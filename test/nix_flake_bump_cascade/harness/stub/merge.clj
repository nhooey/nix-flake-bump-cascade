(ns nix-flake-bump-cascade.harness.stub.merge
  "Stands in for a merge command, as `merge-pull-requests --from <list>
  [--report <file>] [--reason <text>] [<owner/name#N>...]`. Records the
  call, then, for each pull request listed, one `owner/name#N` or URL a
  line of the list or an argument, merges its head branch into its base
  in the bare repository with a merge commit, as GitHub's merge button
  does, and marks it `MERGED` in the state file with its merge commit.

  It waits at the hold lever `merge` first. It leaves a pull request
  named in `$STUB_MERGE_LEAVE`, separated by
  spaces, one not open, and one whose merge conflicts, each named in the
  report, which goes to `--report` or standard output. It exits
  `$STUB_MERGE_EXIT`, by default 0, whatever it merged."
  (:require
   [babashka.fs :as fs]
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.git :as git]
   [nix-flake-bump-cascade.harness.stub.common :as common])
  (:import
   (java.net URI)))

(defn parse-ref
  "The `{:repository :number}` a line such as `o/n#3` or
  `https://github.com/o/n/pull/3` names, or nil for a blank line or a
  `#` comment."
  [line]
  (let [line (str/trim line)]
    (cond
      (or (str/blank? line) (str/starts-with? line "#")) nil
      (str/starts-with? line "https://")
      (let [[_ owner name kind n] (str/split (.getPath (URI. line)) #"/")]
        (when (and (= "pull" kind) (parse-long (or n "")))
          {:repository (str owner "/" name) :number (parse-long n)}))
      :else
      (let [i (str/last-index-of line "#")
            n (when i (parse-long (subs line (inc i))))]
        (when n {:repository (subs line 0 i) :number n})))))

(defn parse-args [args]
  (loop [[a & more :as args] args
         opts {:refs []}]
    (cond
      (empty? args) opts
      (#{"--from" "--report" "--reason"} a) (recur (rest more) (assoc opts (keyword (subs a 2)) (first more)))
      (str/starts-with? a "-") nil
      :else (recur more (update opts :refs conj a)))))

(defn- merge-one
  "Merges the pull request `pr` in its bare repository and returns
  `[outcome merge-commit]`."
  [{:strs [repository number headRefName baseRefName title]}]
  (let [o {:git-dir (common/forge-path repository)}
        base (git/resolve-commit o (str "refs/heads/" baseRefName))
        head (git/resolve-commit o (str "refs/heads/" headRefName))]
    (if-not (and base head)
      [:missing nil]
      (let [{:keys [exit out]} (git/run o "merge-tree" "--write-tree" base head)]
        (if-not (zero? exit)
          [:conflict nil]
          (let [tree (first (str/split-lines out))
                owner (first (str/split repository #"/"))
                commit (git/git o "commit-tree" tree "-p" base "-p" head
                                "-m" (str "Merge pull request #" number " from " owner "/" headRefName)
                                "-m" (or title ""))]
            (git/git o "update-ref" (str "refs/heads/" baseRefName) commit base)
            [:merged commit head]))))))

(defn -main [& args]
  (common/record! "merge-pull-requests" args)
  (common/hold! "merge")
  (let [opts (or (parse-args args)
                 (common/fail! (str "merge stub: unexpected call: " (str/join " " args)) 2))
        lines (concat (when (:from opts) (str/split-lines (slurp (:from opts)))) (:refs opts))
        refs (keep parse-ref lines)
        leave (set (remove str/blank? (str/split (or (System/getenv "STUB_MERGE_LEAVE") "") #"\s+")))
        report (for [{:keys [repository number]} refs
                     :let [label (str repository "#" number)
                           pr (first (filter #(and (common/same-repository? repository (get % "repository"))
                                                   (= number (get % "number")))
                                             (get (common/read-state) "pulls")))]]
                 (cond
                   (some #(common/same-repository? label %) leave) (str "left " label)
                   (nil? pr) (str "missing " label)
                   (not= "OPEN" (get pr "state")) (str "not-open " label)
                   :else
                   (let [[outcome commit head] (merge-one pr)]
                     (when (= :merged outcome)
                       (common/update-state!
                        (fn [state]
                          (update state "pulls"
                                  (fn [pulls]
                                    (mapv #(if (and (common/same-repository? repository (get % "repository"))
                                                    (= number (get % "number")))
                                             (assoc % "state" "MERGED" "mergedAt" (common/now) "closedAt" (common/now)
                                                    "mergeCommit" {"oid" commit} "headRefOid" head)
                                             %)
                                          pulls))))))
                     (str (name outcome) " " label (when commit (str " " commit))))))
        text (str (str/join "\n" (doall report)) "\n")]
    (if (:report opts)
      (spit (:report opts) text)
      (print text))
    (flush)
    (System/exit (parse-long (or (System/getenv "STUB_MERGE_EXIT") "0")))))
