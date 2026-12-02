(ns nix-flake-bump-cascade.harness.lock-test
  (:require
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.lock :as lock]))

(def facts {:rev "abc" :last-modified 1700000000 :tree "t1" :rev-count 4 :branch "master"})

(defn- entry
  ([repository] (entry repository nil))
  ([repository sub-lock]
   {:original (lock/original repository) :locked (lock/locked repository facts) :lock sub-lock}))

(deftest inputs-take-their-defaults
  (is (= {:repository "o/n" :type "github"} (lock/input "o/n")))
  (is (= {:repository "o/n" :type "git" :url "ssh://git@github.com/o/n"}
         (lock/input {:repository "o/n" :type "git"})))
  (is (= {:follows "a/b"} (lock/input {:follows "a/b"}))))

(deftest originals-and-locks-have-the-shape-nix-writes
  (testing "a github input"
    (is (= {"type" "github" "owner" "o" "repo" "n" "ref" "main" "dir" "sub"}
           (lock/original {:repository "o/n" :ref "main" :dir "sub"})))
    (is (= {"type" "github" "owner" "o" "repo" "n" "rev" "abc" "lastModified" 1700000000
            "narHash" (lock/nar-hash "t1")}
           (lock/locked "o/n" facts))))
  (testing "a git input locks the ref its URL gives as written"
    (is (= {"type" "git" "url" "ssh://git@github.com/o/n" "ref" "main" "rev" "abc" "revCount" 4
            "lastModified" 1700000000 "narHash" (lock/nar-hash "t1")}
           (lock/locked {:repository "o/n" :type "git" :ref "main"} facts)))
    (is (= "refs/heads/x" (get (lock/locked {:repository "o/n" :type "git" :ref "refs/heads/x"} facts) "ref"))))
  (testing "and with none, the full name of the default branch"
    (is (= "refs/heads/master" (get (lock/locked {:repository "o/n" :type "git"} facts) "ref")))))

(deftest an-external-input-is-at-a-fixed-revision
  (let [spec {:repository "NixOS/nixpkgs" :ref "nixos-unstable" :external true}]
    (is (= (lock/external-facts spec) (lock/external-facts spec)))
    (is (= 40 (count (:rev (lock/external-facts spec)))))
    (is (not= (:rev (lock/external-facts spec)) (:rev (lock/external-facts "NixOS/nixpkgs"))))))

(deftest an-original-names-its-repository
  (is (= {:type "github" :repository "o/n" :dir "sub"}
         (lock/spec-of-original {"type" "github" "owner" "o" "repo" "n" "dir" "sub"})))
  (is (= {:type "git" :repository "o/n" :url "ssh://git@github.com/o/n.git"}
         (lock/spec-of-original {"type" "git" "url" "ssh://git@github.com/o/n.git"})))
  (is (nil? (lock/spec-of-original {"type" "path" "path" "/x"}))))

(deftest urls-are-flake-references-and-read-back
  (doseq [spec [{:type "github" :repository "o/n"}
                {:type "github" :repository "o/n" :ref "main" :dir "sub"}
                {:type "git" :repository "o/n" :url "ssh://git@github.com/o/n" :ref "main" :dir "a/b"}]]
    (is (= spec (lock/spec-of-url (lock/url spec))) (lock/url spec)))
  (is (= "github:o/n/main?dir=sub" (lock/url {:repository "o/n" :ref "main" :dir "sub"})))
  (is (= "git+ssh://git@github.com/o/n?ref=main&dir=a%2Fb"
         (lock/url {:repository "o/n" :type "git" :ref "main" :dir "a/b"})))
  (is (nil? (lock/spec-of-url "path:/x"))))

(deftest a-flake-without-inputs-locks-an-empty-root
  (is (= {"nodes" {"root" {}} "root" "root" "version" 7} (lock/lock-file {}))))

