(ns nix-flake-bump-cascade.flake-ref-test
  (:require [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.flake-ref :as flake-ref]))

(deftest a-github-input-names-its-repository
  (is (= {:type "github" :repository "octo/widgets" :ref "main" :dir "sub"}
         (flake-ref/repository {"type" "github" "owner" "octo" "repo" "widgets" "ref" "main" "dir" "sub"})))
  (is (= {:type "github" :repository "octo/widgets" :ref nil :dir "."}
         (flake-ref/repository {"type" "github" "owner" "octo" "repo" "widgets"}))
      "the top is \".\", as the plan names it"))

(deftest a-directory-is-read-as-the-plan-names-it
  (doseq [[dir expected] [["./sub" "sub"] ["sub/" "sub"] ["./" "."] ["./nix//dev/" "nix/dev"] ["" "."]]]
    (is (= expected (:dir (flake-ref/repository {"type" "github" "owner" "octo" "repo" "widgets" "dir" dir})))
        (pr-str dir))))

(deftest a-git-input-reads-as-a-github-input-does
  (testing "an SSH URL, the lock's ref a full ref name"
    (is (= {:type "git" :repository "octo/legal-skills" :ref "master" :dir "."}
           (flake-ref/repository {"type" "git"
                                  "url" "ssh://git@github.com/octo/legal-skills"
                                  "ref" "refs/heads/master"}))))
  (testing "a tag's full ref name"
    (is (= "v1" (:ref (flake-ref/repository {"type" "git"
                                             "url" "ssh://git@github.com/octo/widgets"
                                             "ref" "refs/tags/v1"}))))
    (is (= "v1" (:ref (flake-ref/repository {"type" "git" "url" "https://github.com/octo/widgets?ref=refs/tags/v1"})))))
  (testing "a trailing slash and an upper-case scheme"
    (is (= {:type "git" :repository "octo/widgets" :ref nil :dir "."}
           (flake-ref/repository {"type" "git" "url" "HTTPS://github.com/octo/widgets/"})))
    (is (= "octo/widgets"
           (:repository (flake-ref/repository {"type" "git" "url" "GIT+SSH://git@github.com/octo/widgets.git/"})))))
  (testing "an HTTPS URL with .git and a query"
    (is (= {:type "git" :repository "octo/widgets" :ref "main" :dir "nix/sub"}
           (flake-ref/repository {"type" "git"
                                  "url" "https://github.com/octo/widgets.git?ref=main&dir=nix%2Fsub"}))))
  (testing "the reference's own attributes over the URL's query"
    (is (= {:type "git" :repository "octo/widgets" :ref "dev" :dir "a"}
           (flake-ref/repository {"type" "git"
                                  "url" "git+ssh://git@github.com/octo/widgets?ref=main&dir=b"
                                  "ref" "dev"
                                  "dir" "a"}))))
  (testing "the host compared without case"
    (is (= "octo/widgets"
           (:repository (flake-ref/repository {"type" "git" "url" "ssh://git@GitHub.com/octo/widgets"}))))))

(deftest references-to-no-github-repository-read-as-nil
  (is (nil? (flake-ref/repository {"type" "git" "url" "ssh://git@gitlab.com/octo/widgets"})))
  (is (nil? (flake-ref/repository {"type" "git" "url" "ssh://git@github.com/octo"})))
  (is (nil? (flake-ref/repository {"type" "git" "url" "ssh://git@github.com/octo/widgets/extra"})))
  (is (nil? (flake-ref/repository {"type" "git" "url" "ssh://git@github.com/octo/widgets//"})))
  (is (nil? (flake-ref/repository {"type" "git" "url" "file:///srv/octo/widgets"})))
  (is (nil? (flake-ref/repository {"type" "git" "url" "not a url"})))
  (is (nil? (flake-ref/repository {"type" "github" "owner" "octo" "repo" "widgets" "host" "git.example.com"})))
  (is (nil? (flake-ref/repository {"type" "path" "path" "/srv/widgets"})))
  (is (nil? (flake-ref/repository {"type" "indirect" "id" "nixpkgs"}))))
