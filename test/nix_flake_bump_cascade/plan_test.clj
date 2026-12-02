(ns nix-flake-bump-cascade.plan-test
  (:require [babashka.fs :as fs]
            [clj-yaml.core :as yaml]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]
            [edamame.core :as edamame]
            [nix-flake-bump-cascade.main :as main]
            [nix-flake-bump-cascade.plan :as plan]
            [nix-flake-bump-cascade.plan-files :as plan-files]))

(def defaults (:data (plan/parse-yaml (plan-files/defaults-text))))

(def manifest {"octo/widgets" {"checkout" "/src/widgets" "default-branch" "main"}
               "octo/gears" {"checkout" "/src/gears" "default-branch" "master"}})

(def minimal {"name" "spring" "repositories" manifest})

(defn- yaml-text [data]
  (if (string? data) data (yaml/generate-string data :dumper-options {:flow-style :block})))

(defn- write-file [dir file data]
  (let [f (fs/path dir file)]
    (fs/create-dirs (fs/parent f))
    (spit (str f) (yaml-text data))
    (str f)))

(defn- with-dir [f]
  (let [dir (str (fs/create-temp-dir))]
    (try (f dir) (finally (fs/delete-tree dir)))))

(defn- load-in [dir plan-file]
  (plan-files/load-plan {:cwd dir :home (str dir "/home") :plan-file plan-file}))

