(ns nix-flake-bump-cascade.runner
  "Runs, reports, skips, retries and verifies a flake-input bump cascade.

  Pure functions at the top compute derivation diffs, exit codes, status
  views, commit messages, merge lists and verification failures. The edges
  below hold the run lock, read and append the journal, advance steps in
  their worktrees and call the forge."
  (:require [babashka.fs :as fs]
            [babashka.process :as p]
            [cheshire.core :as json]
            [clojure.string :as str]
            [nix-flake-bump-cascade.forge :as forge]
            [nix-flake-bump-cascade.journal :as journal]
            [nix-flake-bump-cascade.lock :as lock]
            [nix-flake-bump-cascade.plan :as plan]
            [nix-flake-bump-cascade.rewrite :as rewrite]
            [nix-flake-bump-cascade.state-folder :as state-folder]
            [nix-flake-bump-cascade.step-states :as step-states]
            [nix-flake-bump-cascade.steps :as steps]
            [nix-flake-bump-cascade.template :as template])
  (:import (java.util.concurrent Semaphore)))

;; Pure helpers.

(defn- key->string [k]
  (if (keyword? k)
    (if-let [ns (namespace k)] (str ns "/" (name k)) (name k))
    (str k)))

(defn stringify-keys
  "Converts keyword keys back to strings recursively, preserving
  namespaced keywords such as `:o/leaf` as `\"o/leaf\"`."
  [x]
  (cond
    (map? x) (into {} (map (fn [[k v]] [(key->string k) (stringify-keys v)])) x)
    (sequential? x) (mapv stringify-keys x)
    :else x))

