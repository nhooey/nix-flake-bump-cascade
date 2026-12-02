(ns nix-flake-bump-cascade.plan-files
  "Reads the plan's files, the shipped defaults, the plan file and its
  manifest file, and hands their texts to the pure
  `nix-flake-bump-cascade.plan`."
  (:require [clojure.java.io :as io]
            [nix-flake-bump-cascade.plan :as plan]))

(def defaults-resource
  "The shipped defaults file, on the classpath."
  "nix-flake-bump-cascade/defaults.yaml")

(defn defaults-text
  "The shipped defaults file's text."
  []
  (slurp (io/resource defaults-resource)))

(defn defaults-layer []
  (plan/read-layer (str "defaults: " (.getPath (io/resource defaults-resource))) (defaults-text)))

(defn- file-layer
  "The layer of the YAML file at `path`, or `{:error}` when it's no file."
  [label path]
  (let [f (io/file path)]
    (if (.isFile f)
      (assoc (plan/read-layer (str label ": " path) (slurp f)) :path path)
      {:error (str label ": " path ": no such file")})))

(defn load-plan
  "Reads the plan file `plan-file`, relative to `cwd`, over the shipped
  defaults, with the manifest file it names, `~` meaning `home`; returns
  what `nix-flake-bump-cascade.plan/effective-plan` does."
  [{:keys [cwd home plan-file]}]
  (if-let [plan-path (plan/absolute-path cwd home plan-file)]
    (let [plan-layer (file-layer "plan" plan-path)
          manifest-path (when-not (:error plan-layer)
                          (plan/manifest-file plan-layer (plan/parent-dir plan-path) home))]
      (plan/effective-plan {:defaults (defaults-layer)
                            :plan plan-layer
                            :manifest (when manifest-path (file-layer "repositories-from" manifest-path))
                            :plan-path plan-path
                            :home home}))
    {:errors [(str "plan: " (plan/render-value plan-file) " must be a path")]}))
