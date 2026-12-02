(ns nix-flake-bump-cascade.test-runner-test
  (:require [babashka.fs :as fs]
            [clojure.test :refer [deftest is]]
            [nix-flake-bump-cascade.test-runner :as runner]))

(deftest a-run-of-no-test-fails
  (is (= 1 (runner/outcome {:test 0 :fail 0 :error 0})))
  (is (= 1 (runner/outcome {:test 3 :fail 1 :error 0})))
  (is (= 1 (runner/outcome {:test 3 :fail 0 :error 1})))
  (is (= 0 (runner/outcome {:test 3 :fail 0 :error 0}))))

(deftest a-folder-of-no-test-file-holds-no-test-namespace
  (let [dir (fs/create-temp-dir)]
    (try
      (spit (str (fs/path dir "helper.clj")) "")
      (is (empty? (runner/test-namespaces (str dir))))
      (fs/create-dirs (fs/path dir "a_b"))
      (spit (str (fs/path dir "a_b" "c_test.clj")) "")
      (is (= ['a-b.c-test] (runner/test-namespaces (str dir))))
      (finally (fs/delete-tree dir)))))
