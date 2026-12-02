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

(defn- load-fixture
  "Loads a plan file from `test/resources/plans/`, for a plan whose YAML
  text is itself under test."
  [file]
  (plan-files/load-plan {:cwd (str (fs/cwd)) :home "/home" :plan-file (str "test/resources/plans/" file)}))

(defn- fixture-text
  "The text of a YAML document in `test/resources/plans/`."
  [file]
  (slurp (str "test/resources/plans/" file)))

(defn- fixture-errors [file]
  (str/join "\n" (:errors (load-fixture file))))

(defn- are-fixture-errors [cases]
  (doseq [[file expected] cases]
    (testing file
      (is (str/includes? (fixture-errors file) expected)))))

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
  (is (= [["b"]] (uncommented-keys (fixture-text "key-without-a-comment.yaml"))) "the check finds a key with no comment")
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
  (let [{:keys [config errors]} (load-fixture "null-on-a-nullable-key.yaml")]
    (is (nil? errors))
    (is (nil? (get-in config ["inputs" "include"]))))
  (is (str/includes? (fixture-errors "null-on-a-key-that-takes-none.yaml")
                     "limits.updates must be set, not null")))

;; YAML.

(deftest a-repeated-key-is-an-error-naming-it
  (testing "at the top"
    (let [errors (fixture-errors "repeated-key-at-the-top.yaml")]
      (is (str/starts-with? errors "plan: "))
      (is (str/includes? errors "found duplicate key name"))))
  (testing "nested"
    (is (str/includes? (fixture-errors "repeated-key-nested.yaml") "found duplicate key updates")))
  (testing "in a manifest file"
    (let [errors (fixture-errors "repeated-key-in-a-manifest/plan.yaml")]
      (is (str/starts-with? errors "repositories-from: "))
      (is (str/includes? errors "found duplicate key default-branch")))))

(deftest yaml-features-a-plan-needs-not-are-refused
  (are-fixture-errors
   [["anchor-on-a-scalar.yaml" "limits.updates has an anchor at line 11"]
    ["anchored-list-and-its-alias.yaml" "has an anchor"]
    ["tag-on-a-scalar.yaml" "limits.updates has a tag at line 11"]
    ["tag-on-a-block-mapping.yaml" "has a tag"]
    ["unknown-tag.yaml" "could not determine a constructor for the tag !ignore"]
    ["second-document.yaml" "expected a single document"]
    ["stray-closing-brace.yaml" "expected <block end>"]
    ["list-at-the-top.yaml" "must hold a mapping, not [a, b]"]
    ["no-document.yaml" "must hold a mapping, not null"]]))

(deftest merge-keys-are-refused
  (are-fixture-errors
   [["merge-key-of-an-anchored-mapping.yaml" "has a merge key, <<, at line 11, column 3; a plan takes no merge keys"]
    ["merge-key-of-a-tagged-mapping.yaml" "has a merge key, <<, at line 11, column 3"]
    ["merge-key-in-a-flow-mapping.yaml" "limits repeats a key; a plan takes no merge keys"]
    ["merge-key-in-a-block-mapping.yaml" "has a merge key, <<, at line 11, column 3"]])
  (testing "the anchor, the alias and the tag beside a merge key are refused too"
    (is (= "a.b has an anchor at line 2, column 5; a plan takes no anchors or aliases"
           (:error (plan/parse-yaml (fixture-text "anchor-on-a-flow-mapping-key.yaml")))))
    (is (str/includes? (:error (plan/parse-yaml (fixture-text "anchor-and-alias-of-a-mapping.yaml")))
                       "a plan takes no anchors or aliases"))
    (is (str/includes? (:error (plan/parse-yaml (fixture-text "tag-on-a-mapping.yaml"))) "has a tag")))
  (testing "a merge key's value never reaches the plan"
    (is (nil? (:config (load-fixture "merge-key-in-a-flow-mapping.yaml"))))))

(def merge-key-after-a-comment
  "A plan's lines, a comment just before a merge key; YAML can't write a
  line break other than a line feed inside a scalar, so these are joined
  with each break in turn."
  ["name: spring"
   "repositories:"
   "  octo/widgets: {checkout: /src/widgets, default-branch: main}"
   "# a comment that the line break ends"
   "limits:"
   "  <<: {updates: 9}"
   ""])

