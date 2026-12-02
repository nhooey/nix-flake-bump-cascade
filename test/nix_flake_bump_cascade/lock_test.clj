(ns nix-flake-bump-cascade.lock-test
  (:require [cheshire.core :as json]
            [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.lock :as lock]))

;; A lock as Nix writes it, read from its fixture file. Nix names the nodes
;; depth first, each node's inputs in sorted order, and gives a name taken
;; already a `_2` suffix: the root's `app` sorts before its `gears`, so
;; `app`'s own `gears` takes the bare key and the root's is `gears_2`.
;; `systems` follows `app`'s own, and `app`'s `nixpkgs` follows the root's.
(def a-lock (json/parse-string (slurp "test/resources/lock-with-a-shadowed-input-name.json")))

(deftest the-root-s-inputs-resolve-through-its-inputs-not-the-node-names
  (is (= [["app" "app"] ["gears" "gears_2"] ["nixpkgs" "nixpkgs"]]
         (map (juxt :name :key) (lock/direct-inputs a-lock)))
      "the root's gears is gears_2, the bare key being app's own")
  (is (= "2222222222222222222222222222222222222222"
         (lock/locked-rev (:node (second (lock/direct-inputs a-lock)))))))

(deftest a-root-input-that-follows-another-is-no-direct-input
  (is (not-any? #{"pkgs" "systems"} (map :name (lock/direct-inputs a-lock)))
      "pkgs and systems follow app's own inputs, which only app's update moves"))

(deftest a-flake-false-input-is-a-non-flake
  (is (lock/non-flake? (assoc (lock/node a-lock "app") "flake" false)))
  (is (not (lock/non-flake? (lock/node a-lock "app"))) "a node with no flake key is a flake"))

(deftest transitive-nodes-are-those-below-the-root-s-own-inputs
  (is (= [{:key "gears" :path ["app" "gears"] :parent "app"}
          {:key "systems" :path ["app" "systems"] :parent "app"}]
         (lock/transitive-nodes a-lock))
      "a follows is no node of its own, and the root's own inputs are no transitive nodes"))

(deftest a-node-names-its-repository-from-its-original-or-locked-reference
  (is (= "octo/gears" (:repository (lock/reference (lock/node a-lock "gears_2")))))
  (testing "an indirect input names the repository it is locked to"
    (is (= "NixOS/nixpkgs" (:repository (lock/reference (lock/node a-lock "nixpkgs"))))))
  (is (nil? (lock/reference {"original" {"type" "path" "path" "./sub"} "locked" {"type" "path" "path" "./sub"}}))))

(deftest a-lock-whose-input-names-a-missing-node-is-a-problem
  (is (empty? (lock/problems a-lock)))
  (is (= ["node root's input gears names the node gears_9, which the lock lacks"]
         (lock/problems (assoc-in a-lock ["nodes" "root" "inputs" "gears"] "gears_9")))))
