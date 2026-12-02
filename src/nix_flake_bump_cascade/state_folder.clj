(ns nix-flake-bump-cascade.state-folder
  "Where a run keeps its state, under
  `${XDG_STATE_HOME:-~/.local/state}/nix-flake-bump-cascade/`: a folder a
  plan name, holding `journal.jsonl`, `run.lock`, `run.json`,
  `logs/<step>/<phase>.log`, `merge-list.txt` and `report.md`, and the
  check slots in `.checks/`, shared by every run under the state root.

  The run lock and each check slot are held as an OS lock on the file, for
  the holder's life: the OS frees it when the holder's process ends,
  however it ends, so a lock file is never deleted or taken over by hand.
  Within this process, a lock file is opened only through `held`, since
  closing any channel on a file frees every lock the process holds on it.

  A run is live while the OS lock on `run.lock` is held; `run.json` gives
  its details: its process id and that process's start time, the plan
  file, the command and the start of the run. A slot file names its
  holder and the check command it started, so the slot counts as held
  while that command runs, even after its holder has gone."
  (:require [babashka.fs :as fs]
            [cheshire.core :as json]
            [clojure.string :as str]
            [nix-flake-bump-cascade.journal :as journal])
  (:import (java.nio ByteBuffer)
           (java.nio.channels FileChannel)
           (java.nio.file OpenOption StandardOpenOption)))

(def program "nix-flake-bump-cascade")

(def machine-checks
  "The check commands alive at once under one state root, across every
  run; a caller can lower it, never raise it."
  2)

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

(defn checks-dir
  "The check slots' folder under `root`, apart from every run folder, as a
  plan name never starts with a dot."
  [root]
  (str (fs/path root ".checks")))

(defn parse-details
  "The process `text`, a `run.json` or a slot file, names: its details
  with `:pid` and `:process-start`, or nil."
  [text]
  (let [details (try (json/parse-string (str/trim (str text)) true) (catch Exception _ nil))]
    (when (and (map? details) (int? (:pid details)) (string? (:process-start details)))
      details)))

;; The edges.

(defn process-start
  "When the process `pid` started, as text, or nil when there is none."
  [pid]
  (let [handle (java.lang.ProcessHandle/of pid)]
    (when (.isPresent handle)
      (let [start (.startInstant (.info ^java.lang.ProcessHandle (.get handle)))]
        (when (.isPresent start) (str (.get start)))))))

(defn process-id
  "The process `pid`: `{:pid :process-start}`."
  [pid]
  {:pid pid :process-start (process-start pid)})

(defn run-id
  "This process: `{:pid :process-start}`."
  []
  (process-id (.pid (java.lang.ProcessHandle/current))))

(defn alive?
  "Whether the process `id` names is the one running under its pid."
  [{:keys [pid] :as id}]
  (boolean (and pid (:process-start id) (= (:process-start id) (process-start pid)))))

(defn- read-or-blank [path] (try (slurp path) (catch Exception _ "")))

(defonce ^:private monitor (Object.))

(defonce ^:private held
  (atom {}))

(defn- lock-key
  "The lock file `path`'s key: its folder's real path, made first, and its
  name, so two spellings of one file are one key."
  [path]
  (let [parent (fs/parent (fs/absolutize path))]
    (fs/create-dirs parent)
    (str (fs/path (fs/real-path parent) (fs/file-name path)))))

(defn- channel ^FileChannel [path]
  (FileChannel/open (fs/path path) ^"[Ljava.nio.file.OpenOption;"
                    (into-array OpenOption [StandardOpenOption/CREATE StandardOpenOption/READ StandardOpenOption/WRITE])))

(defonce ^:private leaked
  (atom []))

(defn leaked-channels
  "How many channels this process keeps open because the JVM refused them
  a lock it already held outside the registry."
  []
  (count @leaked))

(defn- lock-attempt
  "The lock `ch` takes, or nil while another process holds it."
  [^FileChannel ch]
  (.tryLock ch))

