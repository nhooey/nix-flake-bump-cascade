;; Holds an OS lock on the file LOCK, as another process's `live-run`
;; does for a moment to test it, printing `held` once it does, until the
;; file RELEASE is gone.
;;
;; Usage: bb hold-lock-file.clj LOCK RELEASE
(require '[babashka.fs :as fs])
(import '[java.nio.channels FileChannel]
        '[java.nio.file OpenOption StandardOpenOption])

(let [[lock release] *command-line-args*
      ch (FileChannel/open (fs/path lock)
                           ^"[Ljava.nio.file.OpenOption;"
                           (into-array OpenOption [StandardOpenOption/CREATE StandardOpenOption/WRITE]))]
  (when-not (.tryLock ch)
    (println "busy")
    (System/exit 1))
  (println "held")
  (flush)
  (while (fs/exists? release) (Thread/sleep 5))
  (.close ch))
