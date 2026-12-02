(ns nix-flake-bump-cascade.journal
  "A run's journal: `journal.jsonl`, one JSON object a line, each line
  written whole and never changed. The pure core reads the journal's text
  and checks each event; `append!` and `load!` are the edges that touch
  the file."
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clojure.string :as str])
  (:import (java.io RandomAccessFile)
           (java.nio.file Files OpenOption StandardOpenOption)
           (java.time ZonedDateTime)))

(def phases
  "A step's phases, in the order a step runs them."
  ["worktree" "rewrite" "update" "check" "commit" "push" "pr"])

(def failure-kinds #{"update" "check" "push" "pr" "merge" "conflict"})

(def events
  "Each event the journal holds, and the keys it can't do without."
  {"snapshot" []
   "phase" [:step :phase :status]
   "opened" [:step :pr]
   "merged" [:step :pr]
   "failed" [:step :kind]
   "skipped" [:reason]
   "retried" [:step]
   "adopted" [:step :commit]})

(defn event-problems
  "What makes `event` one the journal can't hold, as messages; empty when
  it is whole. A `skipped` event names a `step` left out, or the `line`
  of the journal a run stopped partway through writing."
  [{:keys [event] :as e}]
  (if-not (contains? events event)
    [(str "unknown event " (pr-str event))]
    (concat
     (for [k (events event) :when (nil? (get e k))] (str event " lacks " (name k)))
     (when (and (= event "skipped") (= (some? (:step e)) (some? (:line e))))
       ["skipped names a step or a journal line, one of the two"])
     (when (= event "phase")
       (concat
        (when-not (some #{(:phase e)} phases) [(str "unknown phase " (pr-str (:phase e)))])
        (when-not (#{"started" "done"} (:status e)) [(str "unknown phase status " (pr-str (:status e)))])
        (when (and (= "started" (:status e)) (not (int? (:pid e))))
          ["a started phase lacks the pid of the run that started it"])))
     (when (and (= event "failed") (not (failure-kinds (:kind e))))
       [(str "unknown failure kind " (pr-str (:kind e)))]))))

(defn event-line
  "`event` as the journal's line: its JSON and a newline."
  [event]
  (str (json/generate-string event) "\n"))

(defn- parse-object [line]
  (try (let [v (json/parse-string line true)] (when (map? v) v))
       (catch Exception _ nil)))

(defn read-journal
  "The journal's text as `{:events :cut :bad}`: its JSON objects in order,
  the number of a last line that isn't one, as a run stopped while writing
  it leaves it, and the number of the first other line that isn't one and
  that no `skipped` event names."
  [text]
  (let [body (if (str/ends-with? text "\n") (subs text 0 (dec (count text))) text)
        lines (if (= body "") [] (str/split body #"\n" -1))
        parsed (mapv parse-object lines)
        marked (set (keep #(when (= "skipped" (:event %)) (:line %)) parsed))
        last-n (count lines)
        unreadable (for [[n line obj] (map vector (iterate inc 1) lines parsed)
                         :when (and (nil? obj) (not (str/blank? line)) (not (contains? marked n)))]
                     n)]
    {:events (filterv some? parsed)
     :cut (some #(when (= % last-n) %) unreadable)
     :bad (first (remove #(= % last-n) unreadable))}))

;; The edges.

(defn now [] (str (ZonedDateTime/now)))

(defn- ends-with-newline? [path]
  (with-open [f (RandomAccessFile. (str path) "r")]
    (or (zero? (.length f))
        (do (.seek f (dec (.length f))) (= 10 (.read f))))))

(defn- append-text! [path text]
  (Files/write (fs/path path) (.getBytes ^String text "UTF-8")
               ^"[Ljava.nio.file.OpenOption;"
               (into-array OpenOption [StandardOpenOption/CREATE StandardOpenOption/APPEND])))

(defn append!
  "Appends `event`, stamped with the time, to the journal at `path` as one
  whole line in one write, first ending a last line cut short so the event
  starts a line of its own. Returns the event written; a malformed event
  is refused, writing nothing."
  [path event]
  (let [event (merge {:time (now)} event)
        problems (event-problems event)]
    (when (seq problems)
      (throw (ex-info (str "the journal can't hold " (pr-str event) ": " (str/join "; " problems))
                      {:exit 1 :event event :problems (vec problems)})))
    (fs/create-dirs (fs/parent (fs/absolutize path)))
    (let [newline? (and (fs/exists? path) (not (ends-with-newline? path)))]
      (append-text! path (str (when newline? "\n") (event-line event))))
    event))

(defn load!
  "The events of the journal at `path`, none when it is missing. A last
  line cut short is skipped: `warn!` is called with a message naming it,
  and a `skipped` event naming its line is appended, so the line stays
  skipped once others follow it. Any other line that isn't a JSON object
  stops the run: it throws, with `:exit 1` and the line's number."
  [path warn!]
  (if-not (fs/exists? path)
    []
    (let [{:keys [events cut bad]} (read-journal (slurp path))]
      (when bad
        (throw (ex-info (str "the journal " path "'s line " bad " isn't a JSON object; each line is written"
                             " whole, so something else changed it, and the run stops rather than guess what it held")
                        {:exit 1 :journal path :line bad})))
      (if-not cut
        events
        (do (warn! (str "the journal " path "'s last line, line " cut ", isn't a JSON object, as a run stopped"
                        " partway through writing it leaves it; skipping it"))
            (conj events (append! path {:event "skipped" :line cut
                                        :reason "not a JSON object: a run stopped partway through writing it"})))))))
