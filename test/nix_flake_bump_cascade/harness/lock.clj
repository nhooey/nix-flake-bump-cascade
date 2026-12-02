(ns nix-flake-bump-cascade.harness.lock
  "`flake.lock` files as data: read from the text Nix writes, and written
  for a hand-made lock, such as one of `type: github`, which no world's
  Nix can fetch. Pure."
  (:require
   [clojure.data.json :as json]))

(def empty-lock
  "The lock Nix writes for a flake without inputs."
  {"nodes" {"root" {}} "root" "root" "version" 7})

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
