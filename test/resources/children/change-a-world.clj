;; Builds the test world of the case `one-leaf-behind`, commits to one of
;; its repositories and pushes a branch of another, then prints the leaf's
;; tip and the revision the middle locks it at.
;;
;; Usage: bb -cp test change-a-world.clj
(require '[nix-flake-bump-cascade.harness.cases :as cases]
         '[nix-flake-bump-cascade.harness.forge :as forge])

(forge/with-world [w cases/one-leaf-behind]
  (forge/commit! w "o/leaf" {"x" "1\n"} "Change")
  (forge/push-branch! w "o/mid" "b" {"y" "1\n"} "Branch")
  (println (forge/tip w "o/leaf") (forge/locked-rev w "o/mid" "" "leaf")))
