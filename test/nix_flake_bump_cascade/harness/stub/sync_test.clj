(ns nix-flake-bump-cascade.harness.stub.sync-test
  (:require
   [babashka.process :as p]
   [clojure.string :as str]
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.cases :as cases]
   [nix-flake-bump-cascade.harness.forge :as forge]
   [nix-flake-bump-cascade.harness.lock :as lock]
   [nix-flake-bump-cascade.harness.stub.sync :as sync]))

(def ^:private empty-lock (lock/write-lock (lock/lock-file {})))

(deftest arguments-are-parsed-as-the-real-program-parses-them
  (is (= {:mode "sync" :opts {:repo "o/n" :head "b"}} (sync/parse-args ["--repo" "o/n" "--head=b"])))
  (is (= {:mode "check" :opts {:quiet true}} (sync/parse-args ["check" "--quiet"])))
  (is (= {:help true} (sync/parse-args ["-h"])))
  (is (= {:error "unknown mode: publish (render, sync or check)"} (sync/parse-args ["publish"])))
  (is (= {:error "unknown option: --nope"} (sync/parse-args ["sync" "--nope"])))
  (is (= {:error "--base needs a value"} (sync/parse-args ["--base"])))
  (is (= {:error "unexpected argument: extra"} (sync/parse-args ["sync" "--head" "b" "extra"])))
  (is (= {:error "--pr and --head can't be used together"} (sync/parse-args ["--pr" "1" "--head" "b"]))))

(defn- program [w dir & args]
  (apply forge/run w {:dir dir} "create-or-update-pull-request.sh" args))

(deftest the-repository-is-named-without-case
  (forge/with-world [w cases/nothing-behind]
    (forge/push-branch! w "o/mid" "bump" {"flake.lock" empty-lock} "Bump")
    (let [dir (forge/checkout w "o/mid")]
      (forge/git! w "o/mid" "switch" "--quiet" "bump")
      (is (= "created https://github.com/o/mid/pull/1\n" (:out (program w dir "sync" "--repo" "O/MID"))))
      (is (= "in sync: https://github.com/o/mid/pull/1\n" (:out (program w dir "sync" "--repo" "o/Mid")))))))

