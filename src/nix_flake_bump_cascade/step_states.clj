(ns nix-flake-bump-cascade.step-states
  "Each step's state, a fold over the journal's events, never stored.

  A step's own events move it through modes: `fresh`, a phase `started`,
  `between` phases, `opened`, `failed`, `skipped` and `merged`. Its state
  is its mode, read with the states of the steps it needs and the run
  holding the run lock:

  | State     | Means                                                                |
  | --------- | -------------------------------------------------------------------- |
  | `pending` | waits to run, `ready` once each step it needs is merged or skipped   |
  | `running` | a phase is started by the run holding the run lock                   |
  | `opened`  | its pull request is open at the checked commit                       |
  | `merged`  | the forge shows the pull request merged; the merge commit is kept    |
  | `failed`  | a phase failed, with a kind                                          |
  | `blocked` | a step it needs is `failed` or `blocked`                             |
  | `skipped` | left out by `skip`, with the reason                                  |

  Each `snapshot` holds the derivation it begins, so each step id maps to
  its repository, branch and targets between one snapshot and the next.
  What a step reached under an earlier snapshot carries to the step of a
  later one with the same repository and branch, compared without case,
  as `carry-over` says."
  (:require [clojure.string :as str]
            [nix-flake-bump-cascade.journal :as journal]))

(def phases journal/phases)

(def states ["pending" "running" "opened" "merged" "failed" "blocked" "skipped"])

