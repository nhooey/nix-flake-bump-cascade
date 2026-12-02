(ns nix-flake-bump-cascade.lock
  "A `flake.lock`, parsed from JSON with string keys, read as Nix writes it.

  Nix names each node by its input's name, depth first, and gives a later
  node of a name taken already a `_2`, `_3`, ... suffix, so the root's own
  input `gears` can be the node `gears_2` while a transitive `gears` holds
  the bare key. An input maps its name to a node key, or, for a `follows`,
  to a path of input names from the root, which names another input's node
  and is never read as a node of its own. Every read here goes through the
  inputs, never `nodes[<input name>]`."
  (:require [nix-flake-bump-cascade.flake-ref :as flake-ref]))

(defn root-key
  "The key of the lock's root node."
  [lock]
  (get lock "root" "root"))

(defn node
  "The node at `key`."
  [lock key]
  (get-in lock ["nodes" key]))

(defn- node-inputs [lock key]
  (get (node lock key) "inputs"))

(defn non-flake?
  "Whether a node is an input with `flake = false`, which Nix writes as
  `\"flake\": false` on the node: its repository's whole source tree, not
  one flake."
  [n]
  (false? (get n "flake")))

(defn reference
  "The GitHub repository a node names, as `flake-ref/repository` reads it
  from the node's `original`, or from its `locked` when the `original`
  names none, as an `indirect` input's does."
  [n]
  (or (flake-ref/repository (get n "original"))
      (flake-ref/repository (get n "locked"))))

(defn locked-rev
  "The revision a node is locked at."
  [n]
  (get-in n ["locked" "rev"]))

(defn pinned-rev
  "The revision a node's `original` names, which pins the input to it, or
  nil."
  [n]
  (get-in n ["original" "rev"]))

(defn problems
  "What makes `lock` one this namespace can't read, as messages: its nodes
  must be an object holding its root, each node an object, each node's
  inputs an object mapping a name to a node key or a `follows` path of
  names, and each node key one of its nodes."
  [lock]
  (let [nodes (when (map? lock) (get lock "nodes"))
        input-value? #(or (string? %) (and (sequential? %) (every? string? %)))]
    (cond
      (not (map? lock)) ["isn't an object"]
      (not (map? nodes)) ["has no nodes object"]
      (not (string? (root-key lock))) ["names no root node"]
      (not (map? (get nodes (root-key lock)))) [(str "lacks its root node " (root-key lock))]
      :else (concat
             (for [[k n] (sort-by key nodes)
                   :let [inputs (when (map? n) (get n "inputs"))]
                   :when (not (and (map? n)
                                   (or (nil? inputs)
                                       (and (map? inputs) (every? input-value? (vals inputs))))))]
               (str "node " k " isn't an object whose inputs map each name to a node key or a follows path"))
             (for [[k n] (sort-by key nodes)
                   :let [inputs (when (map? n) (get n "inputs"))]
                   :when (map? inputs)
                   [input-name v] (sort-by key inputs)
                   :when (and (string? v) (not (contains? nodes v)))]
               (str "node " k "'s input " input-name " names the node " v ", which the lock lacks"))))))

(defn direct-inputs
  "The root's own inputs, by name: each one the root maps to a node key,
  as `{:name :key :node}`. An input the root maps to a `follows` path is
  another input's node, which only that input's update moves, so it is
  none of these."
  [lock]
  (let [root (root-key lock)]
    (for [[input-name v] (sort-by key (node-inputs lock root))
          :when (string? v)]
      {:name input-name :key v :node (node lock v)})))

(defn transitive-nodes
  "Each node below the root's own inputs, depth first: each a node owns
  through an input naming a node key, `follows` paths left out as the
  references they are, as `{:key :path :parent}`, `:path` the input names
  from the root and `:parent` the key of the node owning it. A node reached
  twice is given once, at its first path."
  [lock]
  (let [root (root-key lock)
        children (fn [{:keys [key path]}]
                   (for [[input-name v] (sort-by first (node-inputs lock key))
                         :when (string? v)]
                     {:key v :path (conj path input-name) :parent key}))]
    (loop [stack (vec (reverse (children {:key root :path []})))
           seen #{root}
           found []]
      (if-let [{:keys [key] :as entry} (peek stack)]
        (if (contains? seen key)
          (recur (pop stack) seen found)
          (recur (into (pop stack) (reverse (children entry)))
                 (conj seen key)
                 (cond-> found (not= root (:parent entry)) (conj entry))))
        found))))
