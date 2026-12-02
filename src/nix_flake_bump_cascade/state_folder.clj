(ns nix-flake-bump-cascade.state-folder
  "Where a run keeps its state, under
  `${XDG_STATE_HOME:-~/.local/state}/nix-flake-bump-cascade/`: a folder a
  plan name, holding `journal.jsonl`, `run.lock`, `run.json`,
  `logs/<step>/<phase>.log`, `merge-list.txt` and `report.md`, and the
  check slots in `checks/`, shared by every run on the machine.

  A lock file, the run lock or a check slot, holds the process id of its
  holder alone, and is taken over once that process is gone."
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clojure.string :as str]
            [nix-flake-bump-cascade.journal :as journal])
  (:import (java.nio.file FileAlreadyExistsException Files OpenOption StandardOpenOption)))

(def program "nix-flake-bump-cascade")

(defn state-root
  "The program's state folder, from the environment `env`, a map."
  [env]
  (let [home (or (not-empty (env "XDG_STATE_HOME")) (str (fs/path (env "HOME") ".local" "state")))]
    (str (fs/path home program))))

(defn run-files
  "The files of the run of the plan named `plan-name`, under `root`."
  [root plan-name]
  (let [dir (str (fs/path root plan-name))
        file #(str (fs/path dir %))]
    {:dir dir
     :journal (file "journal.jsonl")
     :run-lock (file "run.lock")
     :run-json (file "run.json")
     :merge-list (file "merge-list.txt")
     :report (file "report.md")
     :logs (file "logs")}))

(defn log-path
  "The log of `step`'s `phase`, in the run folder `dir`."
  [dir step phase]
  (str (fs/path dir "logs" step (str phase ".log"))))

(defn checks-dir [root] (str (fs/path root "checks")))

(defn lock-pid
  "The process id a lock file's text holds, or nil."
  [text]
  (parse-long (str/trim (str text))))

(defn run-holder
  "The run holding a lock whose text is `lock-text`: `{:pid}`, with the
  details `details-text`, the run's `run.json`, gives when they are that
  same process's; nil when the lock holds no process id."
  [lock-text details-text]
  (when-let [pid (lock-pid lock-text)]
    (let [details (try (json/parse-string (str/trim (str details-text)) true) (catch Exception _ nil))]
      (if (and (map? details) (= pid (:pid details))) details {:pid pid}))))

;; The edges.

(defn own-pid [] (.pid (java.lang.ProcessHandle/current)))

(defn alive? [pid]
  (let [handle (java.lang.ProcessHandle/of pid)]
    (and (.isPresent handle) (.isAlive ^java.lang.ProcessHandle (.get handle)))))

(defn- read-or-blank [path] (try (slurp path) (catch Exception _ "")))

(defn- write-new!
  "Writes `text` to `path` unless it exists; true when written."
  [path text]
  (try (Files/write (fs/path path) (.getBytes ^String text "UTF-8")
                    ^"[Ljava.nio.file.OpenOption;"
                    (into-array OpenOption [StandardOpenOption/CREATE_NEW StandardOpenOption/WRITE]))
       true
       (catch FileAlreadyExistsException _ false)))

(defn take-lock!
  "Takes the lock file at `path` for the process `pid`: `{:taken true}`,
  or `{:held-by <pid>}` while a live process holds it. A lock whose
  process is gone, or that holds no process id, is taken over."
  [path pid]
  (fs/create-dirs (fs/parent (fs/absolutize path)))
  (loop [tries 3]
    (if (write-new! path (str pid "\n"))
      {:taken true}
      (let [holder (lock-pid (read-or-blank path))]
        (cond
          (and holder (alive? holder)) {:held-by holder}
          (pos? tries) (do (fs/delete-if-exists path) (recur (dec tries)))
          :else (throw (ex-info (str "can't take the lock " path) {:exit 1 :lock path})))))))

(defn live-run
  "The run holding the run lock in `files` while its process is alive:
  `{:pid}` with what its `run.json` says; nil when no live run holds it."
  [{:keys [run-lock run-json]}]
  (when-let [holder (run-holder (read-or-blank run-lock) (read-or-blank run-json))]
    (when (alive? (:pid holder)) holder)))

(defn with-run-lock
  "Runs `f` holding the run lock in `files`, with `run.json` beside it
  naming this process, the plan file `plan`, the `command` and the start
  time; both are removed when `f` ends. A live run holding the lock stops
  this one: it throws, with `:exit 1` and that run's `:pid`."
  [{:keys [run-lock run-json] :as files} {:keys [plan command]} f]
  (let [pid (own-pid)
        {:keys [held-by]} (take-lock! run-lock pid)]
    (when held-by
      (throw (ex-info (str "another run, process " held-by ", holds " run-lock ": wait for it to end")
                      {:exit 1 :pid held-by :lock run-lock})))
    (try (spit run-json (str (json/generate-string {:pid pid :plan plan :command command :started (journal/now)}) "\n"))
         (f)
         (finally (fs/delete-if-exists run-json)
                  (when (= pid (lock-pid (read-or-blank run-lock)))
                    (fs/delete-if-exists run-lock))))))

(defn take-check-slot!
  "Takes one of the `n` check slots in the folder `dir` for the process
  `pid`: the slot's path, or nil while live processes hold all `n`."
  [dir n pid]
  (some (fn [i]
          (let [slot (str (fs/path dir (str "slot-" i ".lock")))]
            (when (:taken (take-lock! slot pid)) slot)))
        (range 1 (inc n))))

(defn release-check-slot! [slot] (fs/delete-if-exists slot))
