(ns nix-flake-bump-cascade.harness.stub.sync
  "Stands in for the PR body program, `create-or-update-pull-request.sh
  [render|sync|check] [options]`, with its options and exit codes. It
  records the call, with the commit checked out where it runs, waits at
  the hold lever `sync`, then:

  - reads the range, `--range` or the merge base of the base branch
    (`origin/<base>` first) and the head (`--head`, else HEAD) in the
    working directory's checkout, through to the head; the base is
    `--base`, else the open pull request's, else the default branch;
  - exits 2 on a usage error, an unknown mode or option, an empty range
    or one holding a fixup!, squash!, amend! or merge commit, and 4 on
    several commits none of which has an allowed `Multi-commit:`
    trailer (`refactor-split`, `vendored-import` or `run-snapshot`);
  - renders the title, the lead commit's subject, and the body, its body
    without trailers, with a `Commits (N)` list for several;
  - `render` prints them; `check` prints `in sync: <url>` and exits 0, or
    names the drift and exits 1, or says no pull request is open;
  - `sync` opens the pull request from the head branch, which must be
    in the bare repository, and prints `created <url>`; or PATCHes the
    open one and prints `synced <url>`, or `in sync: <url>`; a pull
    request whose state has `bodyEditedByHand` is refused with exit 3
    unless `--force`. With `$STUB_SYNC_FAIL` set, it exits 1 with it.

  `--quiet` prints nothing."
  (:require
   [babashka.fs :as fs]
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.git :as git]
   [nix-flake-bump-cascade.harness.stub.common :as common]))

(def ^:private value-options #{"base" "head" "repo" "pr" "range" "lead" "stack-parent" "trailers" "footer"})
(def ^:private flag-options #{"no-footer" "draft" "force" "verbatim" "quiet" "help"})
(def ^:private modes #{"render" "sync" "check"})
(def allowed-reasons #{"refactor-split" "vendored-import" "run-snapshot"})

(defn parse-args
  "`{:mode m :opts {...}}`, `{:help true}` or `{:error message}` for
  `args`, as the real program parses them."
  [args]
  (let [[mode args] (if (and (seq args) (not (str/starts-with? (first args) "-")))
                      [(first args) (rest args)]
                      [nil args])]
    (loop [[a & more :as args] args
           opts {}]
      (cond
        (empty? args)
        (cond
          (:help opts) {:help true}
          (and mode (not (modes mode))) {:error (str "unknown mode: " mode " (render, sync or check)")}
          (and (:pr opts) (:head opts)) {:error "--pr and --head can't be used together"}
          (and (:footer opts) (:no-footer opts)) {:error "--footer and --no-footer can't be used together"}
          :else {:mode (or mode "sync") :opts opts})

        (= "-h" a) (recur more (assoc opts :help true))

        (str/starts-with? a "--")
        (let [[name inline] (str/split (subs a 2) #"=" 2)]
          (cond
            (value-options name) (let [v (or inline (first more))]
                                   (if (or (nil? v) (str/starts-with? v "--"))
                                     {:error (str "--" name " needs a value")}
                                     (recur (if inline more (rest more)) (assoc opts (keyword name) v))))
            (flag-options name) (recur more (assoc opts (keyword name) true))
            :else {:error (str "unknown option: --" name)}))

        :else {:error (str "unexpected argument: " a)}))))

(defn- exit! [code message quiet?]
  (when (and message (not quiet?))
    (binding [*out* (if (zero? code) *out* *err*)] (println message)))
  (System/exit code))

(defn- here [& args] (apply git/git {:dir (str (fs/cwd))} args))

(defn- ref-exists? [ref]
  (zero? (:exit (git/run {:dir (str (fs/cwd))} "rev-parse" "--verify" "--quiet" (str ref "^{commit}")))))

(defn- commit-facts
  "The commit `sha` in the working directory's repository: its subject,
  its body without its trailers, its parents and its `Multi-commit:`
  trailer."
  [sha]
  (let [[subject parents] (str/split (here "show" "--no-patch" "--format=%s%x00%P" sha) #"\u0000" 2)
        body (str/trim (here "show" "--no-patch" "--format=%b" sha))
        trailers (set (remove str/blank? (str/split-lines (here "show" "--no-patch" "--format=%(trailers:only,unfold)" sha))))
        paragraphs (str/split body #"\n\n")
        last-lines (remove str/blank? (str/split-lines (or (last paragraphs) "")))
        reason (here "show" "--no-patch" "--format=%(trailers:key=Multi-commit,valueonly,unfold)" sha)]
    {:sha sha
     :subject subject
     :body (if (and (seq trailers) (seq last-lines) (every? trailers last-lines))
             (str/trim (str/join "\n\n" (butlast paragraphs)))
             body)
     :parents (remove str/blank? (str/split (or parents "") #" "))
     :reason (when-not (str/blank? reason) (str/trim reason))}))

(defn- render [commits]
  (let [lead (or (first (filter :reason commits)) (first commits))]
    {:title (:subject lead)
     :body (if (= 1 (count commits))
             (:body lead)
             (str/trim (str (:body lead) "\n\nCommits (" (count commits) ")\n\n"
                            (str/join "\n" (map #(str "- " (subs (:sha %) 0 7) " " (:subject %)) commits)))))}))

(defn- pulls-of [repository]
  (filter #(common/same-repository? repository (get % "repository")) (get (common/read-state) "pulls")))

(defn- sync-mode [{:keys [mode opts]}]
  (let [quiet? (:quiet opts)
        fail (fn [code message] (exit! code message false))
        given (or (:repo opts) (common/repository-of-dir (str (fs/cwd)))
                  (fail 2 "can't tell the repository: pass --repo <owner/repo>"))
        repository (or (common/forge-name given) (fail 2 (str "can't tell the repository " given)))
        o {:git-dir (common/forge-path repository)}
        by-number (when (:pr opts)
                    (or (first (filter #(= (parse-long (:pr opts)) (get % "number")) (pulls-of repository)))
                        (fail 2 (str "no pull request #" (:pr opts) " in " repository))))
        head (or (get by-number "headRefName") (:head opts)
                 (let [{:keys [exit out]} (git/run {:dir (str (fs/cwd))} "symbolic-ref" "--short" "--quiet" "HEAD")]
                   (when (zero? exit) (str/trim out))))
        _ (when (and (nil? head) (not= "render" mode)) (fail 2 "HEAD is detached: pass --head <branch>"))
        pr (or by-number
               (when head
                 (first (filter #(and (= head (get % "headRefName")) (= "OPEN" (get % "state"))) (pulls-of repository)))))
        base (or (:base opts) (get pr "baseRefName") (git/default-branch o))
        head-ref (cond
                   by-number (or (git/resolve-commit o (str "refs/heads/" head))
                                 (fail 2 (str "can't fetch pull request #" (:pr opts) "'s head")))
                   (:head opts) (or (some #(when (ref-exists? %) %)
                                          [(str "refs/heads/" head) (str "refs/remotes/origin/" head)])
                                    (fail 2 (str "no branch " head)))
                   :else "HEAD")
        range (or (:range opts)
                  (let [b (or (some #(when (ref-exists? %) %) [(str "refs/remotes/origin/" base) base])
                              (fail 2 (str "no branch " base " to diff against")))
                        {:keys [exit out]} (git/run {:dir (str (fs/cwd))} "merge-base" b head-ref)]
                    (when-not (zero? exit) (fail 2 (str "no merge base of " base " and " head)))
                    (str (str/trim out) ".." head-ref)))
        {:keys [exit out]} (git/run {:dir (str (fs/cwd))} "rev-list" "--reverse" range)
        _ (when-not (zero? exit) (fail 2 (str "no commits in " range)))
        shas (remove str/blank? (str/split-lines out))
        _ (when (empty? shas) (fail 2 (str "no commits in " range)))
        commits (mapv commit-facts shas)
        problems (concat
                  (for [{:keys [sha subject]} commits
                        :let [kind (some #(when (str/starts-with? subject (str % "! ")) %) ["fixup" "squash" "amend"])]
                        :when kind]
                    (str (subs sha 0 7) " is a " kind "! commit: squash it first"))
                  (for [{:keys [sha parents]} commits :when (> (count parents) 1)]
                    (str (subs sha 0 7) " is a merge commit: rebase the branch instead")))
        _ (when (seq problems) (fail 2 (str/join "\n" (cons (str "refusing the range " range ":") problems))))
        _ (when (and (> (count commits) 1) (not (some #(allowed-reasons (:reason %)) commits)))
            (exit! 4 (str "github-hygiene-single-commit-pull-requests: this range holds " (count commits)
                          " commits and no commit carries an allowed `Multi-commit:` reason")
                   quiet?))
        {:keys [title body]} (render commits)
        url (when pr (common/pull-request-url repository (get pr "number")))
        in-sync? (and pr (= title (get pr "title")) (= body (get pr "body")))]
    (case mode
      "render" (exit! 0 (str title "\n\n" body) quiet?)
      "check" (cond
                (nil? pr) (exit! 0 (str "no open pull request for " head) quiet?)
                in-sync? (exit! 0 (str "in sync: " url) quiet?)
                :else (do (when-not quiet? (println (str "drift: PR #" (get pr "number") " (" repository ")")))
                          (System/exit 1)))
      "sync" (cond
               (nil? pr)
               (if-not (git/resolve-commit o (str "refs/heads/" head))
                 (fail 1 (str "gh api --method POST repos/" repository "/pulls failed"))
                 (let [state (common/update-state!
                              (fn [state]
                                (let [mine (filter #(common/same-repository? repository (get % "repository"))
                                                   (get state "pulls"))]
                                  (update state "pulls" (fnil conj [])
                                          {"repository" repository
                                           "number" (inc (reduce max 0 (map #(get % "number") mine)))
                                           "state" "OPEN" "title" title "body" body
                                           "headRefName" head "baseRefName" base
                                           "isDraft" (boolean (:draft opts))
                                           "createdAt" (common/now)}))))
                       number (get (last (get state "pulls")) "number")]
                   (exit! 0 (str "created " (common/pull-request-url repository number)) quiet?)))

               (and (get pr "bodyEditedByHand") (not (:force opts)))
               (exit! 3 (str "PR #" (get pr "number") " (" repository ")'s body was edited by hand: the sync is refused")
                      quiet?)

               in-sync? (exit! 0 (str "in sync: " url) quiet?)

               :else
               (do (common/update-state!
                    (fn [state]
                      (update state "pulls"
                              (fn [pulls]
                                (mapv #(if (and (common/same-repository? repository (get % "repository"))
                                                (= (get pr "number") (get % "number")))
                                         (-> % (assoc "title" title "body" body) (dissoc "bodyEditedByHand"))
                                         %)
                                      pulls)))))
                   (exit! 0 (str "synced " url) quiet?))))))

(defn -main [& args]
  (let [{:keys [exit out]} (git/run {:dir (str (fs/cwd))} "rev-parse" "HEAD")]
    (common/record! "create-or-update-pull-request.sh" args
                    (if (zero? exit) {"head" (str/trim out)} {})))
  (common/hold! "sync")
  (let [parsed (parse-args args)]
    (cond
      (:help parsed) (exit! 0 "Usage: create-or-update-pull-request.sh [render|sync|check] [options]" false)
      (:error parsed) (exit! 2 (str (:error parsed) " (try --help)") false)
      (System/getenv "STUB_SYNC_FAIL") (exit! 1 (str "sync refused: " (System/getenv "STUB_SYNC_FAIL")) false)
      :else (sync-mode parsed))))
