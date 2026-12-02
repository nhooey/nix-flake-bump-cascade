(ns nix-flake-bump-cascade.state-folder-test
  (:require [babashka.fs :as fs]
            [babashka.process :as process]
            [cheshire.core :as json]
            [clojure.java.io :as io]
            [clojure.string :as str]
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
  (is (= "/r/skills/logs/nhooey/skills~1/check.log" (state-folder/log-path "/r/skills" "nhooey/skills~1" "check"))))

(deftest the-check-slots-are-apart-from-every-run-folder
  (is (= "/r/.checks" (state-folder/checks-dir "/r")))
  (is (not= (state-folder/checks-dir "/r") (:dir (state-folder/run-files "/r" "checks")))))

;; Child processes, each a babashka running a script under
;; test/resources/children/ with the source on its class path, that die
;; with the test runner where they can, and are killed when a test ends.

(defn- start
  "Starts the child script `script` with the arguments `args`."
  [script & args]
  (let [child (process/process (into ["bb" "-cp" "src" (str (fs/path "test" "resources" "children" script))] (map str args))
                               {:err :inherit :shutdown process/destroy-tree})]
    (assoc child :reader (io/reader (:out child)))))

(defn- next-line
  "The next line `child` prints."
  [child]
  (.readLine ^java.io.BufferedReader (:reader child)))

(defn- kill! [child]
  (.destroyForcibly ^Process (:proc child))
  (deref child 10000 nil))

(defmacro ^:private with-children
  "Runs `body` with `name` bound to the children `starts` start, killing
  each when it ends."
  [[name starts] & body]
  `(let [~name (vec ~starts)]
     (try ~@body
          (finally (run! kill! ~name)))))

(defn- refusal [f]
  (try (f) nil (catch clojure.lang.ExceptionInfo e e)))

(deftest the-run-lock-holds-one-run
  (fs/with-temp-dir [dir {}]
    (let [files (state-folder/run-files (str dir) "run")
          me (state-folder/run-id)]
      (testing "a free lock is taken, and run.json names the run and when its process started"
        (is (= :ran (state-folder/with-run-lock files {:plan "/p.json" :command "run"}
                      (fn []
                        (is (= (merge me {:plan "/p.json" :command "run"})
                               (dissoc (json/parse-string (slurp (:run-json files)) true) :started)))
                        (is (= me (select-keys (state-folder/live-run files) [:pid :process-start])))
                        (testing "a second taker in the same process is refused"
                          (is (= 1 (:exit (ex-data (refusal #(state-folder/with-run-lock files {} (constantly :ran))))))))
                        :ran))))
        (is (not (fs/exists? (:run-json files))))
        (is (nil? (state-folder/live-run files))))
      (testing "a run.json naming a live process names no run while no run holds the lock"
        (spit (:run-json files) (json/generate-string me))
        (is (nil? (state-folder/live-run files)))
        (fs/delete (:run-json files)))
      (testing "run.json another run wrote is left to it"
        (state-folder/with-run-lock files {} #(spit (:run-json files) (json/generate-string {:pid 1 :process-start "x"})))
        (is (fs/exists? (:run-json files)))
        (fs/delete (:run-json files))))))

(defn- run-lock-holder [dir]
  (start "hold-run-lock.clj" dir "run"))

(deftest the-run-lock-is-free-once-its-run-ends
  (fs/with-temp-dir [dir {}]
    (let [files (state-folder/run-files (str dir) "run")]
      (with-children [[child] [(run-lock-holder dir)]]
        (is (= "held" (next-line child)))
        (let [child-pid (.pid ^Process (:proc child))]
          (is (= child-pid (:pid (state-folder/live-run files))))
          (let [e (refusal #(state-folder/with-run-lock files {} (constantly :ran)))]
            (is (= 1 (:exit (ex-data e))))
            (is (= child-pid (:pid (ex-data e))))))
        (testing "the lock alone says a run is live, whatever run.json holds"
          (spit (:run-json files) "garbled")
          (is (= {} (state-folder/live-run files))))
        (kill! child)
        (testing "the killed run left its run.json, and no run is live"
          (is (fs/exists? (:run-json files)))
          (is (nil? (state-folder/live-run files))))
        (is (= :ran (state-folder/with-run-lock files {} (constantly :ran))))))))

(deftest a-probe-holding-the-run-lock-for-a-moment-is-no-run
  (fs/with-temp-dir [dir {}]
    (let [files (state-folder/run-files (str dir) "run")
          release (str (fs/path dir "release"))]
      (fs/create-dirs (:dir files))
      (spit release "")
      ;; Another process's `live-run`, holding the lock to test it until
      ;; this one has found it held and looked for a run, and ending
      ;; before this one pauses to try the lock again.
      (with-children [[probe] [(start "hold-lock-file.clj" (:run-lock files) release)]]
        (is (= "held" (next-line probe)))
        (let [details @#'state-folder/live-details
              looked (atom 0)]
          (is (nil? (with-redefs-fn {#'state-folder/live-details (fn [run-json]
                                                                    (swap! looked inc)
                                                                    (fs/delete-if-exists release)
                                                                    (deref probe 10000 nil)
                                                                    (details run-json))}
                      #(state-folder/live-run files))))
          (testing "it found the lock held once, and free when it tried again"
            (is (= 1 @looked))
            (is (= 0 (:exit (deref probe 10000 nil))))))))))

(deftest check-slots-bound-the-checks-under-a-state-root
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))
          a (state-folder/take-check-slot! checks)
          b (state-folder/take-check-slot! checks)]
      (is (= 2 state-folder/machine-checks))
      (is (and a b (not= a b)))
      (testing "no caller holds more than the limit, whatever cap it asks for"
        (is (nil? (state-folder/take-check-slot! checks 10))))
      (state-folder/release-check-slot! a)
      (testing "a cap lowers the limit"
        (is (nil? (state-folder/take-check-slot! checks 1))))
      (let [c (state-folder/take-check-slot! checks 2)]
        (is (some? c))
        (state-folder/release-check-slot! c))
      (state-folder/release-check-slot! b))))

(deftest two-spellings-of-one-slot-folder-are-one-folder
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir "root" ".checks"))
          _ (fs/create-dirs (fs/path dir "root"))
          _ (fs/create-sym-link (fs/path dir "link") (fs/path dir "root"))
          other (str (fs/path dir "link" ".checks"))
          a (state-folder/take-check-slot! checks 1)]
      (try
        (is (some? a))
        (is (nil? (state-folder/take-check-slot! other 1)))
        (finally (state-folder/release-check-slot! a))))))

(deftest a-slot-folder-that-is-a-link-is-counted-through-it
  (fs/with-temp-dir [dir {}]
    (let [real (str (fs/path dir "real-checks"))
          checks (str (fs/path dir ".checks"))
          _ (fs/create-dirs real)
          _ (fs/create-sym-link checks real)
          a (state-folder/take-check-slot! real 1)]
      (try
        (is (some? a))
        (is (nil? (state-folder/take-check-slot! checks 1)))
        (finally (state-folder/release-check-slot! a))))))

(defn- slot-file-channel
  "A channel on `path` of its own, outside the state folder's registry."
  ^java.nio.channels.FileChannel [path]
  (java.nio.channels.FileChannel/open
   (fs/path path)
   ^"[Ljava.nio.file.OpenOption;"
   (into-array java.nio.file.OpenOption [java.nio.file.StandardOpenOption/CREATE java.nio.file.StandardOpenOption/WRITE])))

(deftest a-lock-attempt-that-fails-closes-its-channel
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))
          seen (atom nil)]
      (is (thrown? java.io.IOException
                   (with-redefs [state-folder/lock-attempt (fn [ch] (reset! seen ch) (throw (java.io.IOException. "no lock")))]
                     (state-folder/take-check-slot! checks 1))))
      (is (some? @seen))
      (is (not (.isOpen ^java.nio.channels.FileChannel @seen))))))

(deftest a-lock-this-process-holds-outside-the-registry-is-kept
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))
          _ (fs/create-dirs checks)
          own (slot-file-channel (fs/path checks "slot-1.lock"))
          before (state-folder/leaked-channels)]
      (try
        (is (some? (.tryLock own)))
        (is (thrown? clojure.lang.ExceptionInfo (state-folder/take-check-slot! checks 1)))
        (testing "the channel the JVM refused a second lock on stays open, so closing it can't free the first"
          (is (= (inc before) (state-folder/leaked-channels)))
          (is (.isOpen ^java.nio.channels.FileChannel (peek @@#'state-folder/leaked))))
        (testing "another process still finds slot-1.lock held"
          (with-children [[child] [(start "take-check-slot.clj" checks 1)]]
            (is (= "ready" (next-line child)))
            (is (= "busy" (next-line child)))))
        (finally (.close own))))))

(deftest a-failed-take-frees-the-slot
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))]
      (testing "a failure writing the holder's id"
        (is (thrown? Exception (with-redefs [state-folder/run-id #(throw (ex-info "no id" {}))]
                                 (state-folder/take-check-slot! checks 1))))
        (let [slot (state-folder/take-check-slot! checks 1)]
          (is (some? slot))
          (state-folder/release-check-slot! slot)))
      (testing "a failure while probing the slots"
        (is (thrown? Exception (with-redefs [state-folder/alive? (fn [_] (throw (ex-info "no answer" {})))]
                                 (state-folder/take-check-slot! checks 1))))
        (let [slot (state-folder/take-check-slot! checks 1)]
          (is (some? slot))
          (state-folder/release-check-slot! slot))))))

(deftest racing-takers-in-one-process-hold-a-slot-each
  (fs/with-temp-dir [dir {}]
    (doseq [round (range 60)
            :let [checks (str (fs/path dir (str "round-" round)))]]
      (when (odd? round)
        ;; A slot a run that ended left behind, with its process id.
        (fs/create-dirs checks)
        (spit (str (fs/path checks "slot-1.lock")) (str (json/generate-string {:pid 999999 :process-start "x"}) "\n")))
      (let [takers (doall (repeatedly 8 #(future (state-folder/take-check-slot! checks 1))))
            taken (filter some? (map deref takers))]
        (is (= 1 (count taken)) (str "round " round))
        (run! state-folder/release-check-slot! taken)))))

(deftest racing-takers-in-two-processes-hold-one-slot
  (fs/with-temp-dir [dir {}]
    (doseq [round (range 3)
            :let [checks (str (fs/path dir (str "round-" round)))
                  go (str (fs/path dir (str "go-" round)))]]
      (with-children [children (repeatedly 3 #(start "take-check-slot.clj" checks 1 go))]
        (is (every? #(= "ready" (next-line %)) children))
        (spit go "")
        (is (= {"taken" 1 "busy" 2} (frequencies (map next-line children))) (str "round " round))))))

(deftest a-slot-another-process-holds-counts-against-the-limit
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))]
      (with-children [[child] [(start "take-check-slot.clj" checks state-folder/machine-checks)]]
        (is (= "ready" (next-line child)))
        (is (= "taken" (next-line child)))
        (let [mine (state-folder/take-check-slot! checks)]
          (is (some? mine))
          (is (nil? (state-folder/take-check-slot! checks)))
          (kill! child)
          (testing "its slot is free once it ends"
            (let [another (state-folder/take-check-slot! checks)]
              (is (some? another))
              (state-folder/release-check-slot! another)))
          (state-folder/release-check-slot! mine))))))

(deftest a-slot-is-held-while-its-check-command-runs
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))]
      ;; The holder starts a check command that outlives it, names it in
      ;; its slot, and ends.
      (with-children [[holder] [(start "start-check-and-exit.clj" checks)]]
        (let [check-pid (parse-long (str/trim (next-line holder)))
              check (java.lang.ProcessHandle/of check-pid)]
          (try
            (deref holder 30000 nil)
            (is (nil? (state-folder/take-check-slot! checks 1)))
            (.destroyForcibly ^java.lang.ProcessHandle (.get check))
            (.join (.onExit ^java.lang.ProcessHandle (.get check)))
            (let [slot (state-folder/take-check-slot! checks 1)]
              (is (some? slot))
              (state-folder/release-check-slot! slot))
            (finally
              (when (.isPresent check) (.destroyForcibly ^java.lang.ProcessHandle (.get check))))))))))

(deftest with-check-slot-releases-its-slot
  (fs/with-temp-dir [dir {}]
    (let [checks (str (fs/path dir ".checks"))]
      (is (= {:taken true :value :checked} (state-folder/with-check-slot checks (fn [_] :checked))))
      (is (thrown? clojure.lang.ExceptionInfo
                   (state-folder/with-check-slot checks (fn [_] (throw (ex-info "check failed" {}))))))
      (let [a (state-folder/take-check-slot! checks)
            b (state-folder/take-check-slot! checks)]
        (is (and a b))
        (is (= {:taken false} (state-folder/with-check-slot checks (fn [_] :checked))))
        (run! state-folder/release-check-slot! [a b])))))
