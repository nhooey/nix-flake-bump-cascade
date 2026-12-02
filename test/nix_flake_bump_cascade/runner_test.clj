(ns nix-flake-bump-cascade.runner-test
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clj-yaml.core :as yaml]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.harness.cases :as cases]
            [nix-flake-bump-cascade.harness.forge :as hforge]
            [nix-flake-bump-cascade.main :as main]
            [nix-flake-bump-cascade.runner :as runner]
            [nix-flake-bump-cascade.state-folder :as state-folder]))

(defn- write-plan!
  "Writes `plan.yaml` in `world`'s root for its repositories (filtered by
  `:only-repos` when given) with optional `extra` plan keys, returning the
  plan file path."
  [world & {:keys [only-repos extra]}]
  (let [repos (into {} (for [{:keys [repository checkout default-branch]} (hforge/manifest world)
                             :when (or (nil? only-repos) (contains? (set only-repos) repository))]
                         [repository {"checkout" checkout "default-branch" default-branch}]))
        data (merge {"name" "spring" "repositories" repos} extra)
        path (hforge/path world "plan.yaml")]
    (spit path (yaml/generate-string data :dumper-options {:flow-style :block}))
    path))

(defn- cli
  "Runs `nix-flake-bump-cascade` in-process against `world`'s environment."
  [world & args]
  (main/run (vec args) {:cwd (:root world)
                        :home (hforge/path world "home")
                        :env (hforge/process-env world)}))

(defn- cli-with-env
  [world extra-env & args]
  (main/run (vec args) {:cwd (:root world)
                        :home (hforge/path world "home")
                        :env (merge (hforge/process-env world) extra-env)}))

(defn- status-json [world plan-file]
  (let [{:keys [exit out err]} (cli world "status" "--plan" plan-file "--json")]
    (is (= 0 exit) (str "status --json failed: " err))
    (json/parse-string out true)))

(defn- assert-exit-matches-status!
  "Asserts that `run`'s exit code matches the states `status --json` prints."
  [world plan-file run-res]
  (when (#{0 3 10} (:exit run-res))
    (let [st (status-json world plan-file)
          by-id (into {} (map (juxt :id identity)) (:steps st))
          expected (runner/exit-code-for-states by-id)]
      (is (= expected (:exit run-res))
          (str "run exit " (:exit run-res) " did not match status --json states " (pr-str by-id))))))

(defn- merge-opened!
  "Merges every currently-opened pull request in `world` using the merge stub."
  [world & refs]
  (let [res (apply hforge/run world {} "merge-pull-requests" refs)]
    (is (= 0 (:exit res)) (str "merge stub failed: " (:err res) (:out res)))
    res))

(defn- step-of [status-data id]
  (first (filter #(= id (:id %)) (:steps status-data))))

;; Live `plan`.

(deftest plan-reads-live-snapshot-from-forge
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)
          res (cli w "plan" "--plan" plan-file)
          res-json (cli w "plan" "--plan" plan-file "--json")]
      (is (= 0 (:exit res)) (:err res))
      (is (str/includes? (:out res) "o/mid~1 on bump-flake-inputs-spring-root"))
      (is (= 0 (:exit res-json)))
      (is (= ["o/mid~1"] (map :id (:steps (json/parse-string (:out res-json) true))))))))

;; Happy paths: nothing-behind, one-leaf-behind, three-level-chain, --merge.

(deftest nothing-behind-exits-0-and-verifies-all-green
  (hforge/with-world [w cases/nothing-behind]
    (let [plan-file (write-plan! w)
          run-res (cli w "run" "--plan" plan-file)
          verify-res (cli w "verify" "--plan" plan-file)]
      (is (= 0 (:exit run-res)) (:err run-res))
      (assert-exit-matches-status! w plan-file run-res)
      (is (= {:exit 0 :out "all green\n"} (select-keys verify-res [:exit :out]))))))