(defn- try-lock
  "A channel on `key` holding its lock, or nil while another process holds
  it. Called under the monitor, for a file this process holds no lock on.
  A failed attempt closes the channel and is thrown, but the JVM finding
  the lock held here is a fault: the channel is kept open, in `leaked`, as
  closing it, or a cleaner closing it later, would free the other lock."
  [key]
  (let [ch (channel key)
        locked (try (lock-attempt ch)
                    (catch IllegalStateException e
                      (swap! leaked conj ch)
                      (throw (ex-info (str "this process already locks " key ", outside the lock registry")
                                      {:exit 1 :lock key} e)))
                    (catch Throwable e
                      (.close ch)
                      (throw e)))]
    (if locked
      ch
      (do (.close ch) nil))))

(defn- write-text! [^FileChannel ch text]
  (.truncate ch 0)
  (let [buf (ByteBuffer/wrap (.getBytes ^String text "UTF-8"))]
    (loop [position 0]
      (when (.hasRemaining buf)
        (recur (+ position (.write ch buf (long position)))))))
  (.force ch false))

(defn- read-text [^FileChannel ch]
  (let [buf (ByteBuffer/allocate (int (.size ch)))]
    (loop [position 0]
      (let [n (.read ch buf (long position))]
        (when (and (pos? n) (.hasRemaining buf)) (recur (+ position n)))))
    (String. (.array buf) 0 (.position buf) "UTF-8")))

(defn- hold!
  "Keeps the locked channel `ch` on `key` as this process's, writing this
  process's id and start time into the file; on a failure the channel is
  closed, freeing the lock, and the failure thrown."
  [key ^FileChannel ch]
  (try (write-text! ch (str (json/generate-string (run-id)) "\n"))
       (swap! held assoc key ch)
       key
       (catch Throwable e
         (.close ch)
         (throw e))))

(defn- take!
  "Takes the lock file at `path`: its key, or nil while this process or
  another holds it."
  [path]
  (locking monitor
    (let [key (lock-key path)]
      (when-not (contains? @held key)
        (some->> (try-lock key) (hold! key))))))

(defn- release!
  "Frees the lock `key`, one this process holds; another's is never
  touched."
  [key]
  (locking monitor
    (when-let [^FileChannel ch (get @held key)]
      (try (.truncate ch 0)
           (finally (.close ch)
                    (swap! held dissoc key))))))

(defn- locked?
  "Whether a process holds the lock file at `path`: this one, through
  `held`, or another, refusing this one's try."
  [path]
  (locking monitor
    (let [key (lock-key path)]
      (or (contains? @held key)
          (if-let [^FileChannel ch (try-lock key)]
            (do (.close ch) false)
            true)))))

(def ^:private probe-pause-ms
  "How long `live-run` waits before trying the lock again, longer than
  another process's `live-run` holds it to test it."
  200)

(defn- live-details [run-json]
  (let [details (parse-details (read-or-blank run-json))]
    (when (alive? details) details)))

(defn live-run
  "The live run holding the run lock in `files`: the details its
  `run.json` gives while they name a live process, else `{}`; nil when no
  run holds the lock. A lock held with no live run named may be another
  process's `live-run` testing it, so the lock is tried once more before
  answering `{}`."
  [{:keys [run-lock run-json]}]
  (when (and (fs/exists? run-lock) (locked? run-lock))
    (or (live-details run-json)
        (do (Thread/sleep probe-pause-ms)
            (when (locked? run-lock)
              (or (live-details run-json) {}))))))

(defn- write-whole! [path text]
  (let [tmp (str path "." (:pid (run-id)) ".tmp")]
    (spit tmp text)
    (fs/move tmp path {:replace-existing true :atomic-move true})))