(deftest every-yaml-line-break-ends-a-comment
  (doseq [[label line-break] [["a carriage return" "\r"]
                              ["a carriage return and a line feed" "\r\n"]
                              ["a next line, U+0085" (str (char 0x85))]
                              ["a line separator, U+2028" (str (char 0x2028))]
                              ["a paragraph separator, U+2029" (str (char 0x2029))]]]
    (testing label
      (let [{:keys [config errors]} (load-data (str/join line-break merge-key-after-a-comment))]
        (is (nil? config))
        (is (str/includes? (str/join "\n" errors) "has a merge key, <<, at line 6, column 3"))))))

(deftest a-complex-key-is-refused-by-name
  (is (= "has a complex key, a mapping or a list, at line 2, column 3; a plan's keys are strings"
         (:error (plan/parse-yaml (fixture-text "complex-key-at-the-top.yaml")))))
  (is (str/includes? (:error (plan/parse-yaml (fixture-text "complex-key-nested.yaml")))
                     "has a complex key, a mapping or a list, at line 3, column 5")))

(deftest a-nan-reads-the-same-each-time
  (testing "so the check that the marked and plain reads agree passes it"
    (is (Double/isNaN (get-in (plan/parse-yaml (fixture-text "nan-in-limits.yaml")) [:data "limits" "updates"]))))
  (testing "and the schema names it"
    (is (str/ends-with? (fixture-errors "nan-in-limits.yaml")
                        "limits.updates must be a positive integer, not .nan"))))

(deftest flow-style-anchors-and-aliases-are-refused
  (are-fixture-errors
   [["anchor-and-alias-in-a-flow-list.yaml" "ignore-paths[0] has an anchor at line 10, column 16"]
    ["anchor-on-a-flow-mapping-key-in-a-plan.yaml" "has an anchor at line 11, column 18"]
    ["undefined-alias-in-a-flow-list.yaml" "found undefined alias a"]]))

(deftest anchor-tag-and-merge-characters-inside-scalars-and-comments-are-text
  (let [{:keys [config errors]} (load-fixture "indicators-inside-scalars-and-comments.yaml")]
    (is (nil? errors))
    (is (= "a & b * c ! d << e" (get-in config ["check" "default"])))
    (is (= "- {input}: & * ! <<\n" (get-in config ["pull-request" "body"])))))

(def ^:private byte-order-mark (str (char 0xFEFF)))

(deftest a-byte-order-mark-is-the-start-of-the-text
  (testing "so a comment right after it is a comment"
    (is (nil? (:error (plan/parse-yaml (str byte-order-mark (fixture-text "indicators-in-a-first-line-comment.yaml")))))))
  (testing "and no column"
    (is (= "has a merge key, <<, at line 1, column 5; a plan takes no merge keys"
           (:error (plan/parse-yaml (str byte-order-mark (fixture-text "merge-key-on-the-first-line.yaml"))))))))

(deftest a-comment-may-follow-a-flow-indicator-or-a-closing-quote
  (let [{:keys [config errors]} (load-fixture "comments-right-after-flow-indicators.yaml")]
    (is (nil? errors))
    (is (= ["a" "b"] (get config "ignore-paths")))
    (is (= ["octo"] (get-in config ["inputs" "owners"])))
    (is (= {"default" "make check" "repositories" {"octo/widgets" "make test"}} (get config "check")))))

