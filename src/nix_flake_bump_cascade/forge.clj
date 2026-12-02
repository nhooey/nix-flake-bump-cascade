(ns nix-flake-bump-cascade.forge
  "Reads the forge through `gh`: repository tips, flake trees, `flake.lock`
  files, compares and pull request states.

  Every external command runs in `env` with executables resolved on `env`'s
  `PATH`, so tests can point `PATH` at recording stubs without changing the
  process's own environment."
  (:require [babashka.fs :as fs]
            [babashka.process :as p]
            [cheshire.core :as json]
            [clojure.string :as str]
            [nix-flake-bump-cascade.lock :as lock]
            [nix-flake-bump-cascade.plan :as plan])
  (:import (java.net URLEncoder)
           (java.nio.charset StandardCharsets)))

(defn- encode-segment [s]
  (str/replace (URLEncoder/encode (str s) StandardCharsets/UTF_8) "+" "%20"))

(defn- encode-path [path]
  (str/join "/" (map encode-segment (str/split path #"/"))))

(defn resolve-program
  "Resolves `program` against `env`'s `PATH` when it holds no slash."
  [env program]
  (if (str/includes? program "/")
    program
    (let [paths (str/split (or (get env "PATH") (System/getenv "PATH") "") #":")]
      (or (some-> (fs/which program {:paths paths}) str)
          program))))

(defn exec
  "Runs `cmd` in `dir` with `env`, returning `{:exit :out :err}`."
  [{:keys [dir env in]} & cmd]
  (let [env (or env (into {} (System/getenv)))
        [program & args] (map str cmd)
        found (resolve-program env program)
        opts (cond-> {:env env :out :string :err :string}
               dir (assoc :dir (str dir))
               in (assoc :in in))
        result @(apply p/process opts found args)]
    (select-keys result [:exit :out :err])))

(defn- gh-api
  "Calls `gh api` with `args`, returning `{:ok data}` or `{:error message}`."
  [ctx & args]
  (let [{:keys [exit out err]} (apply exec ctx "gh" "api" args)]
    (if (zero? exit)
      {:ok out}
      {:error (str/trim (if (str/blank? err) out err))})))

(defn- gh-api-json [ctx & args]
  (let [{:keys [ok error]} (apply gh-api ctx args)]
    (if error
      {:error error}
      (try {:ok (json/parse-string ok)}
           (catch Exception e
             {:error (str "gh api " (first args) " returned non-JSON: " (ex-message e))})))))

(defn- default-branch-of [config repo]
  (get (get (plan/manifest config) repo) "default-branch"))

(defn- same-repository? [a b]
  (= (str/lower-case (str a)) (str/lower-case (str b))))

(defn- read-tip [ctx repo ref]
  (let [{:keys [ok error]} (gh-api-json ctx (str "repos/" repo "/commits/" (encode-path ref)))]
    (if error
      {:error (str "could not read tip of " repo " at " ref ": " error)}
      {:ok (get ok "sha")})))

(defn- discover-lock-dirs
  "Every directory in `repo` at `tip` holding a `flake.lock`, relative to
  the repository's top, `.` for the top."
  [ctx repo tip]
  (let [{:keys [ok error]} (gh-api-json ctx (str "repos/" repo "/git/trees/" tip "?recursive=1"))]
    (if error
      {:error (str "could not read tree of " repo " at " tip ": " error)}
      {:ok (->> (get ok "tree")
                (filter #(= "blob" (get % "type")))
                (map #(get % "path"))
                (keep (fn [path]
                        (cond
                          (= "flake.lock" path) "."
                          (str/ends-with? path "/flake.lock") (subs path 0 (- (count path) (count "/flake.lock")))
                          :else nil)))
                distinct
                sort
                vec)})))

(defn- read-lock [ctx repo tip dir]
  (let [path (if (= "." dir) "flake.lock" (str dir "/flake.lock"))
        {:keys [ok error]} (gh-api ctx
                                   (str "repos/" repo "/contents/" (encode-path path) "?ref=" tip)
                                   "--header" "Accept: application/vnd.github.raw+json")]
    (if error
      {:error (str "could not read " path " of " repo " at " tip ": " error)}
      (try {:ok (json/parse-string ok)}
           (catch Exception e
             {:error (str path " of " repo " at " tip " isn't JSON: " (ex-message e))})))))

(defn- compare-files
  "The paths changed between `base` and `head` in `repo`, as `{:ok files}`
  or `{:error message}`."
  [ctx repo base head]
  (let [{:keys [ok error]} (gh-api-json ctx (str "repos/" repo "/compare/" base "..." head))]
    (if error
      {:error error}
      {:ok (->> (get ok "files")
                (mapcat (fn [f] (keep #(get f %) ["filename" "previous_filename"])))
                distinct
                vec)})))

(defn compare-status
  "Compares `base` to `head` in `repo`, returning `{:ok status}` (`ahead`,
  `behind`, `identical`, `diverged`) or `{:error message}`."
  [ctx repo base head]
  (let [{:keys [ok error]} (gh-api-json ctx (str "repos/" repo "/compare/" base "..." head))]
    (if error
      {:error error}
      {:ok (get ok "status")})))

(defn- direct-edge-inputs
  "Each direct input across `repos-map` (the snapshot's `repositories`)
  that `plan/edge-repository` takes, as `{:consumer :dir :repository
  :renamed-from :ref :pinned :locked :input-dir}`."
  [config repos-map]
  (for [[consumer entry] repos-map
        [dir lock-data] (get entry "flakes")
        {:keys [node]} (lock/direct-inputs lock-data)
        :let [ref (lock/reference node)]
        :when ref
        :let [edge (plan/edge-repository config ref)]
        :when edge]
    {:consumer consumer
     :dir dir
     :repository (:repository edge)
     :renamed-from (:renamed-from edge)
     :ref (:ref ref)
     :input-dir (:dir ref)
     :pinned (lock/pinned-rev node)
     :locked (lock/locked-rev node)}))

(defn take-snapshot
  "Reads a live snapshot of every manifest repository in `config` from
  the forge through `gh`, returning `{:snapshot data}` or `{:error message}`.

  Reads each repository's default-branch tip, discovers all `flake.lock`
  files in its tree (so `changes-flake?` knows every flake directory),
  reads each lock, reads any non-default ref an input names (leaving an
  unresolved ref absent so `plan` and `verify` report it by input), and
  reads the changed files for each compare from a locked rev to its tip."
  [ctx config]
  (let [repos (sort-by str/lower-case (keys (plan/manifest config)))
        ;; 1. Read each repository's tip, tree, and flake.lock files.
        repo-results
        (reduce (fn [acc repo]
                  (if (:error acc)
                    (reduced acc)
                    (let [branch (default-branch-of config repo)
                          tip-res (read-tip ctx repo branch)]
                      (if (:error tip-res)
                        (reduced tip-res)
                        (let [tip (:ok tip-res)
                              dirs-res (discover-lock-dirs ctx repo tip)]
                          (if (:error dirs-res)
                            (reduced dirs-res)
                            (let [locks-res
                                  (reduce (fn [lacc dir]
                                            (if (:error lacc)
                                              (reduced lacc)
                                              (let [r (read-lock ctx repo tip dir)]
                                                (if (:error r)
                                                  (reduced r)
                                                  (assoc-in lacc [:ok dir] (:ok r))))))
                                          {:ok {}}
                                          (:ok dirs-res))]
                              (if (:error locks-res)
                                (reduced locks-res)
                                (assoc-in acc [:ok repo] {"tip" tip "flakes" (:ok locks-res)})))))))))
                {:ok {}}
                repos)]
    (if (:error repo-results)
      repo-results
      (let [repos-map (:ok repo-results)
            inputs (direct-edge-inputs config repos-map)
            ;; 2. Read any non-default ref an edge input names.
            other-refs (->> inputs
                            (keep (fn [{:keys [repository ref pinned input-dir consumer dir]}]
                                    (let [self? (and (= "ignore" (plan/value config "self-inputs"))
                                                     (same-repository? repository consumer)
                                                     (= input-dir dir))
                                          edge? (not (or self? (plan/ignored-path? config input-dir) pinned))]
                                      (when (and edge? ref (not= ref (default-branch-of config repository)))
                                        [repository ref]))))
                            distinct)
            repos-map (reduce (fn [rm [repo ref]]
                                (let [{:keys [ok]} (read-tip ctx repo ref)]
                                  (if ok
                                    (assoc-in rm [repo "refs" ref] ok)
                                    rm)))
                              repos-map
                              other-refs)
            ;; 3. Read compares from each locked rev to its target tip.
            compare-specs (->> inputs
                               (keep (fn [{:keys [repository renamed-from ref pinned locked input-dir consumer dir]}]
                                       (let [self? (and (= "ignore" (plan/value config "self-inputs"))
                                                        (same-repository? repository consumer)
                                                        (= input-dir dir))
                                             edge? (not (or self? (plan/ignored-path? config input-dir) pinned))
                                             other-ref (when (and ref (not= ref (default-branch-of config repository))) ref)
                                             entry (get repos-map repository)
                                             tip (if other-ref (get-in entry ["refs" other-ref]) (get entry "tip"))]
                                         (when (and edge? locked tip (not= locked tip))
                                           {:repository repository :renamed-from renamed-from :base locked :head tip}))))
                               (reduce (fn [acc {:keys [repository base head] :as spec}]
                                         (let [k [(str/lower-case repository) base head]]
                                           (if (contains? acc k) acc (assoc acc k spec))))
                                       {})
                               vals)
            compares (reduce (fn [acc {:keys [repository renamed-from base head]}]
                               (let [r (compare-files ctx repository base head)
                                     r (if (and (:error r) renamed-from)
                                         (let [alt (compare-files ctx renamed-from base head)]
                                           (if (:ok alt) (assoc alt :repo renamed-from) r))
                                         (assoc r :repo repository))]
                                 (cond
                                   (:ok r)
                                   (conj acc {"repository" (:repo r) "base" base "head" head "files" (:ok r)})

                                   renamed-from
                                   (conj acc {"repository" repository "base" base "head" head "files" []})

                                   :else acc)))
                             []
                             compare-specs)]
        {:snapshot {"repositories" repos-map "compares" compares}}))))

(defn pull-request-status
  "Reads pull request `pr` (number or branch) in `repository` through
  `gh pr view`, returning `{:ok view}` or `{:error message}`."
  [ctx repository pr]
  (let [{:keys [exit out err]}
        (exec ctx "gh" "pr" "view" (str pr) "--repo" repository
              "--json" "number,url,state,headRefName,headRefOid,baseRefName,mergeCommit,mergeable,statusCheckRollup")]
    (if (zero? exit)
      (try {:ok (json/parse-string out)}
           (catch Exception e {:error (str "gh pr view returned non-JSON: " (ex-message e))}))
      {:error (str/trim (if (str/blank? err) out err))})))

(defn find-open-pr
  "Finds an open pull request for `branch` in `repository`, returning
  `{:ok pr}` (nil when none) or `{:error message}`."
  [ctx repository branch]
  (let [{:keys [exit out err]}
        (exec ctx "gh" "pr" "list" "--repo" repository "--head" branch "--state" "open"
              "--json" "number,url,state,headRefName,headRefOid,baseRefName")]
    (if (zero? exit)
      (try {:ok (first (json/parse-string out))}
           (catch Exception e {:error (str "gh pr list returned non-JSON: " (ex-message e))}))
      {:error (str/trim (if (str/blank? err) out err))})))
