(ns nix-flake-bump-cascade.step-states
  "Each step's state, a fold over the journal's events, never stored.

  A step's own events move it through modes: `fresh`, a phase `started`,
  `between` phases, `opened`, `failed`, `skipped` and `merged`. Its state
  is its mode, read with the states of the steps it needs and the run
  lock's process:

  | State     | Means                                                             |
  | --------- | ----------------------------------------------------------------- |
  | `pending` | waits to run, `ready` once each step it needs is merged or skipped |
  | `running` | a phase is started by the process holding the run lock            |
  | `opened`  | its pull request is open at the checked commit                    |
  | `merged`  | the forge shows the pull request merged; the merge commit is kept |
  | `failed`  | a phase failed, with a kind                                       |
  | `blocked` | a step it needs is `failed` or `blocked`                          |
  | `skipped` | left out by `skip`, with the reason                               |"
  (:require [nix-flake-bump-cascade.journal :as journal]))

(def phases journal/phases)

(def states ["pending" "running" "opened" "merged" "failed" "blocked" "skipped"])

(def ^:private fresh {:mode :fresh :done #{}})

(def ^:private adopted-done
  "The phases an adopted fix commit counts done: it is checked again, and
  the phases after the check run again, the commit phase finding the
  agent's commit and nothing left to commit."
  (set (take-while #(not= "check" %) phases)))

(defn- current
  "The events since the last `snapshot`: a new snapshot derives the steps
  again, so the fold starts again with it."
  [events]
  (let [after (take-while #(not= "snapshot" (:event %)) (reverse events))]
    (reverse after)))

(defn- note
  "The worktree and the logs `event` names, kept on the step's record."
  [record {:keys [worktree log phase] :as event}]
  (cond-> record
    worktree (assoc :worktree worktree)
    (and log (or phase (= "failed" (:event event)))) (assoc-in [:logs (or phase "failed")] log)))

(defn- advance
  "The step's record after `event`. A merge is kept whatever follows; a
  skip and a failure hold until a retry, or a failure until an adopted fix
  commit; a retry starts the step again from its worktree, and an adopted
  fix from its check."
  [{:keys [mode] :as record} {:keys [event status phase] :as e}]
  (let [record (note record e)]
    (cond
      (= mode :merged) record
      (= event "merged") (merge record {:mode :merged :pr (:pr e)} (select-keys e [:merge-commit :url]))
      (= event "retried") fresh
      (= mode :skipped) record
      (= event "skipped") (assoc record :mode :skipped :reason (:reason e))
      (= event "failed") (merge (dissoc record :phase :pid :reason)
                                {:mode :failed :kind (:kind e)}
                                (select-keys e [:reason])
                                (when-let [p (or phase (:phase record))] {:failed-phase p}))
      (= event "adopted") (if (= mode :failed)
                            (-> record
                                (dissoc :kind :reason :failed-phase)
                                (assoc :mode :between :commit (:commit e)
                                       :done adopted-done))
                            record)
      (= mode :failed) record
      (and (= event "phase") (= status "started")) (assoc record :mode :started :phase phase :pid (:pid e))
      (and (= event "phase") (= status "done")) (-> record
                                                    (assoc :mode :between)
                                                    (update :done conj phase)
                                                    (dissoc :phase :pid)
                                                    (merge (select-keys e [:commit])))
      (= event "opened") (merge record {:mode :opened :pr (:pr e)} (select-keys e [:commit :url]))
      :else record)))

(defn- records
  "Each step's record after the current events that name it."
  [ids events]
  (reduce (fn [acc {:keys [step] :as e}]
            (if (contains? acc step) (update acc step advance e) acc))
          (zipmap ids (repeat fresh))
          (filter #(and (:step %) (empty? (journal/event-problems %))) (current events))))

(defn- waiting? [record live-pid]
  (or (#{:fresh :between} (:mode record))
      (and (= :started (:mode record)) (not (and live-pid (= live-pid (:pid record)))))))

(defn- blocked
  "The waiting steps a failed step blocks, through every step needing it:
  the least set closed under `a step it needs is failed or blocked`."
  [steps by-id live-pid]
  (let [failed (set (keep (fn [[id r]] (when (= :failed (:mode r)) id)) by-id))
        candidates (filter #(waiting? (by-id (:id %)) live-pid) steps)]
    (loop [found #{}]
      (let [stopped (into failed found)
            more (into found (comp (filter #(some stopped (:needs %))) (map :id)) candidates)]
        (if (= more found) found (recur more))))))

(defn- next-phase
  "The phase a waiting step runs next: one started and never finished,
  else the one after the last phase done, so a phase a step has no use
  for, such as a `rewrite` with nothing to rewrite, can be left out."
  [{:keys [mode phase done]}]
  (if (= mode :started)
    phase
    (get phases (inc (or (last (keep-indexed (fn [i p] (when (done p) i)) phases)) -1)))))

(defn step-states
  "Each step's state, by id, from `steps`, each `{:id :needs}`, the
  journal's `events`, and `live-pid`, the process id holding the run lock
  while it is alive, else nil. A phase that process started is running;
  one any other process started, and never finished, runs again.

  Each value holds `:state`, and the facts the events gave that state:
  `:ready` and `:next-phase` for a pending step, `:phase` for a running
  one, `:kind` and `:failed-phase` for a failed one, `:blocked-by`, `:pr`,
  `:commit`, `:merge-commit`, `:reason`, `:worktree` and `:logs`, each
  phase's log."
  [steps events live-pid]
  (let [by-id (records (map :id steps) events)
        blocked-ids (blocked steps by-id live-pid)
        state-of (fn [id]
                   (when-let [r (by-id id)]
                     (cond
                       (contains? blocked-ids id) "blocked"
                       (waiting? r live-pid) "pending"
                       :else (case (:mode r)
                               :started "running" :opened "opened" :merged "merged"
                               :failed "failed" :skipped "skipped"))))
        done? (fn [id] (and (contains? by-id id) (#{"merged" "skipped"} (state-of id))))]
    (into {}
          (for [{:keys [id needs]} steps
                :let [r (by-id id)
                      s (state-of id)
                      facts (select-keys r [:pr :url :commit :merge-commit :reason :worktree :logs])]]
            [id (merge {:state s}
                       facts
                       (case s
                         "pending" (merge {:ready (every? done? needs)}
                                          (when-let [p (next-phase r)] {:next-phase p}))
                         "running" {:phase (:phase r)}
                         "failed" (select-keys r [:kind :failed-phase])
                         "blocked" {:blocked-by (vec (filter #(#{"failed" "blocked"} (state-of %)) needs))}
                         nil))]))))
