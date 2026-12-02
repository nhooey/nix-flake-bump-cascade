(ns nix-flake-bump-cascade.journal-test
  (:require [babashka.fs :as fs]
            [babashka.process :as process]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.journal :as journal]))

(defn- lines [& events] (str/join (map journal/event-line events)))

(def ^:private snapshot
  {:event "snapshot" :steps [{:id "a/b~0" :repository "a/b" :branch "bump-b" :targets [{:dir "." :input "c" :target "r1"}]}]})

(def ^:private retried {:event "retried" :step "a/b~0"})

(defn- cut-short
  "`event`'s line as a writer that died partway through it leaves it: its
  first half, with no newline."
  [event]
  (let [line (journal/event-line event)]
    (subs line 0 (quot (count line) 2))))

(def ^:private phase-done {:event "phase" :step "a/b~0" :phase "check" :status "done"})

(deftest read-journal-reads-whole-lines
  (testing "an empty journal holds no event"
    (is (= {:events [] :cut nil :bad nil :malformed nil} (journal/read-journal ""))))
  (testing "each line is one JSON object"
    (is (= {:events [snapshot retried] :cut nil :bad nil :malformed nil}
           (journal/read-journal (lines snapshot retried))))))

(deftest read-journal-skips-a-last-line-cut-short
  (testing "a last line that lacks its newline and isn't a JSON object is cut, not bad"
    (let [text (str (lines snapshot) (cut-short phase-done))]
      (is (= {:events [snapshot] :cut 2 :bad nil :malformed nil} (journal/read-journal text)))))
  (testing "a cut line the journal marks skipped no longer counts once lines follow it"
    (let [text (str (lines snapshot) (cut-short phase-done) "\n"
                    (lines {:event "skipped" :line 2 :reason "cut short"} retried))]
      (is (= {:cut nil :bad nil} (select-keys (journal/read-journal text) [:cut :bad])))
      (is (= 3 (count (:events (journal/read-journal text))))))))

(deftest a-garbled-last-line-ending-in-a-newline-is-bad
  (is (= {:cut nil :bad 2} (select-keys (journal/read-journal (str (lines snapshot) (cut-short phase-done) "\n")) [:cut :bad]))))

(deftest read-journal-finds-any-other-unreadable-line
  (testing "an unreadable line before the last is bad"
    (is (= 2 (:bad (journal/read-journal (str (lines snapshot) "not json\n" (lines retried)))))))
  (testing "a JSON value that isn't an object is unreadable"
    (is (= 1 (:bad (journal/read-journal (str "[1,2]\n" (lines snapshot))))))))

(deftest read-journal-finds-the-first-malformed-event
  (let [{:keys [malformed]} (journal/read-journal (lines snapshot
                                                         {:event "failed" :step "a/b~0" :kind "boom"}
                                                         {:event "opened" :step "a/b~0"}))]
    (is (= 2 (:line malformed)))
    (is (seq (:problems malformed)))))

(deftest event-problems-names-each-malformed-event
  (let [step {:id "a/b~0" :repository "a/b" :branch "bump-b" :targets []}
        whole [snapshot
               {:event "snapshot" :steps []}
               {:event "snapshot" :steps [(assoc step :targets [{:dir "sub" :input "c" :target {:repository "a/c" :branch "bump-c"}}
                                                                {:dir "." :input "c" :target "r1"}])]}
               {:event "phase" :step "a/b~0" :phase "rewrite" :status "started" :pid 7 :process-start "t"}
               {:event "phase" :step "a/b~0" :phase "check" :status "done"}
               {:event "opened" :step "a/b~0" :pr 3 :commit "c"}
               {:event "merged" :step "a/b~0" :pr 3 :merge-commit "m"}
               {:event "skipped" :step "a/b~0" :reason "upstream broken"}
               {:event "skipped" :line 4 :reason "cut short"}
               retried
               {:event "adopted" :step "a/b~0" :commit "fix"}
               {:event "failed" :step "a/b~0" :kind "update"}]
        broken [{:event "snapshot"}
                {:event "snapshot" :steps [(dissoc step :branch)]}
                {:event "snapshot" :steps [(dissoc step :targets)]}
                {:event "snapshot" :steps [(assoc step :targets [{:input "c" :target "r1"}])]}
                {:event "snapshot" :steps [(assoc step :targets [{:dir "." :input "c" :target {:repository "a/c"}}])]}
                {:event "snapshot" :steps [(assoc step :targets [{:dir "." :input "c" :target 7}])]}
                {:event "snapshot" :steps [step (assoc step :branch "other")]}
                {:event "snapshot" :steps [step (assoc step :id "a/b~1" :branch "BUMP-B" :repository "A/B")]}
                {:event "phase" :step "a/b~0" :phase "deploy" :status "started" :pid 7 :process-start "t"}
                {:event "phase" :step "a/b~0" :phase "check" :status "started" :pid 7}
                {:event "phase" :step "a/b~0" :phase "check" :status "started" :process-start "t"}
                {:event "failed" :step "a/b~0" :kind "boom"}
                {:event "opened" :step "a/b~0" :pr 3}
                {:event "merged" :step "a/b~0" :pr 3}
                {:event "skipped" :step "a/b~0" :line 3 :reason "both"}
                {:event "unknown" :step "a/b~0"}]]
    (doseq [e whole] (is (empty? (journal/event-problems e)) (pr-str e)))
    (doseq [e broken] (is (seq (journal/event-problems e)) (pr-str e)))))

