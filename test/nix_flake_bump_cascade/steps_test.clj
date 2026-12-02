(ns nix-flake-bump-cascade.steps-test
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.journal :as journal]
            [nix-flake-bump-cascade.lock :as lock]
            [nix-flake-bump-cascade.main :as main]
            [nix-flake-bump-cascade.plan :as plan]
            [nix-flake-bump-cascade.plan-files :as plan-files]
            [nix-flake-bump-cascade.step-states :as step-states]
            [nix-flake-bump-cascade.steps :as steps]))

;; The plan.

(defn- manifest-of [repos]
  (into {} (map (fn [r] [r {"checkout" (str "/src/" r) "default-branch" "main"}])) repos))

(defn- config-of
  "The effective plan of the plan file `data`, over the shipped defaults,
  with the manifest `repos`."
  [repos & {:as data}]
  (let [{:keys [config errors]}
        (plan/effective-plan {:defaults (plan-files/defaults-layer)
                              :plan {:source "plan: /p/plan.yaml"
                                     :data (merge {"name" "spring" "repositories" (manifest-of repos)} data)}
                              :plan-path "/p/plan.yaml"
                              :home "/h"})]
    (assert (empty? errors) (pr-str errors))
    config))

;; Locks, as Nix writes them.

(defn- github
  "A `github` node locked at `rev`, its `original` naming `repo` and `dir`."
  [repo rev & {:keys [dir inputs]}]
  (let [[owner name] (str/split repo #"/")
        ref (cond-> {"owner" owner "repo" name "type" "github"} dir (assoc "dir" dir))]
    (cond-> {"locked" (assoc ref "lastModified" 1700000000 "narHash" "sha256-AAAA" "rev" rev)
             "original" ref}
      inputs (assoc "inputs" inputs))))

(defn- git-ssh
  "A `git` node over SSH locked at `rev`, as Nix writes one: a URL with no
  `?ref=` leaves `original` without a ref, and `locked` holds the branch
  it resolved to; a `ref` given is written to both as given."
  [repo rev & {:keys [dir ref]}]
  (let [url (str "ssh://git@github.com/" repo)]
    {"locked" (cond-> {"lastModified" 1700000000 "narHash" "sha256-AAAA" "ref" (or ref "refs/heads/main")
                       "rev" rev "revCount" 10 "type" "git" "url" url}
                dir (assoc "dir" dir))
     "original" (cond-> {"type" "git" "url" url}
                  ref (assoc "ref" ref)
                  dir (assoc "dir" dir))}))

(defn- lock-of
  "A lock whose root maps each input to the node of its own name, with
  `more` nodes beside them."
  ([inputs] (lock-of inputs {}))
  ([inputs more]
   {"nodes" (merge (into {"root" {"inputs" (into {} (map (fn [k] [k k])) (keys inputs))}} inputs) more)
    "root" "root"
    "version" 7}))

(def nixpkgs (github "NixOS/nixpkgs" "ffff"))

;; Snapshots.

(defn- locked-nodes
  "Every node of `lock-data` with a revision, as `[repository rev]`."
  [lock-data]
  (for [[_ n] (get lock-data "nodes")
        :let [ref (lock/reference n)]
        :when (and ref (lock/locked-rev n))]
    [(:repository ref) (lock/locked-rev n)]))

(defn- snapshot-of
  "A snapshot of `repos`, each `owner/name` to `[tip {dir lock}]`, with a
  compare from each locked revision to its repository's tip, changing
  `files` or, by default, `src/default.nix`."
  ([repos] (snapshot-of repos {}))
  ([repos files]
   (let [tips (into {} (map (fn [[r [tip]]] [(str/lower-case r) tip])) repos)]
     {"repositories" (into {} (map (fn [[r [tip flakes]]] [r {"tip" tip "flakes" flakes}])) repos)
      "compares" (vec (distinct
                       (for [[_ [_ flakes]] repos
                             [_ lock-data] flakes
                             [repo rev] (locked-nodes lock-data)
                             :let [tip (tips (str/lower-case repo))]
                             :when (and tip (not= rev tip))]
                         {"repository" repo "base" rev "head" tip
                          "files" (get files [repo rev] ["src/default.nix"])})))})))

(defn- summary
  "Each step as `[id round dirs needs]`."
  [derivation]
  (map (juxt :id :round :dirs :needs) (:steps derivation)))

(defn- inputs-of [derivation id]
  (mapcat :inputs (:flakes (some #(when (= id (:id %)) %) (:steps derivation)))))

;; A run, modelled apart from `steps`: `nix flake update` locks an input at
;; its branch's tip as it is when the step runs, whatever target the
;; derivation names.

(defn- lock-file [dir] (if (= "." dir) "flake.lock" (str dir "/flake.lock")))

(defn- entry-of
  "The snapshot's entry for `repo`, compared without case."
  [snapshot repo]
  (some (fn [[k v]] (when (= (str/lower-case k) (str/lower-case repo)) v)) (get snapshot "repositories")))

(defn- root-input-key [lock-data input-name] (get-in lock-data ["nodes" "root" "inputs" input-name]))

(defn- run-in-rounds
  "Runs the derivation's steps round by round as `nix flake update` locks
  them: each input of a step at the newest merge of its repository in an
  earlier round, else at what the snapshot gives it, the revision its
  lock's `original` pins, the tip of the ref it names other than `main`,
  or its repository's tip. Each step merges as `m-<id>`, changing the lock
  of each of its directories. Returns `{:locked {[step dir input] rev}
  :history {repository [{:rev :files}]}}`, `input` the lock's input name
  and each repository, in lower case, its merges in order."
  [snapshot derivation]
  (reduce
   (fn [{:keys [history] :as acc} [_ round-steps]]
     (let [locks (for [{:keys [id repository flakes]} round-steps
                       {:keys [dir inputs]} flakes
                       {:keys [name old-name] input-repo :repository} inputs
                       :let [lock-data (get-in (entry-of snapshot repository) ["flakes" dir])
                             lock-name (or old-name name)
                             original (get-in lock-data ["nodes" (root-input-key lock-data lock-name) "original"])
                             ref (get original "ref")]]
                   [[id dir lock-name]
                    (or (get original "rev")
                        (when (and ref (not= "main" ref)) (get-in (entry-of snapshot input-repo) ["refs" ref]))
                        (:rev (last (history (str/lower-case input-repo))))
                        (get (entry-of snapshot input-repo) "tip"))])]
       (-> acc
           (update :locked into locks)
           (update :history #(reduce (fn [h {:keys [id repository dirs]}]
                                       (update h (str/lower-case repository) (fnil conj [])
                                               {:rev (str "m-" id) :files (mapv lock-file dirs)}))
                                     %
                                     round-steps)))))
   {:locked {} :history {}}
   (sort-by key (group-by :round (:steps derivation)))))

(defn- post-run-snapshot
  "The snapshot after `run-in-rounds`: each repository's tip its last
  merge, each stepped flake's inputs locked where the run locked them, and
  a compare from each revision a lock holds of a manifest repository to
  its new tip, over the modelled history. A revision outside that history,
  neither a merge of the run, the snapshot's tip, nor the base of one of
  the snapshot's compares to that tip, throws."
  [snapshot derivation]
  (let [{:keys [locked history]} (run-in-rounds snapshot derivation)
        repository-of (into {} (map (juxt :id :repository)) (:steps derivation))
        repos (get snapshot "repositories")
        merges-of #(history (str/lower-case %))
        old-tip #(get-in repos [% "tip"])
        tip-of #(or (:rev (last (merges-of %))) (old-tip %))
        old-files (into {} (for [c (get snapshot "compares")]
                             [[(str/lower-case (get c "repository")) (get c "base") (get c "head")] (get c "files")]))
        files-since (fn [repo rev]
                      (let [ms (merges-of repo)
                            i (first (keep-indexed (fn [i m] (when (= rev (:rev m)) i)) ms))
                            k [(str/lower-case repo) rev (old-tip repo)]]
                        (cond
                          i (mapcat :files (drop (inc i) ms))
                          (= rev (old-tip repo)) (mapcat :files ms)
                          (contains? old-files k) (concat (old-files k) (mapcat :files ms))
                          :else (throw (ex-info (str "the modelled history of " repo " lacks " rev) {:repository repo :rev rev})))))
        relock (fn [repo dir lock-data]
                 (reduce (fn [l [[id step-dir input-name] rev]]
                           (if (and (= repo (repository-of id)) (= dir step-dir))
                             (assoc-in l ["nodes" (root-input-key l input-name) "locked" "rev"] rev)
                             l))
                         lock-data
                         locked))
        new-repos (into {}
                        (for [[repo entry] repos]
                          [repo (-> entry
                                    (assoc "tip" (tip-of repo))
                                    (update "flakes" #(into {} (for [[dir lock-data] %] [dir (relock repo dir lock-data)]))))]))]
    {"repositories" new-repos
     "compares" (vec (distinct
                      (for [[_ entry] new-repos
                            [_ lock-data] (get entry "flakes")
                            [repo rev] (locked-nodes lock-data)
                            :when (and (contains? repos repo) (not= rev (tip-of repo)))]
                        {"repository" repo "base" rev "head" (tip-of repo) "files" (vec (files-since repo rev))})))}))

(defn- settles?
  "Whether deriving again after the modelled run gives no step and no
  error."
  [config snapshot]
  (let [after (steps/derive-steps config (post-run-snapshot snapshot (steps/derive-steps config snapshot)))]
    (and (empty? (:errors after)) (empty? (:steps after)))))

;; Cases.

(deftest nothing-behind-makes-no-step
  (let [config (config-of ["octo/widgets" "octo/gears"])
        snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (github "octo/gears" "g1") "nixpkgs" nixpkgs})}]
                               "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
        derivation (steps/derive-steps config snapshot)]
    (is (empty? (:steps derivation)))
    (is (= [] (:rounds derivation)))
    (is (= "No step: no input is behind.\n" (steps/show derivation)))))

(deftest one-leaf-behind-makes-one-step
  (let [config (config-of ["octo/widgets" "octo/gears"])
        snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (github "octo/gears" "g0") "nixpkgs" nixpkgs})}]
                               "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
        derivation (steps/derive-steps config snapshot)]
    (is (= [["octo/widgets~1" 1 ["."] []]] (summary derivation)))
    (is (= [{:name "gears" :repository "octo/gears" :dir "." :locked "g0" :tip "g1" :behind true :reasons ["behind"]}]
           (inputs-of derivation "octo/widgets~1")))
    (is (= {:id "octo/widgets~1" :repository "octo/widgets" :number 1 :inputs ["gears"]
            :branch "bump-flake-inputs-spring-root" :targets [{:dir "." :input "gears" :target "g1"}]}
           (select-keys (first (:steps derivation)) [:id :repository :number :inputs :branch :targets])))))

(deftest a-three-level-chain-runs-leaves-first
  (let [config (config-of ["octo/a" "octo/b" "octo/c" "octo/d"])
        snapshot (snapshot-of {"octo/a" ["a1" {"." (lock-of {"b" (github "octo/b" "b1")})}]
                               "octo/b" ["b1" {"." (lock-of {"c" (github "octo/c" "c1")})}]
                               "octo/c" ["c1" {"." (lock-of {"d" (github "octo/d" "d0")})}]
                               "octo/d" ["d1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
        derivation (steps/derive-steps config snapshot)]
    (is (= [["octo/c~1" 1 ["."] []]
            ["octo/b~1" 2 ["."] ["octo/c~1"]]
            ["octo/a~1" 3 ["."] ["octo/b~1"]]]
           (summary derivation)))
    (is (= [{:round 1 :steps ["octo/c~1"]} {:round 2 :steps ["octo/b~1"]} {:round 3 :steps ["octo/a~1"]}]
           (:rounds derivation)))
    (is (= [{:name "c" :repository "octo/c" :dir "." :locked "c1" :tip "c1" :behind false
             :after "octo/c~1" :reasons ["step"]}]
           (inputs-of derivation "octo/b~1"))
        "an input current at the snapshot is bumped to its step's merge")))

(deftest a-commit-touching-only-an-ignored-path-moves-no-target
  (let [snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (github "octo/gears" "g0")})}]
                               "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]}
                              {["octo/gears" "g0"] ["skills-devshell/flake.lock" "README.md"]})]
    (is (empty? (:steps (steps/derive-steps (config-of ["octo/widgets" "octo/gears"]
                                                       "ignore-paths" ["skills-devshell" "README.md"])
                                            snapshot))))
    (is (= [["octo/widgets~1" 1 ["."] []]]
           (summary (steps/derive-steps (config-of ["octo/widgets" "octo/gears"] "ignore-paths" ["skills-devshell"])
                                        snapshot)))
        "a path outside ignore-paths makes the input behind")))

