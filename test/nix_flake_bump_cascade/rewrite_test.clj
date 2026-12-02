(ns nix-flake-bump-cascade.rewrite-test
  (:require [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.rewrite :as rewrite]))

(def ^:private sample-rewrite
  [{:renamed-from "o/old-pkgs"
    :repository "o/new-pkgs"
    :input-names {"old" "new"}}])

(deftest rewrites-quoted-input-and-git-ssh-url
  (let [before (str "{\n"
                    "  description = \"o/app\";\n"
                    "  inputs = {\n"
                    "    \"old\".url = \"git+ssh://git@github.com/o/old-pkgs\";\n"
                    "  };\n"
                    "  outputs = _: { };\n"
                    "}\n")
        expected (str "{\n"
                      "  description = \"o/app\";\n"
                      "  inputs = {\n"
                      "    \"new\".url = \"git+ssh://git@github.com/o/new-pkgs\";\n"
                      "  };\n"
                      "  outputs = _: { };\n"
                      "}\n")]
    (is (= expected (rewrite/rewrite-flake-nix before sample-rewrite)))))

(deftest rewrites-unquoted-identifiers-github-urls-and-follows
  (let [before (str "{\n"
                    "  # old comment mentions o/old-pkgs and old\n"
                    "  inputs = {\n"
                    "    old.url = \"github:O/Old-Pkgs/main?dir=sub\";\n"
                    "    other.inputs.old.follows = \"old\";\n"
                    "    nested.inputs.x.follows = \"old/nixpkgs\";\n"
                    "    old-extra.url = \"github:o/old-pkgs-extra\";\n"
                    "  };\n"
                    "  outputs = { self, old, old-extra }: { inherit old old-extra; };\n"
                    "}\n")
        after (rewrite/rewrite-flake-nix before sample-rewrite)]
    (testing "comments are untouched"
      (is (.contains after "# old comment mentions o/old-pkgs and old")))
    (testing "github URL is rewritten case-insensitively preserving ref and dir"
      (is (.contains after "new.url = \"github:o/new-pkgs/main?dir=sub\";")))
    (testing "follows paths and unquoted identifiers are rewritten"
      (is (.contains after "other.inputs.new.follows = \"new\";"))
      (is (.contains after "nested.inputs.x.follows = \"new/nixpkgs\";"))
      (is (.contains after "outputs = { self, new, old-extra }: { inherit new old-extra; };")))
    (testing "similar names and URLs with extra suffixes are not corrupted"
      (is (.contains after "old-extra.url = \"github:o/old-pkgs-extra\";")))))

(deftest rewrite-is-idempotent
  (let [before "{\n  inputs.\"old\".url = \"https://github.com/o/old-pkgs.git\";\n  outputs = { old, ... }: { };\n}\n"
        once (rewrite/rewrite-flake-nix before sample-rewrite)
        twice (rewrite/rewrite-flake-nix once sample-rewrite)]
    (is (= once twice))))
