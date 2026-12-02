(ns nix-flake-bump-cascade.harness.stub.nix
  "Stands in for `nix`. Records each call, then:

  - `flake update [<input>...] [--flake <dir>] [--refresh]` reads the
    inputs the flake's `flake.nix` declares and writes its `flake.lock`
    as Nix does: an input the lock lacks, or whose `original` the
    `flake.nix` changed, or that the call names, is locked at the tip of
    its ref, or of its default branch, in its bare repository, with its
    own lock there grafted in; every other input keeps its locked
    revision; an entry the `flake.nix` no longer declares is dropped;
    `follows` are kept. An input outside the forge is locked at a fixed
    revision. An input with `flake = false` is locked with no lock of its
    own grafted in. A named input `flake.nix` doesn't declare is Nix's
    error, and so is a `flake.nix` Nix refuses or that declares what the
    stub doesn't take: a transitive input's url, or a follows deeper than
    an input's own input.
    With the marker file `nix-stub-update-fails` in the flake's
    directory, it fails with the marker's text, changing nothing. It
    waits at the hold lever `nix-flake-update` first.
  - `flake check [<dir>]`, of a plain directory path holding a
    `flake.nix` and no other flake reference, records its start, with
    how many checks run at once then, waits at the hold lever
    `nix-flake-check`, records its end
    in `stub/checks.jsonl`, and fails with the text of the marker file
    `nix-stub-check-fails` when the flake's directory holds one.

  The global flags `--extra-experimental-features`, `--option`,
  `--accept-flake-config`, `--print-build-logs`, `--show-trace`,
  `--no-update-lock-file`, `--quiet` and `--keep-going` are taken and
  ignored. Any other call fails, naming it."
  (:require
   [babashka.fs :as fs]
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]
   [nix-flake-bump-cascade.harness.git :as git]
   [nix-flake-bump-cascade.harness.lock :as lock]
   [nix-flake-bump-cascade.harness.stub.common :as common]))

(def update-marker "nix-stub-update-fails")
(def check-marker "nix-stub-check-fails")

(defn parse-args
  "`args` as `{:command [..] :inputs [..] :flake <dir>}`, or nil when a
  flag isn't one the stub takes."
  [args]
  (loop [[a & more :as args] args
         opts {:positional []}]
    (cond
      (empty? args) (let [[group command & rest] (:positional opts)]
                      (assoc opts :command [group command] :inputs (vec rest)))
      (#{"--extra-experimental-features" "--flake" "--commit-lock-file-summary"} a)
      (recur (rest more) (cond-> opts (= "--flake" a) (assoc :flake (first more))))
      (= "--option" a) (recur (drop 2 more) opts)
      (#{"--accept-flake-config" "--print-build-logs" "-L" "--show-trace" "--no-update-lock-file"
         "--quiet" "--keep-going" "--refresh" "--no-build"} a)
      (recur more opts)
      (str/starts-with? a "-") nil
      :else (recur more (update opts :positional conj a)))))

(defn- nix-error [message] (throw (ex-info message {:nix-error true})))