;; The dev-shell cycle through an aggregator: each collection's root lock
;; comes before the aggregator's sources/combinations, which its dev shell
;; pins, and the aggregator's root, which pins a consumer of its
;; combinations, after them; its dev shell, pinning its own repository's
;; combinations and root, comes last.
(def collections-repos
  ["octo/aggregator" "octo/coll-a" "octo/coll-b" "octo/lib" "octo/consumer"])

(def collections-snapshot
  (snapshot-of
   {"octo/lib" ["l1" {"." (lock-of {"nixpkgs" nixpkgs})}]
    "octo/coll-a" ["ca1" {"." (lock-of {"lib" (github "octo/lib" "l0") "nixpkgs" nixpkgs})
                          "skills-devshell" (lock-of {"combinations" (github "octo/aggregator" "ag1" :dir "sources/combinations")})}]
    "octo/coll-b" ["cb1" {"." (lock-of {"lib" (github "octo/lib" "l0")})
                          "skills-devshell" (lock-of {"combinations" (github "octo/aggregator" "ag1" :dir "sources/combinations")})}]
    "octo/aggregator" ["ag1" {"sources/combinations" (lock-of {"coll-a" (github "octo/coll-a" "ca1")
                                                               "coll-b" (git-ssh "octo/coll-b" "cb1")})
                              "." (lock-of {"consumer" (github "octo/consumer" "co1")})
                              "skills-devshell" (lock-of {"combinations" (github "octo/aggregator" "ag0" :dir "sources/combinations")
                                                          "aggregator" (github "octo/aggregator" "ag1")})}]
    "octo/consumer" ["co1" {"." (lock-of {"aggregator" (git-ssh "octo/aggregator" "ag1" :dir "sources/combinations")})}]}
   {["octo/aggregator" "ag0"] ["skills-devshell/flake.lock"]}))

