(ns nix-flake-bump-cascade.main
  "The command line: `nix-flake-bump-cascade <command> [options] [arguments]`,
  each command with options of its own, parsed by babashka.cli."
  (:require [babashka.cli :as cli]
            [clojure.string :as str]
            [nix-flake-bump-cascade.plan :as plan]
            [nix-flake-bump-cascade.plan-files :as plan-files]))

(defn- plan-command
  "`plan`: prints the effective plan or the shipped defaults."
  [{:keys [opts args cwd home]}]
  (let [{:keys [show-config show-defaults]} opts]
    (cond
      (seq args) {:usage (str "plan takes no arguments, not " (str/join " " args))}
      show-defaults {:exit 0 :out (plan-files/defaults-text)}
      (not (:plan opts)) {:usage "plan needs --plan <file>"}
      (not show-config) {:usage "plan takes --show-config or --show-defaults"}
      :else (let [{:keys [errors] :as loaded} (plan-files/load-plan {:cwd cwd :home home :plan-file (:plan opts)})]
              (if (seq errors)
                {:exit 2 :err (str (str/join "\n" errors) "\n")}
                {:exit 0 :out (plan/show-config loaded)})))))

(def commands
  {"plan" {:spec {:plan {:desc "the plan file, YAML" :ref "<file>" :coerce :string}
                  :show-config {:desc "print the effective plan, each value with the file it came from" :coerce :boolean}
                  :show-defaults {:desc "print the shipped defaults file" :coerce :boolean}}
           :usage "plan --plan <file> --show-config | plan --show-defaults"
           :run plan-command}})

(defn usage []
  (str "Usage:\n"
       (str/join (for [[_ {:keys [spec usage]}] (sort-by key commands)]
                   (str "  nix-flake-bump-cascade " usage "\n"
                        (cli/format-opts {:spec spec :indent 4}) "\n")))))

(defn- usage-error [message]
  {:exit 2 :err (str "nix-flake-bump-cascade: " message "\n" (usage))})

(defn run
  "Runs the command line `args` in `cwd`, `~` meaning `home`, returning
  `{:exit :out :err}`."
  [args {:keys [cwd home]}]
  (let [[command & more] args
        {:keys [spec run]} (get commands command)]
    (cond
      (#{"-h" "--help"} command) {:exit 0 :out (usage)}
      (nil? run) (usage-error (if command (str "unknown command " (pr-str command)) "no command"))
      :else
      (let [parsed (try (cli/parse-args (vec more) {:spec spec :restrict true})
                        (catch clojure.lang.ExceptionInfo e {:error (ex-message e)}))]
        (if (:error parsed)
          (usage-error (str command ": " (:error parsed)))
          (let [result (run (assoc parsed :cwd cwd :home home))]
            (if (:usage result) (usage-error (:usage result)) result)))))))

(defn -main [& args]
  (let [{:keys [exit out err]} (run args {:cwd (System/getProperty "user.dir")
                                          :home (System/getProperty "user.home")})]
    (when out (print out) (flush))
    (when err (binding [*out* *err*] (print err) (flush)))
    (System/exit exit)))
