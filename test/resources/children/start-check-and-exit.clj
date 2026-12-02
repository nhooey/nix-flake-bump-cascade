;; Takes a check slot in the folder CHECKS, starts a check command that
;; outlives it, `sleep 600`, names that command in the slot, prints its
;; process id and exits, freeing the slot's lock.
;;
;; Usage: bb -cp src start-check-and-exit.clj CHECKS
(require '[babashka.process :as process]
         '[nix-flake-bump-cascade.state-folder :as state-folder])

(let [[checks] *command-line-args*
      slot (state-folder/take-check-slot! checks 1)
      check (process/process ["sleep" "600"])]
  (state-folder/record-check-child! slot (.pid ^Process (:proc check)))
  (println (.pid ^Process (:proc check)))
  (flush))
