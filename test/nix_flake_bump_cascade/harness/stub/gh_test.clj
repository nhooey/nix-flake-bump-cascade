(ns nix-flake-bump-cascade.harness.stub.gh-test
  (:require
   [clojure.data.json :as json]
   [clojure.string :as str]
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.cases :as cases]
   [nix-flake-bump-cascade.harness.forge :as forge]
   [nix-flake-bump-cascade.harness.lock :as lock]
   [nix-flake-bump-cascade.harness.stub.common :as common]
   [nix-flake-bump-cascade.harness.stub.gh :as gh])
  (:import
   (java.util Base64)))

(deftest endpoints-route-to-their-answers
  (is (= [:commit {:repository "o/n" :query {} :ref "feature/x"}] (gh/route "repos/o/n/commits/feature/x" {})))
  (is (= [:contents {:repository "o/n" :query {"ref" "abc"} :path "sub/flake.lock" :ref "abc"}]
         (gh/route "/repos/o/n/contents/sub/flake.lock?ref=abc" {})))
  (is (= [:compare {:repository "o/n" :query {} :base "a1" :head "b2"}] (gh/route "repos/o/n/compare/a1...b2" {})))
  (is (= [:tree {:repository "o/n" :query {"recursive" "1"} :ref "master"}]
         (gh/route "repos/o/n/git/trees/master" {"recursive" "1"})))
  (is (= [:pulls {:repository "o/n" :query {"head" "o:b" "state" "all"}}]
         (gh/route "repos/o/n/pulls?head=o%3Ab&state=all" {})))
  (is (= :pull (first (gh/route "repos/o/n/pulls/3" {}))))
  (is (nil? (first (gh/route "graphql" {}))))
  (is (nil? (first (gh/route "repos/o/n/issues" {}))))
  (testing "what lies under a pull request or a commit is no answer of the stub's"
    (doseq [endpoint ["repos/o/n/pulls/3/merge" "repos/o/n/pulls/3/files" "repos/o/n/pulls/3/commits"
                      "repos/o/n/pulls/x" "repos/o/n/commits/abc/pulls" "repos/o/n/commits/abc/status"]]
      (is (nil? (first (gh/route endpoint {}))) endpoint)))
  (testing "nor a list the stub doesn't give"
    (doseq [endpoint ["repos/o/n/branches" "repos/o/n/branches/" "repos/o/n/git/trees"
                      "repos/o/n/git/refs/heads" "repos/o/n/git/refs/heads/" "repos/o/n/commits"]]
      (is (nil? (first (gh/route endpoint {}))) endpoint))))

