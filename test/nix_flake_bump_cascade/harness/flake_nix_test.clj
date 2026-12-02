(ns nix-flake-bump-cascade.harness.flake-nix-test
  (:require
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]))

(def inputs
  {"b" {:repository "o/b" :type "git"}
   "a" "o/a"
   "mid" {:repository "o/mid" :inputs {"base" {:follows "a"}}}
   "base" {:follows "mid/base"}})

(deftest a-flake-nix-names-each-input
  (is (= (str "{\n  description = \"o/n\";\n  inputs = {\n"
              "    \"a\".url = \"github:o/a\";\n"
              "    \"b\".url = \"git+ssh://git@github.com/o/b\";\n"
              "    \"base\".follows = \"mid/base\";\n"
              "    \"mid\".url = \"github:o/mid\";\n"
              "    \"mid\".inputs.\"base\".follows = \"a\";\n"
              "  };\n  outputs = _: { };\n}\n")
         (flake-nix/write "o/n" inputs))))

(deftest the-inputs-read-back
  (is (= {"a" {:type "github" :repository "o/a"}
          "b" {:type "git" :repository "o/b" :url "ssh://git@github.com/o/b"}
          "mid" {:type "github" :repository "o/mid" :inputs {"base" {:follows "a"}}}
          "base" {:follows "mid/base"}}
         (flake-nix/inputs (flake-nix/write "o/n" inputs)))))

(deftest inputs-are-read-in-every-form-nix-takes
  (testing "nested sets, dotted paths, comments and other values"
    (is (= {"nixpkgs" {:type "github" :repository "NixOS/nixpkgs" :ref "nixos-unstable"}
            "x" {:type "github" :repository "o/x" :dir "sub"}
            "y" {:type "git" :repository "o/y" :url "ssh://git@github.com/o/y" :ref "main"}}
           (flake-nix/inputs
            (str "# a flake\n{\n  description = \"d\";\n"
                 "  inputs.nixpkgs.url = \"github:NixOS/nixpkgs/nixos-unstable\";\n"
                 "  inputs = { x = { url = \"github:o/x?dir=sub\"; flake = true; }; };\n"
                 "  /* y */ inputs.y.url = \"git+ssh://git@github.com/o/y?ref=main\";\n"
                 "  outputs = { self, ... }: let a = { b = 1; }; in { };\n}\n"))))))

(deftest a-broken-flake-nix-is-an-error
  (is (thrown? clojure.lang.ExceptionInfo (flake-nix/inputs "{ inputs.a.url = \"github:o/a\" }")))
  (is (thrown? clojure.lang.ExceptionInfo (flake-nix/inputs "{ inputs.a.inputs.b.follows = \"c\"; }"))))