(deftest the-dev-shell-cycle-falls-apart-into-steps-a-repository-apiece
  (let [derivation (steps/derive-steps (config-of collections-repos "ignore-paths" ["skills-devshell"])
                                       collections-snapshot)]
    (is (= [["octo/coll-a~1" 1 ["."] []]
            ["octo/coll-b~1" 1 ["."] []]
            ["octo/aggregator~1" 2 ["sources/combinations"] ["octo/coll-a~1" "octo/coll-b~1"]]
            ["octo/coll-a~2" 3 ["skills-devshell"] ["octo/aggregator~1" "octo/coll-a~1"]]
            ["octo/coll-b~2" 3 ["skills-devshell"] ["octo/aggregator~1" "octo/coll-b~1"]]
            ["octo/consumer~1" 3 ["."] ["octo/aggregator~1"]]
            ["octo/aggregator~2" 4 ["."] ["octo/aggregator~1" "octo/consumer~1"]]
            ["octo/aggregator~3" 5 ["skills-devshell"] ["octo/aggregator~1" "octo/aggregator~2"]]]
           (summary derivation)))
    (testing "the aggregator has three steps: its combinations, its root, then its dev shell"
      (is (= [["sources/combinations"] ["."] ["skills-devshell"]]
             (map :dirs (filter #(= "octo/aggregator" (:repository %)) (:steps derivation))))))
    (testing "no flake is in two steps"
      (let [flakes (for [{:keys [repository dirs]} (:steps derivation) dir dirs] [repository dir])]
        (is (= (count flakes) (count (distinct flakes))))))
    (testing "a git+ssh input is an edge"
      (is (= ["octo/aggregator~1"] (map :after (inputs-of derivation "octo/consumer~1"))))
      (is (some #(= "coll-b" (:name %)) (inputs-of derivation "octo/aggregator~1"))))
    (testing "the aggregator's dev shell pinning its own repository's flakes is bumped to their merges"
      (is (= [["aggregator" "octo/aggregator~2"] ["combinations" "octo/aggregator~1"]]
             (map (juxt :name :after) (inputs-of derivation "octo/aggregator~3")))))
    (testing "a target waiting on a step names its repository and branch"
      (is (= [{:dir "." :input "aggregator" :target {:repository "octo/aggregator"
                                                     :branch "bump-flake-inputs-spring-sources-combinations"}}]
             (:targets (some #(when (= "octo/consumer~1" (:id %)) %) (:steps derivation))))))))

(deftest a-self-input-names-its-own-flake-and-makes-no-step
  (let [config (config-of ["octo/widgets"])
        snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"me" (github "octo/widgets" "w0")})
                                                     "sub" (lock-of {"sub" (github "octo/widgets" "w0" :dir "sub")})}]})]
    (is (empty? (:steps (steps/derive-steps config snapshot))))))

(deftest another-flake-of-its-own-repository-is-an-edge
  (let [config (config-of ["octo/widgets" "octo/gears"])
        snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"sub" (github "octo/widgets" "w1" :dir "sub")})
                                                     "sub" (lock-of {"gears" (github "octo/gears" "g0")})}]
                               "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
        derivation (steps/derive-steps config snapshot)]
    (is (= [["octo/widgets~1" 1 ["sub"] []] ["octo/widgets~2" 2 ["."] ["octo/widgets~1"]]] (summary derivation)))
    (is (= "m1" (steps/input-target [{:step "octo/widgets~1" :merge-commit "m1"}]
                                    (first (inputs-of derivation "octo/widgets~2")))))
    (is (empty? (:steps (steps/derive-steps config (post-run-snapshot snapshot derivation))))
        "the run leaves nothing behind")))

(def cycle-snapshot
  (snapshot-of {"octo/a" ["a1" {"." (lock-of {"b" (github "octo/b" "b1") "c" (github "octo/c" "c0")})}]
                "octo/b" ["b1" {"." (lock-of {"a" (github "octo/a" "a1")})}]
                "octo/c" ["c1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))

(deftest a-cycle-stops-the-derivation-until-cut-names-an-edge
  (let [derivation (steps/derive-steps (config-of ["octo/a" "octo/b" "octo/c"]) cycle-snapshot)]
    (is (nil? (:steps derivation)))
    (is (= [[{:flake "octo/a" :dir "." :name "b" :input "octo/b" :input-dir "."}
             {:flake "octo/b" :dir "." :name "a" :input "octo/a" :input-dir "."}]]
           (:cycles derivation)))
    (is (str/includes? (steps/show-cycles (:cycles derivation)) "  octo/a . -> octo/b . (input b)\n")))
  (let [cut [{"flake" "octo/a" "dir" "." "input" "octo/b"}]
        derivation (steps/derive-steps (config-of ["octo/a" "octo/b" "octo/c"] "cut" cut) cycle-snapshot)]
    (is (= [["octo/a~1" 1 ["."] []] ["octo/b~1" 2 ["."] ["octo/a~1"]]] (summary derivation)))
    (is (= [{:flake "octo/a" :dir "." :input "octo/b" :name "b"}] (:cut derivation)))
    (is (= ["c"] (map :name (inputs-of derivation "octo/a~1")))
        "a cut edge's input, current at the snapshot, isn't bumped")
    (is (str/includes? (steps/show derivation) "Cut edges\n  octo/a . -> octo/b (input b)\n"))))

(deftest a-cut-edge-s-input-is-bumped-to-the-snapshot-tip
  (let [derivation (steps/derive-steps (config-of ["octo/a" "octo/b"] "cut" [{"flake" "octo/a" "dir" "." "input" "octo/b"}])
                                       (snapshot-of {"octo/a" ["a1" {"." (lock-of {"b" (github "octo/b" "b0")})}]
                                                     "octo/b" ["b1" {"." (lock-of {"a" (github "octo/a" "a0")})}]}))]
    (is (= [["octo/a~1" 1 ["."] []] ["octo/b~1" 2 ["."] ["octo/a~1"]]] (summary derivation)))
    (let [[input] (inputs-of derivation "octo/a~1")]
      (is (= {:cut true :reasons ["behind"]} (select-keys input [:cut :reasons :after])))
      (is (= "b1" (steps/input-target [{:step "octo/b~1" :merge-commit "m-b"}] input))
          "a cut edge's target stays the snapshot tip"))))

(deftest a-transitive-node-with-an-out-of-scope-parent-is-unreachable
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/cogs"])
        snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"thing" (github "elsewhere/thing" "t1" :inputs {"cogs" "cogs"})
                                                                   "gears" (github "octo/gears" "g1" :inputs {"cogs" "cogs_2"})}
                                                                  {"cogs" (github "octo/cogs" "k0" :inputs {"gears" "gears_2"})
                                                                   "gears_2" (github "octo/gears" "g0")
                                                                   "cogs_2" (github "octo/cogs" "k0")})}]
                               "octo/gears" ["g1" {"." (lock-of {"cogs" (github "octo/cogs" "k1")})}]
                               "octo/cogs" ["k1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
        derivation (steps/derive-steps config snapshot)]
    (is (= [{:flake "octo/widgets" :dir "." :path ["thing" "cogs"] :repository "octo/cogs" :locked "k0"}
            {:flake "octo/widgets" :dir "." :path ["thing" "cogs" "gears"] :repository "octo/gears" :locked "g0"}]
           (:unreachable derivation))
        "thing's cogs and its gears, under an out-of-scope parent; the cogs under gears, in scope, is brought by gears' step")
    (is (str/includes? (steps/show derivation) "Unreachable nodes\n  octo/widgets .: thing -> cogs names octo/cogs at k0\n"))))

(deftest the-root-s-own-input-is-read-through-its-inputs
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/axle"])
        ;; Nix names nodes depth first in sorted input order: `axle` sorts
        ;; before `gears`, so its own `gears` takes the bare key.
        widgets-lock (fn [root-rev transitive-rev]
                       {"nodes" {"root" {"inputs" {"axle" "axle" "gears" "gears_2"}}
                                 "axle" (github "octo/axle" "k1" :inputs {"gears" "gears"})
                                 "gears" (github "octo/gears" transitive-rev)
                                 "gears_2" (github "octo/gears" root-rev)}
                        "root" "root"
                        "version" 7})
        derive (fn [root-rev transitive-rev]
                 (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." (widgets-lock root-rev transitive-rev)}]
                                                          "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]
                                                          "octo/axle" ["k1" {"." (lock-of {"nixpkgs" nixpkgs})}]})))]
    (is (= [{:name "gears" :repository "octo/gears" :dir "." :locked "g0" :tip "g1" :behind true :reasons ["behind"]}]
           (inputs-of (derive "g0" "g1") "octo/widgets~1"))
        "the root's gears is gears_2, behind, while the bare gears is current")
    (is (empty? (:steps (derive "g1" "g0")))
        "the bare gears, behind, is axle's, and the root's gears_2 is current")))