(deftest append-and-read-round-trip
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "run" "journal.jsonl"))]
      (journal/append! path snapshot)
      (journal/append! path retried)
      (is (= ["snapshot" "retried"] (mapv :event (:events (journal/read-events path)))))
      (is (every? :time (journal/load! path (fn [_])))))))

(deftest append-refuses-a-malformed-event
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))]
      (is (thrown? clojure.lang.ExceptionInfo (journal/append! path {:event "failed" :step "a/b~0"})))
      (is (not (fs/exists? path))))))

(defn- cut-journal
  "Three whole lines and a fourth a writer died partway through."
  [path]
  (spit path (str (lines snapshot retried retried) (cut-short phase-done))))

(deftest a-cut-line-is-marked-only-by-a-writer
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))
          warnings (atom [])]
      (cut-journal path)
      (testing "a read, as status makes, reports the cut line and writes nothing"
        (let [before (slurp path)]
          (is (= 4 (:cut (journal/read-events path))))
          (is (= before (slurp path)))))
      (testing "load, under the run lock, warns and marks it"
        (is (= ["snapshot" "retried" "retried" "skipped"] (mapv :event (journal/load! path #(swap! warnings conj %)))))
        (is (= 1 (count @warnings)))
        (is (str/includes? (first @warnings) "line 4")))
      (testing "the marker ends the cut line, so the next event is a whole line of its own"
        (journal/append! path retried)
        (let [{:keys [events cut bad]} (journal/read-events path)]
          (is (nil? cut))
          (is (nil? bad))
          (is (= ["snapshot" "retried" "retried" "skipped" "retried"] (mapv :event events)))
          (is (= 4 (:line (nth events 3))))))
      (testing "a second load finds nothing left to report"
        (reset! warnings [])
        (journal/load! path #(swap! warnings conj %))
        (is (empty? @warnings))))))

(deftest append-marks-a-cut-line-itself
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))]
      (cut-journal path)
      (journal/append! path retried)
      (let [{:keys [events cut bad]} (journal/read-events path)]
        (is (nil? cut))
        (is (nil? bad))
        (is (= ["snapshot" "retried" "retried" "skipped" "retried"] (mapv :event events)))
        (is (= 4 (:line (nth events 3))))))))

(defn- load-failure [path]
  (try (journal/load! path (fn [_])) nil (catch clojure.lang.ExceptionInfo e e)))

(deftest load-stops-on-any-other-unreadable-line
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))]
      (spit path (str "garbage\n" (lines snapshot)))
      (let [e (load-failure path)]
        (is (= 1 (:exit (ex-data e))))
        (is (= 1 (:line (ex-data e))))
        (is (str/includes? (ex-message e) path))))))

(deftest load-stops-on-a-malformed-event
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))]
      (spit path (lines snapshot {:event "merged" :step "a/b~0" :pr 1}))
      (let [e (load-failure path)]
        (is (= 1 (:exit (ex-data e))))
        (is (= 2 (:line (ex-data e))))
        (is (str/includes? (ex-message e) "line 2"))))))

(deftest load-of-a-missing-journal-is-empty
  (fs/with-temp-dir [dir {}]
    (is (= [] (journal/load! (str (fs/path dir "journal.jsonl")) (fn [_]))))
    (is (= [] (:events (journal/read-events (str (fs/path dir "journal.jsonl"))))))))

(deftest a-reader-never-sees-a-line-another-process-is-writing
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))
          signals (str (fs/path dir "signals"))
          lines 30
          _ (fs/create-dirs signals)
          signal (fn [kind i] (fs/path signals (str kind "-" i)))
          writer (process/process
                  ["bb" "-cp" "src" (str (fs/path "test" "resources" "children" "append-large-events.clj")) path (str lines) signals]
                  {:err :inherit :shutdown process/destroy-tree})
          read-once (fn [i] (let [{:keys [events cut bad]} (journal/read-events path)]
                              {:line i :seen (count events) :cut cut :bad bad}))]
      (try
        ;; The test lets the writer start each line, and reads the journal
        ;; again and again until the writer says the line is written, so
        ;; reads fall before, during and after each line's writes.
        (let [reads (vec (mapcat (fn [i]
                                   (spit (str (signal "go" i)) "")
                                   (loop [reads []]
                                     (let [reads (conj reads (read-once i))]
                                       (if (or (fs/exists? (signal "done" i))
                                               (not (.isAlive ^Process (:proc writer))))
                                         reads
                                         (recur reads)))))
                                 (range lines)))]
          (is (zero? (:exit (deref writer 60000 {:exit :timeout}))))
          (is (<= lines (count reads)))
          (testing "every read sees whole lines: those written before the line it waits on, or that line too"
            (is (= [] (remove (fn [{:keys [line seen cut bad]}]
                                (and (nil? cut) (nil? bad) (#{line (inc line)} seen)))
                              reads))))
          (is (= lines (count (:events (journal/read-events path))))))
        (finally (.destroyForcibly ^Process (:proc writer)))))))
