(ns nix-flake-bump-cascade.state-folder-test
  (:require [babashka.fs :as fs]
            [babashka.process :as process]
            [cheshire.core :as json]
            [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.state-folder :as state-folder]))

(deftest the-state-root-follows-xdg-state-home
  (is (= "/s/nix-flake-bump-cascade" (state-folder/state-root {"XDG_STATE_HOME" "/s" "HOME" "/h"})))
  (is (= "/h/.local/state/nix-flake-bump-cascade" (state-folder/state-root {"XDG_STATE_HOME" "" "HOME" "/h"})))
  (is (= "/h/.local/state/nix-flake-bump-cascade" (state-folder/state-root {"HOME" "/h"}))))

(deftest a-run-folder-names-each-file
  (is (= {:dir "/r/skills"
          :journal "/r/skills/journal.jsonl"
          :run-lock "/r/skills/run.lock"
          :run-json "/r/skills/run.json"
          :merge-list "/r/skills/merge-list.txt"
          :report "/r/skills/report.md"
          :logs "/r/skills/logs"}
         (state-folder/run-files "/r" "skills")))
  (is (= "/r/skills/logs/nhooey/skills~1/check.log" (state-folder/log-path "/r/skills" "nhooey/skills~1" "check")))
  (is (= "/r/checks" (state-folder/checks-dir "/r"))))

(defn- dead-pid
  "The id of a process that has exited."
  []
  (let [p (process/process ["true"])]
    @p
    (.pid (:proc p))))

(deftest the-run-lock-is-held-by-a-live-process-alone
  (fs/with-temp-dir [dir {}]
    (let [files (state-folder/run-files (str dir) "run")
          me (state-folder/own-pid)]
      (testing "a free lock is taken, and run.json names the run"
        (is (= :ran (state-folder/with-run-lock files {:plan "/p.json" :command "run"}
                      (fn []
                        (is (= (str me "\n") (slurp (:run-lock files))))
                        (is (= {:pid me :plan "/p.json" :command "run"}
                               (dissoc (json/parse-string (slurp (:run-json files)) true) :started)))
                        (is (= {:pid me :plan "/p.json" :command "run"}
                               (dissoc (state-folder/live-run files) :started)))
                        :ran))))
        (is (not (fs/exists? (:run-lock files))))
        (is (not (fs/exists? (:run-json files))))
        (is (nil? (state-folder/live-run files))))
      (testing "a lock whose process is gone is taken over"
        (spit (:run-lock files) (str (dead-pid) "\n"))
        (is (nil? (state-folder/live-run files)))
        (is (= :ran (state-folder/with-run-lock files {:plan "/p.json" :command "run"} (constantly :ran)))))
      (testing "a lock a live process holds stops the run"
        (spit (:run-lock files) (str me "\n"))
        (let [e (try (state-folder/with-run-lock files {:plan "/p.json" :command "run"} (constantly :ran))
                     (catch clojure.lang.ExceptionInfo e e))]
          (is (= 1 (:exit (ex-data e))))
          (is (= me (:pid (ex-data e)))))
        (is (= {:pid me} (state-folder/live-run files)))))))

(deftest check-slots-bound-the-checks-on-the-machine
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir "checks"))
          me (state-folder/own-pid)
          a (state-folder/take-check-slot! checks 2 me)
          b (state-folder/take-check-slot! checks 2 me)]
      (is (some? a))
      (is (some? b))
      (is (not= a b))
      (is (nil? (state-folder/take-check-slot! checks 2 me)))
      (state-folder/release-check-slot! a)
      (is (= a (state-folder/take-check-slot! checks 2 me)))
      (testing "a slot whose process is gone is taken over"
        (spit b (str (dead-pid) "\n"))
        (is (= b (state-folder/take-check-slot! checks 2 me)))))))
