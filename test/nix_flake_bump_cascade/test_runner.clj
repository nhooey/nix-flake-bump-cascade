(ns nix-flake-bump-cascade.test-runner
  "Finds the test namespaces, every file under the test folder ending in
  `_test.clj`, so a new test file needs no entry anywhere else."
  (:require [clojure.java.io :as io]
            [clojure.string :as str]
            [clojure.test :as t]))

(defn namespace-of
  "The namespace a source file under `root` holds, by Clojure's file naming."
  [root file]
  (let [relative (str (.relativize (.toPath (io/file root)) (.toPath (io/file file))))]
    (-> relative
        (str/replace #"\.clj$" "")
        (str/replace "/" ".")
        (str/replace "_" "-")
        symbol)))

(defn test-namespaces [root]
  (->> (file-seq (io/file root))
       (filter #(and (.isFile %) (str/ends-with? (.getName %) "_test.clj")))
       (map #(namespace-of root %))
       sort))

(defn outcome
  "The exit code of a test run: 1 when it ran no test, or any test failed
  or erred."
  [{:keys [test fail error]}]
  (if (and (pos? test) (zero? (+ fail error))) 0 1))

(defn run-tests
  "Runs the test namespaces under `root`, or the ones `names` gives, and
  exits with `outcome`; finding no test namespace exits 1."
  [root names]
  (let [namespaces (if (seq names) (map symbol names) (test-namespaces root))]
    (if (empty? namespaces)
      (do (binding [*out* *err*] (println "No test namespace under" root))
          (System/exit 1))
      (do (apply require namespaces)
          (System/exit (outcome (apply t/run-tests namespaces)))))))