(defn with-run-lock
  "Runs `f` holding the run lock in `files`, with `run.json` beside it
  naming this process, its start time, the plan file `plan`, the `command`
  and the start of the run. When `f` ends, `run.json` is removed while it
  still names this run, and the lock is freed. A live run holding the
  lock stops this one: it throws, with `:exit 1` and that run's `:pid`
  when `run.json` names it. A taker retries briefly, as `live-run` in
  another process holds the lock for a moment to test it."
  [{:keys [run-lock run-json] :as files} {:keys [plan command]} f]
  (let [me (run-id)
        key (loop [tries 5]
              (or (take! run-lock)
                  (when (pos? tries) (Thread/sleep 20) (recur (dec tries)))))]
    (when-not key
      (let [holder (or (live-details run-json) (live-run files))]
        (throw (ex-info (str "another run" (when (:pid holder) (str ", process " (:pid holder))) ", holds " run-lock
                             ": wait for it to end")
                        {:exit 1 :pid (:pid holder) :lock run-lock}))))
    (try (write-whole! run-json (str (json/generate-string (merge me {:plan plan :command command :started (journal/now)}))
                                     "\n"))
         (f)
         (finally
           (try (when (= me (select-keys (parse-details (read-or-blank run-json)) [:pid :process-start]))
                  (fs/delete-if-exists run-json))
                (finally (release! key)))))))

(defn- slot-number
  "The number a slot file `slot-<n>.lock` holds, or nil for another file."
  [path]
  (let [stem (fs/strip-ext (fs/file-name path))]
    (when (str/starts-with? stem "slot-") (parse-long (subs stem (count "slot-"))))))

(defn- probe
  "A slot file's standing, under the guard: `{:key :held true}` while a
  process holds it or the check command it names runs, else `{:key
  :channel}`, its lock taken."
  [path]
  (let [key (lock-key path)]
    (if (contains? @held key)
      {:key key :held true}
      (if-let [^FileChannel ch (try-lock key)]
        (if (try (alive? (:child (parse-details (read-text ch))))
                 (catch Throwable e
                   (.close ch)
                   (throw e)))
          (do (.close ch) {:key key :held true})
          {:key key :channel ch})
        {:key key :held true}))))

(defn take-check-slot!
  "Takes a check slot in the folder `dir` while fewer than the limit,
  `machine-checks`, or `cap` when lower, are held: the slot, or nil. A
  slot is held while a process holds its lock or the check command its
  file names runs. Takers count and take under the folder's `guard.lock`,
  so two never both see a slot free."
  ([dir] (take-check-slot! dir machine-checks))
  ([dir cap]
   (let [limit (min cap machine-checks)]
     (locking monitor
       (with-open [guard (channel (lock-key (fs/path dir "guard.lock")))]
         (.lock guard)
         (let [probes (volatile! [])
               taken (volatile! nil)]
           (try
             (let [slots (sort-by slot-number (filter slot-number (map str (fs/glob (fs/real-path dir) "slot-*.lock"))))
                   _ (run! #(vswap! probes conj (probe %)) slots)
                   free (remove :held @probes)
                   held-count (count (filter :held @probes))]
               (when (< held-count limit)
                 (vreset! taken
                          (if-let [{:keys [key channel]} (first free)]
                            (do (vswap! probes (partial mapv #(if (= key (:key %)) (dissoc % :channel) %)))
                                (hold! key channel))
                            (let [n (inc (reduce max 0 (map slot-number slots)))
                                  key (lock-key (fs/path dir (str "slot-" n ".lock")))]
                              (some->> (try-lock key) (hold! key)))))))
             @taken
             (finally
               (doseq [{:keys [^FileChannel channel]} @probes :when channel]
                 (.close channel))))))))))

(defn record-check-child!
  "Names `child-pid`, the check command `slot`'s holder started, in the
  slot's file, so the slot stays held while it runs."
  [slot child-pid]
  (locking monitor
    (when-let [ch (get @held slot)]
      (write-text! ch (str (json/generate-string (assoc (run-id) :child (process-id child-pid))) "\n")))))

(defn release-check-slot!
  "Frees `slot`, one this process took."
  [slot]
  (release! slot))

(defn with-check-slot
  "Runs `(f slot)` holding a check slot in `dir`, freed when `f` ends:
  `{:taken true :value}`, or `{:taken false}` while every slot is held."
  ([dir f] (with-check-slot dir machine-checks f))
  ([dir cap f]
   (if-let [slot (take-check-slot! dir cap)]
     (try {:taken true :value (f slot)}
          (finally (release-check-slot! slot)))
     {:taken false})))
