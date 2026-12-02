;; Appends COUNT `retried` events to the journal JOURNAL, each with a pad
;; of a million characters, so each line takes many writes. Before line
;; N, counting from 0, it waits until the file `go-N` exists in the
;; folder SIGNALS, and after it, it writes `done-N` there.
;;
;; Usage: bb -cp src append-large-events.clj JOURNAL COUNT SIGNALS
(require '[babashka.fs :as fs]
         '[nix-flake-bump-cascade.journal :as journal])

(let [[path n signals] *command-line-args*
      pad (apply str (repeat 1000000 "x"))]
  (dotimes [i (parse-long n)]
    (while (not (fs/exists? (fs/path signals (str "go-" i))))
      (Thread/sleep 1))
    (journal/append! path {:event "retried" :step "a/b~0" :pad pad})
    (spit (str (fs/path signals (str "done-" i))) "")))
