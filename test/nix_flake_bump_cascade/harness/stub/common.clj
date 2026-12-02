(ns nix-flake-bump-cascade.harness.stub.common
  "What the stubs share: the paths under the stub root, the call log, the
  pull-request state file, read and written under a file lock, the hold
  levers, and the repository a checkout's origin names.

  The stub root is `*root*` when bound, as the harness binds it, else
  `$STUB_ROOT`. It holds:

  - `forge/<owner>/<name>.git`: one bare repository a repository;
  - `stub/pull-requests.json`: an object whose `pulls` holds each pull
    request with its `repository` and the fields `gh pr view --json`
    names;
  - `stub/calls.jsonl`: one line a stub call, with its `program`, `args`
    and `cwd`;
  - `stub/checks.jsonl` and `stub/checks-running/`: the nix stub's
    `flake check` runs;
  - `stub/holds/<lever>`: a hold; `stub/holds/<lever>.started` gets a
    line each time a stub reaches that lever while it is held."
  (:require
   [babashka.fs :as fs]
   [clojure.data.json :as json]
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.git :as git])
  (:import
   (java.io RandomAccessFile)
   (java.time Instant)))

(def ^:dynamic *root* nil)

(defn root []
  (or *root*
      (System/getenv "STUB_ROOT")
      (throw (ex-info "STUB_ROOT is unset: the stubs run only under the test harness" {}))))

(defn path [& parts] (str (apply fs/path (root) parts)))

(defn same-repository?
  "Whether `a` and `b` name one repository, as GitHub compares names:
  without case."
  [a b]
  (and (string? a) (string? b) (= (str/lower-case a) (str/lower-case b))))

(defn forge-name
  "The `owner/name` of the forge's bare repository `repository` names,
  spelled as the forge spells it, matched without case whatever the file
  system, or nil."
  [repository]
  (when (string? repository)
    (let [[owner name] (str/split repository #"/" 2)
          entry (fn [dir wanted]
                  (when (fs/directory? dir)
                    (first (filter #(and (fs/directory? %)
                                         (= (str/lower-case wanted) (str/lower-case (str (fs/file-name %)))))
                                   (fs/list-dir dir)))))]
      (when (and owner name)
        (when-let [o (entry (path "forge") owner)]
          (when-let [n (entry o (str name ".git"))]
            (str (fs/file-name o) "/" (str/replace (str (fs/file-name n)) #"\.git$" ""))))))))

(defn forge-path
  "The bare repository of `repository`, `owner/name`, matched without
  case."
  [repository]
  (path "forge" (str (or (forge-name repository) repository) ".git")))

(defn forge-repository?
  [repository]
  (some? (forge-name repository)))

(defn repository-of-dir
  "The `owner/name` whose bare repository the origin of the checkout at
  `dir` is, or nil."
  [dir]
  (let [{:keys [exit out]} (git/run {:dir dir} "remote" "get-url" "origin")
        forge (str (fs/canonicalize (path "forge")))]
    (when (zero? exit)
      (let [origin (str (fs/canonicalize (str/trim out)))]
        (when (str/starts-with? origin (str forge "/"))
          (str/replace (subs origin (inc (count forge))) #"\.git$" ""))))))

(defn now [] (str (.truncatedTo (Instant/now) java.time.temporal.ChronoUnit/SECONDS)))

(defn with-file-lock
  "Calls `f` holding an exclusive lock on the file `lock-path`, released
  when the file closes."
  [lock-path f]
  (fs/create-dirs (fs/parent lock-path))
  (with-open [file (RandomAccessFile. (str lock-path) "rw")]
    (.lock (.getChannel file))
    (f)))

(defn append-line!
  "Appends `data` as one JSON line to the file `file`, under its lock."
  [file data]
  (with-file-lock (str file ".lock")
    #(spit file (str (json/write-str data :escape-slash false) "\n") :append true)))

(defn record!
  "Records a call of `program` with `args` in `stub/calls.jsonl`, with
  the entries of `extra` too."
  ([program args] (record! program args {}))
  ([program args extra]
   (append-line! (path "stub" "calls.jsonl")
                 (merge {"program" program "args" (vec args) "cwd" (str (fs/cwd))} extra))))

(defn- state-file [] (path "stub" "pull-requests.json"))

(defn read-state []
  (let [file (state-file)]
    (if (fs/exists? file) (json/read-str (slurp file)) {"pulls" []})))

(defn update-state!
  "Replaces the state with `(f state)` under the state file's lock, and
  returns the new state."
  [f]
  (with-file-lock (str (state-file) ".lock")
    #(let [state (f (read-state))
           tmp (str (state-file) ".new")]
       (spit tmp (json/write-str state :escape-slash false))
       (fs/move tmp (state-file) {:replace-existing true :atomic-move true})
       state)))

(defn pull-request-url [repository number]
  (str "https://github.com/" repository "/pull/" number))

(defn hold-file [lever] (path "stub" "holds" lever))

(defn hold!
  "Blocks while the lever `lever` is held, its hold file present, after
  adding this process to the lever's started file; returns at once when
  it isn't held."
  [lever]
  (let [hold (hold-file lever)]
    (when (fs/exists? hold)
      (spit (str hold ".started") (str (.pid (java.lang.ProcessHandle/current)) "\n") :append true)
      (while (fs/exists? hold)
        (Thread/sleep 20)))))

(defn fail!
  "Prints `message` on standard error and exits `code`."
  ([message] (fail! message 1))
  ([message code]
   (binding [*out* *err*] (println message))
   (System/exit code)))