(deftest a-follows-input-is-the-followed-input-s-to-update
  (let [config (config-of ["octo/widgets" "octo/gears"])
        lock-data {"nodes" {"root" {"inputs" {"gears" ["thing" "gears"] "thing" "thing"}}
                            "thing" (github "elsewhere/thing" "t1" :inputs {"gears" "gears"})
                            "gears" (github "octo/gears" "g0")}
                   "root" "root"
                   "version" 7}
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." lock-data}]
                                                            "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))]
    (is (empty? (:steps derivation)) "a follows makes no step of its own")
    (is (= [["thing" "gears"]] (map :path (:unreachable derivation)))
        "the node it follows, under an out-of-scope parent, is unreachable")))

(deftest a-renamed-repository-gets-a-step-even-when-current
  (let [config (config-of ["octo/widgets" "octo/gears"]
                          "rewrite-inputs" {"octo/old-gears" {"repository" "octo/gears" "input-names" {"old-gears" "gears"}}})
        snapshot (fn [rev]
                   (-> (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"old-gears" (github "octo/old-gears" rev)})}]
                                     "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
                       (update "compares" conj {"repository" "octo/old-gears" "base" "g0" "head" "g1" "files" ["flake.nix"]})))]
    (is (= [{:name "gears" :old-name "old-gears" :renamed-from "octo/old-gears" :repository "octo/gears" :dir "."
             :locked "g1" :tip "g1" :behind false :reasons ["rename"]}]
           (inputs-of (steps/derive-steps config (snapshot "g1")) "octo/widgets~1")))
    (is (= ["behind" "rename"] (:reasons (first (inputs-of (steps/derive-steps config (snapshot "g0")) "octo/widgets~1")))))
    (is (= ["gears"] (:inputs (first (:steps (steps/derive-steps config (snapshot "g1"))))))
        "the step updates the input by its new name")))

(deftest flakes-and-skip-flakes-choose-the-flake-directories
  (let [snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (github "octo/gears" "g0")})
                                                     "nix/dev" (lock-of {"gears" (github "octo/gears" "g0")})}]
                               "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
        dirs (fn [& data] (map :dirs (:steps (steps/derive-steps (apply config-of ["octo/widgets" "octo/gears"] data) snapshot))))]
    (is (= [["." "nix/dev"]] (dirs)) "discover takes every lock, and one repository's flakes of a round are one step")
    (is (= [["."]] (dirs "skip-flakes" {"repositories" {"octo/widgets" ["nix/dev"]}})))
    (is (= [["nix/dev"]] (dirs "flakes" {"repositories" {"octo/widgets" ["nix/dev"]}})))
    (is (= ["flakes names octo/widgets's directory sub, which has no flake.lock at the snapshot's tip w1"]
           (:errors (steps/derive-steps (config-of ["octo/widgets" "octo/gears"] "flakes" {"repositories" {"octo/widgets" ["sub"]}})
                                        snapshot))))))