(defn journal-steps
  "The compact step records stored in a `snapshot` journal event."
  [derivation]
  (mapv #(select-keys % [:id :repository :branch :targets]) (:steps derivation)))

(defn derivation-diff
  "Differences between `journaled` and `derived` step lists (each a vector
  of `{:id :repository :branch :targets}`), as human-readable lines; empty
  when equal."
  [journaled derived]
  (let [by-id #(into {} (map (juxt :id identity)) %)
        old-map (by-id journaled)
        new-map (by-id derived)
        all-ids (sort (distinct (concat (keys old-map) (keys new-map))))]
    (vec
     (for [id all-ids
           :let [o (old-map id)
                 n (new-map id)]
           :when (not= o n)]
       (cond
         (nil? o) (str "+ " id " on " (:branch n))
         (nil? n) (str "- " id " on " (:branch o))
         :else (str "~ " id
                    (when (not= (:branch o) (:branch n))
                      (str " branch " (:branch o) " → " (:branch n)))
                    (when (not= (:targets o) (:targets n))
                      " targets changed")))))))

(defn exit-code-for-states
  "The exit code of `run` from the folded `states` map:
  0 when every step is `merged` or `skipped`,
  10 when any step is `failed` (taking precedence over 3),
  3 when all remaining steps wait on merges."
  [states]
  (let [s (set (map :state (vals states)))]
    (cond
      (contains? s "failed") 10
      (every? #{"merged" "skipped"} s) 0
      :else 3)))

(defn- last-log
  "The most relevant log path for a step's state."
  [{:keys [state phase failed-phase logs]}]
  (when (seq logs)
    (or (when (= "failed" state) (or (get logs failed-phase) (get logs "failed")))
        (when (= "running" state) (get logs phase))
        (some #(get logs %) (reverse journal/phases))
        (val (last logs)))))

(defn status-data
  "Structured status for `status --json`, matching `status`'s text output."
  [steps states live]
  {:live (boolean live)
   :run (when (and live (seq live)) live)
   :steps (mapv (fn [{:keys [id repository branch]}]
                  (let [{:keys [state kind pr url reuse-pr worktree reason next-phase phase blocked-by logs] :as st}
                        (get states id)
                        log (last-log st)]
                    (cond-> {:id id
                             :repository repository
                             :branch branch
                             :state state}
                      kind (assoc :kind kind)
                      pr (assoc :pr pr)
                      url (assoc :url url)
                      reuse-pr (assoc :reuse-pr reuse-pr)
                      worktree (assoc :worktree worktree)
                      log (assoc :log log)
                      (seq logs) (assoc :logs logs)
                      reason (assoc :reason reason)
                      next-phase (assoc :next-phase next-phase)
                      phase (assoc :phase phase)
                      (seq blocked-by) (assoc :blocked-by blocked-by))))
                steps)})

(defn format-status
  "Human-readable `status` output: run liveness line, then one line per step."
  [{:keys [live run steps]}]
  (str "Run: "
       (cond
         (and live (:pid run)) (str "alive (pid " (:pid run) ")")
         live "alive"
         :else "idle")
       "\n"
       (if (empty? steps)
         "No steps.\n"
         (str/join
          (for [{:keys [id state kind pr url reuse-pr worktree log reason]} steps]
            (str id " " state
                 (when kind (str " (" kind ")"))
                 (when pr (str " pr=#" pr (when url (str " " url))))
                 (when (and (not pr) reuse-pr) (str " reuse-pr=#" reuse-pr))
                 (when reason (str " reason=" reason))
                 (when worktree (str " worktree=" worktree))
                 (when log (str " log=" log))
                 "\n"))))))

(defn merge-list-lines
  "The `owner/repo#N` lines for `merge-list.txt`: every opened step whose
  needs are all merged or skipped."
  [steps states]
  (let [done? (fn [id] (#{"merged" "skipped"} (:state (get states id))))]
    (vec
     (for [{:keys [id repository needs]} steps
           :let [{:keys [state pr]} (get states id)]
           :when (and (= "opened" state) pr (every? done? needs))]
       (str repository "#" pr)))))

(defn render-commit-message
  "Renders a step's commit message from `pull-request.subject` and
  `pull-request.body` templates, using `new-revs`, a map of `[dir input-name]`
  to the new locked revision."
  [config step new-revs]
  (let [subject-tmpl (template/parse (plan/value config "pull-request" "subject"))
        body-tmpl (template/parse (plan/value config "pull-request" "body"))
        subject (template/render subject-tmpl {"inputs" (str/join ", " (:inputs step))})
        body-lines (for [{:keys [dir inputs]} (:flakes step)
                         {:keys [name repository locked]} inputs
                         :let [new-rev (or (get new-revs [dir name]) locked)
                               compare-url (str "https://github.com/" repository "/compare/" locked "..." new-rev)]]
                     (template/render body-tmpl {"input" name
                                                 "old" (str locked)
                                                 "new" (str new-rev)
                                                 "compare" compare-url}))]
    (str subject "\n\n" (str/join "\n" body-lines) "\n")))

(defn- last-epoch-events
  "The events after the last `snapshot` event."
  [events]
  (let [idx (last (keep-indexed (fn [i e] (when (= "snapshot" (:event e)) i)) events))]
    (if idx (subvec (vec events) (inc idx)) [])))

(defn force-push-allowed?
  "Whether `step-id` may push with `--force-with-lease` to its existing
  open PR: only when `:reuse-pr` is set and the step was NOT `adopted` in
  this epoch after its last `retried` (or epoch start)."
  [events step-id step-state]
  (boolean
   (and (:reuse-pr step-state)
        (let [step-events (filter #(= step-id (:step %)) (last-epoch-events events))
              last-adopt (last (keep-indexed (fn [i e] (when (= "adopted" (:event e)) i)) step-events))
              last-retry (last (keep-indexed (fn [i e] (when (= "retried" (:event e)) i)) step-events))]
          (or (nil? last-adopt) (and last-retry (> last-retry last-adopt)))))))

(defn- step-base-from-events
  "The `:base` commit recorded by `step-id`'s latest `worktree` `done` event
  in the current epoch, or nil."
  [events step-id]
  (->> (last-epoch-events events)
       (filter #(and (= step-id (:step %))
                     (= "phase" (:event %))
                     (= "worktree" (:phase %))
                     (= "done" (:status %))))
       last
       :base))

(defn- merges-from-events
  "The merged steps in the current epoch in order, each `{:step :merge-commit}`."
  [events]
  (->> (last-epoch-events events)
       (filter #(= "merged" (:event %)))
       (mapv #(select-keys % [:step :merge-commit]))))

(defn- check-failing?
  "Whether any entry in `statusCheckRollup` reports a failed check."
  [rollup]
  (let [bad #{"FAILURE" "ERROR" "TIMED_OUT" "CANCELLED" "ACTION_REQUIRED" "STARTUP_FAILURE"}]
    (boolean
     (some #(or (bad (some-> (get % "conclusion") str/upper-case))
                (bad (some-> (get % "state") str/upper-case)))
           rollup))))

(defn verify-problems
  "Lines describing why `derivation` is not all green, or empty when green."
  [derivation]
  (cond
    (seq (:errors derivation)) (vec (:errors derivation))
    (seq (:cycles derivation)) [(steps/show-cycles (:cycles derivation))]
    (seq (:steps derivation))
    (vec
     (for [{consumer :repository :keys [flakes]} (:steps derivation)
           {:keys [dir inputs]} flakes
           {:keys [name repository locked tip reasons]} inputs]
       (str consumer " " dir ": input " name " (" repository ") at " locked
            " is short of target " tip " (" (str/join ", " reasons) ")")))
    :else []))

;; Side-effecting helpers.

(defn- repo-entry [config repository]
  (some (fn [[k v]] (when (= (str/lower-case k) (str/lower-case repository)) v))
        (plan/manifest config)))

(defn- worktree-path [config {:keys [repository branch]}]
  (let [checkout (get (repo-entry config repository) "checkout")]
    (str (fs/path (str checkout ".worktrees") branch))))

(defn- flake-path [worktree dir file]
  (if (= "." dir)
    (str (fs/path worktree file))
    (str (fs/path worktree dir file))))

(defn- flake-dir-path [worktree dir]
  (if (= "." dir) worktree (str (fs/path worktree dir))))

(defn- write-log! [log-file text]
  (fs/create-dirs (fs/parent log-file))
  (spit log-file text))

(defn- append-log! [log-file text]
  (fs/create-dirs (fs/parent log-file))
  (spit log-file text :append true))

(defn- git [ctx dir & args]
  (apply forge/exec (assoc ctx :dir dir) "git" args))

(defn- remove-worktree! [ctx checkout wt]
  (when (fs/exists? wt)
    (let [{:keys [exit]} (git ctx checkout "worktree" "remove" "--force" wt)]
      (when-not (zero? exit)
        (fs/delete-tree wt)
        (git ctx checkout "worktree" "prune")))))

(defn- parse-pr-url
  "Extracts `{:url :pr}` from `create-or-update-pull-request.sh` output, or nil."
  [out]
  (when-let [[_ url num] (re-find #"(https?://\S+/pull/(\d+))" (str out))]
    {:url url :pr (parse-long num)}))

(defn- acquire-check-slot! [checks-dir]
  (loop []
    (if-let [slot (state-folder/take-check-slot! checks-dir)]
      slot
      (do (Thread/sleep 50) (recur)))))

(defn- run-check-command!
  "Runs `cmd` via `bash -c` in `dir`, recording its child PID in `slot`
  while it runs, and returning `{:exit :out :err}`."
  [{:keys [env]} dir cmd slot]
  (let [env (or env (into {} (System/getenv)))
        bash (forge/resolve-program env "bash")
        proc (p/process {:dir (str dir) :env env :out :string :err :string} bash "-c" cmd)]
    (try
      (state-folder/record-check-child! slot (.pid ^java.lang.Process (:proc proc)))
      (catch Throwable _ nil))
    (select-keys @proc [:exit :out :err])))

(defn- read-worktree-lock [worktree dir]
  (let [f (flake-path worktree dir "flake.lock")]
    (when (fs/exists? f)
      (json/parse-string (slurp f)))))

(defn- locked-rev-in-lock [lock-data input-name]
  (some (fn [{:keys [name node]}]
          (when (= name input-name) (lock/locked-rev node)))
        (lock/direct-inputs lock-data)))

(defn- verify-step-targets
  "Checks that every input of `step` in `worktree` is at or ahead of its
  expected target revision. Returns nil when ok, or an error message."
  [ctx step worktree merges]
  (some (fn [{:keys [dir inputs]}]
          (let [lock-data (read-worktree-lock worktree dir)]
            (if-not lock-data
              (str "missing flake.lock in " dir)
              (some (fn [{:keys [name repository] :as input}]
                      (let [expected (steps/input-target merges input)
                            actual (locked-rev-in-lock lock-data name)]
                        (cond
                          (nil? actual) (str "input " name " in " dir " has no locked revision after update")
                          (= actual expected) nil
                          :else
                          (let [{:keys [ok]} (forge/compare-status ctx repository expected actual)]
                            (when-not (#{"ahead" "identical"} ok)
                              (str "input " name " in " dir " locked at " actual ", short of target " expected))))))
                    inputs))))
        (:flakes step)))

;; Step execution.

(defn- run-phase!
  "Runs a single phase of `step`, logging to `log-file` and appending
  `phase started`, then either `phase done` (and `opened` for `pr`) or
  `failed`. Returns `{:ok true ...}` or `{:failed true}`."
  [{:keys [ctx config files me checks-dir update-sem events]} step step-state phase base-atom commit-atom]
  (let [{:keys [id repository branch dirs flakes]} step
        checkout (get (repo-entry config repository) "checkout")
        default-branch (get (repo-entry config repository) "default-branch")
        wt (worktree-path config step)
        log-file (state-folder/log-path (:dir files) id phase)
        jpath (:journal files)
        fail! (fn [kind reason]
                (append-log! log-file (str "\nERROR (" kind "): " reason "\n"))
                (journal/append! jpath {:event "failed" :step id :kind kind :phase phase
                                        :reason reason :worktree wt :log log-file})
                {:failed true})]
    (write-log! log-file "")
    (journal/append! jpath {:event "phase" :step id :phase phase :status "started"
                            :pid (:pid me) :process-start (:process-start me)
                            :worktree wt :log log-file})
    (case phase
      "worktree"
      (let [fetch (git ctx checkout "fetch" "--quiet" "origin" default-branch)]
        (append-log! log-file (str (:out fetch) (:err fetch)))
        (if-not (zero? (:exit fetch))
          (fail! "update" (str "git fetch origin " default-branch " failed"))
          (let [rev (git ctx checkout "rev-parse" (str "origin/" default-branch))]
            (if-not (zero? (:exit rev))
              (fail! "update" (str "could not resolve origin/" default-branch))
              (let [base (str/trim (:out rev))
                    _ (remove-worktree! ctx checkout wt)
                    _ (fs/create-dirs (fs/parent wt))
                    add (git ctx checkout "worktree" "add" "-B" branch wt (str "origin/" default-branch))]
                (append-log! log-file (str (:out add) (:err add)))
                (if-not (zero? (:exit add))
                  (fail! "update" (str "git worktree add failed: " (str/trim (:err add))))
                  (do (reset! base-atom base)
                      (journal/append! jpath {:event "phase" :step id :phase "worktree" :status "done"
                                              :base base :worktree wt :log log-file})
                      {:ok true})))))))

      "rewrite"
      (try
        (doseq [{:keys [dir inputs]} flakes
                :let [rewrites (vec (distinct (keep #(when-let [old (:renamed-from %)] (plan/rewrite config old)) inputs)))]
                :when (seq rewrites)
                :let [nix-file (flake-path wt dir "flake.nix")
                      before (slurp nix-file)
                      after (rewrite/rewrite-flake-nix before rewrites)]]
          (when (not= before after)
            (spit nix-file after)
            (append-log! log-file (str "rewrote " nix-file "\n"))))
        (journal/append! jpath {:event "phase" :step id :phase "rewrite" :status "done"
                                :worktree wt :log log-file})
        {:ok true}
        (catch Throwable e
          (fail! "update" (str "rewrite failed: " (ex-message e)))))

      "update"
      (do
        (.acquire ^Semaphore update-sem)
        (try
          (let [err (some (fn [{:keys [dir inputs]}]
                            (let [input-names (vec (distinct (map :name inputs)))
                                  fdir (flake-dir-path wt dir)
                                  res (apply forge/exec (assoc ctx :dir fdir)
                                             "nix" "flake" "update" "--refresh" input-names)]
                              (append-log! log-file (str "$ nix flake update --refresh " (str/join " " input-names)
                                                         " (in " dir ")\n" (:out res) (:err res) "\n"))
                              (when-not (zero? (:exit res))
                                (str "nix flake update failed in " dir ": " (str/trim (if (str/blank? (:err res)) (:out res) (:err res)))))))
                          flakes)]
            (if err
              (fail! "update" err)
              (let [base @base-atom
                    diff-base (git ctx wt "diff" "--quiet" base)]
                (if (zero? (:exit diff-base))
                  (fail! "update" "update changed nothing against step base")
                  (let [merges (merges-from-events @events)
                        short (verify-step-targets ctx step wt merges)]
                    (if short
                      (fail! "update" short)
                      (do (journal/append! jpath {:event "phase" :step id :phase "update" :status "done"
                                                  :worktree wt :log log-file})
                          {:ok true})))))))
          (finally (.release ^Semaphore update-sem))))

      "check"
      (let [slot (acquire-check-slot! checks-dir)]
        (try
          (let [cmd (plan/check-command config repository)
                err (some (fn [dir]
                            (let [fdir (flake-dir-path wt dir)
                                  res (run-check-command! ctx fdir cmd slot)]
                              (append-log! log-file (str "$ " cmd " (in " dir ")\n" (:out res) (:err res) "\n"))
                              (when-not (zero? (:exit res))
                                (str "check failed in " dir ": " (str/trim (if (str/blank? (:err res)) (:out res) (:err res)))))))
                          dirs)]
            (if err
              (fail! "check" err)
              (do (journal/append! jpath {:event "phase" :step id :phase "check" :status "done"
                                          :worktree wt :log log-file})
                  {:ok true})))
          (finally (state-folder/release-check-slot! slot))))

      "commit"
      (let [base @base-atom
            head-res (git ctx wt "rev-parse" "HEAD")
            head (str/trim (:out head-res))
            status-res (git ctx wt "status" "--porcelain")
            dirty? (not (str/blank? (:out status-res)))]
        (cond
          (and (= head base) (not dirty?))
          (fail! "update" "nothing to commit")

          dirty?
          (let [paths (vec (for [dir dirs
                                 f ["flake.nix" "flake.lock"]
                                 :when (fs/exists? (flake-path wt dir f))]
                             (if (= "." dir) f (str dir "/" f))))
                add-res (apply git ctx wt "add" "--" paths)]
            (append-log! log-file (str (:out add-res) (:err add-res)))
            (if-not (zero? (:exit add-res))
              (fail! "update" (str "git add failed: " (str/trim (:err add-res))))
              (let [commit-res
                    (if (= head base)
                      (let [new-revs (into {}
                                           (for [{:keys [dir inputs]} flakes
                                                 :let [ld (read-worktree-lock wt dir)]
                                                 {:keys [name]} inputs]
                                             [[dir name] (locked-rev-in-lock ld name)]))
                            msg (render-commit-message config step new-revs)]
                        (git ctx wt "commit" "--message" msg))
                      (git ctx wt "commit" "--amend" "--no-edit"))]
                (append-log! log-file (str (:out commit-res) (:err commit-res)))
                (if-not (zero? (:exit commit-res))
                  (fail! "update" (str "git commit failed: " (str/trim (:err commit-res))))
                  (let [sha (str/trim (:out (git ctx wt "rev-parse" "HEAD")))]
                    (reset! commit-atom sha)
                    (journal/append! jpath {:event "phase" :step id :phase "commit" :status "done"
                                            :commit sha :worktree wt :log log-file})
                    {:ok true})))))

          :else
          ;; Already committed (e.g. adopted fix commit or resumed after commit before journal write).
          (do (reset! commit-atom head)
              (journal/append! jpath {:event "phase" :step id :phase "commit" :status "done"
                                      :commit head :worktree wt :log log-file})
              {:ok true})))

      "push"
      (let [head (str/trim (:out (git ctx wt "rev-parse" "HEAD")))
            remote-res (git ctx wt "ls-remote" "origin" (str "refs/heads/" branch))
            remote-sha (some-> (first (str/split-lines (str/trim (:out remote-res))))
                               (str/split #"\s+")
                               first)]
        (if (and (zero? (:exit remote-res)) (= remote-sha head))
          (do (append-log! log-file (str "origin/" branch " already at " head "\n"))
              (journal/append! jpath {:event "phase" :step id :phase "push" :status "done"
                                      :worktree wt :log log-file})
              {:ok true})
          (let [force? (and remote-sha (force-push-allowed? @events id step-state))
                push-args (cond-> ["push"]
                            force? (conj (str "--force-with-lease=refs/heads/" branch ":" remote-sha))
                            true (conj "origin" (str "HEAD:refs/heads/" branch)))
                res (apply git ctx wt push-args)]
            (append-log! log-file (str "$ git " (str/join " " push-args) "\n" (:out res) (:err res)))
            (if-not (zero? (:exit res))
              (fail! "push" (str/trim (if (str/blank? (:err res)) (:out res) (:err res))))
              (do (journal/append! jpath {:event "phase" :step id :phase "push" :status "done"
                                          :worktree wt :log log-file})
                  {:ok true})))))

      "pr"
      (let [res (forge/exec (assoc ctx :dir wt)
                            "create-or-update-pull-request.sh" "sync"
                            "--repo" repository "--base" default-branch "--head" branch)]
        (append-log! log-file (str (:out res) (:err res)))
        (if-not (zero? (:exit res))
          (fail! "pr" (str/trim (if (str/blank? (:err res)) (:out res) (:err res))))
          (let [parsed (or (parse-pr-url (:out res))
                           (when-let [pr (:ok (forge/find-open-pr ctx repository branch))]
                             {:pr (get pr "number") :url (get pr "url")}))]
            (if-not parsed
              (fail! "pr" (str "could not read pull request URL from sync output: " (str/trim (:out res))))
              (let [commit (or @commit-atom (str/trim (:out (git ctx wt "rev-parse" "HEAD"))))]
                (journal/append! jpath {:event "phase" :step id :phase "pr" :status "done"
                                        :worktree wt :log log-file})
                (journal/append! jpath {:event "opened" :step id :pr (:pr parsed) :url (:url parsed)
                                        :commit commit :worktree wt})
                {:ok true}))))))))

(defn- advance-step!
  "Runs `step` from its `:next-phase` through `pr`, stopping on the first
  failure."
  [{:keys [ctx config events] :as env} step step-state]
  (let [wt (worktree-path config step)
        default-branch (get (repo-entry config (:repository step)) "default-branch")
        initial-base (or (step-base-from-events @events (:id step))
                         (when (fs/exists? wt)
                           (let [r (git ctx wt "rev-parse" (str "origin/" default-branch))]
                             (when (zero? (:exit r)) (str/trim (:out r))))))
        base-atom (atom initial-base)
        commit-atom (atom (:commit step-state))
        start-phase (:next-phase step-state)
        remaining (drop-while #(not= % start-phase) journal/phases)]
    (loop [[phase & more] remaining]
      (when phase
        (let [res (run-phase! env step step-state phase base-atom commit-atom)]
          (when (:ok res)
            (recur more)))))))

;; Forge sync & fix adoption.

(defn- poll-opened-prs!
  "Queries the forge for every step currently `opened`, journaling `merged`,
  `failed` (`conflict` or `merge`) as observed. Returns `{:merged-count n}`
  or `{:error message}`."
  [ctx jpath steps states]
  (reduce (fn [acc {:keys [id repository]}]
            (if (:error acc)
              (reduced acc)
              (let [{:keys [state pr]} (get states id)]
                (if (and (= "opened" state) pr)
                  (let [{:keys [ok error]} (forge/pull-request-status ctx repository pr)]
                    (if error
                      (reduced {:error (str "could not read pull request #" pr " of " repository ": " error)})
                      (case (get ok "state")
                        "MERGED"
                        (do (journal/append! jpath {:event "merged" :step id :pr pr
                                                    :url (get ok "url")
                                                    :merge-commit (get-in ok ["mergeCommit" "oid"])})
                            (update acc :merged-count inc))

                        "CLOSED"
                        (do (journal/append! jpath {:event "failed" :step id :kind "merge"
                                                    :reason (str "pull request #" pr " closed without merging")})
                            acc)

                        "OPEN"
                        (cond
                          (= "CONFLICTING" (get ok "mergeable"))
                          (do (journal/append! jpath {:event "failed" :step id :kind "conflict"
                                                      :reason (str "pull request #" pr " conflicts with its base branch")})
                              acc)

                          (check-failing? (get ok "statusCheckRollup"))
                          (do (journal/append! jpath {:event "failed" :step id :kind "merge"
                                                      :reason (str "pull request #" pr " has failing checks")})
                              acc)

                          :else acc)

                        acc)))
                  acc))))
          {:merged-count 0}
          steps))

(defn- adopt-fixes!
  "Checks each `failed` step's worktree for a fix commit:
  - uncommitted changes leave it failed and are recorded in `notes`;
  - a clean worktree whose HEAD != journaled commit and descends from the
    step's base is journaled `adopted`."
  [ctx config jpath steps events states]
  (let [notes (atom [])]
    (doseq [{:keys [id repository] :as step} steps
            :let [{:keys [state commit worktree]} (get states id)
                  wt (or worktree (worktree-path config step))]
            :when (and (= "failed" state) wt (fs/directory? wt))]
      (let [st (git ctx wt "status" "--porcelain")]
        (if (not (str/blank? (:out st)))
          (swap! notes conj (str id ": uncommitted changes in " wt "; leaving failed"))
          (let [default-branch (get (repo-entry config repository) "default-branch")
                base (or (step-base-from-events events id)
                         (let [r (git ctx wt "rev-parse" (str "origin/" default-branch))]
                           (when (zero? (:exit r)) (str/trim (:out r)))))
                head-res (git ctx wt "rev-parse" "HEAD")
                head (when (zero? (:exit head-res)) (str/trim (:out head-res)))
                journaled (or commit base)]
            (when (and base head (not= head journaled))
              (let [anc (git ctx wt "merge-base" "--is-ancestor" base head)]
                (when (zero? (:exit anc))
                  (journal/append! jpath {:event "adopted" :step id :commit head :worktree wt}))))))))
    @notes))

(defn- write-run-artifacts! [files steps states]
  (let [lines (merge-list-lines steps states)]
    (fs/create-dirs (:dir files))
    (spit (:merge-list files) (if (seq lines) (str (str/join "\n" lines) "\n") ""))
    (spit (:report files) (format-status (status-data steps states nil)))))

(defn- load-derivation-from-events
  "Derives steps from the last `snapshot` event in `events` using `config`,
  returning `{:derivation :last-snap}` or `{:error :exit}`."
  [config origins events]
  (if-let [last-snap (last (filter #(= "snapshot" (:event %)) events))]
    (if-let [raw-snap (:snapshot last-snap)]
      (let [snap (stringify-keys raw-snap)
            derivation (steps/derive-steps config snap)
            branch-errors (when (and (empty? (:errors derivation)) (empty? (:cycles derivation)))
                            (for [{:keys [path message]} (plan/check-step-branches config (:steps derivation))]
                              (str (plan/origin-of origins path) ": " (plan/path-string path) " " message)))]
        (cond
          (seq (:errors derivation)) {:exit 1 :error (str (str/join "\n" (:errors derivation)) "\n")}
          (seq (:cycles derivation)) {:exit 1 :error (steps/show-cycles (:cycles derivation))}
          (seq branch-errors) {:exit 2 :error (str (str/join "\n" branch-errors) "\n")}
          :else {:derivation derivation :last-snap last-snap}))
      {:derivation {:steps (:steps last-snap)} :last-snap last-snap})
    {:derivation nil :last-snap nil}))

(defn- take-and-derive-snapshot
  "Takes a live snapshot from the forge and derives steps, returning
  `{:snapshot :derivation}` or `{:exit :error}`."
  [ctx {:keys [config origins]}]
  (let [{:keys [snapshot error]} (forge/take-snapshot ctx config)]
    (if error
      {:exit 1 :error (str error "\n")}
      (let [problems (steps/snapshot-problems snapshot)
            derivation (when (empty? problems) (steps/derive-steps config snapshot))
            branch-errors (when (and (empty? problems) (empty? (:errors derivation)) (empty? (:cycles derivation)))
                            (for [{:keys [path message]} (plan/check-step-branches config (:steps derivation))]
                              (str (plan/origin-of origins path) ": " (plan/path-string path) " " message)))]
        (cond
          (seq problems) {:exit 1 :error (str (str/join "\n" problems) "\n")}
          (seq (:errors derivation)) {:exit 1 :error (str (str/join "\n" (:errors derivation)) "\n")}
          (seq (:cycles derivation)) {:exit 1 :error (steps/show-cycles (:cycles derivation))}
          (seq branch-errors) {:exit 2 :error (str (str/join "\n" branch-errors) "\n")}
          :else {:snapshot snapshot :derivation derivation})))))

(defn- run-merge-command!
  "Runs the plan's `merge.command` template with `{list}` and `{report}`."
  [ctx config files]
  (let [cmd-templates (plan/value config "merge" "command")
        cwd (plan/value config "merge" "cwd")
        vals-map {"list" (:merge-list files) "report" (:report files)}
        cmd (mapv #(template/render (template/parse %) vals-map) cmd-templates)]
    (apply forge/exec (assoc ctx :dir cwd) cmd)))

;; Commands.

(defn run-command
  "`run --plan <file> [--new-snapshot] [--merge]`."
  [{:keys [loaded opts ctx]}]
  (let [{:keys [config origins]} loaded
        {:keys [new-snapshot merge]} opts
        plan-name (plan/value config "name")
        env (or (:env ctx) (into {} (System/getenv)))
        root (state-folder/state-root env)
        files (state-folder/run-files root plan-name)
        checks-dir (state-folder/checks-dir root)
        jpath (:journal files)
        warnings (atom [])
        warn! #(swap! warnings conj %)]
    (if (and merge (nil? (plan/value config "merge" "command")))
      {:exit 2 :err "run --merge: merge.command is null in the plan\n"}
      (try
        (state-folder/with-run-lock
         files {:plan (:plan opts) :command "run"}
         (fn []
           (let [me (state-folder/run-id)
                 initial-events (journal/load! jpath warn!)
                 has-snap? (boolean (some #(= "snapshot" (:event %)) initial-events))
                 ;; If --new-snapshot on an existing journal, poll open PRs first so merges are recorded before carry-over.
                 _ (when (and new-snapshot has-snap?)
                     (let [{:keys [derivation]} (load-derivation-from-events config origins initial-events)]
                       (when derivation
                         (let [st (step-states/step-states (:steps derivation) initial-events me)
                               poll (poll-opened-prs! ctx jpath (:steps derivation) st)]
                           (when (:error poll)
                             (throw (ex-info (:error poll) {:exit 1})))))))
                 ;; Resolve snapshot + derivation.
                 snap-res
                 (if (or (not has-snap?) new-snapshot)
                   (let [{:keys [snapshot derivation exit error]} (take-and-derive-snapshot ctx loaded)]
                     (if error
                       {:exit exit :err error}
                       (do (journal/append! jpath {:event "snapshot"
                                                   :steps (journal-steps derivation)
                                                   :snapshot snapshot})
                           {:derivation derivation})))
                   (let [{:keys [derivation last-snap exit error]} (load-derivation-from-events config origins initial-events)]
                     (if error
                       {:exit exit :err error}
                       (let [diffs (derivation-diff (:steps last-snap) (journal-steps derivation))]
                         (if (seq diffs)
                           {:exit 1
                            :err (str "the plan's derivation differs from the journaled snapshot:\n"
                                      (str/join "\n" (map #(str "  " %) diffs))
                                      "\nRun with --new-snapshot to start from a fresh snapshot.\n")}
                           {:derivation derivation})))))]
             (if (:err snap-res)
               (cond-> snap-res
                 (seq @warnings) (update :err #(str (str/join "\n" @warnings) "\n" %)))
               (let [derivation (:derivation snap-res)
                     steps (:steps derivation)
                     update-sem (Semaphore. (int (plan/value config "limits" "updates")))]
                 (loop []
                   (let [events-now (:events (journal/read-events jpath))
                         states-before (step-states/step-states steps events-now me)
                         poll (poll-opened-prs! ctx jpath steps states-before)]
                     (if (:error poll)
                       {:exit 1 :err (str (:error poll) "\n")}
                       (let [events-after-poll (:events (journal/read-events jpath))
                             states-after-poll (step-states/step-states steps events-after-poll me)
                             adopt-notes (adopt-fixes! ctx config jpath steps events-after-poll states-after-poll)
                             _ (doseq [n adopt-notes] (warn! n))
                             events-atom (atom (:events (journal/read-events jpath)))
                             states-ready (step-states/step-states steps @events-atom me)
                             runnable (filter #(let [st (get states-ready (:id %))]
                                                 (and (= "pending" (:state st)) (:ready st)))
                                              steps)]
                         ;; Advance all runnable steps concurrently.
                         (when (seq runnable)
                           (let [futs (mapv (fn [step]
                                              (future
                                                (advance-step! {:ctx ctx :config config :files files :me me
                                                                :checks-dir checks-dir :update-sem update-sem
                                                                :events events-atom}
                                                               step (get states-ready (:id step)))))
                                            runnable)]
                             (doseq [f futs] @f)))
                         (let [events-final (:events (journal/read-events jpath))
                               states-final (step-states/step-states steps events-final me)]
                           (write-run-artifacts! files steps states-final)
                           (let [merge-lines (merge-list-lines steps states-final)]
                             (if (and merge (seq merge-lines))
                               (let [mres (run-merge-command! ctx config files)
                                     poll2 (poll-opened-prs! ctx jpath steps states-final)]
                                 (cond
                                   (not (zero? (:exit mres)))
                                   {:exit 1 :err (str "merge command failed: " (str/trim (if (str/blank? (:err mres)) (:out mres) (:err mres))) "\n")}

                                   (:error poll2)
                                   {:exit 1 :err (str (:error poll2) "\n")}

                                   (pos? (:merged-count poll2))
                                   (recur)

                                   :else
                                   (let [ev (:events (journal/read-events jpath))
                                         st (step-states/step-states steps ev nil)]
                                     (write-run-artifacts! files steps st)
                                     {:exit (exit-code-for-states st)
                                      :out (format-status (status-data steps st nil))
                                      :err (when (seq @warnings) (str (str/join "\n" @warnings) "\n"))})))
                               (let [st (step-states/step-states steps events-final nil)]
                                 {:exit (exit-code-for-states st)
                                  :out (format-status (status-data steps st nil))
                                  :err (when (seq @warnings) (str (str/join "\n" @warnings) "\n"))})))))))))))))
        (catch clojure.lang.ExceptionInfo e
          {:exit (or (:exit (ex-data e)) 1)
           :err (str (when (seq @warnings) (str (str/join "\n" @warnings) "\n"))
                     (ex-message e) "\n")})))))

(defn status-command
  "`status --plan <file> [--json]`."
  [{:keys [loaded opts ctx]}]
  (let [{:keys [config origins]} loaded
        plan-name (plan/value config "name")
        env (or (:env ctx) (into {} (System/getenv)))
        root (state-folder/state-root env)
        files (state-folder/run-files root plan-name)
        {:keys [events bad malformed]} (journal/read-events (:journal files))
        live (state-folder/live-run files)]
    (cond
      bad {:exit 1 :err (str "the journal " (:journal files) "'s line " bad " isn't a JSON object\n")}
      malformed {:exit 1 :err (str "the journal " (:journal files) "'s line " (:line malformed)
                                   " holds a malformed event: " (str/join "; " (:problems malformed)) "\n")}
      :else
      (let [{:keys [derivation exit error]} (load-derivation-from-events config origins events)]
        (if error
          {:exit exit :err error}
          (let [steps (or (:steps derivation) [])
                states (if (seq steps) (step-states/step-states steps events live) {})
                data (status-data steps states live)]
            (if (:json opts)
              {:exit 0 :out (str (json/generate-string data {:pretty true}) "\n")}
              {:exit 0 :out (format-status data)})))))))

(defn skip-command
  "`skip --plan <file> <step> --reason <text>`."
  [{:keys [loaded opts args ctx]}]
  (let [{:keys [config origins]} loaded
        [step-id] args
        reason (:reason opts)
        plan-name (plan/value config "name")
        env (or (:env ctx) (into {} (System/getenv)))
        root (state-folder/state-root env)
        files (state-folder/run-files root plan-name)
        jpath (:journal files)]
    (try
      (state-folder/with-run-lock
       files {:plan (:plan opts) :command "skip"}
       (fn []
         (let [events (journal/load! jpath (fn [_]))
               {:keys [derivation exit error]} (load-derivation-from-events config origins events)]
           (cond
             error {:exit exit :err error}
             (nil? derivation) {:exit 1 :err "no snapshot in journal yet\n"}
             :else
             (let [steps (:steps derivation)
                   step (some #(when (= step-id (:id %)) %) steps)]
               (if-not step
                 {:exit 1 :err (str "unknown step " step-id "\n")}
                 (let [states (step-states/step-states steps events nil)
                       st (get states step-id)]
                   (if (= "merged" (:state st))
                     {:exit 1 :err (str "step " step-id " is already merged and cannot be skipped\n")}
                     (do (journal/append! jpath {:event "skipped" :step step-id :reason reason})
                         {:exit 0 :out (str "skipped " step-id ": " reason "\n")})))))))))
      (catch clojure.lang.ExceptionInfo e
        {:exit (or (:exit (ex-data e)) 1)
         :err (str (ex-message e) "\n")}))))

(defn retry-command
  "`retry --plan <file> <step>`."
  [{:keys [loaded opts args ctx]}]
  (let [{:keys [config origins]} loaded
        [step-id] args
        plan-name (plan/value config "name")
        env (or (:env ctx) (into {} (System/getenv)))
        root (state-folder/state-root env)
        files (state-folder/run-files root plan-name)
        jpath (:journal files)]
    (try
      (state-folder/with-run-lock
       files {:plan (:plan opts) :command "retry"}
       (fn []
         (let [events (journal/load! jpath (fn [_]))
               {:keys [derivation exit error]} (load-derivation-from-events config origins events)]
           (cond
             error {:exit exit :err error}
             (nil? derivation) {:exit 1 :err "no snapshot in journal yet\n"}
             :else
             (let [steps (:steps derivation)
                   step (some #(when (= step-id (:id %)) %) steps)]
               (if-not step
                 {:exit 1 :err (str "unknown step " step-id "\n")}
                 (let [states (step-states/step-states steps events nil)
                       st (get states step-id)]
                   (if (= "merged" (:state st))
                     {:exit 1 :err (str "step " step-id " is already merged and cannot be retried\n")}
                     (let [checkout (get (repo-entry config (:repository step)) "checkout")
                           wt (or (:worktree st) (worktree-path config step))]
                       (remove-worktree! ctx checkout wt)
                       (journal/append! jpath {:event "retried" :step step-id})
                       {:exit 0 :out (str "retried " step-id "\n")})))))))))
      (catch clojure.lang.ExceptionInfo e
        {:exit (or (:exit (ex-data e)) 1)
         :err (str (ex-message e) "\n")}))))

(defn verify-command
  "`verify --plan <file>`."
  [{:keys [loaded ctx]}]
  (let [{:keys [config]} loaded
        {:keys [snapshot error]} (forge/take-snapshot ctx config)]
    (if error
      {:exit 1 :err (str error "\n")}
      (let [problems (steps/snapshot-problems snapshot)]
        (if (seq problems)
          {:exit 1 :err (str (str/join "\n" problems) "\n")}
          (let [derivation (steps/derive-steps config snapshot)
                issues (verify-problems derivation)]
            (if (empty? issues)
              {:exit 0 :out "all green\n"}
              {:exit 1 :err (str (str/join "\n" issues) "\n")})))))))
