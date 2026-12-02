(ns nix-flake-bump-cascade.harness.stub.nix-test
  (:require
   [babashka.fs :as fs]
   [babashka.process :as p]
   [clojure.string :as str]
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.cases :as cases]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]
   [nix-flake-bump-cascade.harness.forge :as forge]
   [nix-flake-bump-cascade.harness.lock :as lock]
   [nix-flake-bump-cascade.harness.stub.nix :as nix]))

(deftest arguments-are-parsed-with-the-flags-nix-takes
  (is (= {:positional ["flake" "update" "a" "b"] :command ["flake" "update"] :inputs ["a" "b"] :flake "sub"}
         (nix/parse-args ["--extra-experimental-features" "nix-command flakes" "flake" "update" "--refresh"
                          "a" "--flake" "sub" "b"])))
  (is (nil? (nix/parse-args ["flake" "check" "--impure"]))))

(defn- local-lock [w repository]
  (lock/read-lock (slurp (str (fs/path (forge/checkout w repository) "flake.lock")))))

(defn- nix-in [w repository & args]
  (apply forge/run w {:dir (forge/checkout w repository)} "nix" args))

(defn- write-flake-nix! [w repository inputs]
  (spit (str (fs/path (forge/checkout w repository) "flake.nix")) (flake-nix/write repository inputs)))

