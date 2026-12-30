;; Synchronize matching GitHub `:git/sha` coordinates in a Clojure `deps.edn`
;; file using round-trip AST rewriting via `rewrite-clj.zip`, preserving all
;; comments, reader discards, whitespace, and unrelated formatting.
;;
;; Reads a JSON object on stdin mapping lowercased `"owner/repo"` keys to
;; objects containing `"rev"` (target Git SHA string). Writes the updated
;; `deps.edn` only when at least one `:git/sha` value changed, and prints a
;; deterministic JSON summary to stdout:
;;   {"changed": bool, "updated": [{"lib": ..., "repository": ..., "old_sha": ..., "new_sha": ...}]}

(ns sync-clj-git-deps
  (:require [cheshire.core :as json]
            [clojure.string :as str]
            [rewrite-clj.zip :as z])
  (:import (java.net URI)))

(def ^:private github-host "github.com")
(def ^:private alias-dep-keys #{:extra-deps :replace-deps :override-deps})
(def ^:private allowed-schemes #{"ssh" "https" "http" "git"})
(def ^:private scp-pattern #"^(?:[^@\s]+@)?([A-Za-z0-9.-]+):([^/\s]+)/([^/\s]+?)(?:\.git)?/?$")

(defn- normalize-repo-pair [owner repo]
  (let [trimmed-repo (str/replace (or repo "") #"\.git$" "")]
    (when (and (not (str/blank? owner))
               (not (str/blank? trimmed-repo))
               (not (str/includes? owner "/"))
               (not (str/includes? trimmed-repo "/")))
      (str (str/lower-case owner) "/" (str/lower-case trimmed-repo)))))

(defn parse-github-repo-from-url
  "Extract a lowercased `owner/repo` string from a GitHub Git URL, or nil."
  [raw-url]
  (when (string? raw-url)
    (if-let [[_ host owner repo] (re-matches scp-pattern raw-url)]
      (when (= github-host (str/lower-case host))
        (normalize-repo-pair owner repo))
      (let [stripped (if (str/starts-with? (str/lower-case raw-url) "git+")
                       (subs raw-url 4)
                       raw-url)]
        (try
          (let [uri (URI. stripped)
                scheme (some-> (.getScheme uri) str/lower-case)
                host (some-> (.getHost uri) str/lower-case)
                path (or (.getPath uri) "")
                trimmed (if (str/ends-with? path "/")
                          (subs path 0 (dec (count path)))
                          path)
                parts (str/split trimmed #"/")]
            (when (and (contains? allowed-schemes scheme)
                       (= github-host host)
                       (= 3 (count parts))
                       (str/blank? (first parts)))
              (normalize-repo-pair (second parts) (nth parts 2))))
          (catch Exception _
            nil))))))

(defn parse-github-repo-from-lib
  "Infer a lowercased `owner/repo` string from an `io.github.<owner>/<repo>` symbol, or nil."
  [lib-sym]
  (when (symbol? lib-sym)
    (let [ns-name (namespace lib-sym)
          repo-name (name lib-sym)]
      (when (and ns-name (str/starts-with? ns-name "io.github."))
        (normalize-repo-pair (subs ns-name (count "io.github.")) repo-name)))))

(defn- safe-sexpr [loc]
  (when (and loc (z/sexpr-able? loc))
    (z/sexpr loc)))

(defn- update-map-entries
  "Walk each `[key-loc val-loc]` pair in `map-loc`, applying `(val-fn key-sexpr val-loc)`
   which must return `[new-val-loc change-vec]`. Preserves all whitespace and comments."
  [map-loc val-fn]
  (if-not (and map-loc (z/map? map-loc))
    [map-loc []]
    (if-let [first-key (z/down map-loc)]
      (loop [k-loc first-key
             changes []]
        (let [v-loc (z/right k-loc)]
          (if-not v-loc
            [(z/up k-loc) changes]
            (let [[new-v-loc new-changes] (val-fn (safe-sexpr k-loc) v-loc)
                  all-changes (into changes new-changes)
                  next-k (z/right new-v-loc)]
              (if next-k
                (recur next-k all-changes)
                [(z/up new-v-loc) all-changes])))))
      [map-loc []])))

(defn- read-coord-meta
  "Return `{:has-git-url bool :git-url string-or-nil :git-sha string-or-nil}` from a coord map zipper."
  [coord-loc]
  (if-not (and coord-loc (z/map? coord-loc))
    {:has-git-url false :git-url nil :git-sha nil}
    (if-let [first-key (z/down coord-loc)]
      (loop [k-loc first-key
             acc {:has-git-url false :git-url nil :git-sha nil}]
        (let [v-loc (z/right k-loc)]
          (if-not v-loc
            acc
            (let [k (safe-sexpr k-loc)
                  v (safe-sexpr v-loc)
                  next-acc (cond
                             (= :git/url k) (assoc acc :has-git-url true :git-url v)
                             (= :git/sha k) (assoc acc :git-sha v)
                             :else acc)
                  next-k (z/right v-loc)]
              (if next-k
                (recur next-k next-acc)
                next-acc)))))
      {:has-git-url false :git-url nil :git-sha nil})))

(defn- update-coord-loc [lib-sym coord-loc updates]
  (let [{:keys [has-git-url git-url git-sha]} (read-coord-meta coord-loc)
        repo (if has-git-url
               (parse-github-repo-from-url git-url)
               (parse-github-repo-from-lib lib-sym))
        target (when repo (get updates repo))
        new-sha (when (map? target) (get target "rev"))]
    (if (and repo
             (string? git-sha)
             (string? new-sha)
             (not (str/blank? new-sha))
             (not= git-sha new-sha))
      (update-map-entries
       coord-loc
       (fn [k v-loc]
         (if (and (= :git/sha k) (string? (safe-sexpr v-loc)))
           [(z/replace v-loc new-sha)
            [{:lib (str lib-sym)
              :repository repo
              :old_sha git-sha
              :new_sha new-sha}]]
           [v-loc []])))
      [coord-loc []])))

(defn- update-dep-map [dep-map-loc updates]
  (update-map-entries
   dep-map-loc
   (fn [lib-sym coord-loc]
     (if (symbol? lib-sym)
       (update-coord-loc lib-sym coord-loc updates)
       [coord-loc []]))))

(defn- update-alias-entry [alias-loc updates]
  (update-map-entries
   alias-loc
   (fn [k v-loc]
     (if (contains? alias-dep-keys k)
       (update-dep-map v-loc updates)
       [v-loc []]))))

(defn- update-aliases-map [aliases-loc updates]
  (update-map-entries
   aliases-loc
   (fn [_alias-key alias-loc]
     (update-alias-entry alias-loc updates))))

(defn sync-deps-edn-string
  "Pure round-trip rewrite of `deps.edn` text. Returns `{:text string :changed bool :updated vec}`."
  [text updates]
  (if (or (empty? updates) (not (string? text)))
    {:text text :changed false :updated []}
    (if-let [root-loc (z/of-string text)]
      (let [[new-root-loc changes]
            (update-map-entries
             root-loc
             (fn [k v-loc]
               (cond
                 (= :deps k) (update-dep-map v-loc updates)
                 (= :aliases k) (update-aliases-map v-loc updates)
                 :else [v-loc []])))]
        (if (seq changes)
          {:text (z/root-string new-root-loc)
           :changed true
           :updated changes}
          {:text text
           :changed false
           :updated []}))
      {:text text :changed false :updated []})))

(defn- normalize-updates [raw-updates]
  (if-not (map? raw-updates)
    {}
    (reduce-kv (fn [acc k v]
                 (if (string? k)
                   (assoc acc (str/lower-case k) v)
                   acc))
               {}
               raw-updates)))

(defn- usage []
  (binding [*out* *err*]
    (println "Usage: bb scripts/sync-clj-git-deps.bb <path-to-deps.edn> < updates.json")))

(defn -main [& args]
  (if (not= 1 (count args))
    (do (usage)
        (System/exit 2))
    (try
      (let [path (first args)
            raw-input (slurp *in*)
            parsed-updates (if (str/blank? raw-input)
                             {}
                             (json/parse-string raw-input false))
            updates (normalize-updates parsed-updates)
            original (slurp path)
            {:keys [text changed updated]} (sync-deps-edn-string original updates)]
        (when changed
          (spit path text))
        (println (json/generate-string {:changed changed :updated updated})))
      (catch Exception ex
        (binding [*out* *err*]
          (println (str "sync-clj-git-deps: " (.getMessage ex))))
        (System/exit 1)))))

(when (= *file* (System/getProperty "babashka.file"))
  (apply -main *command-line-args*))
