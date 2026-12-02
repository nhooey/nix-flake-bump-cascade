(ns nix-flake-bump-cascade.harness.cases
  "The worlds of the cascade's test cases, as `harness.forge/world!`
  takes them. Each holds the repositories of one shape of lock graph;
  the program's tests add the plan file, its scope and the changes made
  after a snapshot. Owner `o` is in scope in each; `other` is not. Every
  input is a `git+ssh://git@github.com/<owner>/<name>` reference, which
  real Nix locks.")

(def nothing-behind
  "A leaf and its consumer, the consumer's lock at the leaf's tip."
  {:repositories {"o/leaf" {:flakes {"" {}}}
                  "o/mid" {:flakes {"" {:inputs {"leaf" "o/leaf"}}}}}})

(def one-leaf-behind
  "`nothing-behind`, then a change to the leaf the consumer lacks."
  (assoc nothing-behind
         :commits [{:repository "o/leaf" :files {"lib.nix" "{ }\n"} :message "Change the leaf"}]))

(def three-level-chain
  "A leaf, a middle naming it, and a top naming the middle, then a
  change to the leaf: the top's lock holds the leaf as a transitive node
  under the middle."
  {:repositories {"o/leaf" {:flakes {"" {}}}
                  "o/mid" {:flakes {"" {:inputs {"leaf" "o/leaf"}}}}
                  "o/top" {:flakes {"" {:inputs {"mid" "o/mid"}}}}}
   :commits [{:repository "o/leaf" :files {"lib.nix" "{ }\n"} :message "Change the leaf"}]})

(def dev-shell-cycle
  "Two skill repositories, each with a root flake naming a shared leaf
  and a dev shell sub-flake in `skills-devshell/` that names the
  aggregator, which names the leaf and both skill repositories: a cycle
  only through `skills-devshell/`. Then a change to a skill and one to
  the leaf: the aggregator is behind `o/skills-a` by the skill and the
  dev shell's own commit, and each skill repository gets two steps, its
  root before the aggregator and its dev shell after."
  {:repositories {"o/leaf" {:flakes {"" {}}}
                  "o/skills-a" {:flakes {"" {:inputs {"leaf" "o/leaf"}}
                                         "skills-devshell" {:inputs {"aggregator" "o/aggregator"}}}}
                  "o/skills-b" {:flakes {"" {:inputs {"leaf" "o/leaf"}}
                                         "skills-devshell" {:inputs {"aggregator" "o/aggregator"}}}}
                  "o/aggregator" {:flakes {"" {:inputs {"leaf" "o/leaf" "skills-a" "o/skills-a" "skills-b" "o/skills-b"}}}}}
   :commits [{:repository "o/skills-a" :files {"skills/a/SKILL.md" "# A\n"} :message "Add a skill"}
             {:repository "o/leaf" :files {"lib.nix" "{ }\n"} :message "Change the leaf"}]})

(def self-input
  "A flake whose input names its own repository's root flake."
  {:repositories {"o/self" {:flakes {"" {:inputs {"self-pin" "o/self"}}}}}
   :commits [{:repository "o/self" :files {"lib.nix" "{ }\n"} :message "Change the flake"}]})

(def cycle-needing-cut
  "Two root flakes naming each other: a cycle no ignored path breaks."
  {:repositories {"o/a" {:flakes {"" {:inputs {"b" "o/b"}}}}
                  "o/b" {:flakes {"" {:inputs {"a" "o/a"}}}}}})

(def git-ssh-input
  "A consumer naming its input as `git+ssh://git@github.com/o/private`,
  with its type given, then a change to the input."
  {:repositories {"o/private" {:flakes {"" {}}}
                  "o/consumer" {:flakes {"" {:inputs {"private" {:repository "o/private" :type "git"}}}}}}
   :commits [{:repository "o/private" :files {"lib.nix" "{ }\n"} :message "Change the private flake"}]})

(def sub-flake
  "A consumer naming a sub-flake,
  `git+ssh://git@github.com/o/lib?dir=sub`, then a change inside the
  sub-flake."
  {:repositories {"o/lib" {:flakes {"" {} "sub" {}}}
                  "o/app" {:flakes {"" {:inputs {"lib-sub" {:repository "o/lib" :dir "sub"}}}}}}
   :commits [{:repository "o/lib" :files {"sub/lib.nix" "{ }\n"} :message "Change the sub-flake"}]})

(def transitive-out-of-scope-parent
  "`o/top` names `other/middle`, out of scope, which names `o/leaf`; then
  a change to the leaf, which reaches `o/top`'s lock only as a
  transitive node."
  {:repositories {"o/leaf" {:flakes {"" {}}}
                  "other/middle" {:flakes {"" {:inputs {"leaf" "o/leaf"}}}}
                  "o/top" {:flakes {"" {:inputs {"middle" "other/middle"}}}}}
   :commits [{:repository "o/leaf" :files {"lib.nix" "{ }\n"} :message "Change the leaf"}]})

(def ignored-path-commit
  "A library with a dev shell sub-flake in `dev/`, its consumer, then a
  commit to the library touching only `dev/`: no input is behind when
  `dev/` is ignored."
  {:repositories {"o/lib" {:flakes {"" {} "dev" {}}}
                  "o/app" {:flakes {"" {:inputs {"lib" "o/lib"}}}}}
   :commits [{:repository "o/lib" :files {"dev/notes.md" "notes\n"} :message "Change the dev shell only"}]})

(def four-leaves
  "Four leaves, each with a consumer, then a change to each leaf: four
  steps ready at once."
  {:repositories (merge (into {} (for [i (range 1 5)] [(str "o/leaf-" i) {:flakes {"" {}}}]))
                        (into {} (for [i (range 1 5)]
                                   [(str "o/app-" i) {:flakes {"" {:inputs {"leaf" (str "o/leaf-" i)}}}}])))
   :commits (vec (for [i (range 1 5)]
                   {:repository (str "o/leaf-" i) :files {"lib.nix" "{ }\n"} :message "Change the leaf"}))})

(def rewrite-inputs
  "A consumer naming `old`, `o/old-pkgs`, where the test renames the
  input to `new`, `o/new-pkgs`, in its `flake.nix` and runs `nix flake
  update --refresh new`."
  {:repositories {"o/old-pkgs" {:flakes {"" {}}}
                  "o/new-pkgs" {:flakes {"" {}}}
                  "o/app" {:flakes {"" {:inputs {"old" "o/old-pkgs"}}}}}})

(def follows
  "A base, a middle naming it, and a top naming the base and the middle,
  the middle's base following the top's, then a change to the base: the
  top's lock holds one base node, and the middle's edge is a follows
  path from the root through `base`."
  {:repositories {"o/base" {:flakes {"" {}}}
                  "o/mid" {:flakes {"" {:inputs {"base" "o/base"}}}}
                  "o/top" {:flakes {"" {:inputs {"base" "o/base"
                                                 "mid" {:repository "o/mid" :inputs {"base" {:follows "base"}}}}}}}}
   :commits [{:repository "o/base" :files {"lib.nix" "{ }\n"} :message "Change the base"}]})

(def external-input
  "A flake naming `NixOS/nixpkgs` on `nixos-unstable`, outside the forge:
  a bare repository of one commit the `gh` stub doesn't serve, beside an
  in-scope leaf, then a change to the leaf."
  {:repositories {"o/leaf" {:flakes {"" {}}}
                  "o/app" {:flakes {"" {:inputs {"leaf" "o/leaf"
                                                 "nixpkgs" {:repository "NixOS/nixpkgs" :ref "nixos-unstable"
                                                            :external true}}}}}}
   :commits [{:repository "o/leaf" :files {"lib.nix" "{ }\n"} :message "Change the leaf"}]})

(def all
  "Every case, by name."
  {"nothing-behind" nothing-behind
   "one-leaf-behind" one-leaf-behind
   "three-level-chain" three-level-chain
   "dev-shell-cycle" dev-shell-cycle
   "self-input" self-input
   "cycle-needing-cut" cycle-needing-cut
   "git-ssh-input" git-ssh-input
   "sub-flake" sub-flake
   "transitive-out-of-scope-parent" transitive-out-of-scope-parent
   "ignored-path-commit" ignored-path-commit
   "four-leaves" four-leaves
   "rewrite-inputs" rewrite-inputs
   "follows" follows
   "external-input" external-input})