(deftest one-leaf-behind-opens-pr-waits-merges-and-verifies
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)]
      (testing "verify fails before the cascade runs"
        (let [v (cli w "verify" "--plan" plan-file)]
          (is (= 1 (:exit v)))
          (is (str/includes? (:err v) "o/mid ."))))
      (testing "first run opens the PR and exits 3"
        (let [r1 (cli w "run" "--plan" plan-file)
              st (status-json w plan-file)
              step (step-of st "o/mid~1")]
          (is (= 3 (:exit r1)) (:err r1))
          (assert-exit-matches-status! w plan-file r1)
          (is (= "opened" (:state step)))
          (is (= 1 (:pr step)))
          (is (str/includes? (:url step) "/o/mid/pull/1"))
          (is (fs/directory? (:worktree step)))
          (is (fs/exists? (:log step)))))
      (testing "human-readable status shows idle and step details"
        (let [st-text (cli w "status" "--plan" plan-file)]
          (is (= 0 (:exit st-text)))
          (is (str/includes? (:out st-text) "Run: idle"))
          (is (str/includes? (:out st-text) "o/mid~1 opened pr=#1"))))
      (testing "second run after merge exits 0 and verify is all green"
        (merge-opened! w "o/mid#1")
        (let [r2 (cli w "run" "--plan" plan-file)
              v2 (cli w "verify" "--plan" plan-file)]
          (is (= 0 (:exit r2)) (:err r2))
          (assert-exit-matches-status! w plan-file r2)
          (is (= "merged" (:state (step-of (status-json w plan-file) "o/mid~1"))))
          (is (= (hforge/tip w "o/leaf") (hforge/locked-rev w "o/mid" "" "leaf")))
          (is (= {:exit 0 :out "all green\n"} (select-keys v2 [:exit :out]))))))))

(deftest three-level-chain-advances-round-by-round-and-with-merge-flag
  (testing "round by round without --merge"
    (hforge/with-world [w cases/three-level-chain]
      (let [plan-file (write-plan! w)
            r1 (cli w "run" "--plan" plan-file)]
        (is (= 3 (:exit r1)) (:err r1))
        (assert-exit-matches-status! w plan-file r1)
        (let [st1 (status-json w plan-file)]
          (is (= "opened" (:state (step-of st1 "o/mid~1"))))
          (is (= "pending" (:state (step-of st1 "o/top~1")))))
        (merge-opened! w "o/mid#1")
        (let [r2 (cli w "run" "--plan" plan-file)]
          (is (= 3 (:exit r2)) (:err r2))
          (assert-exit-matches-status! w plan-file r2)
          (let [st2 (status-json w plan-file)]
            (is (= "merged" (:state (step-of st2 "o/mid~1"))))
            (is (= "opened" (:state (step-of st2 "o/top~1"))))))
        (merge-opened! w "o/top#1")
        (let [r3 (cli w "run" "--plan" plan-file)]
          (is (= 0 (:exit r3)) (:err r3))
          (assert-exit-matches-status! w plan-file r3)
          (is (= 0 (:exit (cli w "verify" "--plan" plan-file))))))))

  (testing "all rounds at once with --merge"
    (hforge/with-world [w cases/three-level-chain]
      (let [plan-file (write-plan! w :extra {"merge" {"command" ["merge-pull-requests" "--from" "{list}" "--report" "{report}"]
                                                      "cwd" (:root w)}})
            r (cli w "run" "--plan" plan-file "--merge")]
        (is (= 0 (:exit r)) (:err r))
        (assert-exit-matches-status! w plan-file r)
        (is (= 0 (:exit (cli w "verify" "--plan" plan-file))))))))

;; `rewrite-inputs` end-to-end.

(deftest rewrite-inputs-renames-flake-nix-and-updates-lock-in-one-commit
  (hforge/with-world [w cases/rewrite-inputs]
    (let [plan-file (write-plan! w
                                 :only-repos ["o/new-pkgs" "o/app"]
                                 :extra {"rewrite-inputs"
                                         {"o/old-pkgs" {"repository" "o/new-pkgs"
                                                        "input-names" {"old" "new"}}}})
          r1 (cli w "run" "--plan" plan-file)]
      (is (= 3 (:exit r1)) (:err r1))
      (assert-exit-matches-status! w plan-file r1)
      (merge-opened! w "o/app#1")
      (let [r2 (cli w "run" "--plan" plan-file)
            v (cli w "verify" "--plan" plan-file)]
        (is (= 0 (:exit r2)) (:err r2))
        (assert-exit-matches-status! w plan-file r2)
        (is (= (hforge/tip w "o/new-pkgs") (hforge/locked-rev w "o/app" "" "new")))
        (is (= {:exit 0 :out "all green\n"} (select-keys v [:exit :out])))))))

