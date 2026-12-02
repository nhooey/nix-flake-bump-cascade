(ns nix-flake-bump-cascade.harness.git-test
  (:require
   [clojure.test :refer [deftest is]]
   [nix-flake-bump-cascade.harness.git :as git]))

(deftest name-status-output-becomes-github-files
  (is (= [{"filename" "a.nix" "status" "added"}
          {"filename" "dir/b c" "status" "modified"}
          {"filename" "new" "status" "renamed" "previous_filename" "old"}
          {"filename" "gone" "status" "removed"}]
         (git/parse-name-status "A\u0000a.nix\u0000M\u0000dir/b c\u0000R100\u0000old\u0000new\u0000D\u0000gone\u0000")))
  (is (= [] (git/parse-name-status ""))))

(deftest ls-tree-output-becomes-tree-entries
  (is (= [{"path" "flake.lock" "mode" "100644" "type" "blob" "sha" "aaa" "size" 12}
          {"path" "sub dir" "mode" "040000" "type" "tree" "sha" "bbb"}]
         (git/parse-ls-tree "100644 blob aaa      12\tflake.lock\u0000040000 tree bbb       -\tsub dir\u0000"))))
