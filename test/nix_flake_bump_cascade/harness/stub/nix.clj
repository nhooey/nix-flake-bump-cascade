(ns nix-flake-bump-cascade.harness.stub.nix
  "Stands in for `nix`. Records each call, then:

  - `flake update [<input>...] [--flake <dir>]` and `flake lock [<dir>]`
    wait at the hold lever `nix-flake-update`, fail with the text of the
    marker file `nix-stub-update-fails` when the flake's directory holds
    one, changing nothing, and otherwise run real Nix, `$STUB_REAL_NIX`,
    with the same arguments, in its place: the world's environment
    redirects each input's `git+ssh` URL to its bare repository, so Nix
    locks it offline, and its output, its errors and its exit code are
    Nix's own.
  - `flake check [<dir>]`, of a directory holding a `flake.nix`, records
    its start, with how many checks run at once then, waits at the hold
    lever `nix-flake-check`, records its end in `stub/checks.jsonl`, and
    fails with the text of the marker file `nix-stub-check-fails` when
    the flake's directory holds one. It runs no Nix.

  Each takes a flake only by its directory path, as `flake-path` reads
  it, and fails on any other reference before it runs Nix.

  The global flags `--extra-experimental-features`, `--option`,
  `--accept-flake-config`, `--print-build-logs`, `--show-trace`,
  `--no-update-lock-file`, `--quiet`, `--keep-going`, `--refresh` and
  `--no-build` are taken. Any other call fails, naming it."
  (:require
   [babashka.fs :as fs]
   [babashka.process :as p]
   [clojure.string :as str]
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

(defn- real-nix []
  (or (System/getenv "STUB_REAL_NIX")
      (nix-error "error: nix stub: STUB_REAL_NIX is unset: the stub runs only under the test harness")))

(defn- lock-flake
  "Waits at the lever, fails where the marker says, then becomes real Nix
  run with `args`."
  [{:keys [command flake inputs]} args]
  (common/hold! "nix-flake-update")
  (let [dir (flake-dir (if (= ["flake" "lock"] command) (first inputs) flake))
        marker (fs/path dir update-marker)]
    (when (fs/exists? marker)
      (nix-error (str "error: " (str/trim (slurp (str marker))))))
    (apply p/exec (real-nix) args)))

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
        (["flake" "update"] ["flake" "lock"]) (lock-flake opts args)
        ["flake" "check"] (check-flake opts)
        (common/fail! (str "nix stub: unexpected call: nix " (str/join " " args))))
      (catch clojure.lang.ExceptionInfo e
        (if (:nix-error (ex-data e))
          (common/fail! (ex-message e))
          (throw e))))))
