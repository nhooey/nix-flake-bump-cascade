(ns nix-flake-bump-cascade.harness.flake-nix
  "A world's `flake.nix` files, written from a table's inputs. Each input
  is a `git+ssh://git@github.com/<owner>/<name>` reference, which the
  world's git configuration redirects to a bare repository, so real Nix
  locks it offline. Pure."
  (:require
   [clojure.string :as str])
  (:import
   (java.net URLEncoder)
   (java.nio.charset StandardCharsets)))

;; An input is either `{:follows "a/b"}`, following the input at that
;; path from the root, or `{:repository "owner/name"}`, with an optional
;; `:ref`, `:dir`, `:url`, `:external` (a repository outside the forge),
;; `:flake false` (an input that isn't a flake) and `:inputs`, a map of
;; its own input name to `{:follows "a/b"}`. A table names one as
;; `"owner/name"` or as such a map.

(def github-ssh
  "The start of the URL every input of a world names."
  "ssh://git@github.com/")

(defn input
  "The input `x` names, a repository string or a map, with its defaults
  filled in: type `git`, and the URL GitHub's SSH remote has. Throws on
  another type: no world's Nix can fetch a `github:` input, so a lock of
  that type is written by hand."
  [x]
  (let [spec (if (string? x) {:repository x} x)]
    (cond
      (:follows spec) spec
      (not (contains? #{nil "git"} (:type spec)))
      (throw (ex-info (str "a world's inputs are git+ssh, not " (:type spec) ": " (:repository spec)) {:spec spec}))
      :else (merge {:type "git" :url (str github-ssh (:repository spec))} spec))))

(defn- query [pairs]
  (let [present (filter second pairs)]
    (when (seq present)
      (str "?" (str/join "&" (map (fn [[k v]]
                                    (str k "=" (URLEncoder/encode (str v) StandardCharsets/UTF_8)))
                                  present))))))

(defn url
  "The flake reference `flake.nix` gives for `spec`, such as
  `git+ssh://git@github.com/o/n?ref=main&dir=sub`."
  [spec]
  (let [{:keys [ref dir url]} (input spec)]
    (str "git+" url (query [["ref" ref] ["dir" dir]]))))

(defn- nix-string
  "`s` as a Nix string literal."
  [s]
  (str "\"" (str/escape s {\" "\\\"" \\ "\\\\" \$ "\\$" \newline "\\n"}) "\""))

(defn write
  "A `flake.nix` described by `description`, declaring `inputs`, a map of
  input name to an input as `input` takes it, sorted by name, with empty
  outputs."
  [description inputs]
  (let [line (fn [path value] (str "    " (str/join "." path) " = " value ";\n"))
        lines (mapcat (fn [[n x]]
                        (let [spec (input x)
                              n (nix-string n)]
                          (if (:follows spec)
                            [(line [n "follows"] (nix-string (:follows spec)))]
                            (concat [(line [n "url"] (nix-string (url spec)))]
                                    (when (false? (:flake spec)) [(line [n "flake"] "false")])
                                    (map (fn [[s {:keys [follows]}]]
                                           (line [n "inputs" (nix-string s) "follows"] (nix-string follows)))
                                         (sort-by key (:inputs spec)))))))
                      (sort-by key inputs))]
    (str "{\n"
         "  description = " (nix-string description) ";\n"
         (when (seq lines) (str "  inputs = {\n" (str/join lines) "  };\n"))
         "  outputs = _: { };\n"
         "}\n")))