(deftest comments-are-allowed-in-a-plan-file
  (is (nil? (:errors (load-fixture "comments-before-and-after-a-plan.yaml")))))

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
  (are-fixture-errors
   [["updates-zero.yaml" "limits.updates must be a positive integer, not 0"]
    ["updates-with-a-fraction.yaml" "limits.updates must be a positive integer, not 1.50"]
    ["self-inputs-unknown.yaml" "self-inputs must be one of ignore, not keep"]
    ["self-inputs-unknown-quoted.yaml" "self-inputs must be one of ignore, not \"keep\""]
    ["input-type-unknown.yaml" "inputs.types[0] must be one of github, git, not tarball"]
    ["name-read-as-a-boolean.yaml" "name must be a name of letters, digits, \".\", \"_\" and \"-\" that doesn't start with \".\" or \"-\", not no"]]))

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
    [(assoc minimal "ignore-paths" ["a" "a/"]) "ignore-paths names a 2 times"]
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
                     "repositories.\"octo/widgets\".checkout is also the checkout of octo/gears"))
  (is (str/includes? (errors-of (assoc minimal "repositories" (assoc-in manifest ["octo/widgets" "checkout"] "/SRC/Gears")))
                     "repositories.\"octo/widgets\".checkout is also the checkout of octo/gears; checkouts compare without case"))
  (is (str/includes? (errors-of (assoc minimal "repositories" (assoc-in manifest ["octo/widgets" "checkout"] "/src/gears/widgets")))
                     "repositories.\"octo/widgets\".checkout is inside the checkout of octo/gears"))
  (is (nil? (:errors (load-data (assoc minimal "repositories" (assoc-in manifest ["octo/widgets" "checkout"] "/src/gears-2")))))
      "a checkout whose name extends another's is beside it, not inside"))

(deftest a-string-that-is-no-path-is-refused-not-a-crash
  (doseq [[file expected] [["nul-in-checkout.yaml" "repositories.\"octo/x\".checkout must be a path, not \"a\\0b\""]
                           ["nul-in-merge-cwd.yaml" "merge.cwd must be a path, not \"a\\0b\""]
                           ["nul-in-repositories-from.yaml" "repositories-from must be a path, not \"a\\0b\""]]]
    (testing file
      (is (str/includes? (str/join "\n" (:errors (load-fixture file))) expected))))
  (is (= ["plan: \"a\\0b\" must be a path"]
         (:errors (plan-files/load-plan {:cwd "/" :home "/" :plan-file "a\u0000b"}))))
  (testing "nor is a directory"
    (let [errors (str/join "\n" (:errors (load-fixture "nul-in-directories.yaml")))]
      (is (str/includes? errors "flakes.default must be \"discover\" or a list of distinct directories relative to the repository's top, not [\"a\\0b\"]"))
      (is (str/includes? errors "ignore-paths[0] must be a path relative to the repository's top, not \"c\\0d\""))
      (is (str/includes? errors "cut[0].dir must be a directory relative to the repository's top, \".\" for the top, not \"e\\0f\""))))
  (testing "nor is a command or a template"
    (let [errors (fixture-errors "nul-in-commands-and-templates.yaml")]
      (is (str/includes? errors "check.default must be a command, not \"make\\0check\""))
      (is (str/includes? errors "merge.command[0] must be a template, not \"merge\\0it\""))
      (is (str/includes? errors "pull-request.subject must be a template, not \"Bump\\0{inputs}\""))
      (is (str/includes? errors "pull-request.body must be a template, not \"- {input}\\0\"")))))

(deftest a-repositories-value-beside-repositories-from-is-refused
  (are-errors
   [[(assoc minimal "repositories" 5 "repositories-from" "repos.yaml") "repositories and repositories-from are both set"]
    [(assoc minimal "repositories" true "repositories-from" "repos.yaml") "repositories and repositories-from are both set"]]))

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
  (testing "the new name as the manifest spells it"
    (let [config (:config (load-data (assoc minimal "rewrite-inputs" {"octo/old-gears" (rename "Octo/GEARS")})))]
      (is (= "octo/gears" (:repository (plan/rewrite config "octo/old-gears"))))))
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
                                                 (take 1 steps)))))
  (testing "compared without case"
    (is (= ["gives steps octo/widgets~1 and octo/widgets~2 one branch, Bump-spring-root"]
           (map :message (plan/check-step-branches
                          (assoc-in config ["pull-request" "branch"] "{step}")
                          [{:id "octo/widgets~1" :repository "octo/widgets" :number "Bump-spring-root" :dirs ["."] :inputs []}
                           {:id "octo/widgets~2" :repository "Octo/Widgets" :number "bump-SPRING-root" :dirs ["."] :inputs []}]))))))