(defn- load-data
  "Loads `data`, a map or YAML text, as a plan file in a temporary folder."
  [data]
  (with-dir #(load-in % (write-file % "plan.yaml" data))))

(defn- errors-of [data]
  (str/join "\n" (:errors (load-data data))))

(defn- are-errors [cases]
  (doseq [[data expected] cases]
    (testing (pr-str data)
      (is (str/includes? (errors-of data) expected)))))

;; The defaults file.

(deftest the-defaults-file-parses-and-passes-the-schema
  (is (map? defaults))
  (is (empty? (plan/check-value plan/schema defaults []))))

(defn- fixed-paths
  "The paths of `data` the schema names by a fixed key."
  ([data] (fixed-paths data plan/schema []))
  ([data spec path]
   (when (and (= :record (:kind spec)) (map? data))
     (mapcat (fn [[k v]]
               (let [p (conj path k)]
                 (cons p (fixed-paths v (get-in spec [:keys k]) p))))
             data))))

(deftest the-defaults-file-holds-every-schema-key-and-no-other
  (is (= (set (plan/record-paths)) (set (fixed-paths defaults)))))

(defn uncommented-keys
  "The path of each key in the YAML `text` with no comment line right
  above it."
  [text]
  (let [lines (str/split-lines text)]
    (for [{:keys [path start key?]} (:nodes (plan/parse-yaml text))
          :when key?
          :let [above (get lines (dec (:line start)))]
          :when (not (and above (str/starts-with? (str/triml above) "#")))]
      path)))

(deftest every-key-of-the-defaults-file-has-a-comment
  (is (= [["b"]] (uncommented-keys "# a\na: 1\nb: 2\n")) "the check finds a key with no comment")
  (is (empty? (uncommented-keys (plan-files/defaults-text)))))

;; Every key the program reads is in the defaults file.

(def ^:private plan-ns 'nix-flake-bump-cascade.plan)

(defn- plan-names
  "How a source file's `ns` form names `plan/value`: `:self` in the plan
  namespace, else its alias and whether it refers `value`."
  [[_ ns-name & clauses]]
  (if (= plan-ns ns-name)
    {:self true}
    (let [spec (some (fn [clause]
                       (when (and (seq? clause) (= :require (first clause)))
                         (some #(when (and (vector? %) (= plan-ns (first %))) %) (rest clause))))
                     clauses)
          option (fn [k] (second (drop-while #(not= k %) spec)))
          refer (option :refer)]
      {:alias (option :as)
       :refer (or (= :all refer) (and (sequential? refer) (some #{'value} refer)))})))

(defn- value-symbol? [{:keys [self alias refer]} form]
  (and (symbol? form)
       (or (and (or self refer) (= 'value form))
           (and alias (= (str alias) (namespace form)) (= "value" (name form))))))

(def ^:private top-level-keys (set (keys (:keys plan/schema))))

(defn- literal-path [args]
  (when (every? string? args) (vec args)))

(defn read-paths
  "Each key path the sources under `src-dir` read, parsed with a Clojure
  reader, as `{:file :path}`: each `plan/value` call, and each `get` or
  `get-in` whose literal key starts at a top-level plan key. A path that
  isn't literal strings, and `plan/value` named anywhere but at the head of
  a call, is `:path nil`."
  [src-dir]
  (for [f (sort (map str (fs/glob src-dir "**.clj")))
        :let [[ns-form & forms] (edamame/parse-string-all (slurp f) {:all true :auto-resolve {:current 'user}})
              names (plan-names ns-form)
              forms (remove #(and (seq? %) (= 'defn (first %)) (= 'value (second %))) forms)]
        form (tree-seq coll? seq forms)
        :when (coll? form)
        read (concat
              (when (seq? form)
                (let [[head a b & more] form]
                  (cond
                    (value-symbol? names head) [(literal-path (cons b more))]
                    (and (= 'get-in head) (vector? b) (top-level-keys (first b))) [(literal-path b)]
                    (and (= 'get head) (top-level-keys b)) [[b]])))
              (for [x (if (seq? form) (rest form) form) :when (value-symbol? names x)] nil))]
    {:file f :path read}))

(defn missing-read-keys
  "The reads, from `read-paths`, that `defaults` lacks: a path is held when
  each fixed key down it is in `defaults`."
  [defaults reads]
  (remove (fn [{:keys [path]}]
            (and path
                 (loop [data defaults, spec plan/schema, [k & more] path]
                   (cond
                     (nil? k) true
                     (not= :record (:kind spec)) true
                     (not (contains? data k)) false
                     :else (recur (get data k) (get-in spec [:keys k]) more)))))
          reads))

(deftest the-defaults-file-holds-every-key-the-program-reads
  (let [reads (read-paths "src")]
    (is (< 10 (count reads)) "the scan finds the program's reads")
    (is (empty? (missing-read-keys defaults reads)))))

(deftest the-key-read-check-finds-each-kind-of-read
  (with-dir
    (fn [dir]
      (spit (str (fs/path dir "a.clj"))
            (str "(ns a (:require [nix-flake-bump-cascade.plan :as p :refer [value]]))\n"
                 "(p/value c \"limits\" \"updates\")\n"
                 "(value c \"limits\" \"chekcs\")\n"
                 "(apply p/value c path)\n"
                 "(get-in c [\"merge\" \"cmd\"])\n"
                 "(get c \"nmae\")\n"
                 "(get-in entry [\"checkout\"])\n"))
      (let [reads (read-paths dir)]
        (is (= [["limits" "updates"] ["limits" "chekcs"] nil ["merge" "cmd"]]
               (map :path reads))
            "`get` of an unknown top-level key isn't counted, and isn't a plan read")
        (is (= [["limits" "chekcs"] nil ["merge" "cmd"]]
               (map :path (missing-read-keys defaults reads))))))))

(deftest a-key-the-program-reads-and-the-defaults-lack-fails-the-check
  (is (= [["inputs" "exclude"]]
         (distinct (map :path (missing-read-keys (update defaults "inputs" dissoc "exclude") (read-paths "src")))))))

(deftest the-accessor-refuses-a-key-the-schema-lacks
  (is (= 4 (plan/value defaults "limits" "updates")))
  (is (thrown? clojure.lang.ExceptionInfo (plan/value defaults "limits" "checks"))
      "the machine-wide check limit is no plan key"))

;; Merging.

(deftest a-plan-of-name-and-manifest-gives-the-defaults
  (let [{:keys [config errors]} (load-data minimal)]
    (is (nil? errors))
    (is (= (dissoc (merge defaults minimal) "merge") (dissoc config "merge")))
    (is (fs/absolute? (get-in config ["merge" "cwd"])) "cwd \".\" is the plan file's folder")))

(deftest a-sparse-plan-changes-only-its-keys
  (let [{:keys [config]} (load-data (assoc minimal "skip-flakes" {"default" ["tests"]}))]
    (is (= {"default" ["tests"] "repositories" {}} (get config "skip-flakes")))))

(deftest a-list-replaces-the-default-whole
  (let [{:keys [config]} (load-data (assoc minimal "inputs" {"types" ["git"]}))]
    (is (= ["git"] (get-in config ["inputs" "types"])))
    (is (= [] (get-in config ["inputs" "exclude"])))))

(deftest per-repository-maps-merge-by-repository-without-case
  (let [{:keys [config]} (load-data (assoc minimal
                                           "check" {"repositories" {"Octo/Gears" "make check"}}
                                           "flakes" {"repositories" {"octo/gears" ["." "nix/dev"]}}))]
    (is (= "nix flake check" (plan/check-command config "octo/widgets")))
    (is (= "make check" (plan/check-command config "octo/gears")))
    (is (= "discover" (plan/flake-directories config "octo/widgets")))
    (is (= ["." "nix/dev"] (plan/flake-directories config "OCTO/gears")))
    (is (= [] (plan/skipped-flakes config "octo/gears")))))

(deftest null-replaces-a-value-and-only-a-nullable-key-takes-it
  (is (= {"a" nil "b" 2}
         (:config (plan/merge-layers [{:source "x" :data {"a" 1 "b" 2}} {:source "y" :data {"a" nil}}])))
      "a null in a later layer replaces the earlier value")
  (let [{:keys [config errors]} (load-data (assoc minimal "inputs" {"include" ["octo/gears"]}))]
    (is (nil? errors))
    (is (= ["octo/gears"] (get-in config ["inputs" "include"]))))
  (let [{:keys [config errors]} (load-data (str (yaml-text minimal) "inputs:\n  include: null\n"))]
    (is (nil? errors))
    (is (nil? (get-in config ["inputs" "include"]))))
  (is (str/includes? (errors-of (str (yaml-text minimal) "limits:\n  updates: null\n"))
                     "limits.updates must be set, not null")))

;; YAML.

(def valid-text (yaml-text minimal))

(deftest a-repeated-key-is-an-error-naming-it
  (testing "at the top"
    (let [errors (errors-of (str valid-text "name: autumn\n"))]
      (is (str/starts-with? errors "plan: "))
      (is (str/includes? errors "found duplicate key name"))))
  (testing "nested"
    (is (str/includes? (errors-of (str valid-text "limits:\n  updates: 2\n  updates: 3\n"))
                       "found duplicate key updates")))
  (testing "in a manifest file"
    (with-dir
      (fn [dir]
        (write-file dir "repos.yaml" (str "octo/widgets:\n  checkout: w\n  default-branch: main\n"
                                          "  default-branch: master\n"))
        (let [errors (str/join "\n" (:errors (load-in dir (write-file dir "plan.yaml" {"name" "spring" "repositories-from" "repos.yaml"}))))]
          (is (str/starts-with? errors "repositories-from: "))
          (is (str/includes? errors "found duplicate key default-branch")))))))

(deftest yaml-features-a-plan-needs-not-are-refused
  (are-errors
   [[(str valid-text "limits:\n  updates: &n 2\n") "limits.updates has an anchor at line"]
    [(str valid-text "ignore-paths: &p [a]\nself-inputs: ignore\nskip-flakes:\n  default: *p\n") "has an anchor"]
    [(str valid-text "limits:\n  updates: !!int 2\n") "limits.updates has a tag at line"]
    [(str valid-text "limits: !!map\n  updates: 2\n") "has a tag"]
    [(str valid-text "self-inputs: !ignore x\n") "could not determine a constructor for the tag !ignore"]
    [(str valid-text "---\nname: autumn\n") "expected a single document"]
    [(str valid-text "}\n") "expected <block end>"]
    ["- a\n- b\n" "must hold a mapping, not [a, b]"]
    ["" "must hold a mapping, not null"]]))

(deftest comments-are-allowed-in-a-plan-file
  (is (nil? (:errors (load-data (str "# spring\n" valid-text "# end\n"))))))

;; Validation.

(deftest an-unknown-key-is-a-usage-error-naming-the-nearest
  (let [errors (errors-of (assoc minimal "limits" {"updtes" 3}))]
    (is (str/includes? errors "limits.updtes is no plan key; the nearest is limits.updates"))
    (is (str/starts-with? errors "plan: ")))
  (is (str/includes? (errors-of (assoc minimal "ignore_paths" []))
                     "ignore_paths is no plan key; the nearest is ignore-paths"))
  (is (str/includes? (errors-of (assoc minimal "limits" {"checks" 2}))
                     "limits.checks is no plan key")))

(deftest bad-values-are-shown-as-the-file-wrote-them
  (are-errors
   [[(str valid-text "limits:\n  updates: 0\n") "limits.updates must be a positive integer, not 0"]
    [(str valid-text "limits:\n  updates: 1.50\n") "limits.updates must be a positive integer, not 1.50"]
    [(str valid-text "self-inputs: keep\n") "self-inputs must be one of ignore, not keep"]
    [(str valid-text "self-inputs: \"keep\"\n") "self-inputs must be one of ignore, not \"keep\""]
    [(str valid-text "inputs:\n  types: [tarball]\n") "inputs.types[0] must be one of github, git, not tarball"]
    [(str/replace valid-text "name: spring" "name: no") "name must be a name of letters, digits, \".\", \"_\" and \"-\" that doesn't start with \".\", not no"]]))

(deftest bad-values-are-named-with-their-file-and-key
  (are-errors
   [[(assoc minimal "inputs" {"types" []}) "inputs.types must list one or more"]
    [(assoc minimal "name" "../x") "name must be a name of letters"]
    [(assoc minimal "name" ".hidden") "name must be a name of letters"]
    [(dissoc minimal "name") "plan: "]
    [(dissoc minimal "name") "name must be set"]
    [(assoc minimal "repositories" {"octo" {"checkout" "/x" "default-branch" "main"}})
     "repositories.octo must be an \"owner/name\", not octo"]
    [(assoc minimal "repositories" {"octo/x" {"checkout" "/x"}})
     "repositories.\"octo/x\".default-branch is missing"]
    [(assoc minimal "repositories" {"octo/x" {"checkout" "/x" "default-branch" "a..b"}})
     "repositories.\"octo/x\".default-branch must be a branch name, not a..b"]
    [(assoc minimal "ignore-paths" ["/abs"]) "ignore-paths[0] must be a path relative to the repository's top"]
    [(assoc minimal "flakes" {"default" "everything"}) "flakes.default must be \"discover\" or a list"]
    [(assoc minimal "flakes" {"default" ["../up"]}) "flakes.default must be \"discover\" or a list"]
    [(assoc minimal "pull-request" {"subject" "Bump {old}"})
     "pull-request.subject names {old}; its fields are {inputs}"]
    [(assoc minimal "pull-request" {"body" "{inputs}: {old}"})
     "pull-request.body names {inputs}; its fields are {compare}, {input}, {new}, {old}"]
    [(assoc minimal "pull-request" {"branch" "{name}/{change}"}) "pull-request.branch names {change}"]
    [(assoc minimal "pull-request" {"body" "{inputs"}) "pull-request.body isn't a template"]
    [(assoc minimal "merge" {"command" []}) "merge.command must be null or a list of one or more"]
    [(assoc minimal "merge" {"command" ["merge" "{lists}"]}) "merge.command[1] names {lists}"]
    [(assoc minimal "cut" [{"flake" "octo/widgets" "input" "octo/gears"}]) "cut[0].dir is missing"]
    [(assoc minimal "check" {"default" " "}) "check.default must be a command"]]))

(deftest a-missing-field-blames-the-file-that-wrote-its-entry
  (let [errors (errors-of (assoc minimal "repositories" {"octo/x" {"checkout" "/x"}}))]
    (is (str/starts-with? errors "plan: "))
    (is (str/includes? errors "default-branch is missing")))
  (let [errors (errors-of (assoc minimal "cut" [{"flake" "octo/widgets" "input" "octo/gears"}]))]
    (is (str/starts-with? errors "plan: ")))
  (with-dir
    (fn [dir]
      (write-file dir "repos.yaml" {"octo/widgets" {"checkout" "w"}})
      (let [errors (str/join "\n" (:errors (load-in dir (write-file dir "plan.yaml" {"name" "spring" "repositories-from" "repos.yaml"}))))]
        (is (str/starts-with? errors "repositories-from: "))
        (is (str/includes? errors "default-branch is missing"))))))

(deftest repeated-items-are-refused-where-they-mean-nothing
  (are-errors
   [[(assoc minimal "inputs" {"types" ["git" "git"]}) "inputs.types names git 2 times"]
    [(assoc minimal "inputs" {"owners" ["octo" "Octo"]}) "inputs.owners names octo 2 times, names compared without case"]
    [(assoc minimal "inputs" {"include" ["octo/gears" "Octo/Gears"]}) "inputs.include names octo/gears 2 times"]
    [(assoc minimal "inputs" {"exclude" ["octo/gears" "octo/gears"]}) "inputs.exclude names octo/gears 2 times"]
    [(assoc minimal "ignore-paths" ["a" "a"]) "ignore-paths names a 2 times"]
    [(assoc minimal "skip-flakes" {"default" ["a" "a"]}) "skip-flakes.default names a 2 times"]
    [(assoc minimal "cut" [{"flake" "octo/widgets" "dir" "." "input" "octo/gears"}
                           {"flake" "Octo/Widgets" "dir" "." "input" "octo/gears"}])
     "cut names {flake: octo/widgets, dir: ., input: octo/gears} 2 times"]])
  (is (nil? (:errors (load-data (assoc minimal "merge" {"command" ["echo" "{list}" "{list}"]}))))
      "a command may repeat an argument"))

(deftest repository-keys-equal-without-case-are-refused
  (are-errors
   [[(assoc minimal "repositories" (assoc manifest "Octo/Gears" {"checkout" "/g2" "default-branch" "main"}))
     "repositories names Octo/Gears and octo/gears, one key: names compare without case"]
    [(assoc minimal "check" {"repositories" {"octo/gears" "a" "OCTO/gears" "b"}})
     "check.repositories names OCTO/gears and octo/gears, one key"]]))

(deftest repositories-named-outside-the-manifest-are-errors
  (are-errors
   [[(assoc minimal "check" {"repositories" {"octo/other" "true"}})
     "check.repositories.\"octo/other\" names octo/other, which the manifest doesn't list"]
    [(assoc minimal "cut" [{"flake" "octo/other" "dir" "." "input" "octo/gears"}])
     "cut[0].flake names octo/other, which the manifest doesn't list"]
    [(assoc minimal "cut" [{"flake" "octo/widgets" "dir" "." "input" "octo/other"}])
     "cut[0].input names octo/other, which the manifest doesn't list"]
    [(assoc minimal "inputs" {"include" ["octo/other"]})
     "inputs.include[0] names octo/other, which the manifest doesn't list"]
    [(assoc minimal "inputs" {"exclude" ["octo/other"]})
     "inputs.exclude[0] names octo/other, which the manifest doesn't list"]
    [(assoc minimal "repositories" {}) "repositories must list a repository"]]))

(defn- rename [repository & {:as names}]
  {"repository" repository "input-names" (or names {})})

(deftest rewrite-inputs-are-checked-without-case
  (is (nil? (:errors (load-data (assoc minimal "rewrite-inputs" {"octo/old-gears" (rename "octo/gears" "old-gears" "gears")})))))
  (are-errors
   [[(assoc minimal "rewrite-inputs" {"octo/old" (rename "octo/other")})
     "rewrite-inputs.\"octo/old\".repository names octo/other, which the manifest doesn't list"]
    [(assoc minimal "rewrite-inputs" {"octo/widgets" (rename "octo/gears")})
     "rewrite-inputs.\"octo/widgets\" is in the manifest"]
    [(assoc minimal "rewrite-inputs" {"Octo/Widgets" (rename "octo/gears")})
     "rewrite-inputs.\"Octo/Widgets\" is in the manifest"]
    [(assoc minimal "rewrite-inputs" {"Octo/Gears" (rename "octo/gears")})
     "rewrite-inputs.\"Octo/Gears\".repository names its own repository"]
    [(assoc minimal "rewrite-inputs" {"octo/a" (rename "octo/b") "octo/b" (rename "octo/gears")})
     "rewrite-inputs.\"octo/a\".repository names octo/b, which is renamed again"]
    [(assoc minimal "rewrite-inputs" {"octo/a" (rename "octo/gears") "Octo/A" (rename "octo/widgets")})
     "rewrite-inputs names Octo/A and octo/a, one key"]
    [(assoc minimal "rewrite-inputs" {"octo/old" (rename "octo/gears" "gears" "gears")})
     "rewrite-inputs.\"octo/old\".input-names.gears names its own input"]
    [(assoc minimal "rewrite-inputs" {"octo/old" (rename "octo/gears" "a" "gears" "b" "gears")})
     "rewrite-inputs.\"octo/old\".input-names renames 2 inputs to gears"]
    [(assoc minimal "rewrite-inputs" {"octo/old" (rename "octo/gears" "a b" "gears")})
     "must be a flake input's name, not a b"]
    [(assoc minimal "rewrite-inputs" {"octo/old" {"repository" "octo/gears"}})
     "rewrite-inputs.\"octo/old\".input-names is missing"]]))

(deftest two-repositories-sharing-a-checkout-are-refused
  (is (str/includes? (errors-of (assoc minimal "repositories" (assoc-in manifest ["octo/widgets" "checkout"] "/src/x/../gears")))
                     "repositories.\"octo/widgets\".checkout is also the checkout of octo/gears")))

(deftest a-checkout-may-start-with-the-home-folder
  (with-dir
    (fn [dir]
      (let [{:keys [config errors]} (load-in dir (write-file dir "plan.yaml" (assoc-in minimal ["repositories" "octo/widgets" "checkout"] "~/src/widgets")))]
        (is (nil? errors))
        (is (= (str dir "/home/src/widgets") (get-in config ["repositories" "octo/widgets" "checkout"])))))))

(deftest a-manifest-file-stands-in-for-repositories
  (with-dir
    (fn [dir]
      (let [manifest-file (write-file dir "manifests/repos.yaml"
                                      {"octo/widgets" {"checkout" "../widgets" "default-branch" "main"}})
            loaded (load-in dir (write-file dir "plan.yaml" {"name" "spring" "repositories-from" "manifests/repos.yaml"}))]
        (is (nil? (:errors loaded)))
        (is (= (str dir "/widgets") (get-in loaded [:config "repositories" "octo/widgets" "checkout"]))
            "a checkout is relative to the manifest file's folder")
        (is (str/includes? (plan/show-config loaded)
                           (str "default-branch: main  # repositories-from: " manifest-file))))))
  (is (str/includes? (errors-of (assoc minimal "repositories-from" "repos.yaml"))
                     "repositories and repositories-from are both set"))
  (is (str/includes? (errors-of {"name" "spring" "repositories-from" "absent.yaml"}) "absent.yaml: no such file")))

;; Reading the plan.

(def config (:config (load-data (assoc minimal
                                       "ignore-paths" ["skills-devshell/" "README.md"]
                                       "rewrite-inputs" {"octo/old-gears" (rename "octo/gears" "old-gears" "gears")}))))

(deftest the-inputs-predicate-takes-manifest-repositories
  (is (= {:repository "octo/gears"} (plan/edge-repository config {:type "github" :repository "octo/gears"})))
  (is (= {:repository "octo/gears"} (plan/edge-repository config {:type "git" :repository "Octo/Gears"})))
  (is (nil? (plan/edge-repository config {:type "github" :repository "octo/other"})))
  (let [narrow (assoc-in config ["inputs" "owners"] ["someone"])]
    (is (nil? (plan/edge-repository narrow {:type "github" :repository "octo/gears"}))))
  (let [narrow (assoc-in config ["inputs" "types"] ["github"])]
    (is (nil? (plan/edge-repository narrow {:type "git" :repository "octo/gears"}))))
  (let [narrow (assoc-in config ["inputs" "include"] ["octo/widgets"])]
    (is (nil? (plan/edge-repository narrow {:type "github" :repository "octo/gears"})))
    (is (= {:repository "octo/widgets"} (plan/edge-repository narrow {:type "github" :repository "octo/widgets"}))))
  (let [narrow (assoc-in config ["inputs" "exclude"] ["octo/gears"])]
    (is (nil? (plan/edge-repository narrow {:type "github" :repository "octo/gears"})))))

(deftest a-renamed-repository-is-an-edge-to-its-new-name
  (is (= {:repository "octo/gears" :renamed-from "octo/old-gears"}
         (plan/edge-repository config {:type "github" :repository "Octo/Old-Gears"})))
  (is (= {:repository "octo/gears" :input-names {"old-gears" "gears"} :renamed-from "octo/old-gears"}
         (plan/rewrite config "octo/old-gears")))
  (is (nil? (plan/rewrite config "octo/gears")))
  (testing "the predicate applies to the new name"
    (is (nil? (plan/edge-repository (assoc-in config ["inputs" "exclude"] ["octo/gears"])
                                    {:type "github" :repository "octo/old-gears"})))
    (is (some? (plan/edge-repository (assoc-in config ["inputs" "include"] ["octo/gears"])
                                     {:type "github" :repository "octo/old-gears"})))))

(deftest ignored-paths-match-themselves-and-what-is-under-them
  (is (plan/ignored-path? config "skills-devshell"))
  (is (plan/ignored-path? config "skills-devshell/flake.lock"))
  (is (plan/ignored-path? config "README.md"))
  (is (not (plan/ignored-path? config "skills-devshell-2/flake.lock")))
  (is (not (plan/ignored-path? config "flake.lock"))))

;; A step's branch.

(def steps [{:id "octo/widgets~1" :repository "octo/widgets" :number 1 :dirs ["."] :inputs ["gears"]}
            {:id "octo/widgets~2" :repository "octo/widgets" :number 2 :dirs ["nix/dev"] :inputs ["gears"]}
            {:id "octo/gears~1" :repository "octo/gears" :number 1 :dirs ["."] :inputs ["nixpkgs's"]}])

(deftest a-step-branch-renders-the-template
  (is (= ["bump-flake-inputs-spring-root" "bump-flake-inputs-spring-nix-dev" "bump-flake-inputs-spring-root"]
         (map #(plan/step-branch config %) steps)))
  (is (= "spring/1/nixpkgs-s"
         (plan/step-branch (assoc-in config ["pull-request" "branch"] "{name}/{step}/{inputs}") (last steps))))
  (is (empty? (plan/check-step-branches config steps))))

(deftest step-branches-are-valid-and-unique-in-a-repository
  (is (= [{:path ["pull-request" "branch"]
           :message "gives steps octo/widgets~1 and octo/widgets~2 one branch, bump-spring"}]
         (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "bump-{name}") steps)))
  (is (= ["gives step octo/widgets~1 the branch spring.lock, which isn't a valid branch name"]
         (map :message (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "{name}.lock")
                                                 (take 1 steps))))))

;; Showing the plan.

(deftest show-config-prints-yaml-with-each-value-s-source
  (with-dir
    (fn [dir]
      (let [plan-file (write-file dir "plan.yaml" (assoc minimal "limits" {"updates" 8}))
            {:keys [exit out]} (main/run ["plan" "--plan" "plan.yaml" "--show-config"] {:cwd dir :home dir})
            lines (str/split-lines out)]
        (is (= 0 exit))
        (is (= (:config (load-in dir plan-file)) (yaml/parse-string out :keywords false :seq (fn [x] (vec x))))
            "the output reads back as the effective plan")
        (is (some #(= (str "  updates: 8  # plan: " plan-file) %) lines))
        (is (some #(= (str "name: spring  # plan: " plan-file) %) lines))
        (is (some #(str/starts-with? % "rewrite-inputs: {}  # defaults: ") lines))
        (is (some #(str/starts-with? % "  types: [github, git]  # defaults: ") lines))))))

;; The command line.

(deftest show-config-exits-2-on-a-bad-plan
  (with-dir
    (fn [dir]
      (write-file dir "plan.yaml" (assoc minimal "limit" {}))
      (let [{:keys [exit err]} (main/run ["plan" "--plan" "plan.yaml" "--show-config"] {:cwd dir :home dir})]
        (is (= 2 exit))
        (is (str/includes? err "limit is no plan key; the nearest is limits"))))))

(deftest show-defaults-prints-the-shipped-file
  (is (= {:exit 0 :out (plan-files/defaults-text)} (main/run ["plan" "--show-defaults"] {:cwd "/" :home "/"}))))

(deftest usage-errors-exit-2
  (doseq [args [[] ["frob"] ["plan" "--show-config"] ["plan" "--plan"] ["plan" "--frobnicate"]
                ["plan" "--plan" "p.yaml" "--show-config" "extra"]]]
    (testing (pr-str args)
      (is (= 2 (:exit (main/run args {:cwd "/" :home "/"})))))))
