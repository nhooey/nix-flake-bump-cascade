(ns nix-flake-bump-cascade.bb-edn-test
  (:require
   [clojure.edn :as edn]
   [clojure.test :refer [deftest is]]))

(deftest the-program-s-classpath-leaves-out-the-tests
  (let [config (edn/read-string (slurp "bb.edn"))]
    (is (not-any? #{"test"} (:paths config)))
    (is (some #{"test"} (get-in config [:tasks 'test :extra-paths])))))
