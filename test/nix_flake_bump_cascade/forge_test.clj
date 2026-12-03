(ns nix-flake-bump-cascade.forge-test
  (:require [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.forge :as forge]
            [nix-flake-bump-cascade.harness.cases :as cases]
            [nix-flake-bump-cascade.harness.forge :as hforge]
            [nix-flake-bump-cascade.plan :as plan]
            [nix-flake-bump-cascade.plan-files :as plan-files]
            [nix-flake-bump-cascade.steps :as steps]))

(defn- world-config
  "Builds an effective plan config for `world` with optional extra plan keys."
  [world & {:as extra}]
  (let [repos (into {} (for [{:keys [repository checkout default-branch]} (hforge/manifest world)]
                         [repository {"checkout" checkout "default-branch" default-branch}]))
        {:keys [config errors]}
        (plan/effective-plan {:defaults (plan-files/defaults-layer)
                              :plan {:source "plan: test"
                                     :data (merge {"name" "test-run" "repositories" repos} extra)}
                              :plan-path (hforge/path world "plan.yaml")
                              :home (hforge/path world "home")})]
    (assert (empty? errors) (pr-str errors))
    config))

(defn- world-ctx [world]
  {:dir (:root world) :env (hforge/process-env world)})

(deftest live-snapshot-of-one-leaf-behind-derives-one-step
  (hforge/with-world [w cases/one-leaf-behind]
    (let [config (world-config w)
          {:keys [snapshot error]} (forge/take-snapshot (world-ctx w) config)
          derivation (steps/derive-steps config snapshot)]
      (is (nil? error))
      (is (empty? (steps/snapshot-problems snapshot)))
      (is (empty? (:errors derivation)))
      (is (= [["o/mid~1" 1 ["."] []]]
             (map (juxt :id :round :dirs :needs) (:steps derivation)))))))

(deftest live-snapshot-of-dev-shell-cycle-breaks-with-ignore-paths
  (hforge/with-world [w cases/dev-shell-cycle]
    (let [config (world-config w "ignore-paths" ["skills-devshell"])
          {:keys [snapshot error]} (forge/take-snapshot (world-ctx w) config)
          derivation (steps/derive-steps config snapshot)]
      (is (nil? error))
      (is (empty? (:errors derivation)))
      (is (empty? (:cycles derivation)))
      (is (= [["o/skills-a~1" 1 ["."]]
              ["o/skills-b~1" 1 ["."]]
              ["o/aggregator~1" 2 ["."]]
              ["o/skills-a~2" 3 ["skills-devshell"]]
              ["o/skills-b~2" 3 ["skills-devshell"]]]
             (map (juxt :id :round :dirs) (:steps derivation)))))))

(deftest live-snapshot-of-ignored-path-commit-finds-nothing-behind
  (hforge/with-world [w cases/ignored-path-commit]
    (let [config (world-config w "ignore-paths" ["dev"])
          {:keys [snapshot error]} (forge/take-snapshot (world-ctx w) config)
          derivation (steps/derive-steps config snapshot)]
      (is (nil? error))
      (is (empty? (:errors derivation)))
      (is (empty? (:steps derivation))))))

(deftest live-snapshot-of-sub-flake-and-external-input
  (testing "sub-flake"
    (hforge/with-world [w cases/sub-flake]
      (let [config (world-config w)
            {:keys [snapshot error]} (forge/take-snapshot (world-ctx w) config)
            derivation (steps/derive-steps config snapshot)]
        (is (nil? error))
        (is (= ["o/app~1"] (map :id (:steps derivation)))))))
  (testing "external input is ignored by scope, in-scope leaf still behind"
    (hforge/with-world [w cases/external-input]
      (let [config (world-config w)
            {:keys [snapshot error]} (forge/take-snapshot (world-ctx w) config)
            derivation (steps/derive-steps config snapshot)]
        (is (nil? error))
        (is (= ["o/app~1"] (map :id (:steps derivation))))))))