(deftest what-the-snapshot-lacks-stops-the-derivation
  (let [config (config-of ["octo/widgets" "octo/gears"])
        lock-data (lock-of {"gears" (github "octo/gears" "g0")})]
    (is (= ["the snapshot lacks octo/gears, which the manifest lists"]
           (:errors (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." lock-data}]})))))
    (is (= ["the snapshot has no compare of octo/gears from g0 to g1, which the input gears of octo/widgets . needs"]
           (:errors (steps/derive-steps config (assoc (snapshot-of {"octo/widgets" ["w1" {"." lock-data}]
                                                                    "octo/gears" ["g1" {"." (lock-of {})}]})
                                                      "compares" [])))))
    (is (= ["the snapshot's repository \"octo/gears\" lacks its tip"
            "the snapshot's compare 0 must hold a repository, a base, a head and its files"]
           (steps/snapshot-problems {"repositories" {"octo/gears" {"flakes" {}}} "compares" [{"repository" "octo/gears"}]})))))

(deftest each-flake-s-target-moves-with-the-steps-changing-it
  (let [derivation (steps/derive-steps (config-of collections-repos "ignore-paths" ["skills-devshell"])
                                       collections-snapshot)
        merges [{:step "octo/aggregator~1" :merge-commit "m1"}
                {:step "octo/aggregator~2" :merge-commit "m2"}
                {:step "octo/aggregator~3" :merge-commit "m3"}]]
    (is (= "ag1" (steps/target derivation [] "octo/aggregator" "sources/combinations")))
    (is (= "m1" (steps/target derivation (take 1 merges) "Octo/Aggregator" "sources/combinations")))
    (is (= "ag1" (steps/target derivation (take 1 merges) "octo/aggregator" "."))
        "a step changing a sub-flake leaves the root's target at the tip")
    (is (= "m1" (steps/target derivation merges "octo/aggregator" "sources/combinations"))
        "the root's and the dev shell's steps leave the combinations' target at its own merge")
    (is (= "m2" (steps/target derivation merges "octo/aggregator" ".")))
    (is (= "ca1" (steps/target derivation (take 1 merges) "octo/coll-a" ".")))))

(deftest a-consumer-between-a-sub-flake-and-the-root-is-bumped-once-and-ends-current
  (let [derivation (steps/derive-steps (config-of collections-repos "ignore-paths" ["skills-devshell"])
                                       collections-snapshot)
        {:keys [locked]} (run-in-rounds collections-snapshot derivation)]
    (is (= ["octo/aggregator~1"] (:needs (some #(when (= "octo/consumer~1" (:id %)) %) (:steps derivation))))
        "the consumer needs the last step changing the flake it pins")
    (is (= "m-octo/aggregator~1" (locked ["octo/consumer~1" "." "aggregator"])))
    (is (= 1 (count (filter #(= "octo/consumer" (:repository %)) (:steps derivation))))
        "the consumer is bumped once")))

(deftest a-consumer-of-a-flake-no-step-changes-stays-current
  (let [config (config-of ["octo/x" "octo/r" "octo/c"])
        derivation (steps/derive-steps config
                                       (snapshot-of {"octo/x" ["x1" {"." (lock-of {"nixpkgs" nixpkgs})}]
                                                     "octo/r" ["r1" {"." (lock-of {"nixpkgs" nixpkgs})
                                                                     "sub" (lock-of {"x" (github "octo/x" "x0")})}]
                                                     "octo/c" ["c1" {"." (lock-of {"r" (github "octo/r" "r1")})}]}))
        merges [{:step "octo/r~1" :merge-commit "m-r"}]]
    (is (= [["octo/r~1" 1 ["sub"] []]] (summary derivation)) "only r's sub-flake gets a step")
    (is (= "r1" (steps/target derivation merges "octo/r" "."))
        "r's root keeps the snapshot tip as its target, so c, locked there, is current")
    (is (= "m-r" (steps/target derivation merges "octo/r" "sub"))
        "r's sub-flake moves to its step's merge")))

(defn- with-ref [node ref] (assoc-in node ["original" "ref"] ref))

(deftest an-input-on-another-ref-is-measured-against-that-ref-s-tip
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/cogs"])
        snapshot (fn [widgets-lock]
                   (-> (snapshot-of {"octo/widgets" ["w1" {"." widgets-lock}]
                                     "octo/gears" ["g1" {"." (lock-of {"cogs" (github "octo/cogs" "k0")})}]
                                     "octo/cogs" ["k1" {"." (lock-of {"nixpkgs" nixpkgs})}]})
                       (assoc-in ["repositories" "octo/gears" "refs"] {"release-1" "r1"})
                       (update "compares" conj {"repository" "octo/gears" "base" "r0" "head" "r1" "files" ["src/a.nix"]})))
        derivation (steps/derive-steps config (snapshot (lock-of {"gears" (with-ref (github "octo/gears" "r0") "release-1")})))
        [input] (inputs-of derivation "octo/widgets~1")]
    (is (= [["octo/gears~1" 1 ["."] []] ["octo/widgets~1" 1 ["."] []]] (summary derivation))
        "behind its ref's tip, it waits for no step of the default branch")
    (is (= {:ref "release-1" :tip "r1" :behind true :reasons ["behind"]} (select-keys input [:ref :tip :behind :reasons :after])))
    (is (= "r1" (steps/input-target [{:step "octo/gears~1" :merge-commit "m-g"}] input))
        "its target stays its ref's tip")
    (is (= [{:dir "." :input "gears" :target "r1"}] (:targets (last (:steps derivation)))))
    (testing "a node under it is unreachable, at every depth"
      (let [locked (lock-of {"gears" (with-ref (github "octo/gears" "r0" :inputs {"cogs" "cogs"}) "release-1")}
                            {"cogs" (github "octo/cogs" "k0" :inputs {"axle" "axle"})
                             "axle" (github "octo/axle" "x0")})]
        (is (= [["gears" "cogs"] ["gears" "cogs" "axle"]]
               (map :path (:unreachable (steps/derive-steps (config-of ["octo/widgets" "octo/gears" "octo/cogs" "octo/axle"])
                                                            (-> (snapshot locked)
                                                                (assoc-in ["repositories" "octo/axle"] {"tip" "x0" "flakes" {"." (lock-of {})}})))))))))
    (testing "a ref that is the default branch is the tip"
      (is (= [["octo/gears~1" 1 ["."] []] ["octo/widgets~1" 2 ["."] ["octo/gears~1"]]]
             (summary (steps/derive-steps config (snapshot (lock-of {"gears" (with-ref (github "octo/gears" "g1") "main")})))))))
    (testing "a ref the snapshot holds no tip of stops the derivation"
      (is (= ["the snapshot has no tip of octo/gears's ref other, which the input gears of octo/widgets . names"]
             (:errors (steps/derive-steps config (snapshot (lock-of {"gears" (with-ref (github "octo/gears" "r0") "other")})))))))))

(deftest an-input-pinned-to-a-revision-is-never-behind
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/cogs"])
        pinned (assoc-in (github "octo/gears" "g0") ["original" "rev"] "g0")
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" pinned})}]
                                                            "octo/gears" ["g1" {"." (lock-of {"cogs" (github "octo/cogs" "k0")})}]
                                                            "octo/cogs" ["k1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))]
    (is (= [["octo/gears~1" 1 ["."] []]] (summary derivation))
        "neither behind nor bumped after the step of the flake it pins")))

(deftest an-input-naming-an-ignored-directory-is-no-edge
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/cogs"] "ignore-paths" ["skills-devshell"])
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"dev" (github "octo/gears" "g0" :dir "skills-devshell")})}]
                                                            "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})
                                                                                "skills-devshell" (lock-of {"cogs" (github "octo/cogs" "k0")})}]
                                                            "octo/cogs" ["k1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))]
    (is (= [["octo/gears~1" 1 ["skills-devshell"] []]] (summary derivation))
        "widgets, pinning gears' dev shell, behind and with a step, gets no step")))

(deftest a-transitive-node-under-a-parent-no-step-updates-is-unreachable
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/cogs"] "ignore-paths" ["skills-devshell"])
        widgets-lock (lock-of {"me" (github "octo/widgets" "w1" :inputs {"cogs" "cogs"})
                               "dev" (github "octo/gears" "g1" :dir "skills-devshell" :inputs {"cogs" "cogs_2"})
                               "pinned" (-> (github "octo/gears" "g1" :inputs {"cogs" "cogs_3"})
                                            (assoc-in ["original" "rev"] "g1"))
                               "gears" (github "octo/gears" "g1" :inputs {"cogs" "cogs_4"})}
                              {"cogs" (github "octo/cogs" "k1")
                               "cogs_2" (github "octo/cogs" "k1")
                               "cogs_3" (github "octo/cogs" "k1")
                               "cogs_4" (github "octo/cogs" "k1")})
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." widgets-lock}]
                                                            "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]
                                                            "octo/cogs" ["k1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))]
    (is (= [["dev" "cogs"] ["me" "cogs"] ["pinned" "cogs"]] (sort (map :path (:unreachable derivation))))
        "under a self-input, an ignored directory and a pinned input; gears, an edge, brings its own")))

(deftest a-lock-of-the-wrong-shape-is-a-snapshot-problem
  (let [bad-root {"nodes" {"root" {"inputs" ["gears"]}} "root" "root" "version" 7}
        snapshot {"repositories" {"octo/widgets" {"tip" "w1" "flakes" {"." bad-root "sub" {"nodes" "x"}}}}}]
    (is (= ["the snapshot's repository \"octo/widgets\" has a lock in . that node root isn't an object whose inputs map each name to a node key or a follows path"
            "the snapshot's repository \"octo/widgets\" has a lock in sub that has no nodes object"]
           (steps/snapshot-problems snapshot)))
    (is (empty? (lock/problems (lock-of {"gears" (github "octo/gears" "g1" :inputs {"x" ["gears"]})}))))))

(deftest a-derivation-s-steps-go-through-the-journal-and-its-fold
  (let [derivation (steps/derive-steps (config-of collections-repos "ignore-paths" ["skills-devshell"])
                                       collections-snapshot)
        event {:event "snapshot" :steps (mapv #(select-keys % [:id :repository :branch :targets]) (:steps derivation))}]
    (is (every? (fn [{:keys [id repository branch targets]}]
                  (and (string? id) (string? repository) (string? branch)
                       (sequential? targets) (every? #(and (map? %) (string? (:dir %)) (string? (:input %))) targets)))
                (:steps event))
        "each step holds an id, a repository, a branch and a list of targets, each naming its flake directory")
    (is (empty? (journal/event-problems event)))
    (let [dir (str (fs/create-temp-dir))]
      (try
        (let [path (str (fs/path dir "journal.jsonl"))
              _ (journal/append! path event)
              events (journal/load! path identity)]
          (is (= (map :targets (:steps derivation)) (map :targets (:steps (first events))))
              "the targets read back from the journal as the derivation gave them")
          (let [states (step-states/step-states (:steps derivation) events nil)]
            (is (= #{"octo/coll-a~1" "octo/coll-b~1"} (set (keep (fn [[id s]] (when (:ready s) id)) states)))
                "the fold finds the first round ready")))
        (finally (fs/delete-tree dir))))))

(deftest an-input-is-behind-only-through-changes-to-its-own-flake
  (let [config (config-of ["octo/r"] "ignore-paths" ["skills-devshell"])]
    (is (not (steps/changes-flake? config ["." "sub"] "sub" "flake.lock")) "the root's lock is the root flake's")
    (is (steps/changes-flake? config ["." "sub"] "sub" "sub/flake.lock"))
    (is (steps/changes-flake? config ["." "sub"] "." "src/default.nix"))
    (is (not (steps/changes-flake? config ["." "sub"] "." "sub/default.nix")) "a path belongs to its deepest flake")
    (is (steps/changes-flake? config ["sub" "other"] "sub" "README.md") "a path outside every flake changes them all")
    (is (not (steps/changes-flake? config ["sub"] "sub" "skills-devshell/flake.lock")) "an ignored path changes none"))
  (let [config (config-of ["octo/r" "octo/c"])
        snapshot (snapshot-of {"octo/r" ["r1" {"." (lock-of {"nixpkgs" nixpkgs}) "sub" (lock-of {"nixpkgs" nixpkgs})}]
                               "octo/c" ["c1" {"." (lock-of {"r" (github "octo/r" "r0" :dir "sub")})}]}
                              {["octo/r" "r0"] ["flake.lock"]})]
    (is (empty? (:steps (steps/derive-steps config snapshot)))
        "c, pinning r's sub-flake, isn't behind through r's root lock")))

(deftest the-children-of-an-input-with-a-fixed-target-are-unreachable
  (let [config (config-of ["octo/a" "octo/b" "octo/c" "octo/d"] "cut" [{"flake" "octo/a" "dir" "." "input" "octo/b"}])
        derivation (steps/derive-steps config (snapshot-of {"octo/a" ["a1" {"." (lock-of {"b" (github "octo/b" "b1" :inputs {"c" "c"})}
                                                                                         {"c" (github "octo/c" "c0" :inputs {"d" "d"})
                                                                                          "d" (github "octo/d" "d0")})}]
                                                            "octo/b" ["b1" {"." (lock-of {"c" (github "octo/c" "c0")})}]
                                                            "octo/c" ["c1" {"." (lock-of {"a" (github "octo/a" "a1")
                                                                                          "d" (github "octo/d" "d0")})}]
                                                            "octo/d" ["d1" {"." (lock-of {})}]}))]
    (is (= [["b" "c"] ["b" "c" "d"]] (map :path (:unreachable derivation)))
        "a's b is cut, so no step brings b's c in a's lock, nor c's d, to its target")))

(deftest a-renamed-input-pinned-to-a-revision-keeps-it
  (let [config (config-of ["octo/widgets" "octo/gears"]
                          "rewrite-inputs" {"octo/old-gears" {"repository" "octo/gears" "input-names" {"old-gears" "gears"}}})
        pinned (assoc-in (github "octo/old-gears" "g0") ["original" "rev"] "g0")
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"old-gears" pinned})}]
                                                            "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))
        [input] (inputs-of derivation "octo/widgets~1")]
    (is (= ["rename"] (:reasons input)))
    (is (= [{:dir "." :input "gears" :target "g0"}] (:targets (first (:steps derivation)))))
    (is (= "g0" (steps/input-target [] input)))))

(deftest a-git-input-on-the-default-branch-tracks-the-tip
  (let [config (config-of ["octo/widgets" "octo/gears"])
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (git-ssh "octo/gears" "g0" :ref "main")})}]
                                                            "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})}]}))]
    (is (= [{:name "gears" :repository "octo/gears" :dir "." :locked "g0" :tip "g1" :behind true :reasons ["behind"]}]
           (inputs-of derivation "octo/widgets~1")))))

(deftest a-lock-input-naming-a-missing-node-is-a-snapshot-problem
  (is (= ["the snapshot's repository \"octo/widgets\" has a lock in . that node root's input gears names the node gears_9, which the lock lacks"]
         (steps/snapshot-problems {"repositories" {"octo/widgets" {"tip" "w1"
                                                                    "flakes" {"." {"nodes" {"root" {"inputs" {"gears" "gears_9"}}}
                                                                                   "root" "root"
                                                                                   "version" 7}}}}}))))

;; The command line.

(defn- with-dir [f]
  (let [dir (str (fs/create-temp-dir))]
    (try (f dir) (finally (fs/delete-tree dir)))))

(defn- write-plan [dir data snapshot]
  (spit (str (fs/path dir "plan.yaml")) (json/generate-string data))
  (spit (str (fs/path dir "snapshot.json")) (json/generate-string snapshot)))

(def chain-plan {"name" "spring" "repositories" (manifest-of ["octo/a" "octo/b" "octo/c" "octo/d"])})

(def chain-snapshot
  (snapshot-of {"octo/a" ["a1" {"." (lock-of {"b" (github "octo/b" "b1")})}]
                "octo/b" ["b1" {"." (lock-of {"c" (github "octo/c" "c1")})}]
                "octo/c" ["c1" {"." (lock-of {"d" (github "octo/d" "d0")})}]
                "octo/d" ["d1" {"." (lock-of {})}]}))

(deftest plan-prints-the-rounds-and-their-steps
  (with-dir
    (fn [dir]
      (write-plan dir chain-plan chain-snapshot)
      (let [{:keys [exit out]} (main/run ["plan" "--plan" "plan.yaml" "--snapshot" "snapshot.json"] {:cwd dir :home dir})]
        (is (= 0 exit))
        (is (= (str "Round 1\n"
                    "  octo/c~1 on bump-flake-inputs-spring-root\n"
                    "    .: d from octo/d: d0 → d1 (behind)\n"
                    "    needs: none\n"
                    "Round 2\n"
                    "  octo/b~1 on bump-flake-inputs-spring-root\n"
                    "    .: c from octo/c: c1 → the merge of octo/c~1 (step)\n"
                    "    needs: octo/c~1\n"
                    "Round 3\n"
                    "  octo/a~1 on bump-flake-inputs-spring-root\n"
                    "    .: b from octo/b: b1 → the merge of octo/b~1 (step)\n"
                    "    needs: octo/b~1\n")
               out))))))

(deftest plan-json-prints-the-same-as-data
  (with-dir
    (fn [dir]
      (write-plan dir chain-plan chain-snapshot)
      (let [{:keys [exit out]} (main/run ["plan" "--plan" "plan.yaml" "--snapshot" "snapshot.json" "--json"] {:cwd dir :home dir})
            data (json/parse-string out true)]
        (is (= 0 exit))
        (is (= [{:round 1 :steps ["octo/c~1"]} {:round 2 :steps ["octo/b~1"]} {:round 3 :steps ["octo/a~1"]}] (:rounds data)))
        (is (= ["octo/b~1"] (:needs (last (:steps data)))))
        (is (= [] (:cut data)))
        (is (= [] (:unreachable data)))))))

(deftest plan-exits-1-on-a-cycle-naming-its-edges
  (with-dir
    (fn [dir]
      (write-plan dir {"name" "spring" "repositories" (manifest-of ["octo/a" "octo/b" "octo/c"])} cycle-snapshot)
      (let [{:keys [exit err]} (main/run ["plan" "--plan" "plan.yaml" "--snapshot" "snapshot.json"] {:cwd dir :home dir})]
        (is (= 1 exit))
        (is (str/includes? err "octo/a . -> octo/b . (input b)"))
        (is (str/includes? err "  cut:\n    - flake: octo/a\n      dir: .\n      input: octo/b\n"))))))

(deftest plan-checks-the-step-branches
  (with-dir
    (fn [dir]
      (write-plan dir {"name" "spring"
                       "repositories" (manifest-of collections-repos)
                       "ignore-paths" ["skills-devshell"]
                       "pull-request" {"branch" "bump-{name}"}}
                  collections-snapshot)
      (let [{:keys [exit err]} (main/run ["plan" "--plan" "plan.yaml" "--snapshot" "snapshot.json"] {:cwd dir :home dir})]
        (is (= 2 exit))
        (is (str/includes? err (str "plan: " dir "/plan.yaml: pull-request.branch gives steps octo/aggregator~1 and octo/aggregator~2"
                                    " and octo/aggregator~3 one branch, bump-spring")))))))

(deftest plan-usage-errors-exit-2
  (with-dir
    (fn [dir]
      (write-plan dir chain-plan chain-snapshot)
      (doseq [args [["plan" "--plan" "plan.yaml"]
                    ["plan" "--plan" "plan.yaml" "--show-config" "--json"]
                    ["plan" "--plan" "plan.yaml" "--snapshot" "missing.json"]
                    ["plan" "--plan" "plan.yaml" "--snapshot" (str "snap" (char 0) ".json")]]]
        (testing (pr-str args)
          (is (= 2 (:exit (main/run args {:cwd dir :home dir})))))))))

(deftest plan-exits-1-on-a-lock-of-the-wrong-shape
  (with-dir
    (fn [dir]
      (write-plan dir chain-plan (assoc-in chain-snapshot ["repositories" "octo/a" "flakes" "." "nodes" "root" "inputs"] "b"))
      (let [{:keys [exit err]} (main/run ["plan" "--plan" "plan.yaml" "--snapshot" "snapshot.json"] {:cwd dir :home dir})]
        (is (= 1 exit))
        (is (str/includes? err "has a lock in . that node root isn't an object"))))))

(def snapshot-example "test/resources/snapshot-example.json")

(deftest the-snapshot-example-agents-md-shows-passes-plan
  (is (str/includes? (slurp "AGENTS.md") (str "```json\n" (slurp snapshot-example) "```\n"))
      "AGENTS.md's Steps section shows the fixture as it is")
  (with-dir
    (fn [dir]
      (spit (str (fs/path dir "plan.yaml")) (json/generate-string {"name" "spring" "repositories" (manifest-of ["octo/gears"])}))
      (is (= {:exit 0 :out "No step: no input is behind.\n"}
             (select-keys (main/run ["plan" "--plan" "plan.yaml" "--snapshot" (str (fs/absolutize snapshot-example))]
                                    {:cwd dir :home dir})
                          [:exit :out]))))))

;; Flake = false inputs.

(def skills-repos ["octo/consumer" "octo/skills" "octo/lib"])

(def skills-snapshot
  (snapshot-of {"octo/lib" ["l1" {"." (lock-of {})}]
                "octo/skills" ["s1" {"." (lock-of {"nixpkgs" nixpkgs})
                                     "sources/combinations" (lock-of {"lib" (github "octo/lib" "l0")})
                                     "skills-devshell" (lock-of {"consumer" (github "octo/consumer" "c1")})}]
                "octo/consumer" ["c1" {"." (lock-of {"skills" (assoc (github "octo/skills" "s0") "flake" false)})}]}
               {["octo/skills" "s0"] ["sources/combinations/default.nix"]}))

(deftest a-flake-false-input-takes-its-repository-s-whole-tree
  (let [config (config-of skills-repos "ignore-paths" ["skills-devshell"])
        derivation (steps/derive-steps config skills-snapshot)
        [input] (inputs-of derivation "octo/consumer~1")]
    (is (= [["octo/skills~1" 1 ["sources/combinations"] []]
            ["octo/consumer~1" 2 ["."] ["octo/skills~1"]]
            ["octo/skills~2" 3 ["skills-devshell"] ["octo/consumer~1" "octo/skills~1"]]]
           (summary derivation))
        "a change under sources/combinations makes it behind, and it waits for the steps outside ignore-paths")
    (is (= {:non-flake true :behind true :after "octo/skills~1" :after-all ["octo/skills~1"] :reasons ["behind" "step"]}
           (select-keys input [:non-flake :behind :after :after-all :reasons])))
    (is (= [{:dir "." :input "skills" :target {:repository "octo/skills" :branch "bump-flake-inputs-spring-sources-combinations"}}]
           (:targets (some #(when (= "octo/consumer~1" (:id %)) %) (:steps derivation)))))
    (is (= "m1" (steps/input-target [{:step "octo/skills~1" :merge-commit "m1"} {:step "octo/skills~2" :merge-commit "m2"}] input))
        "its target is the last merge of the steps it waits for")
    (is (str/includes? (steps/show derivation)
                       "    .: skills from octo/skills (flake = false): s0 → the last merge of octo/skills~1 (behind, step)\n"))
    (testing "as a flake, the same input isn't behind through another flake's directory"
      (is (= [["octo/skills~1" 1 ["sources/combinations"] []]]
             (summary (steps/derive-steps config (update-in skills-snapshot ["repositories" "octo/consumer" "flakes" "." "nodes" "skills"]
                                                            dissoc "flake"))))))
    (testing "a change only under ignore-paths leaves it current, bumped only for the step it waits for"
      (is (= [{:behind false :reasons ["step"]}]
             (map #(select-keys % [:behind :reasons])
                  (inputs-of (steps/derive-steps config (update skills-snapshot "compares"
                                                                (fn [cs] (mapv #(if (= "s0" (get % "base")) (assoc % "files" ["skills-devshell/flake.nix"]) %) cs))))
                             "octo/consumer~1")))))))

;; Targets and the journal.

(deftest a-repository-s-steps-merge-in-round-order
  (let [config (config-of ["octo/x" "octo/r" "octo/c" "octo/lib"])
        derivation (steps/derive-steps config (snapshot-of {"octo/lib" ["l1" {"." (lock-of {})}]
                                                            "octo/x" ["x1" {"." (lock-of {"lib" (github "octo/lib" "l0")})}]
                                                            "octo/r" ["r1" {"." (lock-of {"lib" (github "octo/lib" "l0")})
                                                                            "sub" (lock-of {"x" (github "octo/x" "x1")})}]
                                                            "octo/c" ["c1" {"." (lock-of {"r" (assoc (github "octo/r" "r1") "flake" false)})}]}))
        step (fn [id] (some #(when (= id (:id %)) %) (:steps derivation)))
        [input] (inputs-of derivation "octo/c~1")]
    (is (= [["octo/r~1" 1 ["."] []]
            ["octo/x~1" 1 ["."] []]
            ["octo/r~2" 2 ["sub"] ["octo/r~1" "octo/x~1"]]
            ["octo/c~1" 3 ["."] ["octo/r~1" "octo/r~2"]]]
           (summary derivation))
        "r~2 needs r~1, so r's steps merge in round order; the rounds are as before")
    (is (= [{:dir "." :input "r" :target {:repository "octo/r" :branch (:branch (step "octo/r~2"))}}]
           (:targets (step "octo/c~1"))))
    (is (= "m-r2" (steps/input-target [{:step "octo/r~1" :merge-commit "m-r1"}
                                       {:step "octo/x~1" :merge-commit "m-x1"}
                                       {:step "octo/r~2" :merge-commit "m-r2"}]
                                      input))
        "the last of the steps it waits for to merge is the one its journaled target names")))

(deftest a-renamed-input-that-is-no-edge-keeps-its-tip
  (let [config (config-of ["octo/widgets" "octo/gears" "octo/cogs"]
                          "ignore-paths" ["skills-devshell"]
                          "rewrite-inputs" {"octo/old-gears" {"repository" "octo/gears" "input-names" {"old-gears" "gears"}}})
        derivation (steps/derive-steps config (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"old-gears" (github "octo/old-gears" "g0" :dir "skills-devshell")})}]
                                                            "octo/gears" ["g1" {"." (lock-of {"nixpkgs" nixpkgs})
                                                                                "skills-devshell" (lock-of {"cogs" (github "octo/cogs" "k0")})}]
                                                            "octo/cogs" ["k1" {"." (lock-of {})}]}))
        step (some #(when (= "octo/widgets~1" (:id %)) %) (:steps derivation))
        [input] (inputs-of derivation "octo/widgets~1")]
    (is (= ["rename"] (:reasons input)))
    (is (= [{:dir "." :input "gears" :target "g1"}] (:targets step)))
    (is (= "g1" (steps/input-target [{:step "octo/gears~1" :merge-commit "m-g"}] input))
        "the journaled target and input-target agree, though a step changes the flake it names")))

(deftest two-flakes-of-one-step-bumping-one-input-are-told-apart-by-dir
  (let [snapshot (-> (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (github "octo/gears" "g0")})
                                                          "nix/dev" (lock-of {"gears" (with-ref (github "octo/gears" "r0") "release-1")})}]
                                    "octo/gears" ["g1" {"." (lock-of {})}]})
                     (assoc-in ["repositories" "octo/gears" "refs"] {"release-1" "r1"})
                     (update "compares" conj {"repository" "octo/gears" "base" "r0" "head" "r1" "files" ["src/a.nix"]}))
        derivation (steps/derive-steps (config-of ["octo/widgets" "octo/gears"]) snapshot)]
    (is (= [["octo/widgets~1" 1 ["." "nix/dev"] []]] (summary derivation)))
    (is (= [{:dir "." :input "gears" :target "g1"} {:dir "nix/dev" :input "gears" :target "r1"}]
           (:targets (first (:steps derivation)))))))

(deftest a-snapshot-flake-directory-must-be-relative-to-the-top
  (is (= ["the snapshot's repository \"octo/widgets\" names the flake directory \"./sub\", which isn't relative to the repository's top, \".\" for the top"
          "the snapshot's repository \"octo/widgets\" names the flake directory \"/abs\", which isn't relative to the repository's top, \".\" for the top"
          "the snapshot's repository \"octo/widgets\" names the flake directory \"a/../b\", which isn't relative to the repository's top, \".\" for the top"]
         (steps/snapshot-problems {"repositories" {"octo/widgets" {"tip" "w1"
                                                                    "flakes" {"." (lock-of {})
                                                                              "./sub" (lock-of {})
                                                                              "/abs" (lock-of {})
                                                                              "a/../b" (lock-of {})}}}}))))

(deftest an-input-s-leading-dot-slash-names-the-flake
  (let [derivation (steps/derive-steps (config-of ["octo/widgets" "octo/gears" "octo/lib"])
                                       (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (github "octo/gears" "g1" :dir "./sub")})}]
                                                     "octo/gears" ["g1" {"sub" (lock-of {"lib" (github "octo/lib" "l0")})}]
                                                     "octo/lib" ["l1" {"." (lock-of {})}]}))]
    (is (= [["octo/gears~1" 1 ["sub"] []] ["octo/widgets~1" 2 ["."] ["octo/gears~1"]]] (summary derivation)))))

