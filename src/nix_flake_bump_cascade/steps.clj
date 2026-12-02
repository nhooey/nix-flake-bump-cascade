(ns nix-flake-bump-cascade.steps
  "A run's steps, derived from the effective plan and a snapshot of the
  forge by a pure function, with no clone and no fetch.

  The snapshot is data, parsed from JSON with string keys, in the shape
  AGENTS.md's Steps section shows: under `repositories`, each manifest
  repository's `tip`, its default branch's, under `refs`, the tip of each
  other ref an input names, and, under `flakes`, the lock of each flake
  directory at the tip; under `compares`, each compare's `repository`, `base`, `head` and
  the `files` it changes, from a locked revision to a tip.

  - **Nodes** are flakes, a repository and a directory with a `flake.lock`
    in the snapshot.
  - **An edge** runs from a flake to the flake each input of its lock's
    root names, when the plan's `inputs` take the input's repository, after
    `rewrite-inputs`; an input naming its own flake, the same repository
    and directory, is a self-input, current, one naming a directory under
    `ignore-paths` has no consumer, and one whose `original` names a
    revision is pinned to it, so none of them is an edge.
  - **Behind:** an edge's input naming the flake in directory D is behind
    when the compare from its locked revision to its tip, its repository's
    default branch's or its own ref's, changes a path outside
    `ignore-paths` whose deepest flake directory is D, or that lies outside
    every flake directory of its repository. A `flake = false` input takes
    the whole tree: any changed path outside `ignore-paths` makes it
    behind, and it waits for every step of its repository's flakes outside
    `ignore-paths`.
  - **A flake gets a step** when an input is behind, when an input's flake
    has a step, through an edge `cut` doesn't name, or when an input names
    an old repository of `rewrite-inputs`, behind or not.
  - **Rounds** are a topological order of the flakes with steps, leaves
    first; a step is one repository's flakes in one round, its id
    `<owner>/<name>~<n>`, numbered in its repository in round order.
  - **A cycle** among the flakes with steps is named by its edges.
  - **A transitive node** naming a repository the plan takes is
    unreachable when its parent is: a direct input that is no edge or
    whose target stays its tip, or a transitive node that names no
    repository the plan takes or is unreachable itself. No step updates
    it."
  (:require [clojure.string :as str]
            [nix-flake-bump-cascade.lock :as lock]
            [nix-flake-bump-cascade.plan :as plan]))

(defn- lower [s] (some-> s str/lower-case))

(defn- same-repository? [a b] (= (lower a) (lower b)))

;; The snapshot.

