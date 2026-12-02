(ns nix-flake-bump-cascade.harness.flake-nix-test
  (:require
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]))

(def inputs
  {"b" {:repository "o/b" :type "git" :ref "main" :dir "nix/sub" :flake false}
   "a" "o/a"
   "mid" {:repository "o/mid" :inputs {"base" {:follows "a"}}}
   "base" {:follows "mid/base"}})

(deftest a-flake-nix-names-each-input-by-its-git-ssh-url
  (is (= (slurp "test/resources/harness/flake-nix/written.nix") (flake-nix/write "o/n" inputs))))

(deftest an-input-is-git-with-github-s-ssh-url
  (is (= {:repository "o/n" :type "git" :url "ssh://git@github.com/o/n"} (flake-nix/input "o/n")))
  (is (= {:follows "a/b"} (flake-nix/input {:follows "a/b"})))
  (testing "and no world's input is a github: one, which its Nix can't fetch"
    (is (thrown-with-msg? clojure.lang.ExceptionInfo #"git\+ssh, not github"
                          (flake-nix/input {:repository "o/n" :type "github"})))))
