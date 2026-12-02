;; Holds the run lock of the run named NAME under the state root ROOT,
;; printing `held` once it does, until it is killed.
;;
;; Usage: bb -cp src hold-run-lock.clj ROOT NAME
(require '[nix-flake-bump-cascade.state-folder :as state-folder])

(let [[root run-name] *command-line-args*]
  (state-folder/with-run-lock (state-folder/run-files root run-name) {:command "run"}
    (fn []
      (println "held")
      (flush)
      (Thread/sleep 600000))))