(defn- flake-path
  "The directory path the flake reference `ref` names, read as Nix reads
  it: `.`, `..`, a path starting `./`, `../` or `/`, or any path after
  `path:`, such as `path:sub`. Nix reads a bare word such as `sub` as an
  indirect flake id, looked up in the flake registries, which the
  harness's world has none of, so it fails as Nix fails on an id it
  can't find. Any other reference, such as `github:o/n` or `.#checks`,
  is the stub's error, since the harness's flakes are all in its
  checkouts."
  [ref]
  (let [ref (or ref ".")
        not-a-directory #(nix-error (str "error: nix stub: takes a directory, not the flake reference '" ref "'"))]
    (cond
      (or (str/includes? ref "#") (str/includes? ref "?")) (not-a-directory)
      (str/starts-with? ref "path:") (subs ref (count "path:"))
      (or (#{"." ".."} ref) (re-find #"^(\.\.?)?/" ref)) ref
      (re-find #"^[A-Za-z][A-Za-z0-9+.-]*:" ref) (not-a-directory)
      :else (nix-error (str "error: cannot find flake 'flake:" ref "' in the flake registries")))))

(defn- flake-dir
  "The directory the flake reference `ref` names, from the working
  directory, as `flake-path` reads it."
  [ref]
  (str (fs/canonicalize (fs/path (fs/cwd) (flake-path ref)))))

(defn- plain-flake-dir
  "The directory the flake reference `ref` names, as `flake-path` reads
  it, when it holds a `flake.nix`."
  [ref]
  (let [dir (fs/path (fs/cwd) (flake-path ref))]
    (when-not (fs/exists? (fs/path dir "flake.nix"))
      (nix-error (str "error: path '" (fs/path dir "flake.nix") "' does not exist")))
    (str (fs/canonicalize dir))))

(defn- forge [{:keys [repository]}] {:git-dir (common/forge-path repository)})

(defn- tip-facts
  "The facts of the commit the input `spec` follows: its ref's tip, a
  branch name or a full ref such as `refs/heads/main`, or its default
  branch's, in its bare repository. Throws a `:nix-error` when the ref
  names no commit."
  [{:keys [ref repository] :as spec}]
  (let [o (forge spec)
        branch (or ref (git/default-branch o))
        full-ref (if (str/starts-with? branch "refs/") branch (str "refs/heads/" branch))
        rev (or (git/resolve-commit o full-ref)
                (nix-error (str "error: nix stub: no commit at '" full-ref "' in " repository)))]
    (assoc (git/facts o rev) :branch branch)))

(defn- lock-at
  "The `flake.lock` of the input `spec`'s flake at `rev`, or nil."
  [{:keys [dir] :as spec} rev]
  (let [{:keys [exit out]} (git/run (forge spec) "show" (str rev ":" (if dir (str dir "/") "") "flake.lock"))]
    (when (zero? exit) (lock/read-lock out))))

(defn relock
  "`{:lock :updated}` for the flake in `dir`: its `flake.lock` as `flake
  update <named>...` leaves it, `named` a list of inputs or `:all`, and
  `[name old-locked new-locked]` for each input whose revision moved.
  With no input named, only the inputs the lock lacks or whose original
  changed are locked. Throws `{:nix-error true}` as Nix fails."
  [dir named]
  (let [flake (fs/path dir "flake.nix")
        lock-path (fs/path dir "flake.lock")
        _ (when-not (fs/exists? flake) (nix-error (str "error: path '" flake "' does not exist")))
        declared (flake-nix/inputs (slurp (str flake)))
        current (if (fs/exists? lock-path) (lock/read-lock (slurp (str lock-path))) {"nodes" {"root" {}}})
        nodes (get current "nodes")
        direct (lock/root-inputs current)
        named (if (= :all named) (keys declared) named)]
    (doseq [n named
            :when (not (contains? declared n))]
      (nix-error (str "error: '" n "' does not match any input of this flake")))
    (let [entries (into {}
                        (map (fn [[n spec]]
                               (if (:follows spec)
                                 [n {:follows (lock/follows-path (:follows spec))}]
                                 (let [spec (lock/input spec)
                                       original (lock/original spec)
                                       key (get direct n)
                                       existing (when (string? key) (get nodes key))
                                       flake? (not (false? (:flake spec)))
                                       relock? (or (some #{n} named) (nil? existing)
                                                   (not= original (get existing "original"))
                                                   (not= flake? (get existing "flake" true)))
                                       in-forge? (common/forge-repository? (:repository spec))
                                       locked (cond
                                                (not relock?) (get existing "locked")
                                                in-forge? (lock/locked spec (tip-facts spec))
                                                :else (lock/locked spec (lock/external-facts spec)))]
                                   [n {:original original
                                       :locked locked
                                       :old (get existing "locked")
                                       :flake flake?
                                       :lock (when (and in-forge? flake?) (lock-at spec (get locked "rev")))
                                       :overrides (if flake?
                                                    (update-vals (or (:inputs spec) {})
                                                                 #(lock/follows-path (:follows %)))
                                                    {})}]))))
                        declared)]
      {:lock (lock/lock-file (update-vals entries #(dissoc % :old)))
       :updated (for [[n {:keys [old locked]}] (sort-by key entries)
                      :when (and old locked (not= (get old "rev") (get locked "rev")))]
                  [n old locked])})))

(defn- show [locked]
  (str (if (= "git" (get locked "type"))
         (str "git+" (get locked "url") "?rev=")
         (str "github:" (get locked "owner") "/" (get locked "repo") "/"))
       (get locked "rev")))

(defn- update-flake [{:keys [flake inputs]}]
  (common/hold! "nix-flake-update")
  (let [dir (flake-dir flake)
        marker (fs/path dir update-marker)]
    (when (fs/exists? marker)
      (nix-error (str "error: " (str/trim (slurp (str marker))))))
    (let [{:keys [lock updated]} (relock dir (if (seq inputs) inputs :all))
          lock-path (str (fs/path dir "flake.lock"))
          text (lock/write-lock lock)]
      (binding [*out* *err*]
        (doseq [[n old new] updated]
          (println (str "• Updated input '" n "':\n    '" (show old) "'\n  → '" (show new) "'"))))
      (when-not (and (fs/exists? lock-path) (= text (slurp lock-path)))
        (spit lock-path text)))))

(defn- alive? [pid]
  (let [handle (java.lang.ProcessHandle/of pid)]
    (and (.isPresent handle) (.isAlive (.get handle)))))

(defn- running-checks
  "How many checks hold a file in `stub/checks-running/` with a live
  process."
  []
  (->> (fs/list-dir (common/path "stub" "checks-running"))
       (keep #(parse-long (str (fs/file-name %))))
       (filter alive?)
       count))

(defn- check-flake [{:keys [inputs]}]
  (when (next inputs)
    (nix-error (str "error: nix stub: flake check takes one flake, not " (str/join " " inputs))))
  (let [dir (plain-flake-dir (first inputs))
        pid (.pid (java.lang.ProcessHandle/current))
        running (common/path "stub" "checks-running")
        mine (str (fs/path running (str pid)))
        log (common/path "stub" "checks.jsonl")]
    (fs/create-dirs running)
    (spit mine "")
    (let [failure (try
                    (common/append-line! log {"event" "start" "pid" pid "dir" dir "running" (running-checks)
                                              "time" (common/now)})
                    (common/hold! "nix-flake-check")
                    (let [marker (fs/path dir check-marker)
                          failure (when (fs/exists? marker) (str/trim (slurp (str marker))))]
                      (common/append-line! log {"event" "end" "pid" pid "dir" dir "passed" (nil? failure)
                                                "time" (common/now)})
                      failure)
                    (finally (fs/delete-if-exists mine)))]
      (if failure
        (common/fail! (str "error: " failure))
        (println (str "checked " dir))))))

(defn -main [& args]
  (common/record! "nix" args)
  (let [opts (parse-args args)]
    (try
      (case (:command opts)
        ["flake" "update"] (update-flake opts)
        ["flake" "check"] (check-flake opts)
        (common/fail! (str "nix stub: unexpected call: nix " (str/join " " args))))
      (catch clojure.lang.ExceptionInfo e
        (if (:nix-error (ex-data e))
          (common/fail! (ex-message e))
          (throw e))))))
