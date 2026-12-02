(ns nix-flake-bump-cascade.harness.stub.merge-test
  (:require
   [babashka.fs :as fs]
   [clojure.string :as str]
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.cases :as cases]
   [nix-flake-bump-cascade.harness.forge :as forge]
   [nix-flake-bump-cascade.harness.stub.merge :as merge]))

(deftest list-lines-name-pull-requests
  (is (= {:repository "o/n" :number 3} (merge/parse-ref " o/n#3 ")))
  (is (= {:repository "o/n" :number 12} (merge/parse-ref "https://github.com/o/n/pull/12")))
  (is (nil? (merge/parse-ref "")))
  (is (nil? (merge/parse-ref "# a comment")))
  (is (nil? (merge/parse-ref "o/n"))))

(deftest the-listed-pull-requests-merge-in-their-bare-repositories
  (forge/with-world [w cases/four-leaves]
    (let [heads (into {} (for [i [1 2 3]
                               :let [repository (str "o/app-" i)]]
                           [repository (forge/push-branch! w repository "bump" {"flake.lock" (str i "\n")} "Bump")]))
          _ (doseq [repository (keys heads)] (forge/open-pull-request! w repository "bump"))
          _ (forge/commit! w "o/app-3" {"flake.lock" "conflict\n"} "Change the lock on master")
          bases (into {} (for [r (keys heads)] [r (forge/tip w r)]))
          list-file (forge/path w "merge-list.txt")
          report (forge/path w "merge-report.txt")]
      (spit list-file "o/app-1#1\no/app-2#1\no/app-3#1\n")
      (let [{:keys [exit err]} (forge/run w {:env {"STUB_MERGE_LEAVE" "o/app-2#1"}}
                                          "merge-pull-requests" "--from" list-file "--report" report "--reason" "test")]
        (is (zero? exit) err))
      (testing "one merges with a merge commit of its base and head"
        (let [pr (forge/pull-request w "o/app-1" 1)
              commit (get-in pr ["mergeCommit" "oid"])]
          (is (= "MERGED" (get pr "state")))
          (is (= commit (forge/tip w "o/app-1")))
          (is (= (str (get bases "o/app-1") " " (get heads "o/app-1"))
                 (forge/bare-git! w "o/app-1" "show" "--no-patch" "--format=%P" commit)))
          (is (str/starts-with? (forge/bare-git! w "o/app-1" "show" "--no-patch" "--format=%s" commit)
                                "Merge pull request #1 from o/bump"))))
      (testing "one left by name and one that conflicts stay open"
        (is (= ["OPEN" "OPEN"] (map #(get (forge/pull-request w % 1) "state") ["o/app-2" "o/app-3"])))
        (is (= (get bases "o/app-3") (forge/tip w "o/app-3"))))
      (testing "the report names each"
        (let [lines (str/split-lines (slurp report))]
          (is (str/starts-with? (first lines) "merged o/app-1#1 "))
          (is (= ["left o/app-2#1" "conflict o/app-3#1"] (rest lines)))))
      (testing "a merged pull request isn't merged twice"
        (forge/run w {} "merge-pull-requests" "--from" list-file "--report" report)
        (is (= "not-open o/app-1#1" (first (str/split-lines (slurp report))))))
      (is (= 2 (count (forge/calls w "merge-pull-requests")))))))

(deftest pull-requests-are-named-without-case
  (forge/with-world [w cases/nothing-behind]
    (forge/push-branch! w "o/leaf" "change" {"lib.nix" "a\n"} "Change lib")
    (forge/open-pull-request! w "o/leaf" "change")
    (let [list-file (forge/path w "merge-list.txt")
          report (forge/path w "merge-report.txt")
          merge! #(forge/run w {:env %} "merge-pull-requests" "--from" list-file "--report" report)]
      (spit list-file "O/Leaf#1\n")
      (testing "one left by a name of another case stays open"
        (is (zero? (:exit (merge! {"STUB_MERGE_LEAVE" "o/LEAF#1"}))))
        (is (= "left O/Leaf#1\n" (slurp report)))
        (is (= "OPEN" (get (forge/pull-request w "o/leaf" 1) "state"))))
      (testing "and merges by that name"
        (is (zero? (:exit (merge! {}))))
        (is (= "MERGED" (get (forge/pull-request w "o/leaf" 1) "state")))))))

(deftest the-exit-code-is-the-environments
  (forge/with-world [w cases/nothing-behind]
    (let [list-file (forge/path w "empty.txt")]
      (spit list-file "")
      (is (= 7 (:exit (forge/run w {:env {"STUB_MERGE_EXIT" "7"}} "merge-pull-requests" "--from" list-file))))
      (is (fs/exists? list-file)))))
