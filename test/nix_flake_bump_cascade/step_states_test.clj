(ns nix-flake-bump-cascade.step-states-test
  (:require [clojure.test :refer [deftest is testing]]
            [clojure.test.check :as tc]
            [clojure.test.check.generators :as gen]
            [clojure.test.check.properties :as prop]
            [nix-flake-bump-cascade.journal :as journal]
            [nix-flake-bump-cascade.step-states :as step-states]))

;; A chain: the leaf `a`, `b` needing it, and `c` needing `b`.
(def chain
  [{:id "o/a~0" :needs []}
   {:id "o/b~0" :needs ["o/a~0"]}
   {:id "o/c~0" :needs ["o/b~0"]}])

(defn- phase [step p status & {:as extra}]
  (merge {:event "phase" :step step :phase p :status status :pid 1} extra))

(defn- through [step & ps]
  (mapcat (fn [p] [(phase step p "started") (phase step p "done")]) ps))

(defn- states [events & [live-pid]]
  (step-states/step-states chain events live-pid))

(defn- state-of [result id] (get-in result [id :state]))

(deftest no-events-leaves-every-step-pending
  (let [r (states [])]
    (is (= ["pending" "pending" "pending"] (mapv #(state-of r (:id %)) chain)))
    (is (= {:state "pending" :ready true :next-phase "worktree"} (select-keys (r "o/a~0") [:state :ready :next-phase])))
    (is (false? (get-in r ["o/b~0" :ready])))))

(deftest phases-run-in-order-with-the-rewrite-phase-after-the-worktree
  (is (= ["worktree" "rewrite" "update" "check" "commit" "push" "pr"] step-states/phases))
  (is (= "rewrite" (get-in (states (through "o/a~0" "worktree")) ["o/a~0" :next-phase])))
  (is (= "update" (get-in (states (through "o/a~0" "worktree" "rewrite")) ["o/a~0" :next-phase]))))

(deftest a-step-opens-then-merges-and-frees-the-steps-that-need-it
  (let [opened (concat (through "o/a~0" "worktree" "rewrite" "update" "check" "commit" "push" "pr")
                       [{:event "opened" :step "o/a~0" :pr 4 :commit "c1"}])
        merged (concat opened [{:event "merged" :step "o/a~0" :pr 4 :merge-commit "m1"}])]
    (is (= {:state "opened" :pr 4 :commit "c1"} (select-keys ((states opened) "o/a~0") [:state :pr :commit])))
    (is (false? (get-in (states opened) ["o/b~0" :ready])))
    (is (= {:state "merged" :pr 4 :merge-commit "m1"}
           (select-keys ((states merged) "o/a~0") [:state :pr :merge-commit])))
    (is (true? (get-in (states merged) ["o/b~0" :ready])))))

(deftest a-started-phase-runs-only-under-its-live-run
  (let [events [(phase "o/a~0" "worktree" "started" :worktree "/w/a")
                (phase "o/a~0" "worktree" "done")
                (phase "o/a~0" "update" "started" :pid 7 :log "/l/update.log")]]
    (testing "the run lock's process started it: running"
      (is (= {:state "running" :phase "update" :worktree "/w/a"}
             (select-keys ((states events 7) "o/a~0") [:state :phase :worktree]))))
    (testing "another process holds the lock, or none does: the phase runs again"
      (doseq [live [nil 8]]
        (is (= {:state "pending" :ready true :next-phase "update"}
               (select-keys ((states events live) "o/a~0") [:state :ready :next-phase])))))
    (is (= {"update" "/l/update.log"} (get-in (states events) ["o/a~0" :logs])))))

(deftest a-failure-blocks-every-step-after-it
  (let [r (states (concat (through "o/a~0" "worktree" "rewrite" "update")
                          [(phase "o/a~0" "check" "started")
                           {:event "failed" :step "o/a~0" :phase "check" :kind "check" :log "/l/check.log"}]))]
    (is (= {:state "failed" :kind "check" :failed-phase "check"}
           (select-keys (r "o/a~0") [:state :kind :failed-phase])))
    (is (= {:state "blocked" :blocked-by ["o/a~0"]} (select-keys (r "o/b~0") [:state :blocked-by])))
    (is (= {:state "blocked" :blocked-by ["o/b~0"]} (select-keys (r "o/c~0") [:state :blocked-by])))))

(deftest an-adopted-fix-is-checked-again
  (let [r (states (concat (through "o/a~0" "worktree" "rewrite" "update")
                          [{:event "failed" :step "o/a~0" :phase "check" :kind "check"}
                           {:event "adopted" :step "o/a~0" :commit "fix"}]))]
    (is (= {:state "pending" :ready true :next-phase "check" :commit "fix"}
           (select-keys (r "o/a~0") [:state :ready :next-phase :commit])))
    (is (= "pending" (state-of r "o/b~0")))))

(deftest adoption-needs-a-failure
  (is (= "update" (get-in (states (concat (through "o/a~0" "worktree" "rewrite")
                                          [{:event "adopted" :step "o/a~0" :commit "x"}]))
                          ["o/a~0" :next-phase]))))

(deftest a-retry-starts-the-step-again
  (let [r (states (concat (through "o/a~0" "worktree" "rewrite" "update")
                          [{:event "failed" :step "o/a~0" :phase "update" :kind "update"}
                           {:event "retried" :step "o/a~0"}]))]
    (is (= {:state "pending" :next-phase "worktree"} (select-keys (r "o/a~0") [:state :next-phase])))
    (is (nil? (get-in r ["o/a~0" :kind])))))

(deftest a-skip-frees-the-steps-that-need-it
  (let [r (states [{:event "skipped" :step "o/a~0" :reason "upstream broken"}])]
    (is (= {:state "skipped" :reason "upstream broken"} (select-keys (r "o/a~0") [:state :reason])))
    (is (true? (get-in r ["o/b~0" :ready])))))

(deftest merged-is-kept
  (is (= "merged" (state-of (states [{:event "merged" :step "o/a~0" :pr 1 :merge-commit "m"}
                                     {:event "retried" :step "o/a~0"}
                                     {:event "failed" :step "o/a~0" :kind "merge"}
                                     {:event "skipped" :step "o/a~0" :reason "late"}])
                            "o/a~0"))))

(deftest a-new-snapshot-starts-the-fold-again
  (is (= "pending" (state-of (states [{:event "failed" :step "o/a~0" :kind "update"}
                                      {:event "snapshot"}])
                             "o/a~0"))))

(deftest the-cut-line-marker-names-no-step
  (is (= "pending" (state-of (states [{:event "skipped" :line 3 :reason "cut short"}]) "o/a~0"))))

;; Generated journals: a random set of steps, each needing earlier ones,
;; and random events about them, whole or malformed, in any order.

(def gen-steps
  (gen/bind (gen/choose 1 6)
            (fn [n]
              (let [ids (mapv #(str "o/r" % "~0") (range n))]
                (apply gen/tuple
                       (map (fn [i id]
                              (gen/fmap (fn [needs] {:id id :needs (vec (distinct needs))})
                                        (if (zero? i)
                                          (gen/return [])
                                          (gen/vector (gen/elements (subvec ids 0 i)) 0 3))))
                            (range) ids))))))

(defn gen-event [ids]
  (let [step (gen/elements (conj ids "o/unknown~0"))]
    (gen/one-of
     [(gen/hash-map :event (gen/return "phase") :step step
                    :phase (gen/elements (conj step-states/phases "deploy"))
                    :status (gen/elements ["started" "done"]) :pid (gen/elements [1 2]))
      (gen/hash-map :event (gen/return "opened") :step step :pr gen/nat :commit (gen/elements ["c1" "c2"]))
      (gen/hash-map :event (gen/return "merged") :step step :pr gen/nat :merge-commit (gen/return "m"))
      (gen/hash-map :event (gen/return "failed") :step step
                    :kind (gen/elements (conj (vec journal/failure-kinds) "boom")))
      (gen/hash-map :event (gen/return "skipped") :step step :reason (gen/return "r"))
      (gen/hash-map :event (gen/return "skipped") :line gen/nat :reason (gen/return "cut short"))
      (gen/hash-map :event (gen/return "retried") :step step)
      (gen/hash-map :event (gen/return "adopted") :step step :commit (gen/return "fix"))
      (gen/return {:event "snapshot"})
      (gen/return {:event "opened"})])))

(def gen-journal
  (gen/bind gen-steps
            (fn [steps]
              (gen/tuple (gen/return steps)
                         (gen/vector (gen-event (mapv :id steps)) 0 40)
                         (gen/elements [nil 1 2])))))

(defn- one-state-problems
  "What is wrong with `result`, the fold of some journal over `steps`."
  [steps result live-pid]
  (let [by-id (into {} (map (juxt :id identity)) steps)
        state (fn [id] (get-in result [id :state]))]
    (concat
     (when (not= (set (keys by-id)) (set (keys result))) ["the steps folded aren't the steps given"])
     (for [[id {s :state :as r}] result
           problem [(when-not (some #{s} step-states/states) (str id " has no known state"))
                    (when (and (= s "failed") (not (journal/failure-kinds (:kind r)))) (str id " failed with no kind"))
                    (when (and (#{"opened" "merged"} s) (nil? (:pr r))) (str id " has no pull request"))
                    (when (and (= s "running") (nil? live-pid)) (str id " runs with no live run"))
                    (when (and (= s "blocked")
                               (not-any? #(#{"failed" "blocked"} (state %)) (:needs (by-id id))))
                      (str id " is blocked by nothing"))
                    (when (and (= s "pending")
                               (not= (:ready r) (every? #(#{"merged" "skipped"} (state %)) (:needs (by-id id)))))
                      (str id " is ready when it isn't, or not when it is"))]
           :when problem]
       problem))))

(defn- since-last-snapshot [events]
  (count (take-while #(not= "snapshot" (:event %)) (reverse events))))

(deftest every-prefix-of-a-journal-gives-each-step-exactly-one-state
  (let [result
        (tc/quick-check
         300
         (prop/for-all [[steps events live-pid] gen-journal]
           (let [prefixes (map #(subvec events 0 %) (range (inc (count events))))
                 folds (mapv #(step-states/step-states steps % live-pid) prefixes)]
             (and (every? empty? (map #(one-state-problems steps % live-pid) folds))
                  ;; Within one snapshot, a merged step stays merged.
                  (every? (fn [[i j]]
                            (or (< (since-last-snapshot (nth prefixes j)) (- j i))
                                (every? (fn [{:keys [id]}]
                                          (or (not= "merged" (get-in (folds i) [id :state]))
                                              (= "merged" (get-in (folds j) [id :state]))))
                                        steps)))
                          (for [j (range (count folds)) i (range j)] [i j]))))))]
    (is (:pass? result) (pr-str (select-keys result [:shrunk :seed])))))