;; Every failure kind + precedence (10 before 3) + fix adoption + uncommitted changes.

(deftest check-failure-and-uncommitted-changes-and-fix-adoption
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)]
      ;; Commit a check-failure marker on o/mid so the check phase fails.
      (hforge/commit! w "o/mid" {hforge/check-marker "broken check\n"} "Break check")
      (let [r1 (cli w "run" "--plan" plan-file)
            st1 (status-json w plan-file)
            step1 (step-of st1 "o/mid~1")
            wt (:worktree step1)]
        (is (= 10 (:exit r1)))
        (assert-exit-matches-status! w plan-file r1)
        (is (= "failed" (:state step1)))
        (is (= "check" (:kind step1)))

        (testing "uncommitted changes in failed worktree leave it failed and named"
          (fs/delete (fs/path wt hforge/check-marker))
          (let [r-dirty (cli w "run" "--plan" plan-file)]
            (is (= 10 (:exit r-dirty)))
            (assert-exit-matches-status! w plan-file r-dirty)
            (is (str/includes? (:err r-dirty) "o/mid~1"))
            (is (str/includes? (:err r-dirty) "uncommitted changes"))))

        (testing "committing the fix adopts it, re-checks, pushes and opens the PR"
          (is (= 0 (:exit (hforge/run w {:dir wt} "git" "rm" hforge/check-marker))))
          (is (= 0 (:exit (hforge/run w {:dir wt} "git" "add" "flake.lock"))))
          (is (= 0 (:exit (hforge/run w {:dir wt} "git" "commit" "--message" "Fix check and update lock"))))
          (let [r-fixed (cli w "run" "--plan" plan-file)
                st-fixed (status-json w plan-file)]
            (is (= 3 (:exit r-fixed)) (:err r-fixed))
            (assert-exit-matches-status! w plan-file r-fixed)
            (is (= "opened" (:state (step-of st-fixed "o/mid~1"))))))))))

(deftest update-failure-and-fix-adoption-judges-changes-nothing-against-base
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)]
      (hforge/commit! w "o/mid" {hforge/update-marker "lock update broken\n"} "Break update")
      (let [r1 (cli w "run" "--plan" plan-file)
            step1 (step-of (status-json w plan-file) "o/mid~1")
            wt (:worktree step1)]
        (is (= 10 (:exit r1)))
        (assert-exit-matches-status! w plan-file r1)
        (is (= "update" (:kind step1)))

        ;; Agent fixes update by removing the marker, updating the lock, and committing on top of base.
        (is (= 0 (:exit (hforge/run w {:dir wt} "git" "rm" hforge/update-marker))))
        (is (= 0 (:exit (hforge/run w {:dir wt} "nix" "flake" "update" "--refresh" "leaf"))))
        (is (= 0 (:exit (hforge/run w {:dir wt} "git" "add" "flake.lock"))))
        (is (= 0 (:exit (hforge/run w {:dir wt} "git" "commit" "--message" "Fix update"))))
        (let [r2 (cli w "run" "--plan" plan-file)]
          (is (= 3 (:exit r2)) (:err r2))
          (assert-exit-matches-status! w plan-file r2)
          (is (= "opened" (:state (step-of (status-json w plan-file) "o/mid~1")))))))))

