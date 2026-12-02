(ns nix-flake-bump-cascade.harness.git
  "Real git, run for the harness and its stubs, and the parsers of its
  `-z` output."
  (:require
   [babashka.process :as p]
   [clojure.string :as str]))

(def ^:dynamic *env*
  "The whole environment git runs with when a call gives none, or nil
  for this process's own: the harness binds it to its world's, so the
  variables of the process running the tests, such as `GIT_DIR`, never
  reach git; a stub runs in the world's environment already."
  nil)

(defn run
  "Runs git with `args` and returns `{:exit :out :err}`. `opts` takes
  `:dir`, the directory it runs in, `:git-dir`, a bare repository,
  `:env`, the whole environment, by default `*env*`, `:extra-env`,
  variables added to it, `:in`, its standard input, and `:out :bytes`
  for standard output as bytes."
  [{:keys [dir git-dir env extra-env in out]} & args]
  (let [argv (concat ["git"] (when git-dir ["--git-dir" (str git-dir)]) (map str args))
        env (or env *env*)
        result @(apply p/process
                       (cond-> {:out (or out :string) :err :string}
                         env (assoc :env (merge env extra-env))
                         (and (nil? env) extra-env) (assoc :extra-env extra-env)
                         dir (assoc :dir (str dir))
                         in (assoc :in in))
                       argv)]
    (select-keys result [:exit :out :err])))

(defn git
  "Runs git as `run` does and returns its standard output, the last
  newline trimmed; throws with git's standard error on a non-zero exit."
  [opts & args]
  (let [{:keys [exit out err]} (apply run opts args)]
    (when-not (zero? exit)
      (throw (ex-info (str "git " (str/join " " args) " exited " exit ": " err)
                      {:args args :exit exit :err err})))
    (if (string? out) (str/replace out #"\n$" "") out)))

(defn resolve-commit
  "The commit `ref` names in the repository `opts` names, or nil."
  [opts ref]
  (let [{:keys [exit out]} (run opts "rev-parse" "--verify" "--quiet" "--end-of-options" (str ref "^{commit}"))]
    (when (zero? exit) (str/trim out))))

(defn facts
  "The facts a lock records of the commit `rev`: `{:rev :last-modified
  :tree :rev-count}`."
  [opts rev]
  (let [[sha tree time] (str/split (git opts "show" "--no-patch" "--format=%H %T %ct" rev) #" ")]
    {:rev sha
     :tree tree
     :last-modified (parse-long time)
     :rev-count (parse-long (git opts "rev-list" "--count" sha))}))

(defn default-branch
  "The branch HEAD names in the repository `opts` names."
  [opts]
  (git opts "symbolic-ref" "--short" "HEAD"))

(def ^:private statuses
  {\A "added" \M "modified" \D "removed" \R "renamed" \C "copied" \T "changed"})

(defn parse-name-status
  "The files of `git diff --name-status -z` output `s`, each a map with
  GitHub's keys `filename` and `status`, a rename or copy with its
  `previous_filename` too."
  [s]
  (loop [tokens (remove str/blank? (str/split s #"\u0000"))
         files []]
    (if (empty? tokens)
      files
      (let [[code & more] tokens
            status (statuses (first code) "changed")]
        (if (#{"renamed" "copied"} status)
          (let [[from to & rest] more]
            (recur rest (conj files {"filename" to "status" status "previous_filename" from})))
          (let [[path & rest] more]
            (recur rest (conj files {"filename" path "status" status}))))))))

(defn parse-ls-tree
  "The entries of `git ls-tree -z --long` output `s`, each a map with
  the keys `path`, `mode`, `type` and `sha`, a blob with its `size` too."
  [s]
  (->> (str/split s #"\u0000")
       (remove str/blank?)
       (map (fn [entry]
              (let [[meta path] (str/split entry #"\t" 2)
                    [mode type sha size] (str/split (str/trim meta) #"\s+")]
                (cond-> {"path" path "mode" mode "type" type "sha" sha}
                  (= "blob" type) (assoc "size" (parse-long size))))))))