(deftest a-step-branch-is-never-its-repository-s-default-branch
  (is (= ["gives step octo/widgets~1 the branch Main, its repository's default branch"]
         (map :message (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "Main") (take 1 steps)))))
  (is (= ["gives step octo/gears~1 the branch master, its repository's default branch"]
         (map :message (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "master") (drop 2 steps)))))
  (testing "nor a branch that clashes with it as a ref, compared without case"
    (doseq [[branch clash] [["Main/bump" "which git can't hold beside its repository's default branch, main"]
                            ["heads/MAIN" "which git reads as its repository's default branch, main"]
                            ["refs/heads/main" "which git reads as a full ref name"]
                            ["refs/bump" "which git reads as a full ref name"]
                            ["heads/bump" "which git can read as a ref under refs/"]
                            ["Tags/v1" "which git can read as a ref under refs/"]
                            ["remotes/origin/bump" "which git can read as a ref under refs/"]]]
      (is (= [(str "gives step octo/widgets~1 the branch " branch ", " clash)]
             (map :message (plan/check-step-branches (assoc-in config ["pull-request" "branch"] branch) (take 1 steps)))))))
  (testing "nor one the default branch's name nests inside"
    (let [nested (assoc-in config ["repositories" "octo/widgets" "default-branch"] "release/main")]
      (is (= ["gives step octo/widgets~1 the branch release, which git can't hold beside its repository's default branch, release/main"]
             (map :message (plan/check-step-branches (assoc-in nested ["pull-request" "branch"] "release") (take 1 steps)))))))
  (is (empty? (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "main-bump") (take 1 steps)))
      "a name that only starts with the default branch's is its own")
  (testing "a repository with no default branch in the manifest has nothing to clash with"
    (is (empty? (plan/check-step-branches config [(assoc (first steps) :id "octo/elsewhere~1" :repository "octo/elsewhere")])))
    (is (= ["gives step octo/elsewhere~1 the branch refs/bump, which git reads as a full ref name"]
           (map :message (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "refs/bump")
                                                   [(assoc (first steps) :id "octo/elsewhere~1" :repository "octo/elsewhere")]))))))

(deftest render-value-escapes-every-line-break
  (is (= "\"a\\u2028b\\u2029c\"" (plan/render-value (str "a" (char 0x2028) "b" (char 0x2029) "c")))))

(deftest names-starting-with-a-dash-and-head-are-refused
  (is (not (plan/branch-name? "-x")))
  (is (not (plan/branch-name? "HEAD")))
  (testing "nor HEAD or the refs git keeps beside it, in any case"
    (doseq [s ["head" "Head" "fetch_head" "ORIG_HEAD"]]
      (is (not (plan/branch-name? s)) s))
    (is (= ["gives step octo/widgets~1 the branch head, which isn't a valid branch name"]
           (map :message (plan/check-step-branches (assoc-in config ["pull-request" "branch"] "head") (take 1 steps))))))
  (is (plan/branch-name? "x-HEAD"))
  (are-errors
   [[(assoc minimal "name" "-spring") "name must be a name of letters"]
    [(assoc minimal "repositories" (assoc-in manifest ["octo/gears" "default-branch"] "HEAD"))
     "default-branch must be a branch name, not HEAD"]
    [(assoc minimal "repositories" (assoc-in manifest ["octo/gears" "default-branch"] "-main"))
     "default-branch must be a branch name, not -main"]]))

;; Showing the plan.

(deftest show-config-prints-yaml-with-each-value-s-source
  (with-dir
    (fn [dir]
      (let [plan-file (write-file dir "plan.yaml" (assoc minimal "limits" {"updates" 8}))
            {:keys [exit out]} (main/run ["plan" "--plan" "plan.yaml" "--show-config"] {:cwd dir :home dir})
            lines (str/split-lines out)]
        (is (= 0 exit))
        (is (= (:config (load-in dir plan-file)) (yaml/parse-string out :keywords false))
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
      (is (= 2 (:exit (main/run args {:cwd "/" :home "/"}))))))
  (testing "--plan with its value missing before another option"
    (let [{:keys [exit err]} (main/run ["plan" "--plan" "--show-config"] {:cwd "/" :home "/"})]
      (is (= 2 exit))
      (is (str/includes? err "Missing value for option --plan")))))
