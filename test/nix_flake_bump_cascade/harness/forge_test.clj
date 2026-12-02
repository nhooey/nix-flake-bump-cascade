(ns nix-flake-bump-cascade.harness.forge-test
  (:require
   [babashka.fs :as fs]
   [babashka.process :as p]
   [clojure.string :as str]
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.flake-ref :as flake-ref]
   [nix-flake-bump-cascade.harness.cases :as cases]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]
   [nix-flake-bump-cascade.harness.forge :as forge]
   [nix-flake-bump-cascade.harness.git :as git]
   [nix-flake-bump-cascade.harness.lock :as lock]))

(defn- order [table]
  (mapv (juxt :repository :dir) (forge/build-order (forge/flakes table))))

(deftest flakes-are-committed-after-their-inputs
  (is (= [["o/leaf" ""] ["o/mid" ""] ["o/top" ""]]
         (order (:repositories cases/three-level-chain))))
  (testing "a cycle through a dev shell sub-flake needs no break"
    (is (= [["o/leaf" ""] ["o/skills-a" ""] ["o/skills-b" ""] ["o/aggregator" ""]
            ["o/skills-a" "skills-devshell"] ["o/skills-b" "skills-devshell"]]
           (order (:repositories cases/dev-shell-cycle)))))
  (testing "an input naming its own flake is no dependency"
    (is (= [["o/self" ""]] (order (:repositories cases/self-input)))))
  (testing "a cycle is broken at the first flake left"
    (is (= [["o/a" ""] ["o/b" ""]] (order (:repositories cases/cycle-needing-cut))))))

(deftest a-table-names-only-its-own-repositories
  (is (thrown-with-msg? clojure.lang.ExceptionInfo #"names o/missing"
                        (forge/check-table {"o/a" {:flakes {"" {:inputs {"m" "o/missing"}}}}})))
  (testing "but for external inputs and follows"
    (is (some? (forge/check-table {"o/a" {:flakes {"" {:inputs {"m" {:repository "x/y" :external true}
                                                                "f" {:follows "m"}}}}}}))))
  (testing "nor an external repository's owner, which the world redirects elsewhere"
    (is (thrown-with-msg? clojure.lang.ExceptionInfo #"external o/x's owner"
                          (forge/check-table {"o/a" {:flakes {"" {:inputs {"x" {:repository "o/x" :external true}}}}}})))))

(deftest the-environment-drops-git-gh-nix-and-proxy-variables
  (let [w {:root "/w"}
        environment (forge/process-env w {"GIT_DIR" "/elsewhere" "GIT_SSH_COMMAND" "ssh" "GH_TOKEN" "t"
                                           "GH_REPO" "a/b" "GITHUB_TOKEN" "t" "LANG" "C"
                                           "NIX_CONFIG" "substituters = https://cache.nixos.org"
                                           "NIX_REMOTE" "daemon" "NIX_PATH" "nixpkgs=x"
                                           "HTTPS_PROXY" "http://proxy.example.org" "no_proxy" "*"})]
    (is (= "C" (get environment "LANG")))
    (is (= "file" (get environment "GIT_ALLOW_PROTOCOL")))
    (is (= "/w" (get environment "STUB_ROOT")))
    (is (empty? (filter #(contains? environment %) ["GIT_DIR" "GH_TOKEN" "GH_REPO" "GITHUB_TOKEN"
                                                    "NIX_CONFIG" "NIX_PATH" "no_proxy"])))
    (testing "and sets its own, so neither git nor Nix reaches the network"
      (is (= "false" (get environment "GIT_SSH_COMMAND")))
      (is (= "" (get environment "NIX_REMOTE")))
      (is (= "http://127.0.0.1:9" (get environment "HTTPS_PROXY") (get environment "https_proxy")))
      (is (str/starts-with? (get environment "NIX_STORE_DIR") (:dir (forge/nix-home)))))))

(deftest a-world-s-nix-reaches-no-network
  (forge/with-world [w cases/nothing-behind]
    (let [dir (forge/checkout w "o/mid")]
      (doseq [fixture ["unredirected-ssh.nix" "unredirected-https.nix" "unredirected-github.nix"]]
        (testing fixture
          (fs/copy (str "test/resources/harness/flake-nix/" fixture) (fs/path dir "flake.nix") {:replace-existing true})
          (let [{:keys [exit err]} (forge/run w {:dir dir} "nix" "flake" "lock")]
            (is (= 1 exit))
            (is (str/includes? err "error:") err))
          (is (= ["leaf"] (keys (lock/root-inputs (lock/read-lock (slurp (str (fs/path dir "flake.lock"))))))))))
      (testing "while a redirected one locks"
        (spit (str (fs/path dir "flake.nix")) (flake-nix/write "o/mid" {"leaf" "o/leaf"}))
        (is (zero? (:exit (forge/run w {:dir dir} "nix" "flake" "lock"))))))))

