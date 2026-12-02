;; Prints `ready`, waits until the file GO exists when one is named, then
;; tries a check slot in the folder CHECKS with the cap CAP, prints
;; `taken` or `busy`, and holds what it took until it is killed.
;;
;; Usage: bb -cp src take-check-slot.clj CHECKS CAP [GO]
(require '[babashka.fs :as fs]
         '[nix-flake-bump-cascade.state-folder :as state-folder])

(let [[checks cap go] *command-line-args*]
  (println "ready")
  (flush)
  (when go
    (while (not (fs/exists? go)) (Thread/sleep 5)))
  (println (if (state-folder/take-check-slot! checks (parse-long cap)) "taken" "busy"))
  (flush)
  (Thread/sleep 600000))