(deftest nodes-are-keyed-depth-first-as-nix-keys-them
  (testing "a direct input sorting first keeps its name, the transitive one takes _2"
    (let [top (lock/lock-file {"leaf" (entry "o/leaf")
                               "mid" (entry "o/mid" (lock/lock-file {"leaf" (entry "o/leaf")}))})]
      (is (= {"leaf" "leaf" "mid" "mid"} (lock/root-inputs top)))
      (is (= {"leaf" "leaf_2"} (get-in top ["nodes" "mid" "inputs"])))
      (is (not (contains? (get-in top ["nodes" "leaf"]) "inputs")))))
  (testing "a transitive node reached first, through an input sorting first, takes the name"
    (let [top (lock/lock-file {"a-holder" (entry "o/holder" (lock/lock-file {"nixpkgs" (entry "o/nixpkgs")}))
                               "nixpkgs" (entry "o/nixpkgs")})]
      (is (= {"a-holder" "a-holder" "nixpkgs" "nixpkgs_2"} (lock/root-inputs top)))
      (is (= {"nixpkgs" "nixpkgs"} (get-in top ["nodes" "a-holder" "inputs"])))
      (is (= #{"root" "a-holder" "nixpkgs" "nixpkgs_2"} (set (keys (get top "nodes"))))))))

(deftest a-node-two-inputs-share-is-grafted-once
  (let [leaf (entry "o/leaf")
        sub {"nodes" {"root" {"inputs" {"a" "leaf" "b" "leaf"}}
                      "leaf" {"locked" (:locked leaf) "original" (:original leaf)}}
             "root" "root" "version" 7}
        top (lock/lock-file {"x" (assoc leaf :lock sub)})]
    (testing "named after the first input that reaches it, as Nix names it"
      (is (= {"a" "a" "b" "a"} (get-in top ["nodes" "x" "inputs"])))
      (is (= #{"root" "x" "a"} (set (keys (get top "nodes"))))))))

(deftest follows-are-kept-and-grafted-follows-are-prefixed
  (testing "an override replaces the input's own node with a path"
    (let [mid-lock (lock/lock-file {"base" (entry "o/base")})
          top (lock/lock-file {"base" (entry "o/base")
                               "mid" (assoc (entry "o/mid" mid-lock) :overrides {"base" ["base"]})})]
      (is (= {"base" ["base"]} (get-in top ["nodes" "mid" "inputs"])))
      (is (= #{"root" "base" "mid"} (set (keys (get top "nodes")))))))
  (testing "a root input that follows is a path"
    (is (= ["mid" "base"]
           (get (lock/root-inputs (lock/lock-file {"mid" (entry "o/mid" (lock/lock-file {"base" (entry "o/base")}))
                                                   "base" {:follows ["mid" "base"]}}))
                "base"))))
  (testing "a follows path in an input's own lock is prefixed with the input's name"
    (let [mid-lock (lock/lock-file {"base" (entry "o/base")
                                    "util" (assoc (entry "o/util" (lock/lock-file {"base" (entry "o/base")}))
                                                  :overrides {"base" ["base"]})})
          top (lock/lock-file {"mid" (entry "o/mid" mid-lock)})]
      (is (= {"base" ["mid" "base"]} (get-in top ["nodes" "util" "inputs"]))))))

(deftest an-input-that-isn-t-a-flake-is-marked-and-grafts-nothing
  (let [top (lock/lock-file {"a" (assoc (entry "o/a") :flake false)})]
    (is (false? (get-in top ["nodes" "a" "flake"])))
    (is (= #{"root" "a"} (set (keys (get top "nodes")))))))

(deftest locks-are-written-as-nix-writes-them-and-read-back
  (let [l (lock/lock-file {"b" (entry "o/b")})
        text (lock/write-lock l)]
    (is (= l (lock/read-lock text)))
    (is (= (slurp "test/resources/harness/one-github-input-flake-lock.json") text))))