(deftest content-is-wrapped-as-github-sends-it
  (let [wrapped (gh/wrap-base64 (.getBytes (apply str (repeat 100 "x"))))]
    (is (every? #(<= (count %) 60) (str/split-lines wrapped)))
    (is (str/ends-with? wrapped "\n"))))

(defn- gh [w & args]
  (apply forge/run w {} "gh" args))

(defn- gh-json [w & args]
  (let [{:keys [exit out err]} (apply gh w args)]
    (is (zero? exit) err)
    (json/read-str out)))

(deftest the-forge-answers-from-the-bare-repositories
  (forge/with-world [w cases/one-leaf-behind]
    (let [tip (forge/tip w "o/leaf")
          pinned (forge/locked-rev w "o/mid" "" "leaf")]
      (testing "a repository and its default branch"
        (is (= "master" (get (gh-json w "api" "repos/o/leaf") "default_branch"))))
      (testing "a commit, by branch or sha, with its files"
        (let [commit (gh-json w "api" "repos/o/leaf/commits/master")]
          (is (= tip (get commit "sha")))
          (is (= [pinned] (map #(get % "sha") (get commit "parents"))))
          (is (= "Change the leaf" (get-in commit ["commit" "message"])))
          (is (= [{"filename" "lib.nix" "status" "added"}] (get commit "files"))))
        (is (= pinned (get (gh-json w "api" (str "repos/o/leaf/commits/" pinned)) "sha"))))
      (testing "a lock file's contents at a ref"
        (let [file (gh-json w "api" (str "repos/o/mid/contents/flake.lock?ref=" (forge/tip w "o/mid")))
              text (String. (.decode (Base64/getMimeDecoder) ^String (get file "content")) "UTF-8")]
          (is (= "base64" (get file "encoding")))
          (is (= pinned (get-in (lock/read-lock text) ["nodes" "leaf" "locked" "rev"])))))
      (testing "a directory's entries, a flake without inputs having no lock, as Nix writes none"
        (is (= #{"README.md" "flake.nix" "lib.nix"}
               (set (map #(get % "path") (gh-json w "api" "repos/o/leaf/contents/")))))
        (is (= #{"README.md" "flake.lock" "flake.nix"}
               (set (map #(get % "path") (gh-json w "api" "repos/o/mid/contents/"))))))
      (testing "raw content"
        (is (= "{ }\n" (:out (gh w "api" "repos/o/leaf/contents/lib.nix" "-H" "Accept: application/vnd.github.raw")))))
      (testing "a compare from the pinned revision to the tip"
        (let [compare (gh-json w "api" (str "repos/o/leaf/compare/" pinned "...master"))]
          (is (= "ahead" (get compare "status")))
          (is (= 1 (get compare "ahead_by")))
          (is (= [tip] (map #(get % "sha") (get compare "commits"))))
          (is (= [{"filename" "lib.nix" "status" "added"}] (get compare "files")))))
      (testing "a tree, recursive for any value of recursive, as GitHub reads it"
        (forge/commit! w "o/mid" {"sub/flake.lock" (slurp "test/resources/harness/one-github-input-flake-lock.json")}
                       "Add a sub-flake")
        (testing "whose hand-made lock of a github input reads in GitHub's shape"
          (let [file (gh-json w "api" "repos/o/mid/contents/sub/flake.lock?ref=master")
                text (String. (.decode (Base64/getMimeDecoder) ^String (get file "content")) "UTF-8")]
            (is (= {"owner" "o" "repo" "b" "type" "github"}
                   (get-in (lock/read-lock text) ["nodes" "b" "original"])))))
        (doseq [query ["?recursive=1" "?recursive=0" "?recursive=false"]]
          (is (= ["flake.lock" "sub/flake.lock"]
                 (sort (filter #(str/ends-with? % "flake.lock")
                               (map #(get % "path") (get (gh-json w "api" (str "repos/o/mid/git/trees/master" query)) "tree")))))
              query))
        (is (= ["flake.lock"]
               (filter #(str/ends-with? % "flake.lock")
                       (map #(get % "path") (get (gh-json w "api" "repos/o/mid/git/trees/master") "tree"))))))
      (testing "a branch and its ref"
        (is (= (forge/tip w "o/leaf") (get-in (gh-json w "api" "repos/o/leaf/branches/master") ["commit" "sha"])))
        (is (= (forge/tip w "o/leaf") (get-in (gh-json w "api" "repos/o/leaf/git/ref/heads/master") ["object" "sha"]))))
      (testing "--jq filters the answer, printing compact JSON, as gh prints to a pipe"
        (is (= (str (forge/tip w "o/leaf") "\n") (:out (gh w "api" "repos/o/leaf/commits/master" "--jq" ".sha"))))
        (is (= 1 (count (str/split-lines (:out (gh w "api" "repos/o/leaf/commits/master" "--jq" ".commit.author")))))))
      (testing "--slurp wraps the pages in an array, only with --paginate and without --jq"
        (is (= [[]] (gh-json w "api" "--paginate" "--slurp" "repos/o/leaf/pulls")))
        (is (str/includes? (:err (gh w "api" "--slurp" "repos/o/leaf/pulls")) "`--paginate` required"))
        (is (= 1 (:exit (gh w "api" "--paginate" "--slurp" "--jq" "." "repos/o/leaf/pulls"))))))))

(deftest missing-things-answer-as-github-does
  (forge/with-world [w cases/nothing-behind]
    (let [{:keys [exit out err]} (gh w "api" "repos/o/leaf/contents/missing.nix")]
      (is (= 1 exit))
      (is (= "Not Found" (get (json/read-str out) "message")))
      (is (str/includes? err "(HTTP 404)")))
    (is (str/includes? (:err (gh w "api" "repos/o/leaf/commits/nope")) "No commit found for SHA: nope (HTTP 422)"))
    (is (str/includes? (:err (gh w "api" "repos/o/leaf/contents/flake.lock?ref=nope"))
                       "No commit found for the ref nope (HTTP 404)"))
    (is (str/includes? (:err (gh w "api" "repos/o/absent/commits/master")) "(HTTP 404)"))))

(deftest unexpected-calls-fail-and-are-recorded
  (forge/with-world [w cases/nothing-behind]
    (let [{:keys [exit err]} (gh w "pr" "merge" "1")]
      (is (= 1 exit))
      (is (str/includes? err "unexpected call: gh pr merge 1")))
    (is (= 1 (:exit (gh w "api" "--method" "POST" "repos/o/leaf/pulls"))))
    (testing "a field makes a call a POST unless --method GET says otherwise"
      (is (str/includes? (:err (gh w "api" "repos/o/leaf/pulls" "-f" "title=x")) "unexpected call"))
      (is (zero? (:exit (gh w "api" "--method" "GET" "repos/o/leaf/pulls" "-f" "state=all")))))
    (testing "an endpoint under a pull request fails by name"
      (is (str/includes? (:err (gh w "api" "repos/o/leaf/pulls/1/merge"))
                         "unexpected call: gh api repos/o/leaf/pulls/1/merge")))
    (is (= [["pr" "merge" "1"] ["api" "--method" "POST" "repos/o/leaf/pulls"]]
           (take 2 (map #(get % "args") (forge/calls w "gh")))))))

(deftest pull-requests-have-github-s-rest-shapes
  (forge/with-world [w cases/nothing-behind]
    (doseq [i (range 1 4)]
      (forge/push-branch! w "o/leaf" (str "b" i) {(str "f" i) "x\n"} (str "Change " i))
      (forge/open-pull-request! w "o/leaf" (str "b" i)))
    (testing "the single one has merged and mergeable, and a test merge commit while open"
      (let [pr (gh-json w "api" "repos/o/leaf/pulls/1")]
        (is (= false (get pr "merged")))
        (is (= true (get pr "mergeable")))
        (is (= (str (forge/tip w "o/leaf") " " (forge/tip w "o/leaf" "b1"))
               (forge/bare-git! w "o/leaf" "show" "--no-patch" "--format=%P" (get pr "merge_commit_sha"))))
        (is (some? (get pr "created_at")))))
    (testing "a list item has neither"
      (let [items (gh-json w "api" "repos/o/leaf/pulls")]
        (is (= [3 2 1] (map #(get % "number") items)))
        (is (not-any? #(or (contains? % "merged") (contains? % "mergeable")) items))
        (is (every? #(contains? % "merged_at") items))))
    (testing "head filters only as owner:branch"
      (is (= [2] (map #(get % "number") (gh-json w "api" "repos/o/leaf/pulls?head=o:b2"))))
      (is (= [] (gh-json w "api" "repos/o/leaf/pulls?head=other:b2")))
      (is (= 3 (count (gh-json w "api" "repos/o/leaf/pulls?head=b2")))))
    (testing "state=merged is GitHub's validation failure"
      (is (str/includes? (:err (gh w "api" "repos/o/leaf/pulls?state=merged")) "(HTTP 422)")))
    (testing "pages, by page and per_page, and --paginate reads them all"
      (is (= [2] (map #(get % "number") (gh-json w "api" "repos/o/leaf/pulls?per_page=1&page=2"))))
      (is (= [[3] [2] [1]]
             (map #(map (fn [pr] (get pr "number")) %)
                  (gh-json w "api" "--paginate" "--slurp" "repos/o/leaf/pulls?per_page=1")))))))

(deftest pull-requests-come-from-the-state-file
  (forge/with-world [w cases/nothing-behind]
    (let [head (forge/push-branch! w "o/leaf" "change" {"lib.nix" "a\n"} "Change lib")
          n (forge/open-pull-request! w "o/leaf" "change" :title "Change lib")]
      (forge/push-branch! w "o/leaf" "clash" {"lib.nix" "b\n"} "Clash")
      (forge/open-pull-request! w "o/leaf" "clash")
      (testing "a view by number, by URL and by branch"
        (let [view (gh-json w "pr" "view" (str n) "--repo" "o/leaf" "--json" "number,state,headRefOid,mergeable,url")]
          (is (= {"number" 1 "state" "OPEN" "headRefOid" head "mergeable" "MERGEABLE"
                  "url" "https://github.com/o/leaf/pull/1"}
                 view)))
        (is (= 1 (get (gh-json w "pr" "view" "https://github.com/o/leaf/pull/1" "--json" "number" "--repo" "o/leaf") "number")))
        (is (= 2 (get (gh-json w "pr" "view" "clash" "--repo" "o/leaf" "--json" "number") "number"))))
      (testing "the repository from GH_REPO or the working directory's origin"
        (is (= 1 (get (json/read-str (:out (forge/run w {:env {"GH_REPO" "o/leaf"}} "gh" "pr" "view" "1" "--json" "number")))
                      "number")))
        (is (= 1 (get (json/read-str (:out (forge/run w {:dir (forge/checkout w "o/leaf")} "gh" "pr" "view" "1" "--json" "number")))
                      "number"))))
      (testing "a list by head and state"
        (is (= [{"number" 1}] (gh-json w "pr" "list" "--repo" "o/leaf" "--head" "change" "--json" "number")))
        (is (= [2 1] (map #(get % "number") (gh-json w "pr" "list" "--repo" "o/leaf" "--json" "number,title")))))
      (testing "a pull request that conflicts with its base once the other merges"
        (forge/bare-git! w "o/leaf" "update-ref" "refs/heads/master" head)
        (is (= "CONFLICTING" (get (gh-json w "pr" "view" "2" "--repo" "o/leaf" "--json" "mergeable") "mergeable"))))
      (testing "fields the state sets win, and the REST shape follows them"
        (forge/update-pull-request! w "o/leaf" 2 {"state" "CLOSED"})
        (is (= [] (gh-json w "pr" "list" "--repo" "o/leaf" "--head" "clash" "--json" "number")))
        (is (= {"state" "closed" "merged" false}
               (select-keys (gh-json w "api" "repos/o/leaf/pulls/2") ["state" "merged"]))))
      (testing "an unknown field is refused"
        (is (= 1 (:exit (gh w "pr" "view" "1" "--repo" "o/leaf" "--json" "nope"))))))))

(deftest a-list-the-stub-doesn-t-give-is-an-unexpected-call
  (forge/with-world [w cases/nothing-behind]
    (let [{:keys [exit err]} (gh w "api" "repos/o/leaf/branches")]
      (is (= 1 exit))
      (is (str/includes? err "unexpected call: gh api repos/o/leaf/branches")))))

(deftest repository-names-match-without-case
  (forge/with-world [w cases/nothing-behind]
    (forge/push-branch! w "o/leaf" "change" {"lib.nix" "a\n"} "Change lib")
    (forge/open-pull-request! w "o/leaf" "change")
    (is (= "o/leaf" (binding [common/*root* (:root w)] (common/forge-name "O/LEAF"))))
    (is (nil? (binding [common/*root* (:root w)] (common/forge-name "o/leaves"))))
    (is (= "o/leaf" (get (gh-json w "api" "repos/O/Leaf") "full_name")))
    (is (= 1 (get (gh-json w "pr" "view" "1" "--repo" "O/LEAF" "--json" "number") "number")))
    (is (= [1] (map #(get % "number") (gh-json w "api" "repos/O/Leaf/pulls?head=O:change"))))))

(deftest a-test-merge-commit-stays-until-its-base-or-head-moves
  (forge/with-world [w cases/nothing-behind]
    (forge/push-branch! w "o/leaf" "change" {"lib.nix" "a\n"} "Change lib")
    (forge/open-pull-request! w "o/leaf" "change")
    (let [sha #(get (gh-json w "api" "repos/o/leaf/pulls/1") "merge_commit_sha")
          first-sha (sha)]
      (Thread/sleep 1100)
      (is (= first-sha (sha)))
      (forge/commit! w "o/leaf" {"other.nix" "b\n"} "Move the base")
      (is (not= first-sha (sha))))))