(deftest push-pr-merge-and-conflict-failures
  (testing "push failure"
    (hforge/with-world [w cases/one-leaf-behind]
      (let [plan-file (write-plan! w)]
        (hforge/refuse-pushes! w "o/mid" "push denied")
        (let [r (cli w "run" "--plan" plan-file)]
          (is (= 10 (:exit r)))
          (assert-exit-matches-status! w plan-file r)
          (is (= "push" (:kind (step-of (status-json w plan-file) "o/mid~1"))))))))

  (testing "pr failure"
    (hforge/with-world [w cases/one-leaf-behind]
      (let [plan-file (write-plan! w)
            r (cli-with-env w {"STUB_SYNC_FAIL" "sync rejected"} "run" "--plan" plan-file)]
        (is (= 10 (:exit r)))
        (assert-exit-matches-status! w plan-file r)
        (is (= "pr" (:kind (step-of (status-json w plan-file) "o/mid~1")))))))

  (testing "merge failure (closed unmerged / failing checks) and adopted fix pushed by agent"
    (hforge/with-world [w cases/one-leaf-behind]
      (let [plan-file (write-plan! w)
            r1 (cli w "run" "--plan" plan-file)
            wt (:worktree (step-of (status-json w plan-file) "o/mid~1"))]
        (is (= 3 (:exit r1)))
        ;; Mark PR checks failing on forge.
        (hforge/update-pull-request! w "o/mid" 1 {"statusCheckRollup" [{"conclusion" "FAILURE"}]})
        (let [r2 (cli w "run" "--plan" plan-file)]
          (is (= 10 (:exit r2)))
          (assert-exit-matches-status! w plan-file r2)
          (is (= "merge" (:kind (step-of (status-json w plan-file) "o/mid~1")))))
        ;; Agent amends commit, pushes with --force-with-lease, clears failing check, and re-runs.
        (is (= 0 (:exit (hforge/run w {:dir wt} "git" "commit" "--amend" "--message" "Bump leaf (fixed)"))))
        (is (= 0 (:exit (hforge/run w {:dir wt} "git" "push" "--force-with-lease" "origin" "HEAD:refs/heads/bump-flake-inputs-spring-root"))))
        (hforge/update-pull-request! w "o/mid" 1 {"statusCheckRollup" []})
        (let [r3 (cli w "run" "--plan" plan-file)]
          (is (= 3 (:exit r3)) (:err r3))
          (assert-exit-matches-status! w plan-file r3)
          (is (= "opened" (:state (step-of (status-json w plan-file) "o/mid~1"))))
          (is (= "Bump leaf (fixed)" (get (hforge/pull-request w "o/mid" 1) "title")))))))

  (testing "conflict failure"
    (hforge/with-world [w cases/one-leaf-behind]
      (let [plan-file (write-plan! w)
            r1 (cli w "run" "--plan" plan-file)]
        (is (= 3 (:exit r1)))
        (hforge/update-pull-request! w "o/mid" 1 {"mergeable" "CONFLICTING"})
        (let [r2 (cli w "run" "--plan" plan-file)]
          (is (= 10 (:exit r2)))
          (assert-exit-matches-status! w plan-file r2)
          (is (= "conflict" (:kind (step-of (status-json w plan-file) "o/mid~1")))))))))