(deftest sync-opens-one-pull-request-a-branch
  (forge/with-world [w cases/nothing-behind]
    (let [head (forge/push-branch! w "o/mid" "bump-leaf" {"flake.lock" empty-lock}
                                   "Bump leaf\n\nThe leaf moved.\n\nCo-Authored-By: someone <s@example.org>")
          dir (forge/checkout w "o/mid")
          sync #(program w dir "--repo" "o/mid" "--head" "bump-leaf" "--base" "master")]
      (forge/git! w "o/mid" "switch" "--quiet" "bump-leaf")
      (let [{:keys [exit out]} (sync)]
        (is (zero? exit))
        (is (= "created https://github.com/o/mid/pull/1\n" out)))
      (testing "with the head commit's subject, and its body without trailers"
        (is (= {"number" 1 "state" "OPEN" "title" "Bump leaf" "body" "The leaf moved."
                "headRefName" "bump-leaf" "baseRefName" "master"}
               (select-keys (forge/pull-request w "o/mid" 1)
                            ["number" "state" "title" "body" "headRefName" "baseRefName"])))
        (is (some? (get (forge/pull-request w "o/mid" 1) "createdAt"))))
      (testing "again, in sync"
        (is (= "in sync: https://github.com/o/mid/pull/1\n" (:out (sync))))
        (is (= "in sync: https://github.com/o/mid/pull/1\n" (:out (program w dir "check"))))
        (is (= 1 (count (forge/pull-requests w "o/mid")))))
      (testing "an amended commit is synced, and drifts before"
        (forge/git! w "o/mid" "commit" "--quiet" "--amend" "--message" "Bump the leaf")
        (forge/git! w "o/mid" "push" "--quiet" "--force" "origin" "bump-leaf")
        (is (= 1 (:exit (program w dir "check"))))
        (is (= "synced https://github.com/o/mid/pull/1\n" (:out (program w dir "sync"))))
        (is (= "Bump the leaf" (get (forge/pull-request w "o/mid" 1) "title"))))
      (testing "each call recorded with the commit it ran at"
        (is (= head (get (first (forge/calls w "create-or-update-pull-request.sh")) "head")))))))

(deftest the-range-decides-as-the-real-program-does
  (forge/with-world [w cases/nothing-behind]
    (let [dir (forge/checkout w "o/mid")]
      (testing "an empty range is exit 2"
        (forge/git! w "o/mid" "switch" "--quiet" "--create" "empty")
        (forge/git! w "o/mid" "push" "--quiet" "origin" "empty")
        (let [{:keys [exit err]} (program w dir "sync")]
          (is (= 2 exit))
          (is (str/includes? err "no commits in"))))
      (testing "two commits without an allowed Multi-commit trailer are exit 4"
        (forge/git! w "o/mid" "commit" "--quiet" "--allow-empty" "--message" "One")
        (forge/git! w "o/mid" "commit" "--quiet" "--allow-empty" "--message" "Two")
        (forge/git! w "o/mid" "push" "--quiet" "origin" "empty")
        (is (= 4 (:exit (program w dir "sync"))))
        (is (= [] (forge/pull-requests w "o/mid"))))
      (testing "and with one, the lead commit titles it"
        (forge/git! w "o/mid" "commit" "--quiet" "--allow-empty" "--message" "Three\n\nMulti-commit: run-snapshot")
        (forge/git! w "o/mid" "push" "--quiet" "origin" "empty")
        (is (zero? (:exit (program w dir "sync"))))
        (is (= "Three" (get (forge/pull-request w "o/mid" 1) "title")))
        (is (str/includes? (get (forge/pull-request w "o/mid" 1) "body") "Commits (3)")))
      (testing "a fixup! commit is exit 2"
        (forge/git! w "o/mid" "commit" "--quiet" "--allow-empty" "--message" "fixup! Three")
        (is (= 2 (:exit (program w dir "sync"))))))))

(deftest sync-fails-where-told-or-where-github-would
  (forge/with-world [w cases/nothing-behind]
    (forge/push-branch! w "o/mid" "bump" {"flake.lock" empty-lock} "Bump")
    (let [dir (forge/checkout w "o/mid")]
      (forge/git! w "o/mid" "switch" "--quiet" "bump")
      (let [{:keys [exit err]} (forge/run w {:dir dir :env {"STUB_SYNC_FAIL" "the read-back differs"}}
                                          "create-or-update-pull-request.sh" "sync")]
        (is (= 1 exit))
        (is (str/includes? err "the read-back differs")))
      (testing "a usage error is exit 2"
        (is (= 2 (:exit (program w dir "sync" "--nope"))))
        (is (= 2 (:exit (program w dir "publish")))))
      (testing "a head missing on the forge isn't opened"
        (forge/git! w "o/mid" "switch" "--quiet" "--create" "local-only" "master")
        (forge/git! w "o/mid" "commit" "--quiet" "--allow-empty" "--message" "Local")
        (is (= 1 (:exit (program w dir "sync"))))
        (is (= [] (forge/pull-requests w "o/mid"))))
      (testing "a body edited by hand is exit 3, unless --force"
        (forge/git! w "o/mid" "switch" "--quiet" "bump")
        (is (zero? (:exit (program w dir))))
        (forge/update-pull-request! w "o/mid" 1 {"body" "mine" "bodyEditedByHand" true})
        (is (= 3 (:exit (program w dir "sync"))))
        (is (= "synced https://github.com/o/mid/pull/1\n" (:out (program w dir "sync" "--force"))))))))

(deftest sync-can-be-held-and-killed
  (forge/with-world [w cases/nothing-behind]
    (forge/push-branch! w "o/mid" "bump" {"flake.lock" empty-lock} "Bump")
    (forge/git! w "o/mid" "switch" "--quiet" "bump")
    (forge/hold! w "sync")
    (let [proc (forge/start w {:dir (forge/checkout w "o/mid")} "create-or-update-pull-request.sh" "sync")]
      (forge/await-started w "sync" 1)
      (p/destroy-tree proc)
      @proc
      (forge/release! w "sync")
      (is (= [] (forge/pull-requests w "o/mid"))))))
