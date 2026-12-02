(ns nix-flake-bump-cascade.journal-test
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.journal :as journal]))

(defn- lines [& events] (str/join (map journal/event-line events)))

(deftest read-journal-reads-whole-lines
  (testing "an empty journal holds no event"
    (is (= {:events [] :cut nil :bad nil} (journal/read-journal ""))))
  (testing "each line is one JSON object"
    (is (= {:events [{:event "snapshot"} {:event "retried" :step "a/b~0"}] :cut nil :bad nil}
           (journal/read-journal (lines {:event "snapshot"} {:event "retried" :step "a/b~0"}))))))

(deftest read-journal-skips-a-last-line-cut-short
  (testing "a last line that isn't a JSON object is cut, not bad"
    (let [text (str (lines {:event "snapshot"}) "{\"event\":\"pha")]
      (is (= {:events [{:event "snapshot"}] :cut 2 :bad nil} (journal/read-journal text)))))
  (testing "a cut line the journal marks skipped no longer counts once lines follow it"
    (let [text (str (lines {:event "snapshot"}) "{\"event\":\"pha\n"
                    (lines {:event "skipped" :line 2 :reason "cut short"} {:event "retried" :step "a/b~0"}))]
      (is (= {:cut nil :bad nil} (select-keys (journal/read-journal text) [:cut :bad])))
      (is (= 3 (count (:events (journal/read-journal text))))))))

(deftest read-journal-finds-any-other-unreadable-line
  (testing "an unreadable line before the last is bad"
    (is (= 2 (:bad (journal/read-journal (str (lines {:event "snapshot"}) "not json\n"
                                              (lines {:event "retried" :step "a/b~0"})))))))
  (testing "a JSON value that isn't an object is unreadable"
    (is (= 1 (:bad (journal/read-journal (str "[1,2]\n" (lines {:event "snapshot"}))))))))

(deftest event-problems-names-each-malformed-event
  (is (empty? (journal/event-problems {:event "phase" :step "a/b~0" :phase "rewrite" :status "started" :pid 7})))
  (is (empty? (journal/event-problems {:event "skipped" :line 4 :reason "cut short"})))
  (is (seq (journal/event-problems {:event "phase" :step "a/b~0" :phase "deploy" :status "started" :pid 7})))
  (is (seq (journal/event-problems {:event "phase" :step "a/b~0" :phase "check" :status "started"})))
  (is (seq (journal/event-problems {:event "failed" :step "a/b~0" :kind "boom"})))
  (is (seq (journal/event-problems {:event "opened" :step "a/b~0"})))
  (is (seq (journal/event-problems {:event "merged"})))
  (is (seq (journal/event-problems {:event "unknown" :step "a/b~0"}))))

(deftest append-and-load-round-trip
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "run" "journal.jsonl"))]
      (journal/append! path {:event "snapshot"})
      (journal/append! path {:event "retried" :step "a/b~0"})
      (is (= ["snapshot" "retried"] (mapv :event (journal/load! path (fn [_])))))
      (is (every? :time (journal/load! path (fn [_])))))))

(deftest append-refuses-a-malformed-event
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))]
      (is (thrown? clojure.lang.ExceptionInfo (journal/append! path {:event "failed" :step "a/b~0"})))
      (is (not (fs/exists? path))))))

(deftest load-reports-and-marks-a-cut-line
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))
          warnings (atom [])]
      (spit path (str (json/generate-string {:event "snapshot"}) "\n{\"event\":\"phase\",\"st"))
      (is (= ["snapshot" "skipped"] (mapv :event (journal/load! path #(swap! warnings conj %)))))
      (is (= 1 (count @warnings)))
      (is (str/includes? (first @warnings) "line 2"))
      (testing "the marker ends the cut line, so the next event is a whole line of its own"
        (journal/append! path {:event "retried" :step "a/b~0"})
        (let [{:keys [events cut bad]} (journal/read-journal (slurp path))]
          (is (nil? cut))
          (is (nil? bad))
          (is (= ["snapshot" "skipped" "retried"] (mapv :event events)))
          (is (= 2 (:line (second events))))))
      (testing "a second load finds nothing left to report"
        (reset! warnings [])
        (journal/load! path #(swap! warnings conj %))
        (is (empty? @warnings))))))

(deftest load-stops-on-any-other-unreadable-line
  (fs/with-temp-dir [dir {}]
    (let [path (str (fs/path dir "journal.jsonl"))]
      (spit path (str "garbage\n" (json/generate-string {:event "snapshot"}) "\n"))
      (let [e (try (journal/load! path (fn [_])) nil (catch clojure.lang.ExceptionInfo e e))]
        (is (= 1 (:exit (ex-data e))))
        (is (= 1 (:line (ex-data e))))
        (is (str/includes? (ex-message e) path))))))

(deftest load-of-a-missing-journal-is-empty
  (fs/with-temp-dir [dir {}]
    (is (= [] (journal/load! (str (fs/path dir "journal.jsonl")) (fn [_]))))))