(def ^:private fresh {:mode :fresh :done #{}})

(defn step-key
  "What carries a step across snapshots: its repository and branch,
  compared without case."
  [{:keys [repository branch]}]
  [(str/lower-case (str repository)) (str/lower-case (str branch))])

(defn same-targets?
  "Whether two derivations' steps bring the same inputs to the same
  revisions."
  [earlier step]
  (= (set (:targets earlier)) (set (:targets step))))

(defn carry-over
  "The record a step starts a snapshot with, from `record`, what the step
  with its repository and branch reached under an earlier one, whose
  derivation gave it as `earlier`; nil when it starts afresh.

  - A merge carries only when the inputs and their targets are the same.
  - A skip and its reason always carry.
  - An open pull request always carries: with the same targets the step
    keeps its state, opened, failed with its kind, or between or in its
    phases; else it runs again from its `worktree` phase, on its branch,
    with that pull request, `:pr`, as the hint its amended commit goes
    to."
  [record earlier step]
  (let [same (same-targets? earlier step)]
    (case (:mode record)
      :merged (when same record)
      :skipped record
      (when (:pr record)
        (if same record (merge fresh (select-keys record [:pr :url])))))))

(defn- carries? [record]
  (or (#{:merged :skipped} (:mode record)) (some? (:pr record))))

(defn- resume-phase
  "The phase an adopted fix commit resumes at: an `update` failure runs
  the rewrite and the update again, which judge \"changes nothing\"
  against the step's base, so a fix commit already holding the updated
  lock is no failure; any other is checked again."
  [{:keys [kind]}]
  (if (= kind "update") "rewrite" "check"))

(defn- phases-before [phase] (set (take-while #(not= phase %) phases)))

(defn- note
  "The worktree and the logs `event` names, kept on the step's record."
  [record {:keys [worktree log phase] :as event}]
  (cond-> record
    worktree (assoc :worktree worktree)
    (and log (or phase (= "failed" (:event event)))) (assoc-in [:logs (or phase "failed")] log)))

(defn- advance
  "The step's record after `event`. A merge is kept whatever follows; a
  skip and a failure hold until a retry, or a failure until an adopted fix
  commit; a retry starts the step again from its `worktree` phase,
  keeping its pull request as a hint for the rerun. Only an `opened`
  event opens a step, and the step's pull request is the one its latest
  `opened` event names: the fold can't tell an open pull request from a
  closed one, and the runner's `pr` phase writes `opened` with the pull
  request it synced or opened. Once opened, a step's phases leave it
  opened."
  [{:keys [mode] :as record} {:keys [event status phase] :as e}]
  (let [record (note record e)]
    (cond
      (= mode :merged) record
      (= event "merged") (merge record {:mode :merged} (select-keys e [:pr :merge-commit :url]))
      (= event "retried") (merge fresh (select-keys record [:pr :url]))
      (= mode :skipped) record
      (= event "skipped") (merge record {:mode :skipped} (select-keys e [:reason]))
      (= event "failed") (merge (dissoc record :phase :run :reason)
                                {:mode :failed :kind (:kind e)}
                                (select-keys e [:reason])
                                (when-let [p (or phase (:phase record))] {:failed-phase p}))
      (= event "adopted") (if (= mode :failed)
                            (-> record
                                (dissoc :kind :reason :failed-phase)
                                (assoc :mode :between :commit (:commit e)
                                       :done (phases-before (resume-phase record))))
                            record)
      (= mode :failed) record
      (= event "opened") (merge (dissoc record :url) {:mode :opened} (select-keys e [:pr :commit :url]))
      (= mode :opened) record
      (and (= event "phase") (= status "started"))
      (assoc record :mode :started :phase phase :run (select-keys e [:pid :process-start]))
      (and (= event "phase") (= status "done"))
      (-> record
          (assoc :mode :between)
          (update :done conj phase)
          (dissoc :phase :run)
          (merge (select-keys e [:commit])))
      :else record)))

(defn- epochs
  "The events between snapshots, each `{:steps :events}`, oldest first:
  the derivation its snapshot holds, nil before the first, and its events."
  [events]
  (reduce (fn [acc e]
            (if (= "snapshot" (:event e))
              (conj acc {:steps (:steps e) :events []})
              (update-in acc [(dec (count acc)) :events] conj e)))
          [{:steps nil :events []}]
          events))

(defn- start
  "Each step's record as `steps`' snapshot begins, from `carried`, a map
  of step key to `{:record :step}`."
  [carried steps]
  (into {}
        (map (fn [{:keys [id] :as step}]
               [id (or (when-let [{:keys [record] earlier :step} (carried (step-key step))]
                         (carry-over record earlier step))
                       fresh)]))
        steps))

(defn- fold-records [records events]
  (reduce (fn [acc {:keys [step] :as e}]
            (if (contains? acc step) (update acc step advance e) acc))
          records
          events))

(defn- carry
  "What each step key carries past one epoch: `carried`, updated by the
  records its derivation's steps reached."
  [carried {:keys [steps events]}]
  (let [records (fold-records (start carried steps) events)]
    (reduce (fn [acc {:keys [id] :as step}]
              (let [record (records id)]
                (if (carries? record)
                  (assoc acc (step-key step) {:record record :step step})
                  (dissoc acc (step-key step)))))
            carried
            steps)))

(defn- running? [record live]
  (and (= :started (:mode record)) live (= (select-keys live [:pid :process-start]) (:run record))))

(defn- waiting? [record live]
  (or (#{:fresh :between} (:mode record))
      (and (= :started (:mode record)) (not (running? record live)))))

(defn- blocked
  "The waiting steps a failed step blocks, through every step needing it:
  the least set closed under `a step it needs is failed or blocked`."
  [steps by-id live]
  (let [failed (set (keep (fn [[id r]] (when (= :failed (:mode r)) id)) by-id))
        candidates (filter #(waiting? (by-id (:id %)) live) steps)]
    (loop [found #{}]
      (let [stopped (into failed found)
            more (into found (comp (filter #(some stopped (:needs %))) (map :id)) candidates)]
        (if (= more found) found (recur more))))))

(defn- next-phase
  "The phase a waiting step runs next: one started and never finished,
  else the one after the last phase done, so a phase a step has no use
  for, such as a `rewrite` with nothing to rewrite, can be left out. A
  step whose `pr` phase is done and that never opened runs it again."
  [{:keys [mode phase done]}]
  (if (= mode :started)
    phase
    (get phases (inc (or (last (keep-indexed (fn [i p] (when (done p) i)) phases)) -1)) "pr")))

(defn- check-events!
  "Throws, with `:exit 1`, at the first event the journal can't hold."
  [events]
  (doseq [e events
          :let [problems (journal/event-problems e)]
          :when (seq problems)]
    (throw (ex-info (str "the fold can't read " (pr-str e) ": " (str/join "; " problems))
                    {:exit 1 :event e :problems (vec problems)}))))

(defn step-states
  "Each step's state, by id, from `steps`, the derivation of the last
  snapshot, each `{:id :needs :repository :branch :targets}`, the
  journal's `events`, and `live`, the run holding the run lock while it is
  alive, `{:pid :process-start}`, else nil. A phase that run started is
  running; one any other started, and never finished, runs again. An
  event the journal can't hold throws, with `:exit 1`.

  Each value holds `:state`, and the facts the events gave that state:
  `:ready` and `:next-phase` for a pending step, `:phase` for a running
  one, `:kind` and `:failed-phase` for a failed one, `:blocked-by`, `:pr`
  and `:url` for an opened or merged one, `:commit`, `:merge-commit`,
  `:reason`, `:worktree`, `:logs`, each phase's log, and `:reuse-pr` for
  a pending, running, failed or blocked one: the pull request its latest
  `opened` event named, a hint for its branch, as the fold can't tell
  whether that pull request is still open."
  [steps events live]
  (check-events! events)
  (let [parts (epochs events)
        carried (reduce carry {} (butlast parts))
        by-id (fold-records (start carried steps) (:events (last parts)))
        blocked-ids (blocked steps by-id live)
        state-of (fn [id]
                   (when-let [r (by-id id)]
                     (cond
                       (contains? blocked-ids id) "blocked"
                       (waiting? r live) "pending"
                       :else (case (:mode r)
                               :started "running" :opened "opened" :merged "merged"
                               :failed "failed" :skipped "skipped"))))
        done? (fn [id] (#{"merged" "skipped"} (state-of id)))]
    (into {}
          (for [{:keys [id needs]} steps
                :let [r (by-id id)
                      s (state-of id)
                      facts (select-keys r (cond-> [:commit :merge-commit :reason :worktree :logs]
                                             (#{"opened" "merged"} s) (conj :pr :url)))]]
            [id (merge {:state s}
                       facts
                       (when (and (:pr r) (#{"pending" "running" "failed" "blocked"} s)) {:reuse-pr (:pr r)})
                       (case s
                         "pending" {:ready (boolean (every? done? needs)) :next-phase (next-phase r)}
                         "running" {:phase (:phase r)}
                         "failed" (select-keys r [:kind :failed-phase])
                         "blocked" {:blocked-by (vec (filter #(#{"failed" "blocked"} (state-of %)) needs))}
                         nil))]))))
