(ns nix-flake-bump-cascade.flake-ref
  "Reads a lock's input reference, the `original` or `locked` attribute set
  of a `flake.lock` node, into the GitHub repository it names."
  (:require [clojure.string :as str])
  (:import (java.net URI URISyntaxException URLDecoder)))

(def ^:private github-host "github.com")

(defn- query-params
  "The query of a parsed URI as a map, each name and value decoded."
  [^URI uri]
  (let [query (.getRawQuery uri)]
    (if (str/blank? query)
      {}
      (into {}
            (for [pair (str/split query #"&")
                  :let [[k v] (str/split pair #"=" 2)]]
              [(URLDecoder/decode ^String k "UTF-8") (URLDecoder/decode ^String (or v "") "UTF-8")])))))

(defn- short-ref
  "A ref as a `github` input gives it, `refs/heads/` or `refs/tags/` dropped."
  [ref]
  (some (fn [prefix]
          (when (and ref (str/starts-with? ref prefix)) (subs ref (count prefix))))
        ["refs/heads/" "refs/tags/" ""]))

(defn- directory
  "A flake's directory as the plan names it, its empty and \".\" segments
  dropped, such as a leading \"./\" or a trailing \"/\": \".\" for the top."
  [dir]
  (let [segments (remove #{"" "."} (str/split (str dir) #"/"))]
    (if (empty? segments) "." (str/join "/" segments))))

(defn- owner-and-name
  "The `owner/name` of a URL path `/owner/name` or `/owner/name.git`, a
  trailing `/` allowed, or nil."
  [path]
  (let [segments (str/split (str/replace (or path "") #"/$" "") #"/" -1)]
    (when (and (= 3 (count segments)) (= "" (first segments)))
      (let [[_ owner name] segments
            name (cond-> name (str/ends-with? name ".git") (subs 0 (- (count name) 4)))]
        (when (and (seq owner) (seq name))
          (str owner "/" name))))))

(defn parse-git-url
  "Parses a `git` input's URL, such as `ssh://git@github.com/octo/widgets`
  or `https://github.com/octo/widgets.git?ref=main&dir=sub`, into
  `{:repository :ref :dir}`, or nil for a URL that names no GitHub
  repository."
  [url]
  (let [url (cond-> (str url) (str/starts-with? (str/lower-case (str url)) "git+") (subs 4))
        uri (try (URI. url) (catch URISyntaxException _ nil))]
    (when (and uri
               (#{"ssh" "https" "http" "git"} (some-> (.getScheme uri) str/lower-case))
               (= github-host (some-> (.getHost uri) str/lower-case)))
      (when-let [repository (owner-and-name (.getPath uri))]
        (let [params (query-params uri)]
          {:repository repository
           :ref (short-ref (get params "ref"))
           :dir (get params "dir")})))))

(defn repository
  "The GitHub repository a lock reference names, as
  `{:type :repository :ref :dir}`, or nil when it names none.
  A `github` reference gives its `owner`, `repo`, `ref` and `dir`; a `git`
  one gives the same from its URL, the reference's own `ref` and `dir`
  taking precedence over the URL's query. `:dir` is \".\" for the top."
  [{:strs [type owner repo host url ref dir]}]
  (case type
    "github" (when (and (seq owner) (seq repo)
                        (or (nil? host) (= github-host (str/lower-case host))))
               {:type "github" :repository (str owner "/" repo) :ref (short-ref ref) :dir (directory dir)})
    "git" (when-let [parsed (parse-git-url url)]
            {:type "git"
             :repository (:repository parsed)
             :ref (or (short-ref ref) (:ref parsed))
             :dir (directory (or dir (:dir parsed)))})
    nil))