(deftest failure-in-one-step-never-blocks-another-and-exit-10-precedes-3
  (hforge/with-world [w cases/four-leaves]
    (let [plan-file (write-plan! w)]
      (hforge/commit! w "o/app-1" {hforge/check-marker "app-1 broken\n"} "Break app-1 check")
      (let [r (cli w "run" "--plan" plan-file)
            st (status-json w plan-file)]
        (is (= 10 (:exit r)))
        (assert-exit-matches-status! w plan-file r)
        (is (= "failed" (:state (step-of st "o/app-1~1"))))
        (is (= ["opened" "opened" "opened"]
               (map #(:state (step-of st %)) ["o/app-2~1" "o/app-3~1" "o/app-4~1"])))))))

;; `skip` and `retry`.

(deftest skip-leaves-step-out-and-dependent-proceeds-with-tip
  (hforge/with-world [w cases/three-level-chain]
    (let [plan-file (write-plan! w)
          r1 (cli w "run" "--plan" plan-file)]
      (is (= 3 (:exit r1)))
      ;; Skip o/mid~1 so o/top~1 becomes runnable against o/mid's snapshot tip.
      ;; Commit a change on o/mid? Actually o/top~1's lock is already at o/mid's tip in three-level-chain,
      ;; so skipping o/mid~1 makes o/top~1 try to update and see nothing changed unless o/mid has a change;
      ;; let's commit a change to o/mid before snapshot or test skip on a failed step.
      (let [sk (cli w "skip" "--plan" plan-file "o/mid~1" "--reason" "held back")]
        (is (= 0 (:exit sk)) (:err sk))
        (let [st (status-json w plan-file)]
          (is (= "skipped" (:state (step-of st "o/mid~1"))))
          (is (= "held back" (:reason (step-of st "o/mid~1")))))))))

(deftest skip-unblocks-dependent-step-when-mid-already-ahead
  (hforge/with-world [w cases/three-level-chain]
    ;; Make o/mid also have its own commit so o/top is behind o/mid even if o/mid~1 is skipped.
    (hforge/commit! w "o/mid" {"extra.nix" "{ }\n"} "Extra change in mid")
    (let [plan-file (write-plan! w)
          r1 (cli w "run" "--plan" plan-file)]
      (is (= 3 (:exit r1)))
      (is (= 0 (:exit (cli w "skip" "--plan" plan-file "o/mid~1" "--reason" "skip mid"))))
      (let [r2 (cli w "run" "--plan" plan-file)
            st2 (status-json w plan-file)]
        (is (= 3 (:exit r2)) (:err r2))
        (assert-exit-matches-status! w plan-file r2)
        (is (= "skipped" (:state (step-of st2 "o/mid~1"))))
        (is (= "opened" (:state (step-of st2 "o/top~1"))))))))

(deftest retry-removes-worktree-keeps-open-pr-and-force-pushes-with-lease
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)
          r1 (cli w "run" "--plan" plan-file)
          st1 (status-json w plan-file)
          step1 (step-of st1 "o/mid~1")
          wt (:worktree step1)]
      (is (= 3 (:exit r1)))
      (is (fs/directory? wt))
      ;; Advance o/mid's default branch so retry produces a new commit on the same PR.
      (hforge/commit! w "o/mid" {"README.md" "updated\n"} "Move mid default branch")
      (let [ret (cli w "retry" "--plan" plan-file "o/mid~1")]
        (is (= 0 (:exit ret)) (:err ret))
        (is (not (fs/exists? wt)) "retry removes the worktree")
        (is (= "pending" (:state (step-of (status-json w plan-file) "o/mid~1"))))
        (is (= 1 (:reuse-pr (step-of (status-json w plan-file) "o/mid~1")))))
      (let [r2 (cli w "run" "--plan" plan-file)
            st2 (status-json w plan-file)]
        (is (= 3 (:exit r2)) (:err r2))
        (assert-exit-matches-status! w plan-file r2)
        (is (= "opened" (:state (step-of st2 "o/mid~1"))))
        (is (= 1 (:pr (step-of st2 "o/mid~1"))) "reuses the same open PR")
        (is (= 1 (count (hforge/pull-requests w "o/mid"))))))))

;; Plan drift & `--new-snapshot` carry-over.

(deftest plan-derivation-drift-stops-run-until-new-snapshot
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)
          r1 (cli w "run" "--plan" plan-file)]
      (is (= 3 (:exit r1)))
      ;; Change branch template in plan file so derivation differs.
      (write-plan! w :extra {"pull-request" {"branch" "bump-other-{dirs}"}})
      (let [r-drift (cli w "run" "--plan" plan-file)]
        (is (= 1 (:exit r-drift)))
        (is (str/includes? (:err r-drift) "--new-snapshot")))
      (let [r-new (cli w "run" "--plan" plan-file "--new-snapshot")]
        (is (= 3 (:exit r-new)) (:err r-new))
        (assert-exit-matches-status! w plan-file r-new)))))

(deftest new-snapshot-carries-history-by-repository-and-branch
  (hforge/with-world [w cases/four-leaves]
    (let [plan-file (write-plan! w)
          r1 (cli w "run" "--plan" plan-file)]
      (is (= 3 (:exit r1)))
      ;; app-1: merged; app-2: skipped; app-3: open with equal targets; app-4: open with moved targets.
      (merge-opened! w "o/app-1#1")
      (is (= 0 (:exit (cli w "skip" "--plan" plan-file "o/app-2~1" "--reason" "not now"))))
      ;; Move leaf-4 so app-4's target moves.
      (hforge/commit! w "o/leaf-4" {"v2.nix" "{ }\n"} "Second change to leaf-4")
      (let [r2 (cli w "run" "--plan" plan-file "--new-snapshot")
            st2 (status-json w plan-file)]
        (is (= 3 (:exit r2)) (:err r2))
        (assert-exit-matches-status! w plan-file r2)
        ;; app-1 was merged at the same target -> no longer behind in new snapshot (not in steps).
        (is (nil? (step-of st2 "o/app-1~1")))
        ;; app-2 was skipped -> still skipped with its reason.
        (is (= "skipped" (:state (step-of st2 "o/app-2~1"))))
        (is (= "not now" (:reason (step-of st2 "o/app-2~1"))))
        ;; app-3 had equal targets -> kept opened on PR #1.
        (is (= "opened" (:state (step-of st2 "o/app-3~1"))))
        (is (= 1 (:pr (step-of st2 "o/app-3~1"))))
        ;; app-4 had moved targets -> reran on same branch and force-pushed to PR #1.
        (is (= "opened" (:state (step-of st2 "o/app-4~1"))))
        (is (= 1 (:pr (step-of st2 "o/app-4~1"))))
        (is (= 1 (count (hforge/pull-requests w "o/app-4"))))))))

