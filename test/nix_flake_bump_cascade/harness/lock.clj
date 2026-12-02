(ns nix-flake-bump-cascade.harness.lock
  "Flake inputs and `flake.lock` files as data, in the shape Nix writes
  them, for the harness's repositories and the nix stub. Pure: the facts
  of a locked revision come in as arguments."
  (:require
   [clojure.data.json :as json]
   [clojure.string :as str])
  (:import
   (java.net URI URLDecoder URLEncoder)
   (java.nio.charset StandardCharsets)
   (java.security MessageDigest)
   (java.util Base64)))

;; An input is either `{:follows "a/b"}`, following the input at that
;; path from the root, or `{:repository "owner/name" :type
;; "github"|"git"}`, with an optional `:ref`, `:dir`, `:url` (for `git`),
;; `:external` (a repository outside the forge, at a fixed revision),
;; `:flake false` (an input that isn't a flake) and `:inputs`, a map of
;; its own input name to `{:follows "a/b"}`. A table
;; names one as `"owner/name"` or as such a map.

(def ^:private github-ssh "ssh://git@github.com/")

(defn input
  "The input `x` names, a repository string or a map, with its defaults
  filled in: type `github`, and for `git` the URL GitHub's SSH remote has."
  [x]
  (let [spec (if (string? x) {:repository x} x)]
    (if (:follows spec)
      spec
      (let [spec (merge {:type "github"} spec)]
        (cond-> spec
          (and (= "git" (:type spec)) (nil? (:url spec)))
          (assoc :url (str github-ssh (:repository spec))))))))

(defn follows-path
  "The follows path `a/b` as the vector of input names Nix writes, `a`
  then `b`."
  [s]
  (vec (remove str/blank? (str/split s #"/"))))

(defn- repository-of-url
  "The `owner/name` a git URL such as `ssh://git@github.com/o/n.git`
  names, read with a URL parser, or nil when its path has no two parts."
  [url]
  (let [path (.getPath (URI. url))
        parts (remove str/blank? (str/split (or path "") #"/"))]
    (when (= 2 (count parts))
      (str (first parts) "/" (str/replace (second parts) #"\.git$" "")))))

(defn original
  "The `original` attribute set Nix writes for `spec`."
  [spec]
  (let [{:keys [type repository ref dir url]} (input spec)
        [owner repo] (str/split repository #"/" 2)]
    (cond-> (if (= "git" type)
              {"type" "git" "url" url}
              {"type" "github" "owner" owner "repo" repo})
      ref (assoc "ref" ref)
      dir (assoc "dir" dir))))

(defn spec-of-original
  "The input an `original` attribute set names, its repository read from
  `owner` and `repo`, or from a `git` URL; nil for any other type."
  [original]
  (let [{:strs [type owner repo url ref dir]} original
        repository (case type
                     "github" (str owner "/" repo)
                     "git" (repository-of-url url)
                     nil)]
    (when repository
      (cond-> {:type type :repository repository}
        url (assoc :url url)
        ref (assoc :ref ref)
        dir (assoc :dir dir)))))

(defn- parse-query [q]
  (->> (str/split (or q "") #"&")
       (remove str/blank?)
       (map #(str/split % #"=" 2))
       (into {} (map (fn [[k v]] [(URLDecoder/decode k StandardCharsets/UTF_8)
                                  (URLDecoder/decode (or v "") StandardCharsets/UTF_8)])))))

(defn spec-of-url
  "The input a flake reference names: `github:o/n[/ref][?dir=d]`, or
  `git+<url>[?ref=r&dir=d]`, read with a URL parser; nil for any other."
  [s]
  (let [[scheme rest] (str/split s #":" 2)]
    (cond
      (= "github" scheme)
      (let [[path q] (str/split rest #"\?" 2)
            [owner repo & ref] (str/split path #"/")
            query (parse-query q)
            ref (or (when (seq ref) (str/join "/" ref)) (get query "ref"))
            dir (get query "dir")]
        (cond-> {:type "github" :repository (str owner "/" repo)}
          ref (assoc :ref ref)
          dir (assoc :dir dir)))

      (str/starts-with? s "git+")
      (let [uri (URI. (subs s 4))
            {:strs [ref dir]} (parse-query (.getRawQuery uri))
            url (str (.getScheme uri) "://" (.getRawAuthority uri) (.getRawPath uri))]
        (when-let [repository (repository-of-url url)]
          (cond-> {:type "git" :repository repository :url url}
            ref (assoc :ref ref)
            dir (assoc :dir dir)))))))

(defn nar-hash
  "A stand-in `narHash` for a tree: the SRI form of the SHA-256 of its
  object id, the same for the same tree."
  [tree]
  (let [digest (.digest (MessageDigest/getInstance "SHA-256")
                        (.getBytes (str tree) StandardCharsets/UTF_8))]
    (str "sha256-" (.encodeToString (Base64/getEncoder) digest))))

(defn external-facts
  "The fixed facts of an input outside the forge: a revision derived from
  its repository and ref, the same every time."
  [spec]
  (let [{:keys [repository ref]} (input spec)
        digest (.digest (MessageDigest/getInstance "SHA-1")
                        (.getBytes (str repository "@" ref) StandardCharsets/UTF_8))
        rev (apply str (map #(format "%02x" (bit-and % 0xff)) digest))]
    {:rev rev :tree rev :last-modified 1700000000 :rev-count 1 :branch (or ref "main")}))

(defn locked
  "The `locked` attribute set Nix writes for `spec` at a revision with the
  facts `{:rev :last-modified :tree :rev-count :branch}`, `:branch` the
  branch a `git` input without a ref follows. A `git` input's `ref` is
  the one its URL gives, as written, or else `refs/heads/<branch>`, as
  Nix's git fetcher writes it."
  [spec {:keys [rev last-modified tree rev-count branch]}]
  (let [{:keys [type repository ref dir url]} (input spec)
        [owner repo] (str/split repository #"/" 2)
        common {"lastModified" last-modified "narHash" (nar-hash tree) "rev" rev}
        git-ref (or ref (when branch (str "refs/heads/" branch)))]
    (cond-> (if (= "git" type)
              (merge common {"type" "git" "url" url "revCount" rev-count})
              (merge common {"type" "github" "owner" owner "repo" repo}))
      (and git-ref (= "git" type)) (assoc "ref" git-ref)
      dir (assoc "dir" dir))))

(defn- query [pairs]
  (let [present (filter second pairs)]
    (when (seq present)
      (str "?" (str/join "&" (map (fn [[k v]]
                                    (str k "=" (URLEncoder/encode (str v) StandardCharsets/UTF_8)))
                                  present))))))

(defn url
  "The flake reference `flake.nix` gives for `spec`, such as
  `github:o/n/main?dir=sub` or `git+ssh://git@github.com/o/n?ref=main`."
  [spec]
  (let [{:keys [type repository ref dir url]} (input spec)]
    (if (= "git" type)
      (str "git+" url (query [["ref" ref] ["dir" dir]]))
      (str "github:" repository (when ref (str "/" ref)) (query [["dir" dir]])))))

;; The lock graph. A node is named by an id, a map: `{:direct name}` for
;; the direct input `name`, `{:sub [name key]}` for the node `key` of that
;; input's own lock, `:root` for the root. An edge is a node id or a
;; follows path, a vector of input names from the root.

(defn- sub-edge [n v] (if (string? v) {:sub [n v]} (into [n] v)))

(defn- direct-nodes
  "The nodes the direct input `n` brings: its own, and those of its
  lock, each follows path in that lock prefixed with `n`."
  [n {:keys [original locked lock overrides flake]}]
  (let [sub-root-key (get lock "root" "root")
        sub-nodes (get lock "nodes")
        sub-edges (fn [node] (into {} (map (fn [[s v]] [s (sub-edge n v)]) (get node "inputs"))))]
    (into {{:direct n} {:attrs (cond-> {"locked" locked "original" original}
                                 (false? flake) (assoc "flake" false))
                        :edges (merge (sub-edges (get sub-nodes sub-root-key)) overrides)}}
          (for [[k node] sub-nodes
                :when (not= k sub-root-key)]
            [{:sub [n k]} {:attrs (dissoc node "inputs") :edges (sub-edges node)}]))))

(defn- graph
  "The nodes of a lock for `inputs`, by id: `{id {:attrs :edges}}`."
  [inputs]
  (into {:root {:attrs {}
                :edges (into {} (map (fn [[n v]] [n (or (:follows v) {:direct n})]) inputs))}}
        (mapcat (fn [[n v]] (when-not (:follows v) (direct-nodes n v))) inputs)))

(defn- free-key
  "`k`, or the first of `k_2`, `k_3`, … that `taken` doesn't hold, as Nix
  names a second node of one name."
  [taken k]
  (first (remove taken (cons k (map #(str k "_" %) (iterate inc 2))))))

(defn- assign-keys
  "Each node id reachable from the root, keyed as Nix keys it: depth
  first from the root, each node's inputs in name order, a node named
  after the input that first reaches it."
  [nodes]
  (letfn [(visit [keys id name]
            (if (contains? keys id)
              keys
              (reduce (fn [keys [input edge]]
                        (if (and (map? edge) (contains? nodes edge))
                          (visit keys edge input)
                          keys))
                      (assoc keys id (free-key (set (vals keys)) name))
                      (sort-by key (:edges (get nodes id))))))]
    (visit {} :root "root")))

(defn lock-file
  "The `flake.lock` of a flake whose inputs are `inputs`, a map of input
  name to `{:follows [path]}` or to `{:original :locked :lock
  :overrides :flake}`, where `:lock` is the input's own `flake.lock` at
  the locked revision, or nil, `:overrides` maps an input of the input
  to the follows path that replaces it, and `:flake false` marks an
  input that isn't a flake. The input's lock is grafted in
  as Nix grafts it, its follows paths prefixed with the input's name,
  and the nodes are keyed as Nix keys them."
  [inputs]
  (let [nodes (graph inputs)
        keys (assign-keys nodes)
        edge-value (fn [edge] (if (map? edge) (keys edge) edge))]
    {"nodes" (into {}
                   (map (fn [[id k]]
                          (let [{:keys [attrs edges]} (get nodes id)
                                ins (into {} (keep (fn [[n e]] (when-let [v (edge-value e)] [n v]))) edges)]
                            [k (cond-> attrs (seq ins) (assoc "inputs" ins))])))
                   keys)
     "root" "root"
     "version" 7}))

(defn- sorted
  "`x` with every map in it sorted by key, as Nix writes JSON."
  [x]
  (cond
    (map? x) (into (sorted-map) (update-vals x sorted))
    (sequential? x) (mapv sorted x)
    :else x))

(defn write-lock
  "`lock` as the text of a `flake.lock`: sorted keys, two-space indents."
  [lock]
  (str (json/write-str (sorted lock) :indent true :escape-slash false) "\n"))

(defn read-lock
  "The `flake.lock` text `s` as data, string keys kept."
  [s]
  (json/read-str s))

(defn root-inputs
  "The direct inputs of `lock`, as a map of input name to node key, or to
  a follows path."
  [lock]
  (get-in lock ["nodes" (get lock "root" "root") "inputs"] {}))
