(ns nix-flake-bump-cascade.journal
  "A run's journal: `journal.jsonl`, one JSON object a line, each line
  written whole and never changed. The pure core reads the journal's text
  and checks each event. The edges touch the file: `append!` writes a
  line, `read-events` reads the journal for any command, and `load!`, for
  the run holding the run lock, reads it and marks a line cut short.

  Every write and read of a journal holds an OS lock on it, exclusive to
  write and shared to read, so a reader in another process never sees a
  line half written; within this process one monitor orders them, since
  the JVM refuses a second lock on a file it holds one on."
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clojure.string :as str])
  (:import (java.nio ByteBuffer)
           (java.nio.channels FileChannel)
           (java.nio.file OpenOption StandardOpenOption)
           (java.time ZonedDateTime)))

(def phases
  "A step's phases, in the order a step runs them."
  ["worktree" "rewrite" "update" "check" "commit" "push" "pr"])

(def failure-kinds #{"update" "check" "push" "pr" "merge" "conflict"})

(def events
  "Each event the journal holds, and the keys it can't do without. A
  `snapshot` holds the derivation it begins: each step's `id`,
  `repository`, `branch` and `targets`, each target an object naming a
  flake directory of the step, an input of it, and its target, a revision
  or the `repository` and `branch` of the step whose merge it waits for."
  {"snapshot" [:steps]
   "phase" [:step :phase :status]
   "opened" [:step :pr :commit]
   "merged" [:step :pr :merge-commit]
   "failed" [:step :kind]
   "skipped" [:reason]
   "retried" [:step]
   "adopted" [:step :commit]})

(defn- target?
  "Whether `t` is a step's target: a flake directory `dir`, an `input`, and
  its `target`, a revision or `{repository, branch}`."
  [t]
  (and (map? t)
       (string? (:dir t))
       (string? (:input t))
       (let [v (:target t)]
         (or (string? v)
             (and (map? v) (string? (:repository v)) (string? (:branch v)))))))

(defn- derivation-problems
  "What makes `steps`, a snapshot's derivation, one the journal can't hold."
  [steps]
  (if-not (and (sequential? steps) (every? map? steps))
    ["snapshot steps isn't a list of steps"]
    (concat
     (for [{:keys [id repository branch targets] :as step} steps
           problem [(when-not (and (string? id) (string? repository) (string? branch))
                      (str "snapshot step " (pr-str step) " lacks an id, a repository or a branch"))
                    (when-not (and (sequential? targets) (every? target? targets))
                      (str "snapshot step " (pr-str id) "'s targets aren't a list of targets, each a dir, an input,"
                           " and a target that is a revision or a repository and branch"))]
           :when problem]
       problem)
     (when-not (apply distinct? nil (map :id steps))
       ["snapshot steps repeat an id"])
     (when-not (apply distinct? nil (map (juxt (comp str/lower-case str :repository) (comp str/lower-case str :branch)) steps))
       ["snapshot steps repeat a branch of one repository, compared without case"]))))

(defn event-problems
  "What makes `event` one the journal can't hold, as messages; empty when
  it is whole. A `skipped` event names a `step` left out, or the `line` of
  the journal a run stopped partway through writing. A started phase
  names the run that started it: its process id, `pid`, and the time that
  process started, `process-start`."
  [{:keys [event] :as e}]
  (if-not (contains? events event)
    [(str "unknown event " (pr-str event))]
    (concat
     (for [k (events event) :when (nil? (get e k))] (str event " lacks " (name k)))
     (when (and (= event "snapshot") (some? (:steps e)))
       (derivation-problems (:steps e)))
     (when (and (= event "skipped") (= (some? (:step e)) (some? (:line e))))
       ["skipped names a step or a journal line, one of the two"])
     (when (= event "phase")
       (concat
        (when-not (some #{(:phase e)} phases) [(str "unknown phase " (pr-str (:phase e)))])
        (when-not (#{"started" "done"} (:status e)) [(str "unknown phase status " (pr-str (:status e)))])
        (when (and (= "started" (:status e))
                   (not (and (int? (:pid e)) (string? (:process-start e)))))
          ["a started phase lacks the pid and process-start of the run that started it"])))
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
  "The journal's text as `{:events :cut :bad :malformed}`: its JSON
  objects in order; the number of a last line that lacks its newline and
  isn't one, as a writer that died partway through it leaves it; the
  number of the first other line that isn't one and that no `skipped`
  event names, a garbled last line ending in a newline among them; and
  the first object `event-problems` rejects, as `{:line :problems}`."
  [text]
  (let [whole? (or (= text "") (str/ends-with? text "\n"))
        body (if (str/ends-with? text "\n") (subs text 0 (dec (count text))) text)
        lines (if (= body "") [] (str/split body #"\n" -1))
        numbered (map vector (iterate inc 1) lines (map parse-object lines))
        marked (set (keep (fn [[_ _ obj]] (when (= "skipped" (:event obj)) (:line obj))) numbered))
        last-n (count lines)
        unreadable (for [[n line obj] numbered
                         :when (and (nil? obj) (not (str/blank? line)) (not (contains? marked n)))]
                     n)
        cut (when-not whole? (some #(when (= % last-n) %) unreadable))]
    {:events (into [] (keep #(nth % 2)) numbered)
     :cut cut
     :bad (first (remove #(= % cut) unreadable))
     :malformed (some (fn [[n _ obj]]
                        (when obj
                          (let [problems (event-problems obj)]
                            (when (seq problems) {:line n :problems (vec problems)}))))
                      numbered)}))

(def ^:private cut-reason "not a JSON object: a writer stopped partway through it")

;; The edges.

(defn now [] (str (ZonedDateTime/now)))

(defonce ^:private monitor (Object.))

(defn- channel ^FileChannel [path & options]
  (FileChannel/open (fs/path path) ^"[Ljava.nio.file.OpenOption;" (into-array OpenOption options)))

(defn- last-byte [^FileChannel ch size]
  (let [buf (ByteBuffer/allocate 1)]
    (.read ch buf (long (dec size)))
    (.get buf 0)))

(defn- newlines
  "How many newlines the file under `ch` holds in its first `size` bytes."
  [^FileChannel ch size]
  (let [buf (ByteBuffer/allocate 65536)]
    (loop [position 0 n 0]
      (if (>= position size)
        n
        (do (.clear buf)
            (let [read (.read ch buf (long position))
                  bytes (.array buf)]
              (recur (+ position (max read 1))
                     (+ n (count (filter #(= 10 %) (take (max read 0) bytes)))))))))))

(defn- write-fully! [^FileChannel ch ^ByteBuffer buf position]
  (loop [position position]
    (when (.hasRemaining buf)
      (recur (+ position (.write ch buf (long position)))))))

(defn- write-lines!
  "Appends `events`' lines to the journal at `path` under its exclusive
  lock. Holding that lock, no writer is partway through a line, so a last
  line lacking its newline was left by one that died: it is ended, and a
  `skipped` event naming it, its number counted under the same lock, is
  written before the events."
  [path events]
  (locking monitor
    (fs/create-dirs (fs/parent (fs/absolutize path)))
    (with-open [ch (channel path StandardOpenOption/CREATE StandardOpenOption/READ StandardOpenOption/WRITE)]
      (.lock ch)
      (let [size (.size ch)
            cut (when (and (pos? size) (not= 10 (last-byte ch size))) (inc (newlines ch size)))
            marker (when cut {:time (now) :event "skipped" :line cut :reason cut-reason})
            text (str (when cut (str "\n" (event-line marker))) (str/join (map event-line events)))]
        (when (seq text)
          (write-fully! ch (ByteBuffer/wrap (.getBytes text "UTF-8")) size)
          (.force ch false))
        marker))))

(defn append!
  "Appends `event`, stamped with the time, to the journal at `path` as one
  whole line, after marking a last line cut short. Returns the event
  written; a malformed event is refused, writing nothing."
  [path event]
  (let [event (merge {:time (now)} event)
        problems (event-problems event)]
    (when (seq problems)
      (throw (ex-info (str "the journal can't hold " (pr-str event) ": " (str/join "; " problems))
                      {:exit 1 :event event :problems (vec problems)})))
    (write-lines! path [event])
    event))

(defn- read-text [path]
  (locking monitor
    (if-not (fs/exists? path)
      ""
      (with-open [ch (channel path StandardOpenOption/READ)]
        (.lock ch 0 Long/MAX_VALUE true)
        (let [buf (ByteBuffer/allocate (int (.size ch)))]
          (loop [] (when (and (.hasRemaining buf) (pos? (.read ch buf))) (recur)))
          (String. (.array buf) 0 (.position buf) "UTF-8"))))))

(defn read-events
  "The journal at `path` read whole, as `read-journal` gives it; empty when
  it is missing. It writes nothing, so any command, `status` among them,
  can read a journal a run is writing."
  [path]
  (read-journal (read-text path)))

(defn mark-cut!
  "Marks a last line cut short with a `skipped` event naming it, as
  `append!` does before an event: the marker written, or nil when the
  last line is whole."
  [path]
  (write-lines! path []))

(defn load!
  "The events of the journal at `path`, for the run holding the run lock;
  none when it is missing. A last line cut short is skipped: `warn!` is
  called with a message naming it, and `mark-cut!` marks it. Any other
  line that isn't a JSON object, or any event `event-problems` rejects,
  stops the run: it throws, with `:exit 1` and the line's number."
  [path warn!]
  (let [{:keys [events cut bad malformed]} (read-events path)]
    (when bad
      (throw (ex-info (str "the journal " path "'s line " bad " isn't a JSON object; each line is written"
                           " whole, so something else changed it, and the run stops rather than guess what it held")
                      {:exit 1 :journal path :line bad})))
    (when malformed
      (throw (ex-info (str "the journal " path "'s line " (:line malformed) " holds an event the journal can't hold: "
                           (str/join "; " (:problems malformed)) "; the run stops rather than guess what it meant")
                      {:exit 1 :journal path :line (:line malformed) :problems (:problems malformed)})))
    (if-not cut
      events
      (do (warn! (str "the journal " path "'s last line, line " cut ", isn't a JSON object, as a writer stopped"
                      " partway through it leaves it; skipping it"))
          (into events (keep identity) [(mark-cut! path)])))))
