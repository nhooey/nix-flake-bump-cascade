(ns nix-flake-bump-cascade.harness.forge
  "The test harness: a world of bare repositories, one an `owner/name`,
  each with a checkout whose origin it is, holding flakes whose locks
  point at the bare repositories' commits; and the stubs of `gh`, `nix`,
  the merge command and the PR body program first on `PATH`.

  A world is built from a table, a map of `owner/name` to

      {:flakes {\"\" {:inputs {\"leaf\" \"o/leaf\"}}
                \"sub\" {:inputs {\"top\" {:repository \"o/top\" :type \"git\"}}}}
       :default-branch \"master\"
       :files {\"README.md\" \"text\"}}

  Each flake, by directory, `\"\"` the root, names its inputs as
  `harness.flake-nix/input` takes them: an `owner/name` in the table, a
  map with `:dir`, `:ref`, `:flake false` and `:inputs` follows, an
  `:external` repository outside the forge, or a `{:follows \"a/b\"}`.
  Each names its repository as `git+ssh://git@github.com/<owner>/<name>`,
  which the world's git configuration redirects, owner by owner, to the
  bare repositories, so real Nix locks it, offline.

  Each repository starts with one commit of its `:files` and, in each
  flake's directory, a `flake.nix` without inputs, so a flake that a
  cycle or the flake itself names is a flake before it is locked. Each
  flake is then committed alone, its `flake.nix` and the `flake.lock`
  `nix flake lock` writes for it, an input's flake before the flakes that
  name it, so its lock pins each input at the tip of that moment; a
  cycle is broken at the first flake left by repository and directory.
  An `:external` input's repository is a bare repository of one such
  commit, on its `:ref` or `main`, under `elsewhere/`, which the `gh`
  stub doesn't serve. Last, each of the world's `:commits`, `{:repository
  :files :message}`, lands on its repository's default branch, a file
  whose text is nil removed. Every commit has the date `commit-date`, so
  one world's revisions are the same in each build.

  The world's directory holds `forge/`, `elsewhere/`, `checkouts/`,
  `bin/` (the stubs), `stub/` (their state), `home/`, `state/`
  (`XDG_STATE_HOME`), `config/` and `cache/` (`XDG_CACHE_HOME`, Nix's git
  cache). Every command the harness runs gets the world's environment:
  that `PATH`, `STUB_ROOT`, a git identity and date, no system git
  configuration, the global one holding the redirects,
  `GIT_ALLOW_PROTOCOL=file`, `GIT_SSH_COMMAND=false`, a proxy that
  refuses every connection, Nix's store, state and configuration in the
  run's Nix home, `nix-home`, and no other `GIT_*`, `GH_*`, `NIX_*` or
  proxy variable, or `GITHUB_TOKEN`; so a Nix fetch that no redirect
  serves fails rather than reach the network.

  Each bare repository's `pre-receive` hook waits at the hold lever
  `push`, and refuses a push while `refuse-pushes!` says so."
  (:require
   [babashka.fs :as fs]
   [babashka.process :as p]
   [clojure.data.json :as json]
   [clojure.java.io :as io]
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]
   [nix-flake-bump-cascade.harness.git :as git]
   [nix-flake-bump-cascade.harness.lock :as lock]
   [nix-flake-bump-cascade.harness.stub.common :as common]
   [nix-flake-bump-cascade.harness.stub.nix :as nix-stub])
  (:import
   (java.nio.file.attribute PosixFilePermission)
   (java.util HashSet)))

(def commit-date
  "The author and committer date of every commit a world's git makes."
  "@1700000000 +0000")

(def update-marker
  "A file in a flake's directory that makes the nix stub's `flake update`
  there fail with its text."
  nix-stub/update-marker)

(def check-marker
  "A file in a flake's directory that makes the nix stub's `flake check`
  there fail with its text."
  nix-stub/check-marker)

(def stubs
  "The stubs the world's `bin/` holds, by command name, each the
  namespace whose `-main` runs it."
  {"gh" 'nix-flake-bump-cascade.harness.stub.gh
   "nix" 'nix-flake-bump-cascade.harness.stub.nix
   "merge-pull-requests" 'nix-flake-bump-cascade.harness.stub.merge
   "create-or-update-pull-request.sh" 'nix-flake-bump-cascade.harness.stub.sync})

(def levers
  "The hold levers, each where a stub waits while it is held: in `flake
  update`, `flake check`, the PR body program, the merge command, and a
  push's `pre-receive` hook."
  #{"nix-flake-update" "nix-flake-check" "sync" "merge" "push"})

;; The table: pure.

(defn flakes
  "The flakes of `table`, each `{:repository :dir :inputs}`, inputs as
  `harness.flake-nix/input` gives them, sorted by repository and
  directory."
  [table]
  (sort-by (juxt :repository :dir)
           (for [[repository {:keys [flakes]}] table
                 [dir {:keys [inputs]}] flakes]
             {:repository repository
              :dir dir
              :inputs (update-vals (or inputs {}) flake-nix/input)})))

(defn externals
  "Each `:external` input of `table`, `{:repository :ref}`, sorted."
  [table]
  (->> (flakes table)
       (mapcat (comp vals :inputs))
       (filter :external)
       (map #(select-keys % [:repository :ref]))
       distinct
       (sort-by (juxt :repository :ref))))

(defn- owner [repository] (first (str/split repository #"/" 2)))

(defn- flake-id [{:keys [repository dir]}] [repository (or dir "")])

(defn- forge-input? [spec] (not (or (:follows spec) (:external spec))))

(defn build-order
  "`flakes` in the order the world commits them: each after the flakes
  its inputs name, but for an input naming its own flake; in a cycle,
  the first flake left goes next."
  [flakes]
  (let [ids (set (map flake-id flakes))
        needs (into {} (map (fn [f]
                              [(flake-id f)
                               (->> (vals (:inputs f))
                                    (filter forge-input?)
                                    (map flake-id)
                                    (filter #(and (ids %) (not= % (flake-id f))))
                                    set)])
                            flakes))]
    (loop [done []
           remaining (vec flakes)]
      (if (empty? remaining)
        done
        (let [done-ids (set (map flake-id done))
              next (or (first (filter #(every? done-ids (needs (flake-id %))) remaining))
                       (first remaining))]
          (recur (conj done next) (vec (remove #{next} remaining))))))))

(defn check-table
  "Throws when an input of `table` names a repository the table lacks,
  unless it is `:external`, and when an external repository's owner owns
  a repository of the table, since the world redirects each owner to
  one folder."
  [table]
  (doseq [{:keys [repository dir inputs]} (flakes table)
          [n spec] inputs
          :when (and (forge-input? spec) (not (contains? table (:repository spec))))]
    (throw (ex-info (str repository " " (pr-str dir) " input " n " names " (:repository spec)
                         ", which the table lacks")
                    {:repository repository :input (:repository spec)})))
  (let [owners (set (map owner (keys table)))]
    (doseq [{:keys [repository]} (externals table)
            :when (owners (owner repository))]
      (throw (ex-info (str "external " repository "'s owner owns a repository of the table")
                      {:repository repository}))))
  table)

;; Paths and the environment.

(defn path [world & parts] (str (apply fs/path (:root world) parts)))

(defn bare [world repository] (path world "forge" (str repository ".git")))

(defn external-bare
  "The bare repository of the external repository `repository`."
  [world repository]
  (path world "elsewhere" (str repository ".git")))

(defn checkout [world repository] (path world "checkouts" repository))

(defn default-branch [world repository]
  (get-in world [:table repository :default-branch] "master"))

(defn- temporary-folder []
  (or (System/getenv "TMPDIR") (System/getProperty "java.io.tmpdir")))

(defn- test-root
  "The directory whose files are the harness's namespaces, the stubs'
  classpath."
  []
  (if-let [here (io/resource "nix_flake_bump_cascade/harness/forge.clj")]
    (str (-> (io/file here) fs/canonicalize fs/parent fs/parent fs/parent))
    (throw (ex-info "the harness can't find its own source on the classpath" {}))))

(defn- remove-tree!
  "Removes the directory `dir`, a Nix store's read-only directories too,
  each made writable by its owner first."
  [dir]
  (when (fs/exists? dir)
    (fs/walk-file-tree dir {:pre-visit-dir (fn [d _]
                                             (fs/set-posix-file-permissions
                                              d (doto (HashSet. (fs/posix-file-permissions d))
                                                  (.add PosixFilePermission/OWNER_WRITE)))
                                             :continue)})
    (fs/delete-tree dir)))

(def ^:private nix-home*
  (delay
    (let [nix (or (some-> (fs/which "nix") fs/canonicalize str)
                  (throw (ex-info "nix isn't on PATH: the harness locks its flakes with real Nix" {})))
          dir (str (fs/canonicalize (fs/create-temp-dir {:dir (temporary-folder) :prefix "cascade-nix-"})))]
      (doseq [d ["store" "state" "log" "etc" "var"]] (fs/create-dirs (fs/path dir d)))
      (fs/copy (fs/path (test-root) "resources" "harness" "nix.conf") (fs/path dir "etc" "nix.conf"))
      (.addShutdownHook (Runtime/getRuntime) (Thread. #(remove-tree! dir)))
      {:dir dir :nix nix})))

(defn nix-home
  "The run's Nix home, made once a run and removed at its end, which
  every world shares, Nix's store being content-addressed:
  `{:dir :nix}`, `:nix` the real `nix` on the harness's `PATH`, and
  `:dir` holding Nix's `store/`, `state/`, `log/`, `var/` and
  `etc/nix.conf`, a copy of `test/resources/harness/nix.conf`."
  []
  @nix-home*)

(def ^:private refusing-proxy
  "A proxy no connection reaches, for Nix's and git's HTTP."
  "http://127.0.0.1:9")

(defn env
  "The variables the world sets for each command it runs."
  [world]
  (let [{nix-dir :dir nix :nix} (nix-home)
        nix-path (fn [& parts] (str (apply fs/path nix-dir parts)))]
    (merge
     {"STUB_ROOT" (:root world)
      "STUB_REAL_NIX" nix
      "PATH" (str (path world "bin") ":" (System/getenv "PATH"))
      "HOME" (path world "home")
      "XDG_STATE_HOME" (path world "state")
      "XDG_CONFIG_HOME" (path world "config")
      "XDG_CACHE_HOME" (path world "cache")
      "GIT_CONFIG_NOSYSTEM" "1"
      "GIT_CONFIG_GLOBAL" (path world "home" ".gitconfig")
      "GIT_TERMINAL_PROMPT" "0"
      "GIT_ALLOW_PROTOCOL" "file"
      "GIT_SSH_COMMAND" "false"
      "GIT_AUTHOR_NAME" "test" "GIT_AUTHOR_EMAIL" "test@example.org"
      "GIT_COMMITTER_NAME" "test" "GIT_COMMITTER_EMAIL" "test@example.org"
      "GIT_AUTHOR_DATE" commit-date "GIT_COMMITTER_DATE" commit-date
      "NIX_REMOTE" ""
      "NIX_STORE_DIR" (nix-path "store")
      "NIX_STATE_DIR" (nix-path "state")
      "NIX_LOG_DIR" (nix-path "log")
      "NIX_LOCALSTATE_DIR" (nix-path "var")
      "NIX_CONF_DIR" (nix-path "etc")
      "NIX_USER_CONF_FILES" (nix-path "etc" "nix.conf")}
     (into {} (for [v ["http_proxy" "https_proxy" "all_proxy"]
                    variable [v (str/upper-case v)]]
                [variable refusing-proxy])))))

(defn- left-out? [variable]
  (or (some #(str/starts-with? variable %) ["GIT_" "GH_" "NIX_"])
      (= "GITHUB_TOKEN" variable)
      (#{"http_proxy" "https_proxy" "all_proxy" "no_proxy"} (str/lower-case variable))))

(defn process-env
  "The whole environment of a command the world runs, from `base`, by
  default the harness's own."
  ([world] (process-env world (System/getenv)))
  ([world base]
   (merge (into {} (remove (comp left-out? key)) base) (env world))))

(defn run
  "Runs `cmd` in the world's environment with `:env` added, in `:dir`, by
  default the world's directory, with `:in` as its standard input, and
  returns `{:exit :out :err}`. A command without a slash is looked up on
  that environment's `PATH`, the stubs first, never the harness's own."
  [world {:keys [dir in env]} & cmd]
  (let [environment (merge (process-env world) env)
        [program & args] (map str cmd)
        found (if (str/includes? program "/")
                program
                (or (some-> (fs/which program {:paths (str/split (get environment "PATH") #":")}) str)
                    (throw (ex-info (str program " isn't on the world's PATH") {:program program}))))
        result @(apply p/process
                       (cond-> {:dir (str (or dir (:root world)))
                                :env environment
                                :out :string :err :string}
                         in (assoc :in in))
                       found args)]
    (select-keys result [:exit :out :err])))

(defn start
  "Starts `cmd` as `run` runs it, without waiting: a babashka process,
  for a test that holds it at a lever or kills it."
  [world {:keys [dir env]} & cmd]
  (let [environment (merge (process-env world) env)
        [program & args] (map str cmd)
        found (if (str/includes? program "/")
                program
                (str (fs/which program {:paths (str/split (get environment "PATH") #":")})))]
    (apply p/process {:dir (str (or dir (:root world))) :env environment :out :string :err :string}
           found args)))

(defn- in-checkout [world repository] {:dir (checkout world repository) :env (process-env world)})

(defn- in-bare [world repository] {:git-dir (bare world repository) :env (process-env world)})

(defn git!
  "Runs git in `repository`'s checkout and returns its output; throws on
  failure."
  [world repository & args]
  (apply git/git (in-checkout world repository) args))

(defn bare-git!
  "Runs git in `repository`'s bare repository and returns its output;
  throws on failure."
  [world repository & args]
  (apply git/git (in-bare world repository) args))

(defmacro ^:private in-world
  "Runs `body`, a stub's code run in this process, with the world's stub
  root and git environment."
  [world & body]
  `(binding [common/*root* (:root ~world)
             git/*env* (process-env ~world)]
     ~@body))

;; Reading the forge.

(defn tip
  "The commit `ref`, by default the default branch, names in
  `repository`'s bare repository, or nil."
  ([world repository] (tip world repository (default-branch world repository)))
  ([world repository ref]
   (or (git/resolve-commit (in-bare world repository) (str "refs/heads/" ref))
       (git/resolve-commit (in-bare world repository) ref))))

(defn lock-at
  "The `flake.lock` of `repository`'s flake in `dir`, `\"\"` the root, at
  `ref`, by default the default branch's tip, as data, or nil."
  ([world repository dir] (lock-at world repository dir (tip world repository)))
  ([world repository dir ref]
   (let [{:keys [exit out]} (git/run (in-bare world repository) "show"
                                     (str ref ":" (if (str/blank? dir) "" (str dir "/")) "flake.lock"))]
     (when (zero? exit) (lock/read-lock out)))))

(defn locked-rev
  "The revision the direct input `input` of `repository`'s flake in `dir`
  is locked at, on the default branch's tip."
  [world repository dir input]
  (let [l (lock-at world repository dir)]
    (get-in l ["nodes" (get (lock/root-inputs l) input) "locked" "rev"])))

(defn- read-jsonl [file]
  (if (fs/exists? file)
    (mapv json/read-str (remove str/blank? (str/split-lines (slurp file))))
    []))

(defn calls
  "The stub calls recorded, each a map with the keys `program`, `args`
  and `cwd`, of `program` alone when given."
  ([world] (read-jsonl (path world "stub" "calls.jsonl")))
  ([world program] (filterv #(= program (get % "program")) (calls world))))

(defn check-events
  "The nix stub's `flake check` starts and ends, in order."
  [world]
  (read-jsonl (path world "stub" "checks.jsonl")))

(defn max-concurrent-checks
  "The most `flake check` runs alive at once that any start saw."
  [world]
  (reduce max 0 (keep #(get % "running") (check-events world))))

(defn pull-requests
  "The pull requests of the state file, of `repository` alone when given."
  ([world] (get (in-world world (common/read-state)) "pulls" []))
  ([world repository]
   (filterv #(= repository (get % "repository")) (pull-requests world))))

(defn pull-request [world repository number]
  (first (filter #(= number (get % "number")) (pull-requests world repository))))

;; Holds.

(defn hold!
  "Holds `lever`: each stub that reaches it waits until `release!`."
  [world lever]
  (assert (levers lever) (str "no lever " lever))
  (fs/create-dirs (path world "stub" "holds"))
  (spit (path world "stub" "holds" lever) ""))

(defn release! [world lever]
  (fs/delete-if-exists (path world "stub" "holds" lever)))

(defn started
  "How many times a stub has reached the held `lever`."
  [world lever]
  (let [file (path world "stub" "holds" (str lever ".started"))]
    (if (fs/exists? file) (count (remove str/blank? (str/split-lines (slurp file)))) 0)))

(defn await-started
  "Waits until `lever` has been reached `n` times, and throws after
  `timeout-ms`, by default 60 s."
  [world lever n & {:keys [timeout-ms] :or {timeout-ms 60000}}]
  (let [deadline (+ (System/currentTimeMillis) timeout-ms)]
    (loop []
      (cond
        (>= (started world lever) n) true
        (> (System/currentTimeMillis) deadline)
        (throw (ex-info (str "lever " lever " reached " (started world lever) " times, not " n) {}))
        :else (do (Thread/sleep 20) (recur))))))

;; Changing the forge.

(defn- write-files!
  "Writes each path of `files` in `repository`'s checkout, removing one
  whose text is nil, and stages them."
  [world repository files]
  (let [dir (checkout world repository)]
    (doseq [[file text] files
            :let [target (fs/path dir file)]]
      (if (nil? text)
        (git! world repository "rm" "--quiet" "--force" "--" file)
        (do (fs/create-dirs (fs/parent target))
            (spit (str target) text)
            (git! world repository "add" "--" file))))))

(defn- sync-checkout!
  "Brings `repository`'s checkout to its default branch's tip in the bare
  repository, which a merge may have moved, unless it is there."
  [world repository]
  (let [branch (default-branch world repository)
        [head ref] (str/split-lines (git! world repository "rev-parse" "HEAD" "--symbolic-full-name" "HEAD"))]
    (when-not (and (= ref (str "refs/heads/" branch)) (= head (tip world repository)))
      (git! world repository "switch" "--quiet" branch)
      (git! world repository "fetch" "--quiet" "origin")
      (git! world repository "merge" "--quiet" "--ff-only" (str "origin/" branch)))))

(defn commit!
  "Commits `files`, a map of path to text, nil to remove one, on
  `repository`'s default branch with `message`, pushes it, and returns
  the commit."
  [world repository files message]
  (sync-checkout! world repository)
  (write-files! world repository files)
  (git! world repository "commit" "--quiet" "--allow-empty" "--message" message)
  (git! world repository "push" "--quiet" "origin" (default-branch world repository))
  (git! world repository "rev-parse" "HEAD"))

(defn push-branch!
  "Makes `branch` in `repository` from its default branch's tip with one
  commit of `files` and `message`, pushes it, and returns the commit."
  [world repository branch files message]
  (sync-checkout! world repository)
  (git! world repository "switch" "--quiet" "--create" branch)
  (write-files! world repository files)
  (git! world repository "commit" "--quiet" "--allow-empty" "--message" message)
  (git! world repository "push" "--quiet" "origin" branch)
  (let [sha (git! world repository "rev-parse" "HEAD")]
    (git! world repository "switch" "--quiet" (default-branch world repository))
    sha))

(defn open-pull-request!
  "Opens a pull request in the state file from `branch` to `:base`, by
  default the default branch, titled `:title`, and returns its number."
  [world repository branch & {:keys [base title]}]
  (let [state (in-world world
                (common/update-state!
                 (fn [state]
                   (let [number (inc (reduce max 0 (keep #(when (= repository (get % "repository")) (get % "number"))
                                                         (get state "pulls"))))]
                     (update state "pulls" (fnil conj [])
                             {"repository" repository "number" number "state" "OPEN"
                              "title" (or title branch) "body" ""
                              "headRefName" branch
                              "baseRefName" (or base (default-branch world repository))
                              "createdAt" (common/now)})))))]
    (get (last (get state "pulls")) "number")))

(defn update-pull-request!
  "Merges `fields`, a map of `gh pr view --json` field names to values,
  such as `state`, `statusCheckRollup` or the stub's own
  `bodyEditedByHand`, into `repository`'s pull request `number`."
  [world repository number fields]
  (in-world world
    (common/update-state!
     (fn [state]
       (update state "pulls"
               (fn [pulls]
                 (mapv #(if (and (= repository (get % "repository")) (= number (get % "number")))
                          (merge % fields)
                          %)
                       pulls)))))))

(defn- refusal
  "The refusal file of `repository`, under the forge's spelling of its
  name, as the `pre-receive` hook reads it from the repository's folder."
  [world repository]
  (path world "stub" "refuse-pushes" (or (in-world world (common/forge-name repository)) repository)))

(defn refuse-pushes!
  "Makes `repository`'s bare repository refuse every push with `message`."
  [world repository message]
  (fs/create-dirs (fs/parent (refusal world repository)))
  (spit (refusal world repository) message))

(defn accept-pushes!
  "Takes away the refusal `refuse-pushes!` set."
  [world repository]
  (fs/delete-if-exists (refusal world repository)))

;; Building the world.

(defn- write-executable! [file text]
  (fs/create-dirs (fs/parent file))
  (spit (str file) text)
  (fs/set-posix-file-permissions file "rwxr-xr-x"))

(defn- write-stubs!
  "Writes each stub in `bin/`: a shell script that runs its namespace with
  this babashka."
  [world]
  (let [bb (str (or (fs/which "bb") (throw (ex-info "bb isn't on PATH" {}))))
        classpath (test-root)]
    (doseq [[command ns] stubs]
      (write-executable! (path world "bin" command)
                         (str "#!/bin/sh\n"
                              "exec '" bb "' --classpath '" classpath "' --main " ns " \"$@\"\n")))))

(defn- pre-receive
  "The `pre-receive` hook every bare repository gets: it waits while the
  lever `push` is held, then refuses a push while `refuse-pushes!` says
  so."
  []
  (fs/path (test-root) "resources" "harness" "pre-receive.sh"))

(defn- flake-path
  "The path of `file` in the flake directory `dir`, `\"\"` the root."
  [dir file]
  (if (str/blank? dir) file (str dir "/" file)))

(defn- description [repository dir]
  (str repository (when-not (str/blank? dir) (str " " dir))))

(defn- unlocked-flake
  "The `flake.nix` a flake has before it is locked: without inputs."
  [repository dir]
  (flake-nix/write (str (description repository dir) ", before its inputs") {}))

(defn- write-redirects!
  "Writes the world's global git configuration: each owner's
  `ssh://git@github.com/<owner>/` redirected with `insteadOf` to its
  folder of bare repositories, `forge/<owner>/` or, for an external
  repository, `elsewhere/<owner>/`, where git finds `<name>.git` for
  `<name>`. An owner's prefix ends in `/`, so it matches no other owner."
  [world]
  (let [file (path world "home" ".gitconfig")
        owners (concat (for [repository (keys (:table world))] [(owner repository) "forge"])
                       (for [{:keys [repository]} (externals (:table world))] [(owner repository) "elsewhere"]))]
    (fs/delete-if-exists file)
    (doseq [[o folder] (sort (distinct owners))]
      (git/git {:env (process-env world)} "config" "--file" file "--add"
               (str "url." (str (fs/path (:root world) folder o)) "/.insteadOf")
               (str flake-nix/github-ssh o "/")))))

(defn- start-repository!
  "Makes `repository`'s bare repository, with its hook, and its checkout,
  with one commit of the table's `:files` and a `flake.nix` without
  inputs in each flake's directory, pushed."
  [world repository]
  (let [branch (default-branch world repository)
        files (merge {"README.md" (str "# " repository "\n")}
                     (into {} (for [dir (keys (get-in world [:table repository :flakes]))]
                                [(flake-path dir "flake.nix") (unlocked-flake repository dir)]))
                     (get-in world [:table repository :files]))]
    (fs/create-dirs (fs/parent (bare world repository)))
    (fs/create-dirs (checkout world repository))
    (git/git {:dir (:root world) :env (process-env world)}
             "init" "--quiet" "--bare" (str "--initial-branch=" branch) (bare world repository))
    (let [hook (fs/path (bare world repository) "hooks" "pre-receive")]
      (fs/copy (pre-receive) hook {:replace-existing true})
      (fs/set-posix-file-permissions hook "rwxr-xr-x"))
    (git! world repository "init" "--quiet" (str "--initial-branch=" branch))
    (git! world repository "remote" "add" "origin" (bare world repository))
    (write-files! world repository files)
    (git! world repository "commit" "--quiet" "--message" (str "Start " repository))
    (git! world repository "push" "--quiet" "--set-upstream" "origin" branch)))

(defn- start-external!
  "Makes the external repository `repository`'s bare repository, with
  one commit, on `ref` or `main`, of a root `flake.nix` without inputs."
  [world {:keys [repository ref]}]
  (let [branch (or ref "main")
        o {:git-dir (external-bare world repository) :env (process-env world)}
        blob (do (fs/create-dirs (fs/parent (external-bare world repository)))
                 (git/git {:env (process-env world)} "init" "--quiet" "--bare" (str "--initial-branch=" branch)
                          (external-bare world repository))
                 (git/git (assoc o :in (unlocked-flake repository "")) "hash-object" "-w" "--stdin"))
        tree (git/git (assoc o :in (str "100644 blob " blob "\tflake.nix\n")) "mktree")
        commit (git/git o "commit-tree" tree "-m" (str "Start " repository))]
    (git/git o "update-ref" (str "refs/heads/" branch) commit)))

(defn lock-flake!
  "Runs real Nix's `nix flake lock` in `dir`, in the world's environment,
  past the nix stub, and returns the `flake.lock` it writes, or nil for a
  flake without inputs, for which Nix writes none; throws with Nix's
  standard error when it fails."
  [world dir]
  (let [{:keys [exit err]} (run world {:dir (str dir)} (:nix (nix-home)) "flake" "lock")
        file (fs/path dir "flake.lock")]
    (when-not (zero? exit)
      (throw (ex-info (str "nix flake lock in " dir " exited " exit ": " err) {:dir (str dir) :err err})))
    (when (fs/exists? file) (slurp (str file)))))

(defn- commit-flake!
  "Commits the flake `flake`: its `flake.nix`, and the `flake.lock` real
  Nix writes for it, each input at its tip, when it has inputs."
  [world {:keys [repository dir inputs]}]
  (sync-checkout! world repository)
  (let [nix (flake-nix/write (description repository dir) inputs)
        flake-dir (fs/path (checkout world repository) (or dir ""))
        _ (write-files! world repository {(flake-path dir "flake.nix") nix})
        lock (lock-flake! world flake-dir)]
    (commit! world repository
             (cond-> {(flake-path dir "flake.nix") nix}
               lock (assoc (flake-path dir "flake.lock") lock))
             (str "Lock " (if (str/blank? dir) "the root flake" dir)))))

(defn world!
  "Builds the world `spec`, `{:repositories <table> :commits [...]}`, in
  the new directory `dir`, by default one under `$TMPDIR`, and returns it:
  `{:root :table}`, for the functions of this namespace."
  ([spec] (world! (str (fs/create-temp-dir {:dir (temporary-folder) :prefix "cascade-world-"})) spec))
  ([dir {:keys [repositories commits]}]
   (let [world {:root (str (fs/canonicalize dir)) :table (check-table repositories)}]
     (doseq [d ["home" "state" "config" "cache" "stub"]] (fs/create-dirs (path world d)))
     (write-redirects! world)
     (write-stubs! world)
     (doseq [repository (sort (keys repositories))] (start-repository! world repository))
     (doseq [external (externals repositories)] (start-external! world external))
     (doseq [flake (build-order (flakes repositories))] (commit-flake! world flake))
     (doseq [{:keys [repository files message]} commits]
       (commit! world repository files (or message (str "Change " repository))))
     world)))

(defonce ^:private templates (atom {}))

(defn- template
  "The world `spec` builds, built once for the run and kept as the
  template its copies come from."
  [spec]
  (or (get @templates spec)
      (let [world (world! spec)]
        (.addShutdownHook (Runtime/getRuntime) (Thread. #(fs/delete-tree (:root world))))
        (swap! templates assoc spec world)
        world)))

(defn copy-world!
  "A copy of `world` in a new directory, its redirects to its own bare
  repositories, each checkout's origin its own copy of the bare
  repository, and its index refreshed, so the copy's new file stats don't
  read as changes."
  [world]
  (let [dir (fs/create-temp-dir {:dir (temporary-folder) :prefix "cascade-world-"})
        copy (assoc world :root (str (fs/canonicalize dir)))]
    (fs/copy-tree (:root world) (:root copy) {:copy-attributes true :replace-existing true})
    (write-redirects! copy)
    (doseq [repository (keys (:table world))]
      (git! copy repository "remote" "set-url" "origin" (bare copy repository))
      (git/run (in-checkout copy repository) "update-index" "-q" "--refresh"))
    copy))

(defmacro with-world
  "Binds `sym` to a copy of the world `spec` builds, the build done once
  a run, for `body`, and removes the copy after, unless `$KEEP_WORLD` is
  set."
  [[sym spec] & body]
  `(let [~sym (copy-world! (#'template ~spec))]
     (try ~@body
          (finally (when-not (System/getenv "KEEP_WORLD") (fs/delete-tree (:root ~sym)))))))

(defn manifest
  "Each repository of the world, `{:repository :checkout :default-branch}`,
  for a plan file's repository manifest."
  [world]
  (mapv (fn [repository]
          {:repository repository
           :checkout (checkout world repository)
           :default-branch (default-branch world repository)})
        (sort (keys (:table world)))))
