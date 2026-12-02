(ns nix-flake-bump-cascade.step-states-test
  (:require [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]
            [clojure.test.check :as tc]
            [clojure.test.check.generators :as gen]
            [clojure.test.check.properties :as prop]
            [nix-flake-bump-cascade.journal :as journal]
            [nix-flake-bump-cascade.step-states :as step-states]))

(def ^:private t1 [{:dir "." :input "nixpkgs" :target "r1"}])
(def ^:private t2 [{:dir "." :input "nixpkgs" :target "r2"}])

;; A chain: the leaf `a`, `b` needing it, and `c` needing `b`.
(def chain
  [{:id "o/a~0" :needs [] :repository "o/a" :branch "bump" :targets t1}
   {:id "o/b~0" :needs ["o/a~0"] :repository "o/b" :branch "bump" :targets t1}
   {:id "o/c~0" :needs ["o/b~0"] :repository "o/c" :branch "bump" :targets t1}])

(defn- snapshot [steps]
  {:event "snapshot" :steps (mapv #(select-keys % [:id :repository :branch :targets]) steps)})

(def ^:private run-1 {:pid 1 :process-start "2026-12-01T10:00:00Z"})

(defn- phase [step p status & {:as extra}]
  (merge {:event "phase" :step step :phase p :status status}
         (when (= status "started") run-1)
         extra))

(defn- through [step & ps]
  (mapcat (fn [p] [(phase step p "started") (phase step p "done")]) ps))

(defn- opened [step pr] {:event "opened" :step step :pr pr :commit "c1"})

(defn- states [events & [live]]
  (step-states/step-states chain (cons (snapshot chain) events) live))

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

(def ^:private before-pr (apply through "o/a~0" (butlast step-states/phases)))

(deftest a-step-opens-then-merges-and-frees-the-steps-that-need-it
  (let [opened-events (concat before-pr (through "o/a~0" "pr") [(opened "o/a~0" 4)])
        merged (concat opened-events [{:event "merged" :step "o/a~0" :pr 4 :merge-commit "m1"}])]
    (is (= {:state "opened" :pr 4 :commit "c1"} (select-keys ((states opened-events) "o/a~0") [:state :pr :commit])))
    (is (false? (get-in (states opened-events) ["o/b~0" :ready])))
    (is (= {:state "merged" :pr 4 :merge-commit "m1"}
           (select-keys ((states merged) "o/a~0") [:state :pr :merge-commit])))
    (is (true? (get-in (states merged) ["o/b~0" :ready])))))

(deftest the-pull-request-phase-may-finish-after-the-step-opens
  (doseq [live [nil run-1]]
    (is (= "opened" (state-of (states (concat before-pr [(phase "o/a~0" "pr" "started") (opened "o/a~0" 4)
                                                         (phase "o/a~0" "pr" "done")])
                                      live)
                              "o/a~0")))))

(deftest a-step-never-opened-runs-its-pull-request-phase-again
  (let [r ((states (concat before-pr (through "o/a~0" "pr"))) "o/a~0")]
    (is (= {:state "pending" :next-phase "pr"} (select-keys r [:state :next-phase])))))

(deftest a-started-phase-runs-only-under-its-live-run
  (let [events [(phase "o/a~0" "worktree" "started" :worktree "/w/a")
                (phase "o/a~0" "worktree" "done")
                (phase "o/a~0" "update" "started" :log "/l/update.log")]]
    (testing "the run holding the run lock started it: running"
      (is (= {:state "running" :phase "update" :worktree "/w/a"}
             (select-keys ((states events run-1) "o/a~0") [:state :phase :worktree]))))
    (testing "another run holds the lock, the same pid started anew, or none does: the phase runs again"
      (doseq [live [nil {} {:pid 2 :process-start (:process-start run-1)} {:pid 1 :process-start "2026-12-02T00:00:00Z"}]]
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

(deftest an-adopted-fix-for-an-update-failure-runs-the-rewrite-and-update-again
  (doseq [failed-phase ["rewrite" "update"]]
    (is (= "rewrite" (get-in (states (concat (through "o/a~0" "worktree" "rewrite")
                                             [{:event "failed" :step "o/a~0" :phase failed-phase :kind "update"}
                                              {:event "adopted" :step "o/a~0" :commit "fix"}]))
                             ["o/a~0" :next-phase])))))

(deftest an-adopted-fix-to-an-opened-pull-request-reopens-it
  (let [events (concat before-pr (through "o/a~0" "pr") [(opened "o/a~0" 4)
                                                         {:event "failed" :step "o/a~0" :kind "merge"}
                                                         {:event "adopted" :step "o/a~0" :commit "fix"}])]
    (is (= {:next-phase "check" :reuse-pr 4} (select-keys ((states events) "o/a~0") [:next-phase :reuse-pr])))
    (is (= {:state "opened" :pr 4}
           (select-keys ((states (concat events (through "o/a~0" "check" "commit" "push" "pr") [(opened "o/a~0" 4)])) "o/a~0")
                        [:state :pr])))))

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

(deftest a-retry-runs-again-to-the-same-pull-request
  (let [events (concat before-pr (through "o/a~0" "pr") [(opened "o/a~0" 4)
                                                         {:event "failed" :step "o/a~0" :kind "merge"}
                                                         {:event "retried" :step "o/a~0"}])]
    (is (= {:state "pending" :next-phase "worktree" :reuse-pr 4}
           (select-keys ((states events) "o/a~0") [:state :next-phase :reuse-pr])))
    (is (= {:state "opened" :pr 4}
           (select-keys ((states (concat events (apply through "o/a~0" step-states/phases) [(opened "o/a~0" 4)])) "o/a~0")
                        [:state :pr])))))

(deftest a-retried-step-whose-pull-request-was-closed-opens-only-on-its-next-opened-event
  ;; Pull request 4 opens, its owner closes it unmerged, and the step is
  ;; retried: the rerun's `pr` phase opens 5, as GitHub keeps 4 closed.
  (let [retried (concat before-pr (through "o/a~0" "pr") [(opened "o/a~0" 4)
                                                          {:event "retried" :step "o/a~0"}])
        rerun (concat retried (apply through "o/a~0" step-states/phases))]
    (testing "every phase done, with no opened event since the retry: the pr phase runs again"
      (is (= {:state "pending" :next-phase "pr" :reuse-pr 4}
             (select-keys ((states rerun) "o/a~0") [:state :next-phase :reuse-pr]))))
    (testing "the step's pull request is the one its latest opened event names"
      (let [r ((states (concat rerun [(opened "o/a~0" 5)])) "o/a~0")]
        (is (= {:state "opened" :pr 5} (select-keys r [:state :pr])))
        (is (nil? (:reuse-pr r)))))))

(deftest only-an-opened-or-merged-step-names-its-pull-request
  (let [with-url (assoc (opened "o/a~0" 4) :url "https://forge/o/a/pull/4")
        events (concat before-pr (through "o/a~0" "pr") [with-url])
        pull-request #(select-keys % [:pr :url :reuse-pr])]
    (testing "opened and merged steps name it as `:pr` and `:url`"
      (is (= {:pr 4 :url "https://forge/o/a/pull/4"} (pull-request ((states events) "o/a~0"))))
      (is (= {:pr 4 :url "https://forge/o/a/pull/4"}
             (pull-request ((states (concat events [{:event "merged" :step "o/a~0" :pr 4 :merge-commit "m"}])) "o/a~0")))))
    (testing "failed, pending and running steps give it only as the hint `:reuse-pr`"
      (let [failed (concat events [{:event "failed" :step "o/a~0" :kind "merge"}])
            retried (concat failed [{:event "retried" :step "o/a~0"}])]
        (doseq [[r id] [[((states failed) "o/a~0") "failed"]
                        [((states retried) "o/a~0") "pending"]
                        [((states (concat retried [(phase "o/a~0" "worktree" "started")]) run-1) "o/a~0") "running"]]]
          (is (= {:reuse-pr 4} (pull-request r)) id))))
    (testing "a skipped step names none"
      (is (= {} (pull-request ((states (concat events [{:event "skipped" :step "o/a~0" :reason "late"}])) "o/a~0")))))))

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

;; Snapshots.

(defn- step [id repository branch targets] {:id id :needs [] :repository repository :branch branch :targets targets})

(def ^:private earlier
  [(step "o/a~0" "o/a" "bump" t1)
   (step "o/b~0" "o/b" "bump" t1)
   (step "o/c~0" "o/c" "bump" t1)
   (step "o/d~0" "o/d" "bump" t1)])

(def ^:private earlier-events
  [(snapshot earlier)
   (opened "o/a~0" 1)
   {:event "merged" :step "o/b~0" :pr 2 :merge-commit "m2"}
   {:event "skipped" :step "o/c~0" :reason "broken upstream"}
   {:event "failed" :step "o/d~0" :kind "check"}])

(defn- after [steps & events]
  (step-states/step-states steps (concat earlier-events [(snapshot steps)] events) nil))

(deftest a-new-snapshot-carries-each-repository-and-branch
  (let [renumbered [(step "o/a~7" "O/A" "Bump" t1)
                    (step "o/b~7" "o/b" "BUMP" t1)
                    (step "o/c~7" "o/c" "bump" t2)
                    (step "o/d~7" "o/d" "bump" t1)
                    (step "o/e~7" "o/e" "bump" t1)]
        r (after renumbered)]
    (testing "an open pull request with the same targets stays opened"
      (is (= {:state "opened" :pr 1 :commit "c1"} (select-keys (r "o/a~7") [:state :pr :commit]))))
    (testing "a merge with the same targets carries"
      (is (= {:state "merged" :pr 2 :merge-commit "m2"} (select-keys (r "o/b~7") [:state :pr :merge-commit]))))
    (testing "a skip carries whatever the targets"
      (is (= {:state "skipped" :reason "broken upstream"} (select-keys (r "o/c~7") [:state :reason]))))
    (testing "a failure, and a step of a new branch, start afresh"
      (is (= {:state "pending" :next-phase "worktree"} (select-keys (r "o/d~7") [:state :next-phase])))
      (is (= {:state "pending" :next-phase "worktree"} (select-keys (r "o/e~7") [:state :next-phase]))))))

(deftest a-snapshot-with-moved-targets-runs-the-step-again
  (let [moved [(step "o/a~0" "o/a" "bump" t2) (step "o/b~0" "o/b" "bump" t2)]
        r (after moved)]
    (testing "an open pull request: the step runs again from its `worktree` phase, with that pull request as its hint"
      (is (= {:state "pending" :next-phase "worktree" :reuse-pr 1} (select-keys (r "o/a~0") [:state :next-phase :reuse-pr])))
      (testing "and is opened again by its pr phase's opened event"
        (is (= "pending" (state-of (apply after moved (apply through "o/a~0" step-states/phases)) "o/a~0")))
        (is (= {:state "opened" :pr 1}
               (select-keys ((apply after moved (concat (apply through "o/a~0" step-states/phases) [(opened "o/a~0" 1)])) "o/a~0")
                            [:state :pr])))))
    (testing "a merge doesn't carry"
      (is (= {:state "pending" :next-phase "worktree"} (select-keys (r "o/b~0") [:state :next-phase])))
      (is (nil? (get-in r ["o/b~0" :merge-commit]))))))

(deftest a-step-holding-an-open-pull-request-keeps-its-state-with-the-same-targets
  (let [steps [(step "o/a~1" "o/a" "bump" t1)]
        carried (fn [& events]
                  ((step-states/step-states steps (concat [(snapshot earlier) (opened "o/a~0" 1)] events [(snapshot steps)]) nil)
                   "o/a~1"))]
    (testing "failed stays failed, with its kind"
      (is (= {:state "failed" :kind "merge" :reuse-pr 1}
             (select-keys (carried {:event "failed" :step "o/a~0" :kind "merge"}) [:state :kind :reuse-pr]))))
    (testing "a step between phases after an adopted fix goes on from where it was"
      (is (= {:state "pending" :next-phase "push" :reuse-pr 1}
             (select-keys (apply carried {:event "failed" :step "o/a~0" :kind "check"}
                                 {:event "adopted" :step "o/a~0" :commit "fix"}
                                 (through "o/a~0" "check" "commit"))
                          [:state :next-phase :reuse-pr]))))
    (testing "a started phase runs again, from where it was"
      (is (= {:state "pending" :next-phase "push" :reuse-pr 1}
             (select-keys (apply carried {:event "failed" :step "o/a~0" :kind "check"}
                                 {:event "adopted" :step "o/a~0" :commit "fix"}
                                 (concat (through "o/a~0" "check" "commit") [(phase "o/a~0" "push" "started")]))
                          [:state :next-phase :reuse-pr]))))))

(deftest a-branch-carries-only-within-its-repository
  (let [r (after [(step "o/x~0" "o/x" "bump" t1)])]
    (is (= "pending" (state-of r "o/x~0")))))

(deftest a-reused-id-starts-from-its-own-branch
  (let [r (after [(step "o/b~0" "o/e" "bump" t1) (step "o/a~0" "o/b" "bump" t1)])]
    (is (= "pending" (state-of r "o/b~0")))
    (is (= "merged" (state-of r "o/a~0")))))

(deftest a-retry-under-a-later-snapshot-undoes-what-it-carried
  (let [steps [(step "o/c~1" "o/c" "bump" t1)]]
    (is (= "pending" (state-of (step-states/step-states
                                steps
                                (concat earlier-events [(snapshot steps) {:event "retried" :step "o/c~1"} (snapshot steps)])
                                nil)
                               "o/c~1")))))

(deftest the-cut-line-marker-names-no-step
  (is (= "pending" (state-of (states [{:event "skipped" :line 3 :reason "cut short"}]) "o/a~0"))))

(deftest a-malformed-event-stops-the-fold
  (is (thrown? clojure.lang.ExceptionInfo (states [{:event "merged" :step "o/a~0" :pr 1}]))))

;; The reference model: each step's own events read through a table of
;; transitions, keyed by repository and branch from the snapshot that
;; began them, and the state read straight from the needs.

(defn- event-kind [{:keys [event status]}]
  (if (= event "phase") (keyword status) (keyword event)))

(def ^:private transitions
  "[mode kind] -> mode, for each change; an event the table lacks changes
  nothing. `:any` is every mode but `:merged`."
  {[:any :merged] :merged
   [:any :retried] :fresh
   [:fresh :skipped] :skipped [:started :skipped] :skipped [:between :skipped] :skipped
   [:opened :skipped] :skipped [:failed :skipped] :skipped
   [:fresh :failed] :failed [:started :failed] :failed [:between :failed] :failed
   [:opened :failed] :failed [:failed :failed] :failed
   [:failed :adopted] :between
   [:fresh :started] :started [:started :started] :started [:between :started] :started
   [:fresh :done] :between [:started :done] :between [:between :done] :between
   [:fresh :opened] :opened [:started :opened] :opened [:between :opened] :opened})

(def ^:private model-fresh {:mode :fresh :done #{}})

(defn- model-step [s e]
  (let [kind (event-kind e)
        to (when-not (= :merged (:mode s)) (or (transitions [:any kind]) (transitions [(:mode s) kind])))
        s' (assoc s :mode to)]
    (if-not to
      s
      (case kind
        ;; A retry keeps the step's pull request as a hint for the rerun;
        ;; only an `opened` event opens the step.
        :retried (assoc model-fresh :pr? (:pr? s))
        (:merged :opened) (assoc s' :pr? true)
        :skipped s'
        :failed (assoc s' :kind (:kind e) :failed-phase (or (:phase e) (:phase s)) :phase nil :by nil)
        :adopted (assoc s' :done (set (take-while #(not= % (if (= "update" (:kind s)) "rewrite" "check"))
                                                  step-states/phases)))
        :started (assoc s' :phase (:phase e) :by (select-keys e [:pid :process-start]))
        :done (assoc s' :done (conj (:done s) (:phase e)) :phase nil :by nil)))))

(defn- model-key [{:keys [repository branch]}] [(str/lower-case repository) (str/lower-case branch)])

(defn- model-start
  "A step's state as its snapshot begins, from what its key carried, by
  the rule that a step of the new derivation keeps what the earlier step
  of its repository and branch reached as follows. A merge is kept only
  when their inputs and targets are equal; a skip and its reason are
  kept whatever they are. A pull request is kept too: with equal targets
  the step keeps its state, `opened`, `failed` or partway through its
  phases; with moved ones the step runs again from its `worktree` phase
  on that branch, with that pull request as its hint. Every other step
  starts afresh."
  [carried step]
  (let [{s :state earlier :step} (carried (model-key step))
        equal-targets (= (set (:targets earlier)) (set (:targets step)))
        merge? (= :merged (:mode s))
        skip? (= :skipped (:mode s))
        open-pull-request? (and (:pr? s) (not merge?))]
    (cond
      merge? (if equal-targets s model-fresh)
      skip? s
      open-pull-request? (if equal-targets s (assoc model-fresh :pr? true))
      :else model-fresh)))

(defn- model-modes
  "Each step id's model state after `events`, which begin with a
  snapshot or are about `steps` alone."
  [steps events]
  (let [begin (fn [carried derivation] (into {} (map (fn [st] [(:id st) (model-start carried st)])) derivation))
        end (fn [carried derivation modes]
              (reduce (fn [acc st]
                        (let [s (modes (:id st))]
                          (if (or (#{:merged :skipped} (:mode s)) (:pr? s))
                            (assoc acc (model-key st) {:state s :step st})
                            (dissoc acc (model-key st)))))
                      carried derivation))
        [_ _ modes]
        (reduce (fn [[carried derivation modes] e]
                  (if (= "snapshot" (:event e))
                    (let [carried (end carried derivation modes)]
                      [carried (:steps e) (begin carried (:steps e))])
                    [carried derivation (if (contains? modes (:step e)) (update modes (:step e) model-step e) modes)]))
                [{} nil (begin {} steps)]
                events)]
    modes))

(defn- model
  "Each step's `{:state :ready :next-phase :reuse-pr?}` by the reference model."
  [steps events live]
  (let [modes (model-modes steps events)
        needs (into {} (map (juxt :id :needs)) steps)
        running? (fn [id] (let [{:keys [mode by]} (modes id)] (and (= mode :started) live (= by (select-keys live [:pid :process-start])))))
        waiting? (fn [id] (and (#{:fresh :between :started} (:mode (modes id))) (not (running? id))))
        state (fn state [id]
                (cond
                  (running? id) "running"
                  (waiting? id) (if (some #(#{"failed" "blocked"} (state %)) (needs id)) "blocked" "pending")
                  :else (name (:mode (modes id)))))
        place #(.indexOf ^java.util.List step-states/phases %)
        next-phase (fn [{:keys [mode phase done]}]
                     (if (= mode :started)
                       phase
                       (or (first (filter (fn [p] (every? #(< (place %) (place p)) done)) step-states/phases))
                           "pr")))]
    (into {}
          (map (fn [{:keys [id]}]
                 (let [s (state id)]
                   [id (cond-> {:state s :reuse-pr? (boolean (and (:pr? (modes id)) (#{"pending" "running" "failed" "blocked"} s)))}
                         (= s "pending") (assoc :ready (every? #(#{"merged" "skipped"} (state %)) (needs id))
                                                :next-phase (next-phase (modes id))))])))
          steps)))

;; Generated journals: derivations over a few repositories and branches,
;; spelled in either case, that renumber step ids, give an id to another
;; branch, and share a branch name across repositories, each with random
;; whole events about its steps, in any order.

(def ^:private keys-universe
  (for [repository ["o/a" "o/b"] branch ["bump" "fix"]] [repository branch]))

(def gen-derivation
  (gen/let [chosen (gen/fmap #(vec (distinct %)) (gen/vector (gen/elements keys-universe) 1 4))
            ids (gen/shuffle (mapv #(str "o/r" % "~0") (range 6)))
            upper (gen/vector gen/boolean (count chosen))
            targets (gen/vector (gen/elements [t1 t2]) (count chosen))
            needs (gen/vector (gen/vector (gen/choose 0 3) 0 2) (count chosen))]
    (mapv (fn [i [repository branch]]
            {:id (ids i)
             :repository (if (upper i) (str/upper-case repository) repository)
             :branch (if (upper i) (str/upper-case branch) branch)
             :targets (targets i)
             :needs (vec (distinct (keep #(when (< % i) (ids %)) (needs i))))})
          (range) chosen)))

(def runs [{:pid 1 :process-start "t1"} {:pid 2 :process-start "t2"} {:pid 1 :process-start "t3"}])

(defn gen-event [ids]
  (gen/bind
   (gen/elements (conj ids "o/unknown~0"))
   (fn [step]
     (gen/frequency
      [[6 (gen/fmap (fn [[p run]] (merge {:event "phase" :step step :phase p :status "started"} run))
                    (gen/tuple (gen/elements step-states/phases) (gen/elements runs)))]
       [6 (gen/fmap (fn [p] {:event "phase" :step step :phase p :status "done"}) (gen/elements step-states/phases))]
       [2 (gen/fmap (fn [pr] {:event "opened" :step step :pr pr :commit "c1"}) gen/nat)]
       [1 (gen/return {:event "merged" :step step :pr 9 :merge-commit "m"})]
       [2 (gen/fmap (fn [[k p]] (merge {:event "failed" :step step :kind k} (when p {:phase p})))
                    (gen/tuple (gen/elements (vec journal/failure-kinds))
                               (gen/elements (conj step-states/phases nil))))]
       [1 (gen/return {:event "skipped" :step step :reason "r"})]
       [1 (gen/fmap (fn [n] {:event "skipped" :line n :reason "cut short"}) gen/nat)]
       [1 (gen/return {:event "retried" :step step})]
       [2 (gen/return {:event "adopted" :step step :commit "fix"})]]))))

(def gen-journal
  (gen/let [derivations (gen/vector gen-derivation 1 3)
            segments (apply gen/tuple (map #(gen/vector (gen-event (mapv :id %)) 0 15) derivations))
            live (gen/elements (conj runs nil {}))]
    {:derivations derivations
     :events (vec (mapcat (fn [d es] (cons (snapshot d) es)) derivations segments))
     :live live}))

(defn- derivation-at
  "The derivation of the last snapshot of `prefix`, with its needs."
  [derivations prefix]
  (let [n (count (filter #(= "snapshot" (:event %)) prefix))]
    (derivations (max 0 (dec n)))))

(defn- problems
  "What is wrong with `result`, the fold of `events` over `steps`."
  [steps events result live]
  (let [by-id (into {} (map (juxt :id identity)) steps)
        state (fn [id] (get-in result [id :state]))
        expected (model steps events live)]
    (concat
     (when (not= (set (keys by-id)) (set (keys result))) ["the steps folded aren't the steps given"])
     (for [[id {s :state :as r}] result
           :let [m (expected id)
                 got (cond-> {:state s :reuse-pr? (some? (:reuse-pr r))}
                       (= s "pending") (assoc :ready (:ready r) :next-phase (:next-phase r)))]
           problem [(when (not= got m) (str id " is " (pr-str got) ", the model says " (pr-str m)))
                    (when-not (some #{s} step-states/states) (str id " has no known state"))
                    (when (and (= s "failed") (not (journal/failure-kinds (:kind r)))) (str id " failed with no kind"))
                    (when (and (#{"opened" "merged"} s) (nil? (:pr r))) (str id " has no pull request"))
                    (when (and (= s "merged") (nil? (:merge-commit r))) (str id " has no merge commit"))
                    (when (and (= s "running") (empty? live)) (str id " runs with no live run"))
                    (when (and (= s "blocked")
                               (not-any? #(#{"failed" "blocked"} (state %)) (:needs (by-id id))))
                      (str id " is blocked by nothing"))]
           :when problem]
       problem))))

(deftest every-prefix-of-a-journal-gives-each-step-the-models-state
  (let [result
        (tc/quick-check
         300
         (prop/for-all [{:keys [derivations events live]} gen-journal]
           (every? (fn [n]
                     (let [prefix (subvec events 0 n)
                           steps (derivation-at derivations prefix)]
                       (empty? (problems steps prefix (step-states/step-states steps prefix live) live))))
                   (range (inc (count events))))))]
    (is (:pass? result) (pr-str (select-keys result [:shrunk :seed])))))
