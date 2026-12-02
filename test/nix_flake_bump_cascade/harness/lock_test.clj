(ns nix-flake-bump-cascade.harness.lock-test
  (:require
   [clojure.test :refer [deftest is]]
   [nix-flake-bump-cascade.harness.lock :as lock]))

(deftest a-hand-made-github-lock-is-read-and-written-as-nix-writes-it
  (let [text (slurp "test/resources/harness/one-github-input-flake-lock.json")
        l (lock/read-lock text)]
    (is (= {"b" "b"} (lock/root-inputs l)))
    (is (= {"owner" "o" "repo" "b" "type" "github"} (get-in l ["nodes" "b" "original"])))
    (is (= text (lock/write-lock l)))))
