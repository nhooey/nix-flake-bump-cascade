(ns nix-flake-bump-cascade.harness.stub.gh
  "Stands in for `gh`. Records each call, then answers:

  - `api <endpoint>`, GET only, from the bare repositories themselves:
    `repos/<R>`, `repos/<R>/commits/<ref>`,
    `repos/<R>/contents/<path>?ref=<ref>`, `repos/<R>/compare/<a>...<b>`,
    `repos/<R>/git/trees/<ref>[?recursive=<any>]`,
    `repos/<R>/git/ref/heads/<b>` and `repos/<R>/branches/<b>`, in
    GitHub's REST shapes; and `repos/<R>/pulls[?state&head=<owner>:<b>&
    base&page&per_page]` and `repos/<R>/pulls/<N>` from the state file. It
    takes `--jq` (compact output, as gh prints to a pipe), `--paginate`,
    `--slurp` (with `--paginate`, without `--jq`), `--header`, `--method`
    and `--field`, which make a call a POST unless `--method GET` makes
    them query parameters. A missing repository, ref or path answers as
    GitHub does: the error body on standard output, `gh: <message> (HTTP
    <status>)` on standard error, exit 1. File content is base64 wrapped
    at 60 characters, as GitHub sends it, or raw with an `Accept` header
    naming `raw`.
  - `pr view <N|URL|branch>` and `pr list` with `--repo`, `--json`,
    `--jq`, and for `list` `--head`, `--base`, `--state` and `--limit`,
    from the state file. `headRefOid` is the head branch's tip in the bare
    repository unless the state sets it, and an open pull request's
    `mergeable` is `MERGEABLE` or `CONFLICTING` by `git merge-tree` of its
    base and head, unless the state sets it.
  - `repo view [<R>] --json <fields>`.

  The repository is `--repo`, else `$GH_REPO`, else the one the working
  directory's origin is. Any other call fails, naming it."
  (:require
   [babashka.fs :as fs]
   [babashka.process :as p]
   [clojure.data.json :as json]
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.git :as git]
   [nix-flake-bump-cascade.harness.stub.common :as common])
  (:import
   (java.net URI URLDecoder)
   (java.nio.charset StandardCharsets)
   (java.util Base64)))

;; Routes: pure.

(defn- decode [s] (URLDecoder/decode s StandardCharsets/UTF_8))

(defn parse-query
  "The query string `q` as a map, values decoded."
  [q]
  (->> (str/split (or q "") #"&")
       (remove str/blank?)
       (map #(str/split % #"=" 2))
       (into {} (map (fn [[k v]] [(decode k) (decode (or v ""))])))))

(def ^:private commit-subresources
  "The endpoints under `commits/<sha>/` the stub doesn't answer, told
  from a ref with a slash in it."
  #{"pulls" "comments" "status" "statuses" "check-runs" "check-suites" "branches-where-head"})

(defn route
  "The request `endpoint` names, with the query parameters `fields`
  merged in: `[kind params]`, kind nil when the stub doesn't answer it."
  [endpoint fields]
  (let [[path q] (str/split (str/replace endpoint #"^/" "") #"\?" 2)
        query (merge (parse-query q) fields)
        [top owner name & more] (str/split path #"/")
        repository (str owner "/" name)
        joined (str/join "/" (rest more))
        base {:repository repository :query query}]
    (if (or (not= "repos" top) (str/blank? owner) (str/blank? name))
      [nil base]
      (case (first more)
        nil [:repository base]
        "commits" (if (and (seq (rest more))
                           (not (and (> (count (rest more)) 1) (commit-subresources (last more)))))
                    [:commit (assoc base :ref joined)]
                    [nil base])
        "contents" [:contents (assoc base :path joined :ref (get query "ref"))]
        "compare" (let [[a b] (str/split joined #"\.\.\.?" 2)]
                    (if (and a b) [:compare (assoc base :base a :head b)] [nil base]))
        "branches" (if (str/blank? joined) [nil base] [:branch (assoc base :branch joined)])
        "pulls" (case (count (rest more))
                  0 [:pulls base]
                  1 (if-let [n (parse-long (second more))] [:pull (assoc base :number n)] [nil base])
                  [nil base])
        "git" (let [[kind & ref] (rest more)
                    ref (str/join "/" ref)]
                (case kind
                  "trees" (if (str/blank? ref) [nil base] [:tree (assoc base :ref ref)])
                  ("ref" "refs") (if (and (str/starts-with? ref "heads/") (not= "heads/" ref))
                                   [:ref (assoc base :branch (subs ref 6))]
                                   [nil base])
                  [nil base]))
        [nil base]))))

(defn wrap-base64
  "The base64 of `bytes` in lines of 60 characters, each ending in a
  newline, as GitHub's contents API sends it."
  [bytes]
  (let [encoded (.encodeToString (Base64/getEncoder) bytes)]
    (str/join (map #(str (apply str %) "\n") (partition-all 60 encoded)))))

;; Answers from the forge.

(defn- not-found [] {:status 404 :body {"message" "Not Found"}})

(defn- opts-of [repository] {:git-dir (common/forge-path repository)})

(defn- html [repository & parts] (str/join "/" (into ["https://github.com" repository] parts)))

(defn- person [name email date] {"name" name "email" email "date" date})

(defn- commit-files [o sha first-parent]
  (git/parse-name-status
   (if first-parent
     (git/git o "diff" "--name-status" "-z" "-M" first-parent sha)
     (git/git o "diff-tree" "--root" "--no-commit-id" "-r" "--name-status" "-z" "-M" sha))))

(defn- commit-object
  "The commit `sha` as GitHub's commit endpoints give it, with its files
  when `files?`."
  [repository sha files?]
  (let [o (opts-of repository)
        fields (str/split (git/git o "show" "--no-patch" "--format=%H%x00%T%x00%P%x00%an%x00%ae%x00%aI%x00%cn%x00%ce%x00%cI%x00%B" sha)
                          #"\u0000" -1)
        [sha tree parents an ae ad cn ce cd message] fields
        parents (remove str/blank? (str/split parents #" "))]
    (cond-> {"sha" sha
             "html_url" (html repository "commit" sha)
             "commit" {"message" (str/trimr message)
                       "tree" {"sha" tree}
                       "author" (person an ae ad)
                       "committer" (person cn ce cd)}
             "parents" (mapv (fn [p] {"sha" p}) parents)}
      files? (assoc "files" (commit-files o sha (first parents))))))

(defn- with-commit
  "`(f sha)` for the commit `ref` names in `repository`, or GitHub's 422."
  [repository ref f]
  (if-let [sha (git/resolve-commit (opts-of repository) ref)]
    (f sha)
    {:status 422 :body {"message" (str "No commit found for SHA: " ref)}}))

(defn- default-branch [repository] (git/default-branch (opts-of repository)))

(defn- answer-repository [{:keys [repository]}]
  (let [[owner name] (str/split repository #"/")]
    {:status 200
     :body {"full_name" repository "name" name "owner" {"login" owner}
            "private" false "html_url" (html repository)
            "default_branch" (default-branch repository)}}))

(defn- answer-commit [{:keys [repository ref]}]
  (with-commit repository ref (fn [sha] {:status 200 :body (commit-object repository sha true)})))

(defn- answer-contents [{:keys [repository path ref]} raw?]
  (let [o (opts-of repository)
        ref (or ref (default-branch repository))
        sha (git/resolve-commit o ref)]
    (if-not sha
      {:status 404 :body {"message" (str "No commit found for the ref " ref)}}
      (do
        (let [spec (str sha ":" path)
              {:keys [exit out]} (git/run o "cat-file" "-t" spec)
              type (str/trim out)]
          (cond
            (not (zero? exit)) (not-found)
            (= "blob" type)
            (let [bytes (git/git (assoc o :out :bytes) "cat-file" "blob" spec)]
              (if raw?
                {:status 200 :raw bytes}
                {:status 200
                 :body {"type" "file" "encoding" "base64" "size" (count bytes)
                        "name" (last (str/split path #"/")) "path" path
                        "sha" (git/git o "rev-parse" spec)
                        "content" (wrap-base64 bytes)
                        "html_url" (html repository "blob" ref path)}}))
            (= "tree" type)
            {:status 200
             :body (mapv (fn [{:strs [path type sha size]}]
                           (let [name (last (str/split path #"/"))]
                             {"name" name "path" path "sha" sha
                              "type" (case type "blob" "file" "tree" "dir" "commit" "submodule" type)
                              "size" (or size 0)}))
                         (map (fn [entry]
                                (update entry "path" #(if (str/blank? path) % (str path "/" %))))
                              (git/parse-ls-tree (git/git o "ls-tree" "-z" "--long" spec))))}
            :else (not-found)))))))

(defn- answer-compare [{:keys [repository base head]}]
  (let [o (opts-of repository)]
    (with-commit repository base
      (fn [b]
        (with-commit repository head
          (fn [h]
            (let [{:keys [exit out]} (git/run o "merge-base" b h)]
              (if-not (zero? exit)
                {:status 404 :body {"message" (str "No common ancestor between " base " and " head ".")}}
                (let [mb (str/trim out)
                      ahead (vec (remove str/blank? (str/split-lines (git/git o "rev-list" "--reverse" (str mb ".." h)))))
                      behind (parse-long (git/git o "rev-list" "--count" (str mb ".." b)))]
                  {:status 200
                   :body {"status" (cond (and (empty? ahead) (zero? behind)) "identical"
                                         (zero? behind) "ahead"
                                         (empty? ahead) "behind"
                                         :else "diverged")
                          "ahead_by" (count ahead)
                          "behind_by" behind
                          "total_commits" (count ahead)
                          "base_commit" (commit-object repository b false)
                          "merge_base_commit" (commit-object repository mb false)
                          "commits" (mapv #(commit-object repository % false) ahead)
                          "files" (git/parse-name-status (git/git o "diff" "--name-status" "-z" "-M" mb h))
                          "html_url" (html repository "compare" (str base "..." head))}})))))))))

(defn- answer-tree [{:keys [repository ref query]}]
  (let [o (opts-of repository)
        {:keys [exit out]} (git/run o "rev-parse" "--verify" "--quiet" "--end-of-options" (str ref "^{tree}"))]
    (if-not (zero? exit)
      (not-found)
      (let [tree (str/trim out)
            recursive? (contains? query "recursive")
            entries (git/parse-ls-tree (apply git/git o (concat ["ls-tree" "-z" "--long"]
                                                                (when recursive? ["-r" "-t"])
                                                                [tree])))]
        {:status 200 :body {"sha" tree "tree" (vec entries) "truncated" false}}))))

(defn- answer-branch [{:keys [repository branch]} kind]
  (if-let [sha (git/resolve-commit (opts-of repository) (str "refs/heads/" branch))]
    {:status 200
     :body (if (= :ref kind)
             {"ref" (str "refs/heads/" branch) "object" {"sha" sha "type" "commit"}}
             {"name" branch "commit" (commit-object repository sha false)})}
    (not-found)))

;; Pull requests.

(defn- test-merge
  "The tree of the merge of `head` into `base` in `repository`, or nil
  when they conflict or either is missing."
  [repository base head]
  (let [o (opts-of repository)
        b (git/resolve-commit o (str "refs/heads/" base))
        h (git/resolve-commit o (str "refs/heads/" head))]
    (when (and b h)
      (let [{:keys [exit out]} (git/run o "merge-tree" "--write-tree" b h)]
        {:base b :head h :tree (when (zero? exit) (first (str/split-lines out)))}))))

(defn pull-view
  "The pull request `pr` of the state as `gh pr view --json` gives it."
  [pr]
  (let [{:strs [repository number state headRefName baseRefName]} pr
        o (opts-of repository)]
    (merge {"title" "" "body" "" "isDraft" false "isCrossRepository" false
            "createdAt" "1970-01-01T00:00:00Z"
            "mergedAt" nil "closedAt" nil "mergeCommit" nil "statusCheckRollup" []
            "author" {"login" (first (str/split repository #"/"))}}
           (dissoc pr "repository")
           {"number" number
            "url" (common/pull-request-url repository number)
            "headRefOid" (or (get pr "headRefOid") (git/resolve-commit o (str "refs/heads/" headRefName)))
            "baseRefOid" (git/resolve-commit o (str "refs/heads/" baseRefName))
            "mergeable" (or (get pr "mergeable")
                            (if (= "OPEN" state)
                              (if-let [{:keys [tree]} (test-merge repository baseRefName headRefName)]
                                (if tree "MERGEABLE" "CONFLICTING")
                                "UNKNOWN")
                              "UNKNOWN"))})))

(def ^:private test-merge-date
  "The author and committer date of every test merge commit, so one base
  and head always give the same commit."
  "@0 +0000")

(defn- merge-commit-sha
  "The pull request's merge commit when merged; when open and mergeable,
  a test merge commit of its head into its base, as GitHub keeps one,
  the same commit until the base or the head moves."
  [pr v]
  (or (get-in v ["mergeCommit" "oid"])
      (when (and (= "OPEN" (v "state")) (= "MERGEABLE" (v "mergeable")))
        (when-let [{:keys [base head tree]} (test-merge (get pr "repository") (v "baseRefName") (v "headRefName"))]
          (when tree
            (git/git (assoc (opts-of (get pr "repository"))
                            :extra-env {"GIT_AUTHOR_DATE" test-merge-date "GIT_COMMITTER_DATE" test-merge-date})
                     "commit-tree" tree "-p" base "-p" head
                     "-m" (str "Merge " head " into " base)))))))

(defn- pull-rest
  "The pull request `pr` as `repos/<R>/pulls/<N>` gives it, or as an item
  of `repos/<R>/pulls` without the fields only the single one has."
  [pr single?]
  (let [v (pull-view pr)]
    (cond-> {"number" (v "number") "html_url" (v "url") "title" (v "title") "body" (v "body")
             "state" (if (= "OPEN" (v "state")) "open" "closed")
             "draft" (v "isDraft")
             "created_at" (v "createdAt")
             "merged_at" (v "mergedAt") "closed_at" (v "closedAt")
             "merge_commit_sha" (merge-commit-sha pr v)
             "head" {"ref" (v "headRefName") "sha" (v "headRefOid")}
             "base" {"ref" (v "baseRefName") "sha" (v "baseRefOid")}}
      single? (assoc "merged" (= "MERGED" (v "state"))
                     "mergeable" (case (v "mergeable") "MERGEABLE" true "CONFLICTING" false nil)))))

(defn- pulls-of [repository]
  (filter #(common/same-repository? repository (get % "repository")) (get (common/read-state) "pulls")))

(def ^:private state-filters
  {"open" #{"OPEN"} "closed" #{"CLOSED" "MERGED"} "merged" #{"MERGED"} "all" #{"OPEN" "CLOSED" "MERGED"}})

(defn- newest-first [pulls] (sort-by #(- (get % "number")) pulls))

(def ^:private rest-states {"open" #{"OPEN"} "closed" #{"CLOSED" "MERGED"} "all" #{"OPEN" "CLOSED" "MERGED"}})

(defn- answer-pulls
  "A page of the repository's pull requests. `head` filters only in its
  `owner:branch` form, and is ignored in any other, as GitHub ignores it."
  [{:keys [repository query]}]
  (let [states (rest-states (get query "state" "open"))
        [head-owner head-branch] (some-> (get query "head") (str/split #":" 2))
        owner (first (str/split repository #"/"))
        base (get query "base")
        per-page (min 100 (or (parse-long (get query "per_page" "")) 30))
        page (max 1 (or (parse-long (get query "page" "")) 1))]
    (if-not states
      {:status 422 :body {"message" "Validation Failed"}}
      {:status 200
       :body (->> (pulls-of repository)
                  (filter #(states (get % "state")))
                  (filter #(or (nil? head-branch)
                               (and (common/same-repository? head-owner owner)
                                    (= head-branch (get % "headRefName")))))
                  (filter #(or (nil? base) (= base (get % "baseRefName"))))
                  newest-first
                  (drop (* per-page (dec page)))
                  (take per-page)
                  (mapv #(pull-rest % false)))})))

(defn- answer-pull [{:keys [repository number]}]
  (if-let [pr (first (filter #(= number (get % "number")) (pulls-of repository)))]
    {:status 200 :body (pull-rest pr true)}
    (not-found)))

;; The command line.

(defn- unexpected [args]
  (common/fail! (str "gh stub: unexpected call: gh " (str/join " " args))))

(defn parse-flags
  "The flags of `args` as a map, `:positional` holding the rest; each of
  `with-value` takes the argument after it, each of `bare` none, and any
  other flag is nil, so the call is refused."
  [args with-value bare]
  (loop [[a & more :as args] args
         opts {:positional []}]
    (cond
      (empty? args) opts
      (contains? with-value a) (recur (rest more) (update opts (with-value a) (fnil conj []) (first more)))
      (contains? bare a) (recur more (assoc opts (bare a) true))
      (str/starts-with? a "-") nil
      :else (recur more (update opts :positional conj a)))))

(defn- emit
  "Prints `data` as JSON, through `jq --compact-output --raw-output
  <expr>` when `jq` is given, as gh prints to a pipe."
  [data jq]
  (let [text (json/write-str data :escape-slash false)]
    (if jq
      (let [{:keys [exit out err]} @(p/process {:in text :out :string :err :string}
                                               "jq" "--compact-output" "--raw-output" jq)]
        (print out)
        (flush)
        (when-not (zero? exit) (common/fail! err exit)))
      (println text))))

(defn- api [args]
  (let [opts (or (parse-flags args
                              {"--jq" :jq "-q" :jq "-H" :headers "--header" :headers "-X" :method "--method" :method
                               "-f" :fields "--raw-field" :fields "-F" :fields "--field" :fields "--cache" :cache}
                              {"--paginate" :paginate "--slurp" :slurp})
                 (unexpected (cons "api" args)))
        [endpoint & extra] (:positional opts)
        method (str/upper-case (or (last (:method opts)) (if (seq (:fields opts)) "POST" "GET")))
        fields (into {} (map #(str/split % #"=" 2)) (:fields opts))
        raw? (some #(and (str/starts-with? (str/lower-case %) "accept:") (str/includes? % "raw")) (:headers opts))
        jq (last (:jq opts))
        [kind params] (route (or endpoint "") fields)]
    (when (:slurp opts)
      (cond
        (not (:paginate opts)) (common/fail! "`--paginate` required when passing `--slurp`")
        jq (common/fail! "the `--slurp` option is not supported with `--jq` or `--template`")))
    (when (or (nil? endpoint) (seq extra) (not= "GET" method) (nil? kind))
      (unexpected (cons "api" args)))
    (let [params (update params :repository #(or (common/forge-name %) %))
          answer (fn [params]
                   (if-not (common/forge-repository? (:repository params))
                     (not-found)
                     (case kind
                       :repository (answer-repository params)
                       :commit (answer-commit params)
                       :contents (answer-contents params raw?)
                       :compare (answer-compare params)
                       :tree (answer-tree params)
                       (:branch :ref) (answer-branch params kind)
                       :pulls (answer-pulls params)
                       :pull (answer-pull params))))
          first-answer (answer params)
          pages (if (and (:paginate opts) (= :pulls kind) (< (:status first-answer) 400))
                  (let [start (or (parse-long (get-in params [:query "page"] "")) 1)
                        pages (->> (iterate inc start)
                                   (map #(:body (answer (assoc-in params [:query "page"] (str %)))))
                                   (take-while seq)
                                   vec)]
                    (if (empty? pages) [[]] pages))
                  [(:body first-answer)])
          {:keys [status body raw]} first-answer]
      (cond
        (>= status 400) (do (println (json/write-str body))
                            (common/fail! (str "gh: " (get body "message") " (HTTP " status ")")))
        raw (do (.write System/out ^bytes raw) (.flush System/out))
        (:slurp opts) (emit pages nil)
        :else (doseq [page pages] (emit page jq))))))

(defn- repository-for [opts]
  (or (last (:repo opts))
      (System/getenv "GH_REPO")
      (common/repository-of-dir (str (fs/cwd)))
      (common/fail! "gh stub: no repository: give --repo, set GH_REPO or run in a checkout")))

(defn- select-fields [view fields]
  (let [names (str/split fields #",")
        unknown (remove #(contains? view %) names)]
    (when (seq unknown)
      (common/fail! (str "Unknown JSON field: " (pr-str (first unknown)))))
    (select-keys view names)))

(defn- number-of-url
  "The number a pull request URL such as
  `https://github.com/o/n/pull/3` names, read with a URL parser, or nil."
  [s]
  (when (str/starts-with? s "https://")
    (let [[_ _owner _name kind n] (str/split (.getPath (URI. s)) #"/")]
      (when (= "pull" kind) (parse-long (or n ""))))))

(defn- find-pull [repository selector]
  (let [pulls (pulls-of repository)
        number (or (parse-long selector) (number-of-url selector))]
    (if number
      (first (filter #(= number (get % "number")) pulls))
      (first (sort-by #(if (= "OPEN" (get % "state")) 0 1)
                      (newest-first (filter #(= selector (get % "headRefName")) pulls)))))))

(def ^:private pr-flags {"--repo" :repo "-R" :repo "--json" :json "--jq" :jq "-q" :jq
                         "--head" :head "-H" :head "--base" :base "-B" :base
                         "--state" :state "-s" :state "--limit" :limit "-L" :limit})

(defn- pr-view [args]
  (let [opts (or (parse-flags args pr-flags {}) (unexpected (concat ["pr" "view"] args)))
        repository (repository-for opts)
        [selector] (:positional opts)
        pr (and selector (find-pull repository selector))]
    (when-not pr
      (common/fail! (str "no pull requests found for branch " (pr-str selector))))
    (let [view (pull-view pr)]
      (if-let [fields (last (:json opts))]
        (emit (select-fields view fields) (last (:jq opts)))
        (println (str (view "title") "\n" (view "url") "\n" (view "state")))))))

(defn- pr-list [args]
  (let [opts (or (parse-flags args pr-flags {}) (unexpected (concat ["pr" "list"] args)))
        repository (repository-for opts)
        states (get state-filters (or (last (:state opts)) "open"))
        head (last (:head opts))
        base (last (:base opts))
        limit (parse-long (or (last (:limit opts)) "30"))
        views (->> (pulls-of repository)
                   (filter #(states (get % "state")))
                   (filter #(or (nil? head) (= head (get % "headRefName"))))
                   (filter #(or (nil? base) (= base (get % "baseRefName"))))
                   newest-first
                   (take limit)
                   (map pull-view))]
    (when-not states (unexpected (concat ["pr" "list"] args)))
    (if-let [fields (last (:json opts))]
      (emit (mapv #(select-fields % fields) views) (last (:jq opts)))
      (doseq [v views]
        (println (str/join "\t" [(v "number") (v "title") (v "headRefName") (v "state")]))))))

(defn- repo-view [args]
  (let [opts (or (parse-flags args {"--json" :json "--jq" :jq "-q" :jq} {}) (unexpected (concat ["repo" "view"] args)))
        given (or (first (:positional opts)) (repository-for opts))
        repository (or (common/forge-name given)
                       (common/fail! (str "GraphQL: Could not resolve to a Repository with the name '" given "'.")))
        [owner name] (str/split repository #"/")]
    (let [view {"nameWithOwner" repository "name" name "owner" {"login" owner}
                "url" (html repository) "defaultBranchRef" {"name" (default-branch repository)}}]
      (emit (select-fields view (or (last (:json opts)) "nameWithOwner,url")) (last (:jq opts))))))

(defn -main [& args]
  (common/record! "gh" args)
  (case (vec (take 2 args))
    ["pr" "view"] (pr-view (drop 2 args))
    ["pr" "list"] (pr-list (drop 2 args))
    ["repo" "view"] (repo-view (drop 2 args))
    (if (= "api" (first args))
      (api (rest args))
      (unexpected args))))