(deftest each-world-is-a-copy-of-its-case
  (let [first-tip (forge/with-world [w cases/nothing-behind]
                    (let [before (forge/tip w "o/leaf")]
                      (forge/commit! w "o/leaf" {"x" "1\n"} "Change one copy")
                      before))]
    (forge/with-world [w cases/nothing-behind]
      (is (= first-tip (forge/tip w "o/leaf")))
      (is (= (forge/bare w "o/leaf") (forge/git! w "o/leaf" "remote" "get-url" "origin")))
      (testing "with each checkout's index refreshed, so nothing reads as changed"
        (doseq [repository ["o/leaf" "o/mid"]]
          (is (zero? (:exit (forge/run w {:dir (forge/checkout w repository)} "git" "diff-files" "--quiet")))
              repository))))))

(defn- decoy-state
  "What a run could change in the repository `dir`: its refs, its
  configuration and its index."
  [dir env]
  (let [git-dir (fs/path dir ".git")]
    {:refs (git/git {:dir dir :env env} "for-each-ref")
     :config (slurp (str (fs/path git-dir "config")))
     :index (vec (fs/read-all-bytes (fs/path git-dir "index")))}))

(deftest the-harness-leaves-the-runner-s-repository-alone
  (let [decoy (str (fs/canonicalize (fs/create-temp-dir {:prefix "cascade-decoy-"})))
        clean {"PATH" (System/getenv "PATH") "HOME" decoy "GIT_CONFIG_NOSYSTEM" "1"
               "TMPDIR" (System/getProperty "java.io.tmpdir")
               "GIT_AUTHOR_NAME" "d" "GIT_AUTHOR_EMAIL" "d@example.org"
               "GIT_COMMITTER_NAME" "d" "GIT_COMMITTER_EMAIL" "d@example.org"}]
    (try
      (git/git {:dir decoy :env clean} "init" "--quiet")
      (spit (str (fs/path decoy "file")) "decoy\n")
      (git/git {:dir decoy :env clean} "add" "file")
      (git/git {:dir decoy :env clean} "commit" "--quiet" "--message" "Decoy")
      (let [before (decoy-state decoy clean)
            {:keys [exit out err]} @(p/process {:env (assoc clean
                                                            "GIT_DIR" (str (fs/path decoy ".git"))
                                                            "GIT_INDEX_FILE" (str (fs/path decoy ".git" "index"))
                                                            "GIT_WORK_TREE" decoy)
                                                :out :string :err :string}
                                               (str (fs/which "bb")) "-cp" (#'forge/test-root)
                                               (str (fs/path (#'forge/test-root) "resources" "children" "change-a-world.clj")))]
        (is (zero? exit) err)
        (is (= 2 (count (str/split (str/trim out) #" "))) out)
        (is (= before (decoy-state decoy clean))))
      (finally (fs/delete-tree decoy)))))

(deftest a-world-holds-bare-repositories-and-checkouts
  (forge/with-world [w cases/three-level-chain]
    (testing "each checkout's origin is its bare repository, at its tip"
      (doseq [repository ["o/leaf" "o/mid" "o/top"]]
        (is (fs/directory? (forge/bare w repository)))
        (is (= (forge/bare w repository) (forge/git! w repository "remote" "get-url" "origin")))
        (is (= "true" (forge/bare-git! w repository "rev-parse" "--is-bare-repository")))))
    (testing "each lock pins its input at the tip it had, and the later change leaves it behind"
      (let [leaf-tip (forge/tip w "o/leaf")
            pinned (forge/locked-rev w "o/mid" "" "leaf")]
        (is (some? pinned))
        (is (not= leaf-tip pinned))
        (is (= pinned (forge/bare-git! w "o/leaf" "rev-parse" "master~1")))
        (is (= (forge/tip w "o/mid") (forge/locked-rev w "o/top" "" "mid")))))
    (testing "the input's own lock is grafted in as a transitive node"
      (let [top (forge/lock-at w "o/top" "")]
        (is (= {"leaf" "leaf"} (get-in top ["nodes" "mid" "inputs"])))
        (is (= (forge/locked-rev w "o/mid" "" "leaf") (get-in top ["nodes" "leaf" "locked" "rev"])))))
    (testing "a flake.nix names each input by its git+ssh URL"
      (is (str/includes? (slurp (str (fs/path (forge/checkout w "o/top") "flake.nix")))
                         "\"mid\".url = \"git+ssh://git@github.com/o/mid\";")))
    (testing "and real Nix locks it under that URL, with the facts of the bare repository's commit"
      (let [locked (get-in (forge/lock-at w "o/top" "") ["nodes" "mid" "locked"])
            rev (get locked "rev")]
        (is (= {"type" "git" "url" "ssh://git@github.com/o/mid" "ref" "refs/heads/master"}
               (select-keys locked ["type" "url" "ref"])))
        (is (= (parse-long (forge/bare-git! w "o/mid" "rev-list" "--count" rev)) (get locked "revCount")))
        (is (= 1700000000 (get locked "lastModified")))
        (is (str/starts-with? (get locked "narHash") "sha256-"))))))

(deftest a-world-s-revisions-are-the-same-in-each-build
  (let [tips (fn [] (let [w (forge/world! cases/nothing-behind)]
                      (try (mapv #(forge/tip w %) ["o/leaf" "o/mid"])
                           (finally (fs/delete-tree (:root w))))))]
    (is (= (tips) (tips)))))

(deftest a-hand-made-github-lock-reads-as-nix-writes-it
  (forge/with-world [w cases/nothing-behind]
    (forge/commit! w "o/mid" {"flake.lock" (slurp "test/resources/harness/one-github-input-flake-lock.json")}
                   "Lock a github input by hand")
    (is (= "abc" (forge/locked-rev w "o/mid" "" "b")))
    (is (= {:type "github" :repository "o/b" :ref nil :dir "."}
           (flake-ref/repository (get-in (forge/lock-at w "o/mid" "") ["nodes" "b" "original"]))))))

(deftest a-world-runs-commands-with-its-stubs-first
  (forge/with-world [w cases/nothing-behind]
    (let [{:keys [exit out]} (forge/run w {} "sh" "-c" "command -v gh; command -v nix; echo $XDG_STATE_HOME; echo ${GH_REPO:-unset}")]
      (is (zero? exit))
      (is (= [(forge/path w "bin" "gh") (forge/path w "bin" "nix") (forge/path w "state") "unset"]
             (str/split-lines out))))
    (testing "a command named without a slash is the world's, not the harness's"
      (is (= (forge/path w "bin" "gh")
             (str/trim (:out (forge/run w {} "sh" "-c" "command -v gh"))))))))

(deftest commits-and-branches-land-in-the-bare-repository
  (forge/with-world [w cases/nothing-behind]
    (let [before (forge/tip w "o/leaf")
          after (forge/commit! w "o/leaf" {"lib.nix" "x\n" "README.md" nil} "Change")]
      (is (= after (forge/tip w "o/leaf")))
      (is (= before (forge/bare-git! w "o/leaf" "rev-parse" "master~1")))
      (is (= "D\tREADME.md\nA\tlib.nix"
             (forge/bare-git! w "o/leaf" "diff" "--name-status" "master~1" "master"))))
    (let [sha (forge/push-branch! w "o/mid" "update" {"flake.lock" (lock/write-lock lock/empty-lock)} "Update")]
      (is (= sha (forge/tip w "o/mid" "update")))
      (is (= "master" (forge/git! w "o/mid" "branch" "--show-current"))))))

(deftest a-bare-repository-can-refuse-pushes
  (forge/with-world [w cases/nothing-behind]
    (forge/refuse-pushes! w "o/leaf" "pushes are refused")
    (is (thrown-with-msg? clojure.lang.ExceptionInfo #"pushes are refused"
                          (forge/commit! w "o/leaf" {"x" "1"} "Refused")))
    (forge/accept-pushes! w "o/leaf")
    (let [sha (forge/commit! w "o/leaf" {"y" "1"} "Accepted")]
      (is (= sha (forge/tip w "o/leaf"))))
    (testing "named without case, under the name the hook reads"
      (forge/refuse-pushes! w "O/LEAF" "refused by another name")
      (is (= ["o/leaf"] (map #(str (fs/relativize (forge/path w "stub" "refuse-pushes") %))
                             (fs/glob (forge/path w "stub" "refuse-pushes") "*/*"))))
      (is (thrown-with-msg? clojure.lang.ExceptionInfo #"refused by another name"
                            (forge/commit! w "o/leaf" {"z" "1"} "Refused")))
      (forge/accept-pushes! w "O/Leaf")
      (is (some? (forge/commit! w "o/leaf" {"z" "1"} "Accepted"))))))

(deftest the-stubs-run-with-the-hook-s-shell
  (forge/with-world [w cases/nothing-behind]
    (doseq [command (keys forge/stubs)]
      (is (= "#!/bin/sh" (first (str/split-lines (slurp (forge/path w "bin" command))))) command))))

(deftest a-push-can-be-held-and-killed
  (forge/with-world [w cases/nothing-behind]
    (let [before (forge/tip w "o/leaf")]
      (forge/git! w "o/leaf" "commit" "--quiet" "--allow-empty" "--message" "Held")
      (forge/hold! w "push")
      (let [push (forge/start w {:dir (forge/checkout w "o/leaf")} "git" "push" "--quiet" "origin" "master")]
        (forge/await-started w "push" 1)
        (is (= before (forge/tip w "o/leaf")))
        (p/destroy-tree push)
        @push
        (forge/release! w "push")
        (is (= before (forge/tip w "o/leaf")))))))

(deftest every-case-builds
  (doseq [[name spec] cases/all]
    (testing name
      (forge/with-world [w spec]
        (doseq [{:keys [repository dir inputs]} (forge/flakes (:repositories spec))]
          (is (= (set (keys inputs))
                 (set (keys (lock/root-inputs (forge/lock-at w repository dir)))))
              (str repository " " dir)))))))

(deftest the-cases-have-the-shapes-they-name
  (testing "nothing behind: the consumer pins the leaf's tip"
    (forge/with-world [w cases/nothing-behind]
      (is (= (forge/tip w "o/leaf") (forge/locked-rev w "o/mid" "" "leaf")))))
  (testing "the dev shell cycle: the aggregator is behind a skill repository by a skill and its dev shell"
    (forge/with-world [w cases/dev-shell-cycle]
      (let [pinned (forge/locked-rev w "o/aggregator" "" "skills-a")
            files (forge/bare-git! w "o/skills-a" "diff" "--name-only" pinned "master")]
        (is (= ["skills-devshell/flake.lock" "skills-devshell/flake.nix" "skills/a/SKILL.md"]
               (str/split-lines files)))
        (is (= (forge/bare-git! w "o/aggregator" "rev-parse" "master")
               (forge/locked-rev w "o/skills-b" "skills-devshell" "aggregator")))
        (testing "and the shared leaf is behind for both skill roots and the aggregator"
          (doseq [[repository dir] [["o/skills-a" ""] ["o/skills-b" ""] ["o/aggregator" ""]]]
            (is (= (forge/bare-git! w "o/leaf" "rev-parse" "master~1")
                   (forge/locked-rev w repository dir "leaf"))
                repository))))))
  (testing "a git+ssh input is locked by its URL and its branch"
    (forge/with-world [w cases/git-ssh-input]
      (let [node (get-in (forge/lock-at w "o/consumer" "") ["nodes" "private"])]
        (is (= {"type" "git" "url" "ssh://git@github.com/o/private"} (get node "original")))
        (is (= "refs/heads/master" (get-in node ["locked" "ref"])))
        (is (= 2 (get-in node ["locked" "revCount"]))))))
  (testing "an input that follows another is a path, with no node of its own"
    (forge/with-world [w cases/follows]
      (let [top (forge/lock-at w "o/top" "")]
        (is (= {"base" ["base"]} (get-in top ["nodes" "mid" "inputs"])))
        (is (= #{"root" "base" "mid"} (set (keys (get top "nodes")))))
        (is (str/includes? (slurp (str (fs/path (forge/checkout w "o/top") "flake.nix")))
                           "\"mid\".inputs.\"base\".follows = \"base\";")))))
  (testing "an external input is locked at its own repository's one commit, outside the forge"
    (forge/with-world [w cases/external-input]
      (let [node (get-in (forge/lock-at w "o/app" "") ["nodes" "nixpkgs"])]
        (is (= (git/git {:git-dir (forge/external-bare w "NixOS/nixpkgs") :env (forge/process-env w)}
                        "rev-parse" "nixos-unstable")
               (get-in node ["locked" "rev"])))
        (is (= {"type" "git" "url" "ssh://git@github.com/NixOS/nixpkgs" "ref" "nixos-unstable"}
               (get node "original")))
        (is (not (fs/exists? (forge/bare w "NixOS/nixpkgs")))))))
  (testing "a sub-flake input names its directory"
    (forge/with-world [w cases/sub-flake]
      (is (= "sub" (get-in (forge/lock-at w "o/app" "") ["nodes" "lib-sub" "original" "dir"])))))
  (testing "an out-of-scope parent brings the leaf as a transitive node"
    (forge/with-world [w cases/transitive-out-of-scope-parent]
      (let [top (forge/lock-at w "o/top" "")]
        (is (= ["middle"] (keys (lock/root-inputs top))))
        (is (= "ssh://git@github.com/o/leaf" (get-in top ["nodes" "leaf" "original" "url"]))))))
  (testing "the commits after an ignored path's consumer's pin touch only that path"
    (forge/with-world [w cases/ignored-path-commit]
      (is (= ["dev/flake.nix" "dev/notes.md"]
             (str/split-lines (forge/bare-git! w "o/lib" "diff" "--name-only"
                                               (forge/locked-rev w "o/app" "" "lib") "master")))))))