(deftest flake-update-is-real-nix
  (forge/with-world [w cases/nothing-behind]
    (testing "which writes no lock for a flake without inputs"
      (is (zero? (:exit (nix-in w "o/leaf" "flake" "lock"))))
      (is (not (fs/exists? (fs/path (forge/checkout w "o/leaf") "flake.lock")))))
    (let [{:keys [exit]} (nix-in w "o/mid" "flake" "update")]
      (is (zero? exit)))
    (is (= [["flake" "lock"] ["flake" "update"]] (map #(get % "args") (forge/calls w "nix"))))))

(deftest flake-update-locks-each-named-input-at-its-tip
  (forge/with-world [w cases/three-level-chain]
    (let [mid-tip (forge/commit! w "o/mid" {"lib.nix" "x\n"} "Change the middle")
          before (local-lock w "o/top")
          {:keys [exit err]} (nix-in w "o/top" "flake" "update" "--refresh" "mid")
          after (local-lock w "o/top")]
      (is (zero? exit) err)
      (is (str/includes? err "Updated input 'mid'"))
      (is (= mid-tip (get-in after ["nodes" "mid" "locked" "rev"])))
      (testing "the input's own lock is grafted again, so the transitive leaf stays the middle's"
        (is (= (get-in before ["nodes" "leaf"]) (get-in after ["nodes" "leaf"]))))
      (testing "the transitive leaf moves once the middle's lock moves"
        (nix-in w "o/mid" "flake" "update" "leaf")
        (forge/git! w "o/mid" "commit" "--quiet" "--all" "--message" "Update leaf")
        (forge/git! w "o/mid" "push" "--quiet" "origin" "master")
        (nix-in w "o/top" "flake" "update")
        (is (= (forge/tip w "o/leaf") (get-in (local-lock w "o/top") ["nodes" "leaf" "locked" "rev"])))))))

(deftest flake-update-follows-a-git-ssh-url-and-a-sub-flake
  (forge/with-world [w cases/git-ssh-input]
    (nix-in w "o/consumer" "flake" "update" "private")
    (is (= (forge/tip w "o/private") (get-in (local-lock w "o/consumer") ["nodes" "private" "locked" "rev"]))))
  (forge/with-world [w cases/sub-flake]
    (nix-in w "o/app" "flake" "update" "--flake" "." "lib-sub")
    (let [node (get-in (local-lock w "o/app") ["nodes" "lib-sub"])]
      (is (= (forge/tip w "o/lib") (get-in node ["locked" "rev"])))
      (is (= "sub" (get-in node ["locked" "dir"]))))))

(deftest flake-update-reads-the-inputs-from-flake-nix
  (forge/with-world [w cases/rewrite-inputs]
    (testing "a renamed input is locked by its new name and the old entry is dropped"
      (write-flake-nix! w "o/app" {"new" "o/new-pkgs"})
      (let [{:keys [exit err]} (nix-in w "o/app" "flake" "update" "--refresh" "new")
            l (local-lock w "o/app")]
        (is (zero? exit) err)
        (is (= {"new" "new"} (lock/root-inputs l)))
        (is (= (forge/tip w "o/new-pkgs") (get-in l ["nodes" "new" "locked" "rev"])))
        (is (= #{"root" "new"} (set (keys (get l "nodes")))))))
    (testing "an input whose url changed is relocked by flake lock though not named"
      (write-flake-nix! w "o/app" {"new" {:repository "o/new-pkgs" :ref "master"}})
      (let [{:keys [exit err]} (nix-in w "o/app" "flake" "lock")]
        (is (zero? exit) err))
      (is (= "master" (get-in (local-lock w "o/app") ["nodes" "new" "original" "ref"]))))
    (testing "an input flake.nix doesn't declare is Nix's warning, which changes nothing"
      (let [before (local-lock w "o/app")
            {:keys [exit err]} (nix-in w "o/app" "flake" "update" "old")]
        (is (zero? exit) err)
        (is (str/includes? err "warning: 'old' does not match any input of this flake") err)
        (is (= before (local-lock w "o/app")))))))

(deftest flake-update-keeps-follows-and-external-inputs
  (forge/with-world [w cases/follows]
    (nix-in w "o/top" "flake" "update" "base")
    (let [l (local-lock w "o/top")]
      (is (= (forge/tip w "o/base") (get-in l ["nodes" "base" "locked" "rev"])))
      (is (= {"base" ["base"]} (get-in l ["nodes" "mid" "inputs"])))))
  (forge/with-world [w cases/external-input]
    (let [before (get-in (local-lock w "o/app") ["nodes" "nixpkgs"])
          {:keys [exit err]} (nix-in w "o/app" "flake" "update")]
      (is (zero? exit) err)
      (is (= before (get-in (local-lock w "o/app") ["nodes" "nixpkgs"])))
      (is (= (forge/tip w "o/leaf") (get-in (local-lock w "o/app") ["nodes" "leaf" "locked" "rev"]))))))

(deftest flake-update-fails-as-nix-does
  (forge/with-world [w cases/one-leaf-behind]
    (let [dir (forge/checkout w "o/mid")
          before (slurp (str (fs/path dir "flake.lock")))]
      (testing "on a flake.nix it can't fetch an input of"
        (spit (str (fs/path dir "flake.nix")) (flake-nix/write "o/mid" {"leaf" "o/absent"}))
        (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "update" "leaf")]
          (is (= 1 exit))
          (is (str/includes? err "error:") err))
        (forge/git! w "o/mid" "checkout" "--quiet" "--" "flake.nix"))
      (testing "where the update marker says so"
        (spit (str (fs/path dir forge/update-marker)) "the leaf can't be fetched\n")
        (doseq [command [["flake" "update" "leaf"] ["flake" "lock"]]]
          (let [{:keys [exit err]} (apply nix-in w "o/mid" command)]
            (is (= 1 exit))
            (is (= "error: the leaf can't be fetched\n" err)))))
      (is (= before (slurp (str (fs/path dir "flake.lock"))))))))

(deftest flake-update-can-be-held-and-killed
  (forge/with-world [w cases/one-leaf-behind]
    (let [dir (forge/checkout w "o/mid")
          before (slurp (str (fs/path dir "flake.lock")))]
      (forge/hold! w "nix-flake-update")
      (let [update (forge/start w {:dir dir} "nix" "flake" "update")]
        (forge/await-started w "nix-flake-update" 1)
        (p/destroy-tree update)
        @update
        (forge/release! w "nix-flake-update")
        (is (= before (slurp (str (fs/path dir "flake.lock")))))))))

(deftest flake-check-fails-where-the-marker-says
  (forge/with-world [w cases/nothing-behind]
    (let [dir (forge/checkout w "o/mid")]
      (is (zero? (:exit (nix-in w "o/mid" "flake" "check"))))
      (spit (str (fs/path dir forge/check-marker)) "attribute 'x' missing\n")
      (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "check" "--print-build-logs" ".")]
        (is (= 1 exit))
        (is (= "error: attribute 'x' missing\n" err)))
      (is (= [["start" nil] ["end" true] ["start" nil] ["end" false]]
             (map (juxt #(get % "event") #(get % "passed")) (forge/check-events w)))))))

(defn- add-sub-flake!
  "Gives `repository`'s checkout a directory `sub` holding a copy of its
  `flake.nix`, staged, since Nix reads only the files git tracks, so a
  reference to `sub` names a directory with a flake."
  [w repository]
  (let [dir (forge/checkout w repository)]
    (fs/create-dirs (fs/path dir "sub"))
    (fs/copy (fs/path dir "flake.nix") (fs/path dir "sub" "flake.nix"))
    (forge/git! w repository "add" "--" "sub/flake.nix")))

(deftest flake-check-takes-only-a-directory-path
  (forge/with-world [w cases/nothing-behind]
    (add-sub-flake! w "o/mid")
    (doseq [ref ["github:o/mid" ".#checks" "?dir=x" "./absent"]]
      (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "check" ref)]
        (is (= 1 exit) ref)
        (is (str/starts-with? err "error: ") err)))
    (testing "a bare word is an indirect flake id, as Nix reads it, even where a directory has its name"
      (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "check" "sub")]
        (is (= 1 exit))
        (is (= "error: cannot find flake 'flake:sub' in the flake registries\n" err))))
    (is (= 1 (:exit (nix-in w "o/mid" "flake" "check" "." "./sub"))))
    (is (empty? (forge/check-events w)))
    (doseq [ref ["." "./sub" "path:sub" "path:." (forge/checkout w "o/mid")]]
      (is (zero? (:exit (nix-in w "o/mid" "flake" "check" ref))) ref))))

(deftest flake-update-takes-only-a-directory-path
  (forge/with-world [w cases/nothing-behind]
    (add-sub-flake! w "o/mid")
    (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "update" "--flake" "sub")]
      (is (= 1 exit))
      (is (= "error: cannot find flake 'flake:sub' in the flake registries\n" err)))
    (is (not (fs/exists? (fs/path (forge/checkout w "o/mid") "sub" "flake.lock"))))
    (is (zero? (:exit (nix-in w "o/mid" "flake" "update" "--flake" "./sub"))))
    (is (fs/exists? (fs/path (forge/checkout w "o/mid") "sub" "flake.lock")))))

(deftest flake-update-locks-an-input-that-isn-t-a-flake-alone
  (forge/with-world [w cases/three-level-chain]
    (write-flake-nix! w "o/top" {"mid" {:repository "o/mid" :flake false}})
    (let [{:keys [exit err]} (nix-in w "o/top" "flake" "update")
          l (local-lock w "o/top")
          node (get-in l ["nodes" "mid"])]
      (is (zero? exit) err)
      (is (false? (get node "flake")))
      (is (= (forge/tip w "o/mid") (get-in node ["locked" "rev"])))
      (is (not (contains? node "inputs")))
      (is (= #{"root" "mid"} (set (keys (get l "nodes"))))))))

(deftest flake-update-follows-a-ref-given-in-full-and-keeps-it-as-written
  (forge/with-world [w cases/one-leaf-behind]
    (write-flake-nix! w "o/mid" {"leaf" {:repository "o/leaf" :ref "refs/heads/master"}})
    (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "update")
          locked (get-in (local-lock w "o/mid") ["nodes" "leaf" "locked"])]
      (is (zero? exit) err)
      (is (= (forge/tip w "o/leaf") (get locked "rev")))
      (is (= "refs/heads/master" (get locked "ref"))))
    (testing "a branch named alone, kept as written too"
      (write-flake-nix! w "o/mid" {"leaf" {:repository "o/leaf" :ref "master"}})
      (nix-in w "o/mid" "flake" "update")
      (is (= "master" (get-in (local-lock w "o/mid") ["nodes" "leaf" "locked" "ref"]))))
    (testing "and one that names no commit is an error"
      (write-flake-nix! w "o/mid" {"leaf" {:repository "o/leaf" :ref "refs/heads/absent"}})
      (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "update")]
        (is (= 1 exit))
        (is (str/includes? err "error:") err)))))

(deftest flake-update-relays-nix-s-refusal-of-a-flake-nix
  (forge/with-world [w cases/one-leaf-behind]
    (let [dir (forge/checkout w "o/mid")
          before (slurp (str (fs/path dir "flake.lock")))]
      (fs/copy "test/resources/harness/flake-nix/interpolated-leaf-url.nix" (fs/path dir "flake.nix")
               {:replace-existing true})
      (let [{:keys [exit err]} (nix-in w "o/mid" "flake" "update")]
        (is (= 1 exit))
        (is (str/includes? err "error:") err)
        (is (str/includes? err "inputs.leaf.url") err))
      (is (= before (slurp (str (fs/path dir "flake.lock"))))))))

(deftest flake-check-records-how-many-run-at-once
  (forge/with-world [w cases/four-leaves]
    (forge/hold! w "nix-flake-check")
    (let [runs (mapv #(forge/start w {:dir (forge/checkout w (str "o/app-" %))} "nix" "flake" "check")
                     (range 1 4))]
      (forge/await-started w "nix-flake-check" 3)
      (forge/release! w "nix-flake-check")
      (is (every? zero? (map (comp :exit deref) runs)))
      (is (= 3 (forge/max-concurrent-checks w)))
      (is (= 6 (count (forge/check-events w)))))))

(deftest unexpected-calls-fail
  (forge/with-world [w cases/nothing-behind]
    (let [{:keys [exit err]} (forge/run w {} "nix" "build" ".#x")]
      (is (= 1 exit))
      (is (str/includes? err "unexpected call: nix build .#x")))))
