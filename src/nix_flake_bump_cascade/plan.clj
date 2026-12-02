(ns nix-flake-bump-cascade.plan
  "The plan file: its schema, its YAML reading, its merge over the shipped
  defaults, its validation, and `value`, the one accessor the program reads
  plan keys through.

  Every function here is pure: the files' texts, paths and the home folder
  come in as arguments, from `nix-flake-bump-cascade.plan-files`."
  (:require [clj-yaml.core :as yaml]
            [clojure.string :as str]
            [clojure.walk :as walk]
            [nix-flake-bump-cascade.template :as template])
  (:import (java.nio.file Paths)))

;; The schema: the shape and type of each key. The values are in the
;; defaults file alone, and a test holds the two to the same keys.

(def ^:private repository {:kind :repository})
(def ^:private directory {:kind :directory})
(def ^:private directories {:kind :list :item directory :distinct true})
(def ^:private input-name {:kind :input-name})

(defn- per-repository [spec]
  {:kind :record
   :keys {"default" spec
          "repositories" {:kind :map-of :key repository :val spec}}})

(def schema
  {:kind :record
   :keys
   {"name" {:kind :run-name :nullable true}
    "repositories" {:kind :map-of
                    :key repository
                    :val {:kind :record
                          :keys {"checkout" {:kind :path}
                                 "default-branch" {:kind :branch}}}}
    "repositories-from" {:kind :path :nullable true}
    "flakes" (per-repository {:kind :flakes})
    "skip-flakes" (per-repository directories)
    "inputs" {:kind :record
              :keys {"owners" {:kind :list :item {:kind :owner} :nullable true :distinct true}
                     "types" {:kind :list
                              :item {:kind :enum :values ["github" "git"]}
                              :distinct true
                              :non-empty true}
                     "include" {:kind :list :item repository :nullable true :distinct true}
                     "exclude" {:kind :list :item repository :distinct true}}}
    "ignore-paths" {:kind :list :item {:kind :ignore-path} :distinct true}
    "self-inputs" {:kind :enum :values ["ignore"]}
    "cut" {:kind :list
           :distinct true
           :item {:kind :record
                  :keys {"flake" repository "dir" directory "input" repository}}}
    "rewrite-inputs" {:kind :map-of
                      :key repository
                      :val {:kind :record
                            :keys {"repository" repository
                                   "input-names" {:kind :map-of :key input-name :val input-name}}}}
    "check" (per-repository {:kind :command})
    "pull-request" {:kind :record
                    :keys {"branch" {:kind :template :fields #{"name" "step" "dirs" "inputs"}}
                           "subject" {:kind :template :fields #{"inputs"}}
                           "body" {:kind :template :fields #{"input" "old" "new" "compare"}}}}
    "limits" {:kind :record
              :keys {"updates" {:kind :positive-integer}}}
    "merge" {:kind :record
             :keys {"command" {:kind :list
                               :item {:kind :template :fields #{"list" "report"}}
                               :non-empty true
                               :nullable true}
                    "cwd" {:kind :path}}}}})

(defn schema-at
  "The schema of the value at `path`, or nil when the schema has no such
  place."
  [path]
  (reduce (fn [spec segment]
            (case (:kind spec)
              :record (or (get-in spec [:keys segment]) (reduced nil))
              :map-of (if (string? segment) (:val spec) (reduced nil))
              :list (if (integer? segment) (:item spec) (reduced nil))
              (reduced nil)))
          schema
          path))

(defn record-paths
  "Every path the schema names by a fixed key, descending through records
  only: the keys a complete defaults file holds."
  ([] (record-paths schema []))
  ([spec path]
   (when (= :record (:kind spec))
     (mapcat (fn [[k sub]] (cons (conj path k) (record-paths sub (conj path k))))
             (:keys spec)))))

;; The accessor.

(defn value
  "The plan's value at `path`, a key of the schema. The program reads every
  plan value through this function, with literal keys, so a test can hold
  them to the defaults file."
  [config & path]
  (when-not (schema-at path)
    (throw (ex-info (str "The plan has no key " (str/join "." path)) {:path path})))
  (get-in config path))

;; Rendering paths and values for messages.

(defn- bare-key? [k]
  (and (string? k) (seq k)
       (every? #(or (Character/isLetterOrDigit (char %)) (#{\- \_} %)) k)))

(def ^:private line-breaks
  "YAML's line breaks, by code point, since a line or paragraph separator
  can't sit in a source file without ending its line there."
  (set (map char [0x0a 0x0d 0x85 0x2028 0x2029])))

(defn line-break?
  "Whether `c` ends a line in YAML as SnakeYAML reads it: a line feed, a
  carriage return, a next line (U+0085), a line separator (U+2028) or a
  paragraph separator (U+2029)."
  [c]
  (contains? line-breaks c))

(defn- needs-escape?
  "Whether `c` can't stand as itself in a one-line double-quoted scalar."
  [c]
  (or (Character/isISOControl (char c)) (line-break? c)))

(defn- double-quoted
  "A string as a YAML double-quoted scalar."
  [s]
  (str "\""
       (apply str (map #(case %
                          \\ "\\\\"
                          \" "\\\""
                          \newline "\\n"
                          \tab "\\t"
                          \return "\\r"
                          \u0000 "\\0"
                          (if (needs-escape? %) (format "\\u%04x" (int %)) %))
                       s))
       "\""))

(defn path-string
  "A path as `limits.updates`, `cut[0].flake` or
  `repositories.\"octo/widgets\".checkout`."
  [path]
  (str/join
   (map-indexed (fn [i segment]
                  (let [dot (when (pos? i) ".")]
                    (cond
                      (integer? segment) (str "[" segment "]")
                      (bare-key? segment) (str dot segment)
                      (string? segment) (str dot (double-quoted segment))
                      :else (str dot segment))))
                path)))

(defn render-value
  "A value as YAML on one line: a string quoted only when YAML needs it,
  and double-quoted with escapes when it holds a control character or a
  line break, null as `null`, and a list or mapping in flow style."
  [v]
  (if (and (string? v) (some needs-escape? v))
    (double-quoted v)
    (str/trim-newline
     (yaml/generate-string v :dumper-options {:flow-style :flow :split-lines false}))))

;; Reading YAML.

(defn- yaml-error
  "SnakeYAML's message on one line, its source excerpts left out."
  [message]
  (->> (str/split-lines (or message ""))
       (remove #(or (str/blank? %) (str/starts-with? % "    ")))
       (map #(-> (str/trim %)
                 (str/replace-first "in 'reader', " "at ")
                 (str/replace #":$" "")))
       (reduce (fn [parts line]
                 (if (and (seq parts) (str/starts-with? line "at "))
                   (conj (pop parts) (str (peek parts) " " line))
                   (conj parts line)))
               [])
       (str/join "; ")))

(defn- walk-node
  "The plain data under a marked node, mappings as maps with their keys as
  written and sequences as vectors, and each node with its path, its start
  and its end; a key's node is marked `:key?`, and a scalar's `:scalar?`.
  `:repeats` holds the path of each mapping that holds a key twice, as a
  merge key can leave it, and `:complex-keys` the start of each key that is
  a mapping or a sequence."
  [node path]
  (let [v (:unmark node)
        here {:path path :start (:start node) :end (:end node)}]
    (cond
      (map? v)
      (let [children (for [[k-node v-node] v
                           :let [k (:unmark k-node)]]
                       [k {:path (conj path k) :key? true :scalar? true :start (:start k-node) :end (:end k-node)}
                        (walk-node v-node (conj path k))])
            complex (for [[k-node _] v :when (coll? (:unmark k-node))] (:start k-node))]
        {:data (into {} (map (fn [[k _ child]] [k (:data child)])) children)
         :nodes (into [here] (mapcat (fn [[_ key-node child]] (cons key-node (:nodes child)))) children)
         :repeats (cond-> (vec (mapcat (comp :repeats #(nth % 2)) children))
                    (< (count (distinct (map first children))) (count children)) (conj path))
         :complex-keys (into (vec complex) (mapcat (comp :complex-keys #(nth % 2))) children)})

      (or (sequential? v) (set? v))
      (let [children (map-indexed (fn [i n] (walk-node n (conj path i))) v)]
        {:data (mapv :data children)
         :nodes (into [here] (mapcat :nodes) children)
         :repeats (vec (mapcat :repeats children))
         :complex-keys (vec (mapcat :complex-keys children))})

      :else {:data v :nodes [(assoc here :scalar? true)] :repeats [] :complex-keys []})))

(defn- plain
  "Parsed YAML as plain data: maps, and sequences as vectors."
  [v]
  (cond
    (map? v) (into {} (map (fn [[k x]] [k (plain x)])) v)
    (or (sequential? v) (set? v)) (mapv plain v)
    :else v))

(defn- comparable
  "`v` with each NaN, which equals nothing, as `::nan`, so that two reads
  of one text compare equal."
  [v]
  (walk/postwalk #(if (and (double? %) (Double/isNaN %)) ::nan %) v))

(defn- offset
  "The `char` offset in `text` of a SnakeYAML mark's index, which counts
  code points."
  [^String text index]
  (try (.offsetByCodePoints text 0 (int index))
       (catch IndexOutOfBoundsException _ (count text))))

(defn- position [{:keys [line column]}]
  (str "line " (inc line) ", column " (inc column)))

(defn- refused-feature
  "The anchor or tag a node starts with, as an error, or nil. An alias is
  its anchor's node again, so it starts with the anchor."
  [^String text {:keys [start path]}]
  (let [i (offset text (:index start))
        what (str (when (seq path) (str (path-string path) " ")) "has ")]
    (when (< i (count text))
      (case (.charAt text i)
        \& (str what "an anchor at " (position start) "; a plan takes no anchors or aliases")
        \! (str what "a tag at " (position start) "; a plan takes no tags")
        nil))))

(def ^:private byte-order-mark (char 0xFEFF))

(defn- text-start
  "The offset where `text`'s content starts: after a byte order mark,
  which SnakeYAML reads as no character of the first line."
  [^String text]
  (if (and (seq text) (= byte-order-mark (.charAt text 0))) 1 0))

(defn- line-and-column
  "The position of `text`'s character at `i`, as `{:line :column}`, both
  counted from 0, each line break ending a line as SnakeYAML's marks count
  them, a carriage return and a line feed together one break."
  [^String text i]
  (loop [j (text-start text), line 0, line-start (text-start text)]
    (if (>= j i)
      {:line line :column (.codePointCount text (int line-start) (int i))}
      (let [c (.charAt text j)]
        (cond
          (and (= \return c) (< (inc j) (count text)) (= \newline (.charAt text (inc j))))
          (recur (+ j 2) (inc line) (+ j 2))
          (line-break? c) (recur (inc j) (inc line) (inc j))
          :else (recur (inc j) line line-start))))))

(defn- next-line-break
  "The offset of the first line break in `text` at or after `i`, or the
  text's length."
  [^String text i]
  (or (some #(when (line-break? (.charAt text %)) %) (range i (count text)))
      (count text)))

(defn- comment-start?
  "Whether the `#` at `i`, outside every scalar, starts a comment, as it
  does at the start of the text or after a space, a tab, a line break, a
  flow indicator or a closing quote."
  [^String text i]
  (or (= i (text-start text))
      (let [p (.charAt text (dec i))]
        (or (contains? #{\space \tab \[ \] \{ \} \, \" \'} p) (line-break? p)))))

(defn- structure-error
  "The first anchor, alias, tag or merge key in `text` outside the spans of
  its scalars `nodes` and its comments, as an error, or nil. A merge key's
  mapping is folded into its parent, and an alias into its anchor's node,
  so neither leaves a node of its own to find."
  [^String text nodes]
  (let [spans (reduce (fn [m {:keys [start end]}]
                        (let [from (offset text (:index start))]
                          (assoc m from (max (get m from from) (offset text (:index end))))))
                      {}
                      (filter :scalar? nodes))
        n (count text)
        at (fn [i what why] (str "has " what " at " (position (line-and-column text i)) "; " why))]
    (loop [i 0]
      (when (< i n)
        (let [span-end (get spans i i)
              c (.charAt text i)]
          (cond
            (> span-end i) (recur span-end)
            (and (= \# c) (comment-start? text i)) (recur (next-line-break text i))
            (= \& c) (at i "an anchor" "a plan takes no anchors or aliases")
            (= \* c) (at i "an alias" "a plan takes no anchors or aliases")
            (= \! c) (at i "a tag" "a plan takes no tags")
            (and (= \< c) (< (inc i) n) (= \< (.charAt text (inc i)))) (at i "a merge key, <<," "a plan takes no merge keys")
            :else (recur (inc i))))))))

(defn parse-yaml
  "Parses `text`, one YAML document, into `{:data :nodes :texts}`, or
  `{:error}`. `:data` is the document with its keys as written, `:nodes`
  each node's path, start and end, and `:texts` each value's source text
  by path, nil for a value that spans lines. A repeated key, a key that is
  a mapping or a list, an anchor, an alias, a tag, a merge key, a second
  document and text that isn't YAML are errors. An empty document is
  `{:data nil}`."
  [^String text]
  (try
    (let [options [:keywords false :allow-duplicate-keys false]
          unmarked (apply yaml/parse-string text options)]
      (if (nil? unmarked)
        {:data nil :nodes [] :texts {}}
        (let [{:keys [data nodes repeats complex-keys]} (walk-node (apply yaml/parse-string text :mark true options) [])
              refused (concat (for [start complex-keys]
                                (str "has a complex key, a mapping or a list, at " (position start)
                                     "; a plan's keys are strings"))
                              (keep #(refused-feature text %) nodes)
                              (for [path repeats]
                                (str (when (seq path) (str (path-string path) " ")) "repeats a key; a plan takes no merge keys")))
              structure (structure-error text nodes)]
          (cond
            (seq refused) {:error (first refused)}
            structure {:error structure}
            (not= (comparable data) (comparable (plain unmarked))) {:error "reads differently through a merge key; a plan takes no merge keys"}
            :else
            {:data data
             :nodes nodes
             :texts (into {}
                          (for [{:keys [path start end key?]} nodes
                                :when (not key?)
                                :let [s (subs text (offset text (:index start)) (offset text (:index end)))]]
                            [path (when-not (some line-break? s) s)]))}))))
    (catch Exception e
      {:error (yaml-error (ex-message e))})))

(defn read-layer
  "Parses a file's text into a layer, `{:source :data :texts}`, or
  `{:error}` naming the file. A layer is a mapping."
  [source text]
  (let [{:keys [data error] :as parsed} (parse-yaml text)]
    (cond
      error {:error (str source ": " error)}
      (not (map? data)) {:error (str source ": must hold a mapping, not " (render-value data))}
      :else (assoc (select-keys parsed [:data :texts]) :source source))))

;; Paths.

(defn absolute-path
  "`path` made absolute against `base`, `~` and a leading `~/` meaning
  `home`, and normalized; nil for a string that is no path, such as one
  holding a NUL."
  [base home path]
  (let [expanded (cond
                   (= "~" path) home
                   (str/starts-with? path "~/") (str home (subs path 1))
                   :else path)]
    (try
      (let [p (Paths/get expanded (make-array String 0))]
        (str (.normalize (if (.isAbsolute p) p (Paths/get base (into-array String [expanded]))))))
      ;; java.nio.file.InvalidPathException, which babashka names only by
      ;; its superclass.
      (catch IllegalArgumentException _ nil))))

(defn parent-dir [path]
  (str (.getParent (Paths/get path (make-array String 0)))))

;; Merging layers.

(defn merge-values
  "Merges `later` over `earlier`: maps key by key, anything else replaced."
  [earlier later]
  (if (and (map? earlier) (map? later))
    (merge-with merge-values earlier later)
    later))

(defn- leaf-paths
  "Each path in `data` to a value that is no map, or an empty map."
  ([data] (leaf-paths data []))
  ([data path]
   (if (and (map? data) (seq data))
     (mapcat (fn [[k v]] (leaf-paths v (conj path k))) data)
     [path])))

(defn merge-layers
  "Merges `layers`, each `{:source :data :texts}`, in order, into
  `{:config :origins :texts}`: each leaf's origin is the last layer that
  set it, as `{:source :rank}`, and each value's source text is the last
  layer's that wrote one at its path."
  [layers]
  {:config (reduce merge-values {} (map :data layers))
   :origins (into {}
                  (for [[rank {:keys [source data]}] (map-indexed vector layers)
                        path (leaf-paths data)]
                    [path {:source source :rank rank}]))
   :texts (into {} (mapcat :texts) layers)})

(defn- prefix? [prefix path]
  (and (<= (count prefix) (count path)) (= prefix (subvec (vec path) 0 (count prefix)))))

(defn origin-of
  "The source of the value at `path`: the layer that set it, else, at the
  nearest ancestor of `path` with any value set at or under it, the last
  layer that set one."
  [origins path]
  (or (:source (get origins path))
      (some (fn [n]
              (let [ancestor (subvec (vec path) 0 n)
                    under (filter #(prefix? ancestor (key %)) origins)]
                (when (seq under)
                  (:source (val (apply max-key (comp :rank val) under))))))
            (range (count path) -1 -1))))

;; Validation against the schema.

(defn- edit-distance [a b]
  (peek
   (reduce (fn [previous [i ca]]
             (reduce (fn [row [j cb]]
                       (conj row (min (inc (peek row))
                                      (inc (nth previous (inc j)))
                                      (+ (nth previous j) (if (= ca cb) 0 1)))))
                     [(inc i)]
                     (map-indexed vector b)))
           (vec (range (inc (count b))))
           (map-indexed vector a))))

(defn nearest
  "The candidate nearest `word` by edit distance."
  [word candidates]
  (when (seq candidates)
    (apply min-key #(edit-distance word %) (sort candidates))))

(defn- lower [s] (some-> s str/lower-case))

(defn- name-char? [c]
  (or (Character/isLetterOrDigit (char c)) (#{\- \_ \.} c)))

(defn- github-name? [s]
  (and (string? s) (seq s) (every? name-char? s) (not (#{"." ".."} s))))

(defn- run-name? [s]
  (and (github-name? s) (not (str/starts-with? s ".")) (not (str/starts-with? s "-"))))

(defn repository-name?
  "Whether `s` is an `owner/name`."
  [s]
  (and (string? s)
       (let [parts (str/split s #"/" -1)]
         (and (= 2 (count parts)) (every? github-name? parts)))))

(defn- input-name? [s]
  (and (string? s) (seq s)
       (let [c (first s)] (or (Character/isLetter (char c)) (= \_ c)))
       (every? #(or (Character/isLetterOrDigit (char %)) (#{\- \_ \'} %)) s)))

(defn relative-directory?
  "Whether `s` is a directory relative to a repository's top, \".\" for
  the top, with no NUL and no empty, \".\" or \"..\" segment."
  [s]
  (and (string? s)
       (not (str/includes? s "\u0000"))
       (or (= "." s)
           (and (seq s)
                (not (str/starts-with? s "/"))
                (every? #(and (seq %) (not (#{"." ".."} %))) (str/split s #"/" -1))))))

(defn- strip-trailing-slash [s]
  (cond-> s (str/ends-with? s "/") (subs 0 (dec (count s)))))

(defn- ignore-path? [s]
  (and (string? s)
       (not= "." (strip-trailing-slash s))
       (relative-directory? (strip-trailing-slash s))))

(defn branch-name?
  "Whether `s` is a valid branch name, by `git check-ref-format --branch`'s
  rules, and not `HEAD`, `FETCH_HEAD` or `ORIG_HEAD`, compared without
  case, since a filesystem that ignores case holds one file for both."
  [s]
  (and (string? s) (seq s)
       (not (#{"@" "head" "fetch_head" "orig_head"} (lower s)))
       (not (str/starts-with? s "-"))
       (not-any? #(or (Character/isISOControl (char %))
                      (Character/isWhitespace (char %))
                      (#{\~ \^ \: \? \* \[ \\} %))
                 s)
       (not-any? #(str/includes? s %) [".." "@{" "//"])
       (not (str/starts-with? s "/"))
       (not-any? #(str/ends-with? s %) ["/" "." ".lock"])
       (not-any? #(or (str/starts-with? % ".") (str/ends-with? % ".lock")) (str/split s #"/"))))

(defn- has-nul?
  "Whether the string `s` holds a NUL, which no path, argument or text git
  or a shell takes can hold."
  [s]
  (str/includes? s (str (char 0))))

(def ^:private string-kinds
  {:run-name [run-name? "a name of letters, digits, \".\", \"_\" and \"-\" that doesn't start with \".\" or \"-\""]
   :repository [repository-name? "an \"owner/name\""]
   :owner [github-name? "an owner's name"]
   :input-name [input-name? "a flake input's name"]
   :directory [relative-directory? "a directory relative to the repository's top, \".\" for the top"]
   :ignore-path [ignore-path? "a path relative to the repository's top"]
   :path [#(and (string? %) (seq %) (not (str/includes? % "\u0000"))) "a path"]
   :branch [branch-name? "a branch name"]
   :command [#(and (string? %) (not (str/blank? %)) (not (has-nul? %))) "a command"]
   :flakes [#(or (= "discover" %) (and (vector? %) (every? relative-directory? %) (apply distinct? "" %)))
            "\"discover\" or a list of distinct directories relative to the repository's top"]})

(defn- wrong
  "An error: the value at `path` isn't `expected`."
  [path expected v]
  [{:path path :expected expected :value v}])

(defn- check-string [spec v path]
  (let [[ok? expected] (string-kinds (:kind spec))]
    (when-not (ok? v) (wrong path expected v))))

(defn- check-template [spec v path]
  (if (or (not (string? v)) (has-nul? v))
    (wrong path "a template" v)
    (let [parsed (template/parse v)]
      (if (:error parsed)
        [{:path path :message (str "isn't a template: " (:error parsed))}]
        (when-let [unknown (seq (remove (:fields spec) (template/fields parsed)))]
          [{:path path
            :message (str "names " (str/join ", " (map #(str "{" % "}") unknown))
                          "; its fields are " (str/join ", " (map #(str "{" % "}") (sort (:fields spec)))))}])))))

(defn- identity-of
  "What two values of `spec` are compared by: repository and owner names
  without case, and ignored paths without a trailing slash."
  [spec v]
  (case (:kind spec)
    (:repository :owner) (if (string? v) (lower v) v)
    :ignore-path (if (string? v) (strip-trailing-slash v) v)
    :record (if (map? v) (into {} (map (fn [[k x]] [k (identity-of (get-in spec [:keys k]) x)])) v) v)
    v))

(defn- repeats
  "The groups of `values` that are one under `spec`'s identity, each of two
  or more."
  [spec values]
  (filter #(< 1 (count %)) (vals (group-by #(identity-of spec %) values))))

(defn check-value
  "Each way `v`, at `path`, departs from `spec`, as `{:path :message}` or
  `{:path :expected :value}`."
  [spec v path]
  (cond
    (and (nil? v) (:nullable spec)) nil
    (nil? v) [{:path path :message "must be set, not null"}]
    :else
    (case (:kind spec)
      :record
      (if-not (map? v)
        (wrong path "a mapping" v)
        (concat
         (for [k (sort-by str (keys v)) :when (not (contains? (:keys spec) k))]
           {:path (conj path k)
            :message (str "is no plan key; the nearest is "
                          (path-string (conj path (nearest (str k) (keys (:keys spec))))))})
         (for [k (sort (keys (:keys spec))) :when (not (contains? v k))]
           {:path (conj path k) :message "is missing"})
         (mapcat (fn [[k sub]] (when (contains? v k) (check-value sub (get v k) (conj path k))))
                 (sort-by key (:keys spec)))))

      :map-of
      (if-not (map? v)
        (wrong path "a mapping" v)
        (concat
         (for [group (repeats (:key spec) (keys v))]
           {:path path
            :message (str "names " (str/join " and " (map render-value (sort group)))
                          ", one key: names compare without case")})
         (mapcat (fn [[k sub-v]]
                   (concat (map #(assoc % :key? true) (check-string (:key spec) k (conj path k)))
                           (check-value (:val spec) sub-v (conj path k))))
                 (sort-by (comp str key) v))))

      :list
      (cond
        (not (vector? v)) (wrong path "a list" v)
        (and (:non-empty spec) (empty? v))
        [{:path path :message (if (:nullable spec) "must be null or a list of one or more" "must list one or more")}]
        :else (concat
               (mapcat (fn [[i item]] (check-value (:item spec) item (conj path i)))
                       (map-indexed vector v))
               (when (:distinct spec)
                 (for [group (repeats (:item spec) v)]
                   {:path path
                    :message (str "names " (render-value (first group)) " " (count group) " times"
                                  (when (#{:repository :owner} (:kind (:item spec))) ", names compared without case"))}))))

      :enum
      (when-not (some #{v} (:values spec))
        (wrong path (str "one of " (str/join ", " (map render-value (:values spec)))) v))

      :positive-integer
      (when-not (and (integer? v) (pos? v))
        (wrong path "a positive integer" v))

      :template (check-template spec v path)

      (check-string spec v path))))

;; Reading a valid plan.

(defn manifest
  "The manifest: each repository's `owner/name` to its `checkout` and
  `default-branch`."
  [config]
  (value config "repositories"))

(defn- by-repository
  "The value `m` holds for `repo`, its keys compared without case."
  [m repo]
  (some (fn [[k v]] (when (= (lower k) (lower repo)) v)) m))

(defn manifest-repository
  "The manifest's `owner/name` for `repo`, compared without case, or nil."
  [config repo]
  (some #(when (= (lower repo) (lower %)) %) (keys (manifest config))))

(defn rewrite
  "The rename `rewrite-inputs` gives `repo`, as `{:renamed-from :repository
  :input-names}`, `:repository` spelt as the manifest spells it, or nil."
  [config repo]
  (some (fn [[old entry]]
          (when (= (lower old) (lower repo))
            {:renamed-from old
             :repository (or (manifest-repository config (get entry "repository")) (get entry "repository"))
             :input-names (get entry "input-names")}))
        (value config "rewrite-inputs")))

(defn edge-repository
  "The manifest's repository an input names, after `rewrite-inputs`, when
  the `inputs` predicate takes it, as `{:repository}`, with `:renamed-from`
  for a renamed one; else nil. `input` is `{:type :repository}`, as
  `nix-flake-bump-cascade.flake-ref/repository` reads it."
  [config {:keys [type repository]}]
  (let [renamed (rewrite config repository)
        listed (manifest-repository config (or (:repository renamed) repository))
        owners (value config "inputs" "owners")
        include (value config "inputs" "include")
        named-in (fn [names] (some #(= (lower listed) (lower %)) names))]
    (when (and listed
               (some #{type} (value config "inputs" "types"))
               (or (nil? owners) (some #(= (lower (first (str/split listed #"/"))) (lower %)) owners))
               (or (nil? include) (named-in include))
               (not (named-in (value config "inputs" "exclude"))))
      (cond-> {:repository listed}
        renamed (assoc :renamed-from (:renamed-from renamed))))))

(defn ignored-path?
  "Whether `path`, relative to a repository's top, is one of the plan's
  `ignore-paths` or under one."
  [config path]
  (boolean
   (some #(let [p (strip-trailing-slash %)]
            (or (= p path) (str/starts-with? path (str p "/"))))
         (value config "ignore-paths"))))

(defn flake-directories
  "A repository's flake directories: \"discover\" or a list."
  [config repo]
  (or (by-repository (value config "flakes" "repositories") repo) (value config "flakes" "default")))

(defn skipped-flakes
  "The directories `discover` leaves out of a repository."
  [config repo]
  (or (by-repository (value config "skip-flakes" "repositories") repo) (value config "skip-flakes" "default")))

(defn check-command
  "The command run in each flake directory of a repository's step."
  [config repo]
  (or (by-repository (value config "check" "repositories") repo) (value config "check" "default")))

;; A step's branch.

(defn- branch-safe
  "`s` with each character a branch name shouldn't hold as \"-\"."
  [s]
  (apply str (map #(if (or (Character/isLetterOrDigit (char %)) (#{\- \_ \.} %)) % \-) s)))

(defn- dir-label [dir]
  (if (= "." dir) "root" (branch-safe dir)))

(defn branch-fields
  "The branch template's fields for `step`, `{:repository :number :dirs
  :inputs}`."
  [config {:keys [number dirs inputs]}]
  {"name" (value config "name")
   "step" (str number)
   "dirs" (str/join "-" (map dir-label dirs))
   "inputs" (str/join "-" (map branch-safe inputs))})

(defn step-branch
  "The branch of `step`, rendered from the plan's template."
  [config step]
  (template/render (template/parse (value config "pull-request" "branch")) (branch-fields config step)))

(defn- default-branch-clash
  "How `branch` clashes with the default branch `default`, compared without
  case, or nil, and nil for a nil `default`: as the same branch, as one git
  can't hold beside it, one inside the other's name, or as a name git reads
  as the default branch, `heads/<default>`."
  [branch default]
  (when default
    (let [b (lower branch), d (lower default)]
      (cond
        (= b d) "its repository's default branch"
        (or (str/starts-with? b (str d "/")) (str/starts-with? d (str b "/")))
        (str "which git can't hold beside its repository's default branch, " (render-value default))
        (= b (str "heads/" d)) (str "which git reads as its repository's default branch, " (render-value default))))))

(defn- ref-name-clash
  "How `branch`, compared without case, reads to git as another ref's
  name, or nil: one starting with `refs/` as a full ref name, and one
  starting with `heads/`, `tags/` or `remotes/` as a name under `refs/`."
  [branch]
  (let [b (lower branch)]
    (cond
      (str/starts-with? b "refs/") "which git reads as a full ref name"
      (some #(str/starts-with? b %) ["heads/" "tags/" "remotes/"]) "which git can read as a ref under refs/")))

(defn check-step-branches
  "Each step whose rendered branch isn't a valid branch name, clashes with
  its repository's default branch, or is another step's of its repository,
  each compared without case, as `{:path :message}`."
  [config steps]
  (let [branches (map (fn [step] [step (step-branch config step)]) steps)]
    (concat
     (for [[{:keys [id]} branch] branches :when (not (branch-name? branch))]
       {:path ["pull-request" "branch"]
        :message (str "gives step " id " the branch " (render-value branch) ", which isn't a valid branch name")})
     (for [[{:keys [id repository]} branch] branches
           :let [clash (or (default-branch-clash branch (get (by-repository (manifest config) repository) "default-branch"))
                           (ref-name-clash branch))]
           :when clash]
       {:path ["pull-request" "branch"]
        :message (str "gives step " id " the branch " (render-value branch) ", " clash)})
     (for [group (vals (group-by (fn [[step branch]] [(lower (:repository step)) (lower branch)]) branches))
           :when (< 1 (count group))]
       {:path ["pull-request" "branch"]
        :message (str "gives steps " (str/join " and " (map (comp :id first) group))
                      " one branch, " (render-value (second (first group))))}))))

;; Validation across keys, on a plan that passes the schema.

(defn check-references
  "Each key that names a repository the manifest lacks, and each other
  way the plan's keys disagree, as `{:path :message}`; `:blame :plan` marks
  an error the plan file is to fix wherever its value came from."
  [config]
  (let [listed? #(manifest-repository config %)
        unlisted (fn [path repo]
                   (when-not (listed? repo)
                     [{:path path :message (str "names " (render-value repo) ", which the manifest doesn't list")}]))
        rewrites (value config "rewrite-inputs")
        renamed? (fn [repo] (some #(= (lower repo) (lower %)) (keys rewrites)))]
    (concat
     (when (nil? (value config "name"))
       [{:path ["name"] :message "must be set: it names the run's state folder" :blame :plan}])
     (when (empty? (manifest config))
       [{:path ["repositories"] :message "must list a repository, inline or through repositories-from" :blame :plan}])
     (let [checkouts (sort (for [[repo entry] (manifest config)] [repo (lower (get entry "checkout"))]))]
       (for [[repo checkout] checkouts
             [other other-checkout] checkouts
             :when (not= repo other)
             :let [same? (= checkout other-checkout)
                   inside? (str/starts-with? checkout (str (strip-trailing-slash other-checkout) "/"))]
             :when (or (and same? (pos? (compare repo other))) inside?)]
         {:path ["repositories" repo "checkout"]
          :message (str (if same? "is also the checkout of " "is inside the checkout of ") other
                        "; checkouts compare without case")}))
     (for [[k overrides] [["flakes" (value config "flakes" "repositories")]
                          ["skip-flakes" (value config "skip-flakes" "repositories")]
                          ["check" (value config "check" "repositories")]]
           repo (sort (keys overrides))
           e (unlisted [k "repositories" repo] repo)]
       e)
     (for [[i entry] (map-indexed vector (value config "cut"))
           k ["flake" "input"]
           e (unlisted ["cut" i k] (get entry k))]
       e)
     (for [k ["include" "exclude"]
           [i repo] (map-indexed vector (get (value config "inputs") k))
           e (unlisted ["inputs" k i] repo)]
       e)
     (for [[old entry] (sort-by key rewrites)
           :let [new (get entry "repository")
                 path ["rewrite-inputs" old]
                 names (get entry "input-names")]
           e (concat
              (when (listed? old)
                [{:path path :message "is in the manifest; a renamed repository's old name isn't"}])
              (unlisted (conj path "repository") new)
              (when (= (lower old) (lower new))
                [{:path (conj path "repository") :message "names its own repository; names compare without case"}])
              (when (and (not= (lower old) (lower new)) (renamed? new))
                [{:path (conj path "repository")
                  :message (str "names " (render-value new) ", which is renamed again; name the last name")}])
              (for [[from to] (sort-by key names) :when (= from to)]
                {:path (conj path "input-names" from) :message "names its own input"})
              (for [group (repeats {:kind :input-name} (vals names)) :when (seq group)]
                {:path (conj path "input-names")
                 :message (str "renames " (count group) " inputs to " (render-value (first group)))}))]
       e))))

;; The effective plan.

(defn manifest-file
  "The path of the manifest file a plan layer names, or nil."
  [plan-layer plan-dir home]
  (let [from (get-in plan-layer [:data "repositories-from"])]
    (when (and (string? from) (seq from))
      (absolute-path plan-dir home from))))

(defn- resolve-checkouts
  "A manifest with each checkout that is a path made absolute against
  `dir`; validation refuses any other."
  [repositories dir home]
  (if (map? repositories)
    (into {}
          (map (fn [[repo entry]]
                 [repo (if (and (map? entry) (string? (get entry "checkout")) (seq (get entry "checkout")))
                         (update entry "checkout" #(or (absolute-path dir home %) %))
                         entry)]))
          repositories)
    repositories))

(defn- format-error
  "An error as a line naming its file and key, a value shown as its file
  wrote it."
  [origins texts plan-source {:keys [path message expected blame key?] :as error}]
  (str (if (= :plan blame) plan-source (or (origin-of origins path) plan-source))
       ": " (path-string path) " "
       (if expected
         (str "must be " expected ", not " (or (when-not key? (get texts path)) (render-value (:value error))))
         message)))

(defn effective-plan
  "The plan, merged over the defaults and validated, as `{:config :origins
  :texts}`, or `{:errors [line ...]}`, each naming its file and key.
  `defaults`, `plan` and `manifest` are layers from `read-layer`, `manifest`
  nil when the plan names no manifest file; `plan-path` is absolute."
  [{:keys [defaults plan manifest plan-path home]}]
  (let [plan-dir (parent-dir plan-path)
        plan-data (:data plan)
        both? (and (some? (get plan-data "repositories-from"))
                   (contains? plan-data "repositories")
                   (not= {} (get plan-data "repositories")))]
    (cond
      (:error defaults) {:errors [(:error defaults)]}
      (:error plan) {:errors [(:error plan)]}
      both? {:errors [(str (:source plan) ": repositories and repositories-from are both set; give one")]}
      (:error manifest) {:errors [(:error manifest)]}
      :else
      (let [plan-layer (update plan :data #(cond-> %
                                             (map? (get % "repositories"))
                                             (update "repositories" resolve-checkouts plan-dir home)))
            manifest-layer (when manifest
                             {:source (:source manifest)
                              :data {"repositories" (resolve-checkouts (:data manifest)
                                                                       (parent-dir (:path manifest))
                                                                       home)}
                              :texts (update-keys (:texts manifest) #(into ["repositories"] %))})
            {:keys [config origins texts]} (merge-layers (remove nil? [defaults plan-layer manifest-layer]))
            cwd (get-in config ["merge" "cwd"])
            config (cond-> config
                     (and (string? cwd) (seq cwd)) (assoc-in ["merge" "cwd"] (or (absolute-path plan-dir home cwd) cwd)))
            schema-errors (check-value schema config [])
            errors (if (seq schema-errors) schema-errors (check-references config))]
        (if (seq errors)
          {:errors (mapv #(format-error origins texts (:source plan) %) errors)}
          {:config config :origins origins :texts texts})))))

;; Showing the effective plan.

(defn show-config
  "The effective plan as YAML, each value with the file it came from in a
  comment."
  [{:keys [config origins]}]
  (letfn [(lines [m path indent]
            (mapcat (fn [k]
                      (let [v (get m k)
                            p (conj path k)
                            head (str indent (render-value k) ":")]
                        (if (and (map? v) (seq v))
                          (cons head (lines v p (str indent "  ")))
                          [(str head " " (render-value v) "  # " (origin-of origins p))])))
                    (sort-by str (keys m))))]
    (str (str/join "\n" (lines config [] "")) "\n")))