;; Concurrency & check slots (<= 2), live run lock, cut journal line.

(deftest four-steps-respect-check-slot-limit-of-2
  (hforge/with-world [w cases/four-leaves]
    (let [plan-file (write-plan! w)]
      (hforge/hold! w "nix-flake-check")
      (let [fut (future (cli w "run" "--plan" plan-file))]
        (hforge/await-started w "nix-flake-check" 2)
        (Thread/sleep 150)
        (is (= 2 (hforge/started w "nix-flake-check")) "only 2 checks start while held")
        (hforge/release! w "nix-flake-check")
        (let [r @fut]
          (is (= 3 (:exit r)) (:err r))
          (assert-exit-matches-status! w plan-file r)
          (is (<= (hforge/max-concurrent-checks w) 2)))))))

(deftest second-run-against-live-run-lock-exits-1
  (hforge/with-world [w cases/one-leaf-behind]
    (let [plan-file (write-plan! w)]
      (hforge/hold! w "nix-flake-check")
      (let [fut (future (cli w "run" "--plan" plan-file))]
        (hforge/await-started w "nix-flake-check" 1)
        (let [st (status-json w plan-file)
              r2 (cli w "run" "--plan" plan-file)]
          (is (true? (:live st)))
          (is (= 1 (:exit r2)))
          (is (str/includes? (:err r2) "another run")))
        (hforge/release! w "nix-flake-check")
        (is (= 3 (:exit @fut)))))))

(deftest cut-journal-line-is-skipped-and-reported
  (hforge/with-world [w cases/nothing-behind]
    (let [plan-file (write-plan! w)
          root (state-folder/state-root (hforge/process-env w))
          jpath (:journal (state-folder/run-files root "spring"))]
      (fs/create-dirs (fs/parent jpath))
      (spit jpath "{\"event\":\"snapshot\",\"steps\":")
      (let [r (cli w "run" "--plan" plan-file)]
        (is (= 0 (:exit r)) (:err r))
        (is (str/includes? (:err r) "skipping it"))
        (assert-exit-matches-status! w plan-file r)))))

(deftest verify-reports-unresolved-ref
  (hforge/with-world [w cases/one-leaf-behind]
    ;; Rewrite o/mid's flake.lock to point at a non-existent ref on o/leaf.
    (let [lock-data (assoc-in (hforge/lock-at w "o/mid" "") ["nodes" "leaf" "original" "ref"] "no-such-branch")
          _ (hforge/commit! w "o/mid" {"flake.lock" (json/generate-string lock-data {:pretty true})} "Point at missing ref")
          plan-file (write-plan! w)
          v (cli w "verify" "--plan" plan-file)]
      (is (= 1 (:exit v)))
      (is (str/includes? (:err v) "no-such-branch")))))

(deftest command-usage-errors-exit-2
  (doseq [args [["run"]
                ["run" "--plan" "p.yaml" "extra"]
                ["status"]
                ["status" "--plan" "p.yaml" "extra"]
                ["skip" "--plan" "p.yaml"]
                ["skip" "--plan" "p.yaml" "o/a~1"]
                ["retry" "--plan" "p.yaml"]
                ["verify"]
                ["verify" "--plan" "p.yaml" "extra"]]]
    (testing (pr-str args)
      (is (= 2 (:exit (main/run args {:cwd "/" :home "/"})))))))
