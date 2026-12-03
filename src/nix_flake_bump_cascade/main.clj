(ns nix-flake-bump-cascade.main
  "The command line: `nix-flake-bump-cascade <command> [options] [arguments]`,
  each command with options of its own, parsed by babashka.cli."
  (:require [babashka.cli :as cli]
            [cheshire.core :as json]
            [clojure.java.io :as io]
            [clojure.string :as str]
            [nix-flake-bump-cascade.forge :as forge]
            [nix-flake-bump-cascade.plan :as plan]
            [nix-flake-bump-cascade.plan-files :as plan-files]
            [nix-flake-bump-cascade.runner :as runner]
            [nix-flake-bump-cascade.steps :as steps]))

(defn- steps-branch-errors
  "Each step branch `plan/check-step-branches` refuses, as a line naming
  the file the branch template came from."
  [config origins steps]
  (for [{:keys [path message]} (plan/check-step-branches config steps)]
    (str (plan/origin-of origins path) ": " (plan/path-string path) " " message)))

(defn- read-snapshot
  "The snapshot file at `path`, relative to `cwd`, parsed with string keys,
  as `{:snapshot}`, or `{:error}`."
  [cwd home path]
  (let [absolute (try (plan/absolute-path cwd home path) (catch Exception _ nil))
        f (some-> absolute io/file)]
    (cond
      (nil? f) {:error (str "snapshot: " (pr-str path) " isn't a path")}
      (not (.isFile f)) {:error (str "snapshot: " f ": no such file")}
      :else (try {:snapshot (json/parse-string (slurp f))}
                 (catch Exception e {:error (str "snapshot: " f ": isn't JSON: " (ex-message e))})))))

(defn- lines [messages]
  (str (str/join "\n" messages) "\n"))

(defn- derive-plan
  "`plan` without `--show-config`: derives the steps from the plan and the
  snapshot and prints them, or the cycle or the snapshot's lack that stops
  the derivation, with exit 1."
  [{:keys [config origins]} snapshot json?]
  (let [problems (steps/snapshot-problems snapshot)
        {:keys [errors cycles] :as derivation} (when (empty? problems) (steps/derive-steps config snapshot))
        branch-errors (steps-branch-errors config origins (:steps derivation))]
    (cond
      (seq problems) {:exit 1 :err (lines problems)}
      (seq errors) {:exit 1 :err (lines errors)}
      (seq cycles) {:exit 1 :err (steps/show-cycles cycles)}
      (seq branch-errors) {:exit 2 :err (lines branch-errors)}
      json? {:exit 0 :out (str (json/generate-string (steps/as-data derivation) {:pretty true}) "\n")}
      :else {:exit 0 :out (steps/show derivation)})))

(defn- load-plan-or-error [{:keys [opts cwd home]} f]
  (let [{:keys [errors] :as loaded} (plan-files/load-plan {:cwd cwd :home home :plan-file (:plan opts)})]
    (if (seq errors)
      {:exit 2 :err (lines errors)}
      (f loaded))))

(defn- plan-command
  "`plan`: derives and prints the steps (from `--snapshot` or a live forge
  snapshot), or prints the effective plan or the shipped defaults."
  [{:keys [opts args cwd home env] :as req}]
  (let [{:keys [show-config show-defaults snapshot json]} opts]
    (cond
      (seq args) {:usage (str "plan takes no arguments, not " (str/join " " args))}
      show-defaults {:exit 0 :out (plan-files/defaults-text)}
      (not (:plan opts)) {:usage "plan needs --plan <file>"}
      (and show-config (or snapshot json)) {:usage "plan --show-config takes no --snapshot or --json"}
      :else
      (load-plan-or-error
       req
       (fn [loaded]
         (cond
           show-config {:exit 0 :out (plan/show-config loaded)}
           snapshot (let [{:keys [error] :as read} (read-snapshot cwd home snapshot)]
                      (if error
                        {:exit 2 :err (lines [error])}
                        (derive-plan loaded (:snapshot read) json)))
           :else (let [{:keys [snapshot error]} (forge/take-snapshot {:dir cwd :env env} (:config loaded))]
                   (if error
                     {:exit 1 :err (lines [error])}
                     (derive-plan loaded snapshot json)))))))))