;; Settling.

(deftest after-the-run-every-input-is-current
  (doseq [[label config snapshot] [["the aggregator" (config-of collections-repos "ignore-paths" ["skills-devshell"]) collections-snapshot]
                                   ["the chain" (config-of ["octo/a" "octo/b" "octo/c" "octo/d"]) chain-snapshot]
                                   ["a flake = false input" (config-of skills-repos "ignore-paths" ["skills-devshell"]) skills-snapshot]]]
    (testing label
      (is (settles? config snapshot) "deriving again after the modelled run gives no step and no error"))))

(deftest a-cut-cycle-never-settles
  (let [config (config-of ["octo/a" "octo/b"] "cut" [{"flake" "octo/a" "dir" "." "input" "octo/b"}])
        snapshot (snapshot-of {"octo/a" ["a1" {"." (lock-of {"b" (github "octo/b" "b0")})}]
                               "octo/b" ["b1" {"." (lock-of {"a" (github "octo/a" "a0")})}]})]
    (is (not (settles? config snapshot))
        "the cut edge's input stays at b's snapshot tip, which b's step then merges past")))

(deftest the-modelled-history-refuses-a-revision-outside-it
  (let [config (config-of ["octo/widgets" "octo/gears"])
        snapshot (snapshot-of {"octo/widgets" ["w1" {"." (lock-of {"gears" (assoc-in (github "octo/gears" "gz") ["original" "rev"] "gz")})}]
                               "octo/gears" ["g1" {"." (lock-of {})}]})
        snapshot (update snapshot "compares" (fn [cs] (vec (remove #(= "gz" (get % "base")) cs))))]
    (is (thrown-with-msg? clojure.lang.ExceptionInfo #"the modelled history of octo/gears lacks gz"
                          (post-run-snapshot snapshot (steps/derive-steps config snapshot))))))