(defn snapshot-problems
  "What makes `snapshot` one the derivation can't read, as messages."
  [snapshot]
  (if-not (map? snapshot)
    ["the snapshot must be a JSON object"]
    (let [repositories (get snapshot "repositories")
          compares (get snapshot "compares")]
      (concat
       (when-not (map? repositories)
         ["the snapshot's repositories must be an object, each repository by owner/name"])
       (for [[repo entry] (when (map? repositories) (sort-by key repositories))
             problem (cond
                       (not (plan/repository-name? repo)) ["isn't an owner/name"]
                       (not (map? entry)) ["must be an object"]
                       :else (concat
                              (when-not (string? (get entry "tip")) ["lacks its tip"])
                              (let [refs (get entry "refs")]
                                (when-not (or (nil? refs)
                                              (and (map? refs) (every? string? (keys refs)) (every? string? (vals refs))))
                                  ["must map each ref to its tip under refs"]))
                              (let [locks (get entry "flakes")]
                                (if-not (map? locks)
                                  ["must map each flake directory to its lock"]
                                  (for [[dir lock-data] (sort-by key locks)
                                        problem (if (plan/relative-directory? dir)
                                                  (map #(str "has a lock in " dir " that " %) (lock/problems lock-data))
                                                  [(str "names the flake directory " (pr-str dir)
                                                        ", which isn't relative to the repository's top, \".\" for the top")])]
                                    problem)))))]
         (str "the snapshot's repository " (pr-str repo) " " problem))
       (when-not (or (nil? compares) (sequential? compares))
         ["the snapshot's compares must be a list"])
       (for [[i c] (map-indexed vector (when (sequential? compares) compares))
             :when (not (and (map? c)
                             (every? #(string? (get c %)) ["repository" "base" "head"])
                             (sequential? (get c "files"))
                             (every? string? (get c "files"))))]
         (str "the snapshot's compare " i " must hold a repository, a base, a head and its files"))))))

(defn- snapshot-entry
  "The snapshot's entry for `repo`, compared without case."
  [snapshot repo]
  (some (fn [[k v]] (when (same-repository? k repo) v)) (get snapshot "repositories")))

(defn- compare-index [snapshot]
  (into {}
        (for [c (get snapshot "compares")]
          [[(lower (get c "repository")) (get c "base") (get c "head")] (get c "files")])))

;; Flakes and their inputs.

(defn- flake-dirs
  "A repository's flake directories, as `{:dirs :errors}`: those `flakes`
  lists, each with a lock in the snapshot, or with `discover`, each
  directory the snapshot holds a lock of, less `skip-flakes`."
  [config repo entry]
  (let [locks (get entry "flakes")
        listed (plan/flake-directories config repo)]
    (if (= "discover" listed)
      {:dirs (sort (remove (set (plan/skipped-flakes config repo)) (keys locks)))}
      {:dirs (filter #(contains? locks %) listed)
       :errors (for [dir listed :when (not (contains? locks dir))]
                 (str "flakes names " repo "'s directory " dir
                      ", which has no flake.lock at the snapshot's tip " (get entry "tip")))})))

(defn- cut?
  "Whether `cut` names the edge from the flake `repo` `dir` to `input`."
  [config repo dir input]
  (boolean
   (some #(and (same-repository? (get % "flake") repo)
               (= (get % "dir") dir)
               (same-repository? (get % "input") input))
         (plan/value config "cut"))))

(defn- default-branch
  "The manifest's default branch of `repo`, compared without case."
  [config repo]
  (some (fn [[k entry]] (when (same-repository? k repo) (get entry "default-branch")))
        (plan/manifest config)))

(defn- deepest-flake-dir
  "The deepest of `dirs` holding `path`, \".\" holding every path, or nil
  when none does."
  [dirs path]
  (->> dirs
       (filter #(or (= "." %) (= path %) (str/starts-with? path (str % "/"))))
       (sort-by #(if (= "." %) 0 (inc (count (str/split % #"/")))))
       last))

(defn changes-flake?
  "Whether a change to `path` changes the flake in `dir` of a repository
  whose flake directories are `dirs`: `path` is outside `ignore-paths`,
  and its deepest flake directory is `dir`, or it lies outside every flake
  directory."
  [config dirs dir path]
  (and (not (plan/ignored-path? config path))
       (let [owner (deepest-flake-dir (conj (set dirs) dir) path)]
         (or (nil? owner) (= owner dir)))))

(defn- read-input
  "A direct input of the flake `repo` `dir`, read against the plan and the
  snapshot, or nil when the plan's `inputs` take no repository it names:
  `{:key :name :lock-name :repository :renamed-from :dir :ref :pinned
  :non-flake :locked :tip :edge :cut :behind :error}`, `:name` the input's
  name after `rewrite-inputs` and `:tip` its target at the snapshot.

  - An input naming its own flake, the same repository and directory, is
    a self-input: current, and no edge.
  - One naming a directory under `ignore-paths` has no consumer: no edge.
  - One whose `original` names a revision, `:pinned`, keeps it: no edge,
    never behind, and its target is that revision.
  - One naming a `ref` other than its repository's default branch, `:ref`,
    is measured against that ref's tip in the snapshot's `refs`, and its
    target stays that tip, as a cut edge's does.
  - An edge's input is behind when the compare from its locked revision to
    its tip changes its flake, by `changes-flake?` over the flake
    directories the snapshot holds of its repository.
  - A `flake = false` input, `:non-flake`, takes its repository's whole
    tree, so any changed path outside `ignore-paths` makes it behind."
  [{:keys [config snapshot compares]} repo dir {lock-name :name n :node k :key}]
  (when-let [ref (lock/reference n)]
    (when-let [{:keys [repository renamed-from]} (plan/edge-repository config ref)]
      (let [self? (and (= "ignore" (plan/value config "self-inputs"))
                       (same-repository? repository repo)
                       (= (:dir ref) dir))
            pinned (lock/pinned-rev n)
            non-flake (lock/non-flake? n)
            edge?(not (or self? (plan/ignored-path? config (:dir ref)) pinned))
            other-ref (when (and (:ref ref) (not= (:ref ref) (default-branch config repository))) (:ref ref))
            entry (snapshot-entry snapshot repository)
            tip (cond
                  pinned pinned
                  other-ref (get (get entry "refs") other-ref)
                  :else (get entry "tip"))
            locked (lock/locked-rev n)
            files (when (and edge? locked tip (not= locked tip))
                    (some #(get compares [(lower %) locked tip]) (remove nil? [repository renamed-from])))
            error (when (and edge? entry)
                    (cond
                      (nil? tip) (str "the snapshot has no tip of " repository "'s ref " other-ref
                                      ", which the input " lock-name " of " repo " " dir " names")
                      (nil? locked) (str "the input " lock-name " of " repo " " dir " has no locked revision")
                      (and (not= locked tip) (nil? files))
                      (str "the snapshot has no compare of " repository " from " locked " to " tip
                           ", which the input " lock-name " of " repo " " dir " needs")))]
        (cond-> {:key k
                 :name (get (:input-names (when renamed-from (plan/rewrite config renamed-from))) lock-name lock-name)
                 :lock-name lock-name
                 :repository repository
                 :dir (:dir ref)
                 :locked locked
                 :tip tip
                 :edge (boolean edge?)
                 :cut (boolean (and edge? (cut? config repo dir repository)))
                 :behind (boolean (some (if non-flake
                                          #(not (plan/ignored-path? config %))
                                          #(changes-flake? config (keys (get entry "flakes")) (:dir ref) %))
                                        files))}
          other-ref (assoc :ref other-ref)
          pinned (assoc :pinned true)
          non-flake (assoc :non-flake true)
          renamed-from (assoc :renamed-from renamed-from)
          error (assoc :error error))))))

(defn- fixed-target?
  "Whether an edge's target stays its `:tip`, so it waits on no step: a
  cut edge's, and one naming a ref other than the default branch, which no
  step merges into. A pinned input, no edge, keeps its revision too."
  [input]
  (boolean (or (:cut input) (:ref input) (:pinned input))))

(defn- unreachable-nodes
  "The transitive nodes of the flake `repo` `dir`'s lock that name a
  repository the plan takes while their parent is unreached, so no step
  brings it to its target. A direct input is reached when its node key is
  in `edge-keys`, an edge whose target moves with the steps; a transitive
  node is reached when it names a repository the plan takes and its parent
  is reached, at every depth. `lock/transitive-nodes` gives each parent
  before its children."
  [config repo dir lock-data edge-keys]
  (let [direct-keys (set (map :key (lock/direct-inputs lock-data)))
        reached? (fn [reached parent]
                   (if (contains? direct-keys parent) (contains? edge-keys parent) (contains? reached parent)))]
    (:unreachable
     (reduce (fn [{:keys [reached] :as acc} {:keys [key path parent]}]
               (let [n (lock/node lock-data key)
                     taken (some->> (lock/reference n) (plan/edge-repository config))]
                 (cond
                   (not taken) acc
                   (reached? reached parent) (update acc :reached conj key)
                   :else (update acc :unreachable conj {:flake repo :dir dir :path path
                                                        :repository (:repository taken)
                                                        :locked (lock/locked-rev n)}))))
             {:reached #{} :unreachable []}
             (lock/transitive-nodes lock-data)))))

;; The graph.

(defn- target-flake [input] [(:repository input) (:dir input)])

(defn- fixpoint
  "The least set holding `start` and each of `ids` with a dependency in it."
  [start ids deps-of]
  (loop [found (set start)]
    (let [more (into found (filter #(some found (deps-of %))) ids)]
      (if (= more found) found (recur more)))))

(defn- layers
  "Each of `ids` with its round, one more than the highest of its
  dependencies', as `{:rounds :left}`, `:left` the ids no round reaches, on
  a cycle or after one."
  [ids deps-of]
  (loop [rounds {} left (set ids)]
    (let [ready (filter #(every? rounds (deps-of %)) left)]
      (if (empty? ready)
        {:rounds rounds :left left}
        (recur (into rounds (map (fn [id] [id (inc (reduce max 0 (map rounds (deps-of id))))])) ready)
               (reduce disj left ready))))))

(defn- reachable
  "The ids reachable from `id` in one step or more."
  [id deps-of]
  (loop [seen #{} frontier (vec (deps-of id))]
    (if-let [x (peek frontier)]
      (if (contains? seen x)
        (recur seen (pop frontier))
        (recur (conj seen x) (into (pop frontier) (deps-of x))))
      seen)))

(defn- strongly-connected
  "The sets of two or more of `ids` each reaching every other."
  [ids deps-of]
  (let [reach (into {} (map (fn [id] [id (reachable id deps-of)])) ids)]
    (distinct
     (for [id (sort-by #(mapv lower %) ids)
           :when (contains? (reach id) id)]
       (into (sorted-set-by #(compare (mapv lower %1) (mapv lower %2)))
             (filter #(and (contains? (reach id) %) (contains? (reach %) id)))
             ids)))))

(defn- flake-order [[repo dir]] [(lower repo) dir])

;; The derivation.

(defn- step-input
  "An input as its step shows it: `:after` the step whose merge is its
  target, and, for a `flake = false` input, `:after-all` every step it
  waits for, in round order, `:after` the last."
  [input reasons waits]
  (cond-> (select-keys input [:name :repository :dir :locked :tip :behind])
    (not= (:name input) (:lock-name input)) (assoc :old-name (:lock-name input))
    (:renamed-from input) (assoc :renamed-from (:renamed-from input))
    (:cut input) (assoc :cut true)
    (:ref input) (assoc :ref (:ref input))
    (:pinned input) (assoc :pinned true)
    (:non-flake input) (assoc :non-flake true)
    (seq waits) (assoc :after (last waits))
    (and (seq waits) (:non-flake input)) (assoc :after-all (vec waits))
    true (assoc :reasons reasons)))

(defn derive-steps
  "The steps the plan `config` and the `snapshot` give, as
  `{:steps :rounds :cut :unreachable :cycles :errors :tips}`:

  - `:steps`, each `{:id :repository :number :round :dirs :inputs :flakes
    :needs :branch :targets}`, in round order; `:inputs` the step's input
    names, `:flakes` each directory's inputs, `:needs` the step changing
    the flake each input pins, for a `flake = false` input every step of
    its repository outside `ignore-paths`, and its own repository's steps
    of earlier rounds, so a repository's steps merge in round order and
    the last of them to merge is the one of the highest round; `:targets`
    each flake
    directory's inputs and their targets, `{:dir :input :target}`, the
    target a revision, the snapshot tip, or `{:repository :branch}`, the
    step whose merge it waits for, the shape the journal's `snapshot` event
    holds;
  - `:rounds`, each `{:round :steps}`;
  - `:cut`, each edge `cut` names, `{:flake :dir :input :name}`;
  - `:unreachable`, each transitive node no step reaches, `{:flake :dir
    :path :repository :locked}`;
  - `:cycles`, each a cycle's edges, `{:flake :dir :name :input
    :input-dir}`, the derivation stopping before its steps;
  - `:errors`, what the snapshot lacks, the derivation stopping before its
    steps;
  - `:tips`, each repository's tip."
  [config snapshot]
  (let [ctx {:config config :snapshot snapshot :compares (compare-index snapshot)}
        repos (sort-by lower (keys (plan/manifest config)))
        entries (into {} (map (fn [repo] [repo (snapshot-entry snapshot repo)])) repos)
        missing (for [repo repos :when (nil? (entries repo))]
                  (str "the snapshot lacks " repo ", which the manifest lists"))
        dirs (into {} (for [repo repos :when (entries repo)] [repo (flake-dirs config repo (entries repo))]))
        flakes (for [repo repos
                     :when (entries repo)
                     dir (:dirs (dirs repo))
                     :let [lock-data (get (get (entries repo) "flakes") dir)
                           inputs (vec (keep #(read-input ctx repo dir %) (lock/direct-inputs lock-data)))]]
                 {:id [repo dir]
                  :inputs inputs
                  :unreachable (unreachable-nodes config repo dir lock-data (set (keep #(when (and (:edge %) (not (fixed-target? %))) (:key %)) inputs)))})
        by-id (into {} (map (juxt :id identity)) flakes)
        errors (concat missing (mapcat (comp :errors val) dirs) (keep :error (mapcat :inputs flakes)))
        cuts (for [{[repo dir] :id inputs :inputs} flakes, i inputs :when (:cut i)]
               {:flake repo :dir dir :input (:repository i) :name (:lock-name i)})
        base {:cut (vec cuts)
              :unreachable (vec (mapcat :unreachable flakes))
              :tips (into {} (map (fn [repo] [repo (get (entries repo) "tip")])) (filter entries repos))}
        target-flakes (fn [i]
                        (if (:non-flake i)
                          (filter (fn [[r d]] (and (same-repository? r (:repository i)) (not (plan/ignored-path? config d))))
                                  (keys by-id))
                          (filter by-id [(target-flake i)])))
        edges-of (fn [id] (filter #(and (:edge %) (not (fixed-target? %)) (seq (target-flakes %))) (:inputs (by-id id))))
        own? (fn [{:keys [inputs]}] (some #(or (:renamed-from %) (and (:edge %) (:behind %))) inputs))
        stepped (fixpoint (map :id (filter own? flakes)) (map :id flakes) #(mapcat target-flakes (edges-of %)))
        deps-of (fn [id] (distinct (filter stepped (mapcat target-flakes (edges-of id)))))
        {:keys [rounds left]} (layers stepped deps-of)
        cycles (for [scc (strongly-connected left #(filter left (deps-of %)))]
                 (vec (for [[repo dir :as id] scc
                            i (edges-of id)
                            :when (some #(contains? scc %) (target-flakes i))]
                        {:flake repo :dir dir :name (:lock-name i) :input (:repository i) :input-dir (:dir i)})))]
    (cond
      (seq errors) (assoc base :errors (vec (distinct errors)))
      (seq cycles) (assoc base :cycles (vec cycles))
      :else
      (let [groups (group-by (fn [[repo :as id]] [repo (rounds id)]) stepped)
            numbers (into {}
                          (mapcat (fn [[_ keys]] (map-indexed (fn [i k] [k (inc i)]) (sort-by second keys))))
                          (group-by first (keys groups)))
            step-id (fn [[repo :as k]] (str repo "~" (numbers k)))
            step-of (fn [[repo :as id]] (step-id [repo (rounds id)]))
            steps (for [[repo round :as k] (sort-by (fn [[repo round]] [round (lower repo)]) (keys groups))
                        :let [ids (sort-by flake-order (groups k))
                              step-flakes (for [[_ dir :as id] ids]
                                            {:dir dir
                                             :inputs (vec
                                                      (for [i (:inputs (by-id id))
                                                            :let [waits (when (and (:edge i) (not (fixed-target? i)))
                                                                          (->> (target-flakes i) (filter stepped) (sort-by rounds)
                                                                               (map step-of) distinct))
                                                                  reasons (cond-> []
                                                                            (and (:edge i) (:behind i)) (conj "behind")
                                                                            (seq waits) (conj "step")
                                                                            (:renamed-from i) (conj "rename"))]
                                                            :when (seq reasons)]
                                                        (step-input i reasons waits)))})
                              step {:id (step-id k)
                                    :repository repo
                                    :number (numbers k)
                                    :round round
                                    :dirs (mapv :dir step-flakes)
                                    :inputs (vec (sort (distinct (mapcat #(map :name (:inputs %)) step-flakes))))
                                    :flakes (vec step-flakes)
                                    :needs (vec (sort (distinct (concat (map #(str repo "~" %) (range 1 (numbers k)))
                                                                        (mapcat #(or (:after-all %) (some-> (:after %) vector))
                                                                                (mapcat :inputs step-flakes))))))}]]
                    (assoc step :branch (plan/step-branch config step)))
            branches (into {} (map (juxt :id :branch)) steps)
            with-targets (fn [{:keys [flakes] :as step}]
                           (assoc step :targets
                                  (vec (sort-by pr-str
                                                (for [{:keys [dir inputs]} flakes
                                                      {:keys [name after tip repository]} inputs]
                                                  {:dir dir
                                                   :input name
                                                   :target (if after {:repository repository :branch (branches after)} tip)})))))]
        (assoc base
               :steps (mapv with-targets steps)
               :rounds (vec (for [[round group] (sort-by key (group-by :round steps))]
                              {:round round :steps (mapv :id group)})))))))

;; Targets.

(defn target
  "The revision an input naming the flake `repository` `dir` is bumped to
  when its step runs, the flake's own target: the repository's snapshot
  tip, until a step changing that flake merges, then the merge commit of
  the last such step merged. A step changes the lock in each of its flake
  directories, and a path belongs to the deepest flake directory holding
  it, so a step changes the flakes of its own directories and no other.
  `merges` is the merged steps in the order they merged, each `{:step
  :merge-commit}`."
  [derivation merges repository dir]
  (let [changing (set (keep #(when (and (same-repository? (:repository %) repository)
                                        (some #{dir} (:dirs %)))
                               (:id %))
                            (:steps derivation)))]
    (or (:merge-commit (last (filter #(changing (:step %)) merges)))
        (some (fn [[k tip]] (when (same-repository? k repository) tip)) (:tips derivation)))))

(defn input-target
  "The revision a step's input is bumped to, the one its step's `:targets`
  names: for an input waiting on steps, `:after-all` or `:after`, the
  merge commit of the last of them merged, else its `:tip`. An input that
  waits on no step, as a cut edge's, one naming another ref, a pinned one
  and one that is no edge, stays at its `:tip`. `merges` is the merged
  steps in the order they merged, each `{:step :merge-commit}`."
  [merges {:keys [after after-all tip]}]
  (let [waits (set (or after-all (when after [after])))]
    (or (:merge-commit (last (filter #(waits (:step %)) merges))) tip)))

;; Showing the derivation.

(defn- short-rev [rev] (if (and (string? rev) (< 12 (count rev))) (subs rev 0 12) (str rev)))

(defn- show-input [{:keys [name old-name repository renamed-from dir ref pinned non-flake locked tip after after-all reasons]}]
  (str name (when old-name (str " (was " old-name ")"))
       " from " repository (when (not= "." dir) (str " " dir)) (when ref (str " at ref " ref))
       (when non-flake " (flake = false)")
       (when pinned (str " pinned to " (short-rev tip)))
       (when renamed-from (str ", renamed from " renamed-from))
       ": " (short-rev locked)
       (cond
         after-all (str " → the last merge of " (str/join ", " after-all))
         after (str " → the merge of " after)
         :else (str " → " (short-rev tip)))
       " (" (str/join ", " reasons) ")"))

(defn show-cycles
  "A cycle's message: its edges, and how `cut` names one."
  [cycles]
  (str (str/join
        (for [edges cycles]
          (str "A cycle that ignore-paths leaves, with no edge cut:\n"
               (str/join (for [{:keys [flake dir name input input-dir]} edges]
                           (str "  " flake " " dir " -> " input " " input-dir " (input " name ")\n"))))))
       "Name one edge of each in the plan's cut, such as:\n"
       (let [{:keys [flake dir input]} (first (first cycles))]
         (str "  cut:\n    - flake: " flake "\n      dir: " (plan/render-value dir) "\n      input: " input "\n"))))

(defn show
  "The derivation as text: the rounds, each step's branch, flakes, inputs
  and needs, the cut edges and the unreachable nodes."
  [{:keys [rounds steps cut unreachable]}]
  (let [by-id (into {} (map (juxt :id identity)) steps)]
    (str
     (if (empty? steps)
       "No step: no input is behind.\n"
       (str/join
        (for [{:keys [round] ids :steps} rounds]
          (str "Round " round "\n"
               (str/join
                (for [{:keys [id branch flakes needs]} (map by-id ids)]
                  (str "  " id " on " branch "\n"
                       (str/join (for [{:keys [dir inputs]} flakes
                                       input inputs]
                                   (str "    " dir ": " (show-input input) "\n")))
                       "    needs: " (if (seq needs) (str/join ", " needs) "none") "\n")))))))
     (when (seq cut)
       (str "Cut edges\n"
            (str/join (for [{:keys [flake dir input name]} cut]
                        (str "  " flake " " dir " -> " input " (input " name ")\n")))))
     (when (seq unreachable)
       (str "Unreachable nodes\n"
            (str/join (for [{:keys [flake dir path repository locked]} unreachable]
                        (str "  " flake " " dir ": " (str/join " -> " path) " names " repository
                             " at " (short-rev locked) "\n"))))))))

(defn as-data
  "The derivation as `plan --json` prints it."
  [derivation]
  (select-keys derivation [:rounds :steps :cut :unreachable]))