(defn- run-command [{:keys [opts args cwd env] :as req}]
  (cond
    (seq args) {:usage (str "run takes no arguments, not " (str/join " " args))}
    (not (:plan opts)) {:usage "run needs --plan <file>"}
    :else (load-plan-or-error req #(runner/run-command {:loaded % :opts opts :ctx {:dir cwd :env env}}))))

(defn- status-command [{:keys [opts args cwd env] :as req}]
  (cond
    (seq args) {:usage (str "status takes no arguments, not " (str/join " " args))}
    (not (:plan opts)) {:usage "status needs --plan <file>"}
    :else (load-plan-or-error req #(runner/status-command {:loaded % :opts opts :ctx {:dir cwd :env env}}))))

(defn- skip-command [{:keys [opts args cwd env] :as req}]
  (cond
    (not (:plan opts)) {:usage "skip needs --plan <file>"}
    (or (not (:step opts)) (seq args)) {:usage "skip needs one <step> argument"}
    (str/blank? (:reason opts)) {:usage "skip needs --reason <text>"}
    :else (load-plan-or-error req #(runner/skip-command {:loaded % :opts opts :args [(:step opts)] :ctx {:dir cwd :env env}}))))

(defn- retry-command [{:keys [opts args cwd env] :as req}]
  (cond
    (not (:plan opts)) {:usage "retry needs --plan <file>"}
    (or (not (:step opts)) (seq args)) {:usage "retry needs one <step> argument"}
    :else (load-plan-or-error req #(runner/retry-command {:loaded % :opts opts :args [(:step opts)] :ctx {:dir cwd :env env}}))))

(defn- verify-command [{:keys [opts args cwd env] :as req}]
  (cond
    (seq args) {:usage (str "verify takes no arguments, not " (str/join " " args))}
    (not (:plan opts)) {:usage "verify needs --plan <file>"}
    :else (load-plan-or-error req #(runner/verify-command {:loaded % :opts opts :ctx {:dir cwd :env env}}))))

(def commands
  {"plan" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}
                  :snapshot {:desc "the snapshot of the forge, JSON, to derive the steps from" :ref "<file>" :coerce :string}
                  :json {:desc "print the steps as JSON" :coerce :boolean}
                  :show-config {:desc "print the effective plan, each value with the file it came from" :coerce :boolean}
                  :show-defaults {:desc "print the shipped defaults file" :coerce :boolean}}
           :usage "plan --plan <file> [--snapshot <file>] [--json] | plan --plan <file> --show-config | plan --show-defaults"
           :run plan-command}
   "run" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}
                 :new-snapshot {:desc "take a fresh snapshot from the forge, carrying history by repository and branch" :coerce :boolean}
                 :merge {:desc "run the configured merge command on opened pull requests" :coerce :boolean}}
          :usage "run --plan <file> [--new-snapshot] [--merge]"
          :run run-command}
   "status" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}
                    :json {:desc "print the status as JSON" :coerce :boolean}}
             :usage "status --plan <file> [--json]"
             :run status-command}
   "skip" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}
                  :reason {:desc "why the step is left out" :ref "<text>" :coerce :string}}
           :args->opts [:step]
           :usage "skip --plan <file> <step> --reason <text>"
           :run skip-command}
   "retry" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}}
            :args->opts [:step]
            :usage "retry --plan <file> <step>"
            :run retry-command}
   "verify" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}}
             :usage "verify --plan <file>"
             :run verify-command}})

(defn usage []
  (str "Usage:\n"
       (str/join (for [[_ {:keys [spec usage]}] (sort-by key commands)]
                   (str "  nix-flake-bump-cascade " usage "\n"
                        (cli/format-opts {:spec spec :indent 4}) "\n")))))

(defn- usage-error [message]
  {:exit 2 :err (str "nix-flake-bump-cascade: " message "\n" (usage))})

(defn run
  "Runs the command line `args` in `cwd`, `~` meaning `home`, with optional
  `env` (defaults to the process environment), returning `{:exit :out :err}`."
  [args {:keys [cwd home env]}]
  (let [[command & more] args
        {:keys [spec run args->opts]} (get commands command)]
    (cond
      (#{"-h" "--help"} command) {:exit 0 :out (usage)}
      (nil? run) (usage-error (if command (str "unknown command " (pr-str command)) "no command"))
      :else
      (let [parse-spec (if args->opts
                         (merge spec (zipmap args->opts (repeat {:coerce :string})))
                         spec)
            cli-opts (cond-> {:spec parse-spec :restrict true}
                       args->opts (assoc :args->opts args->opts))
            parsed (try (cli/parse-args (vec more) cli-opts)
                        (catch clojure.lang.ExceptionInfo e {:error (ex-message e)}))]
        (if (:error parsed)
          (usage-error (str command ": " (:error parsed)))
          (let [result (run (assoc parsed :cwd cwd :home home :env env))]
            (if (:usage result) (usage-error (:usage result)) result)))))))

(defn -main [& args]
  (let [{:keys [exit out err]} (run args {:cwd (System/getProperty "user.dir")
                                          :home (System/getProperty "user.home")
                                          :env (into {} (System/getenv))})]
    (when out (print out) (flush))
    (when err (binding [*out* *err*] (print err) (flush)))
    (System/exit exit)))
