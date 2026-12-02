# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

The program, `nix-flake-bump-cascade`, is written in babashka; this file states its design, and its layout so far.

## Layout

- `flake.nix`: the dev shell, the formatter and the checks.
- `bb.edn`: the classpath, `src/` and `resources/`, and the `test` task, which adds `test/`.
- `src/nix_flake_bump_cascade/`: the program, namespaces under `nix-flake-bump-cascade.`, pure functions in a core and side effects at the edges.
  - `main.clj`: the command line, `bb -m nix-flake-bump-cascade.main <command>`, each command's options parsed by babashka.cli.
  - `plan.clj`: pure: the plan file's schema, its YAML reading, its merge over the defaults, its validation, and `value`, the one accessor the program reads plan keys through, each key a literal string.
  - `plan_files.clj`: reads the defaults, the plan file and its manifest file, and hands their texts to `plan.clj`.
  - `flake_ref.clj`: a lock's `github` or `git` input reference read into the GitHub repository it names.
  - `lock.clj`: a `flake.lock` read as Nix writes it, each input through its node's `inputs`, a root input that is a `follows` path no input of its own.
  - `steps.clj`: pure: the steps, rounds, cut edges and unreachable nodes derived from the effective plan and a snapshot, each flake's target, and their text.
  - `template.clj`: the plan's `{field}` templates.
  - `journal.clj`: the journal's events, its reader and its writer.
  - `step_states.clj`: the fold from the journal's events to each step's state.
  - `state_folder.clj`: the state folder's files, the run lock and the check slots.
  - `forge.clj`: reads repository tips, flake trees, `flake.lock` files, compares and pull request states from the forge through `gh`.
  - `rewrite.clj`: pure: applies `rewrite-inputs` to a `flake.nix` file without touching comments or unrelated identifiers.
  - `runner.clj`: implements `run`, `status`, `skip`, `retry` and `verify`, advancing steps concurrently under `limits.updates` and the shared check slots.
- `resources/nix-flake-bump-cascade/defaults.yaml`: the plan file's shipped defaults, every key with a comment.
- `test/nix_flake_bump_cascade/`: the tests, one namespace a source namespace, ending `-test`, each file ending in `_test.clj` and found by `test_runner.clj` with no list to edit.
- `test/nix_flake_bump_cascade/harness/`: the test harness, described under [Tests](#tests).
- `test/resources/`: the tests' fixture files, read by their path from the repository's top, such as `flake.lock` and `flake.nix` fixtures, the YAML texts under `plans/` that the plan tests read, the bare repositories' `pre-receive` hook and the scripts tests run as children, which `nix fmt` leaves as written.
- `nix/run-tests.sh`: the script `flake.nix`'s `checks.tests` runs `bb test` with in the sandbox.
- `LICENSE`: the MIT License.

## Build and test

- `nix develop`: the dev shell `nix-flake-bump-cascade-devshell`, with babashka, git, gh, jq, nixfmt and the treefmt wrapper.
- `bb test`: runs every test namespace under `test/`, exiting 1 on a failure, an error or no test at all; `bb test <namespace>...` runs those named.
- `nix fmt`: formats the tree with treefmt, nixfmt for Nix and prettier for Markdown, JSON and YAML.
- `nix flake check`: runs `bb test` in the sandbox, with no network and nixpkgs' `nix` for the harness's locks, and fails on any file `nix fmt` would change.
  `bb test` outside it locks with the `nix` on `PATH`.

## Tests

The program's tests run it against a world of bare repositories with real git, and stubs of everything that reaches the network, first on `PATH`.

- **`harness.forge`:** `world!` builds a world from a table of repositories, each with its flakes and their inputs, into a temporary directory; `with-world` gives each test its own copy of a world built once a run, and removes the copy after.
  Each repository is a bare repository, `forge/<owner>/<name>.git`, with a checkout whose origin it is.
  Each repository's first commit holds a `flake.nix` without inputs in each flake's directory, so a cycle or a self-input locks.
  Each flake is then committed after the flakes its inputs name, with the `flake.lock` real Nix's `nix flake lock` writes, pinning each input at that moment's tip; a flake without inputs has no `flake.lock`, as Nix writes none.
  An input may follow another, or be `:external`: a bare repository of one commit under `elsewhere/`, which the `gh` stub doesn't serve.
  Every commit has the date `forge/commit-date`, so a world's revisions are the same in each build.
  `run` and `start` run a command in the world's environment: the stubs first on `PATH`, `STUB_ROOT`, a temporary `HOME` and `XDG_STATE_HOME`, a git identity and date, the redirects and Nix's variables below, and no other `GIT_*`, `GH_*`, `NIX_*` or proxy variables.
  The harness's own git runs in that environment too, so a test run inside a git hook leaves the hook's repository alone.
  `commit!`, `push-branch!`, `open-pull-request!`, `update-pull-request!` and `refuse-pushes!` change the world; `tip`, `lock-at`, `locked-rev`, `pull-requests`, `calls` and `max-concurrent-checks` read it.
  `hold!` holds a lever, `nix-flake-update`, `nix-flake-check`, `sync`, `merge` or `push`, where each process that reaches it waits; `await-started` waits until enough have, and `release!` lets them go, so a test can kill a run mid-phase or run checks at once.
- **Real Nix, offline:** each `flake.nix` names its inputs as `git+ssh://git@github.com/<owner>/<name>`, and the world's global git configuration redirects each owner's `ssh://git@github.com/<owner>/` with `insteadOf` to its folder of bare repositories.
  Nix runs without a daemon, its store, state and `nix.conf` (`test/resources/harness/nix.conf`: no registry, no substituter) in one Nix home a test run makes under `$TMPDIR` and removes at its end, and its git cache in the world's `XDG_CACHE_HOME`.
  `GIT_ALLOW_PROTOCOL=file`, `GIT_SSH_COMMAND=false` and a proxy that refuses every connection make any fetch no redirect serves fail, such as a `github:` input, which no world's flake names; a lock of `type: github` is written by hand.
- **`harness.flake-nix`:** a table's inputs, and the `flake.nix` written from them.
- **`harness.lock`:** `flake.lock` files read from the text Nix writes, and hand-made ones written in its shape.
- **`harness.cases`:** the world of each test case: nothing behind, one leaf behind, a three-level chain, the dev shell cycle through an aggregator with a shared leaf, a self-input, a cycle that needs `cut`, a `git+ssh` input, a sub-flake, a transitive node with an out-of-scope parent, a commit touching only an ignored path, four steps ready at once, an input to rename, an input that follows another, and an external input.
- **`gh` stub:** answers `api` reads of repositories, commits, contents, compares, trees and branches from the bare repositories, in GitHub's REST shapes, and `pr view`, `pr list` and the pull request endpoints from `stub/pull-requests.json`.
  An open pull request's `merge_commit_sha` stays the same until its base or head moves, as on GitHub.
- **`nix` stub:** `flake update` and `flake lock` run real Nix with the same arguments; `flake check` runs no Nix, and records its start, with how many run at once, and its end in `stub/checks.jsonl`.
  Each takes a flake only by its directory path, such as `.`, `./sub`, an absolute path or `path:sub`; a bare `sub` fails as Nix fails on an indirect flake id with no registry entry.
  The marker file `nix-stub-update-fails` or `nix-stub-check-fails` in a flake's directory fails the update or lock, or the check, with its text.
- **`merge-pull-requests` stub:** merges each listed pull request in its bare repository with a merge commit and marks it merged, but those `$STUB_MERGE_LEAVE` names and those that conflict.
- **`create-or-update-pull-request.sh` stub:** takes the real program's modes, options and exit codes, renders the range's commits, and prints `created`, `synced` or `in sync:` with the pull request's URL, or fails with `$STUB_SYNC_FAIL`.
- **Every stub** records its arguments and directory in `stub/calls.jsonl`, matches repository names without case, as GitHub does, and fails on a call it doesn't answer, naming it.

## Conventions

- JSON is written as data or in a fixture file, never as an escaped string literal; a test of malformed JSON generates the line and then cuts it.

## Design

### What the program guarantees

- **Declared:** one plan file states the scope, the target and the rules, and holds no step.
- **Derived:** the steps, their order and their pull requests come from the plan file and a snapshot of the forge.
- **Marked:** each step's state is read from an append-only journal.
- **Resumable:** `run` after a stop goes on from the journal and the forge, and repeats no update, check, push or pull request that still holds.
- **Supervised:** a stop that needs judgement exits 10, naming the step, its failure kind, its worktree and its log, and the next `run` takes the agent's fix from the worktree.
- **No merge token:** the program merges nothing itself; it hands a list of pull requests to a configured merge command.
- **Bounded:** at most 2 `nix flake check` runs are alive at once across the runs under one state root.

### The plan file

One YAML file, merged over the defaults file that ships with the program, `resources/nix-flake-bump-cascade/defaults.yaml`, which lists every key with its default and a comment:

```yaml
name: spring
repositories-from: repositories.yaml
ignore-paths: [skills-devshell]
rewrite-inputs:
  octo/old-gears:
    repository: octo/gears
    input-names:
      old-gears: gears
merge:
  command: [merge-pull-requests, --from, "{list}", --report, "{report}"]
```

- **Merging:** a mapping merges key by key, and a list or a scalar replaces the default whole.
  `null` gives no value to a key whose comment says it takes null, and is an error on any other key.
- **Usage errors**, exit 2, each naming its file and key, a value shown as the file wrote it:
  - an unknown key, naming the nearest known one;
  - a repeated key, a complex key, an anchor, an alias, a tag, a merge key or a second document;
  - a bad value, a repeated item in a list of distinct items, and two keys or items that name one repository;
  - a NUL in a path, a directory, a command or a template.
- **Error values** holding a control character or a line break are shown double-quoted with escapes, so each error is one line.
- **Merge keys, anchors, aliases and tags** are found in the text outside strings and comments, since the YAML library folds a merge key into its mapping before the program sees it.
  A comment starts at a `#` at the start of the text, after a byte order mark, or after a space, a tab, a line break, a flow indicator (`[`, `]`, `{`, `}`, `,`) or a closing quote, as the library reads one.
  It ends at any YAML line break: line feed, carriage return, U+0085, U+2028 or U+2029.
  Error positions count lines the same way, and a byte order mark is no column.
- **Repository names,** `owner/name`, compare without case everywhere.

| Key                 | Holds                                                                                                      |
| ------------------- | ---------------------------------------------------------------------------------------------------------- |
| `name`              | the run's name, which names its state folder, not starting with `.` or `-`                                 |
| `repositories`      | the manifest: each `owner/name`, its checkout path and its default branch                                  |
| `repositories-from` | the manifest as a YAML file of its own, in place of `repositories`                                         |
| `flakes`            | per repository, the flake directories, or `discover`: every `flake.lock` in the tip's tree                 |
| `skip-flakes`       | per repository, the directories `discover` leaves out                                                      |
| `inputs`            | the predicate as data: `owners`, `types` (`github`, `git`), `include` and `exclude`                        |
| `ignore-paths`      | paths whose changes make no input behind and whose flakes no edge reaches, such as a dev shell's sub-flake |
| `self-inputs`       | `ignore`: an input naming its own flake makes no step and counts as current                                |
| `cut`               | the edges to cut in a cycle the ignored paths leave, each a consumer flake and the repository it names     |
| `rewrite-inputs`    | renamed repositories, old `owner/name` to the new one and the renamed input names                          |
| `check`             | the command run in each flake directory of a step, with a per-repository override                          |
| `pull-request`      | templates for the branch, the subject and each input's body line                                           |
| `limits`            | `updates`, alive at once in one run; the check limit of a state root is no plan key                        |
| `merge`             | the command, as a list of arguments over `{list}` and `{report}`, and its working directory                |

- **A renamed repository:** a flake whose lock names an old name of `rewrite-inputs` gets a step even when nothing is behind, and the step points the input at the new repository under its new input name; `inputs`' predicate applies to the new name.
- **A checkout** is shared by no two repositories and inside no other's, compared without case.
- **A branch,** a default branch or a step's, is a valid branch name that isn't `HEAD`, `FETCH_HEAD` or `ORIG_HEAD` in any case and doesn't start with `-`.
- **A step's branch** renders `{name}`, `{step}`, `{dirs}` and `{inputs}`, and, compared without case, is unique among its repository's steps, isn't its repository's default branch, isn't a name either of the two nests inside, such as `main/x` beside `main`, and doesn't start with `refs/`, `heads/`, `tags/` or `remotes/`, which git reads as other refs' names.
- **A `git` input** with a URL such as `ssh://git@github.com/octo/widgets` is read with a URL parser into the same `owner/name`, `ref` and `dir` a `github` input gives, `dir` `.` for the top.
- **The program reads each plan key through `plan/value`** with literal keys. A test parses the sources and fails when the defaults file lacks a key they read, through `plan/value`, `get` or `get-in`, or when they name `plan/value` other than as the head of a call; others fail when the defaults file and the schema differ, or a key in it lacks a comment.
- **`plan --plan <file> --show-config`** prints the effective plan as YAML, each value with the file it came from in a comment; `plan --show-defaults` prints the defaults file.

The target is a snapshot: every in-scope repository's tip and lock files, read once when a run starts and journaled.

### Steps

The steps are a pure function of the effective plan and the snapshot, `steps/derive-steps`.
The snapshot is JSON: each manifest repository's `tip`, its default branch's, the tip of each other ref an input names under `refs`, which may be left out when none does, and, under `flakes`, the `flake.lock` of each flake directory at the tip, and `compares`, the files each compare from a locked revision to a tip changes.

```json
{
  "repositories": {
    "octo/gears": {
      "tip": "<rev>",
      "refs": { "release-1": "<rev>" },
      "flakes": {
        ".": { "nodes": { "root": {} }, "root": "root", "version": 7 }
      }
    }
  },
  "compares": [
    {
      "repository": "octo/gears",
      "base": "<rev>",
      "head": "<rev>",
      "files": ["flake.lock"]
    }
  ]
}
```

This example is `test/resources/snapshot-example.json`, which a test runs through `plan`.
Each key under `flakes` is a directory relative to the repository's top, `.` for the top, and an input's `dir` is read the same way, a leading `./` dropped.

- **Nodes are flakes,** a repository and a directory: the directories `flakes` lists, or, for `discover`, each one the snapshot holds a lock of, less `skip-flakes`.
- **A direct input** is one the lock's root maps to a node key; one the root maps to a `follows` path moves only with the input it follows.
- **An edge** runs from a flake to the flake a direct input names, its repository and `dir`, when `inputs` takes the repository after `rewrite-inputs`.
  - An input naming its own flake, the same repository and directory, is a self-input: no edge, and current.
    One naming another flake directory of its own repository is an edge.
  - An input naming a directory under `ignore-paths` names a flake with no consumer: no edge.
  - An input whose `original` names a `rev` is pinned to it: no edge, never behind, and its target is that revision, under a `rewrite-inputs` old name too.
  - An input naming a `ref` other than its repository's default branch is measured against that ref's tip in `refs`, and its target stays that tip, as a cut edge's does, since no step merges into that ref.
- **Behind:** an edge's input naming the flake in directory D is behind when the compare from its locked revision to its tip changes a file outside `ignore-paths` whose deepest flake directory is D, or that lies outside every flake directory of its repository, the directories the snapshot holds a lock of.
  An input with `flake = false` takes the whole tree, so any changed file outside `ignore-paths` makes it behind.
- **A flake gets a step** when an input is behind, when the flake of an input has a step through an edge `cut` doesn't name, or when an input names an old repository of `rewrite-inputs`, behind or not.
- **Rounds:** a topological order, leaves first; a step is one repository's flakes in one round, and one pull request, its id `<owner>/<name>~<n>`, numbered in its repository in round order.
- **Target:** each flake's own: its repository's snapshot tip, until a step changing that flake merges, then the latest such merge commit; a cut edge's target, and a non-default ref's, stays the snapshot tip, as does that of an input that is no edge, renamed or not, and a pinned input's is its revision.
  A step changes the lock of each of its flake directories, and a path belongs to the deepest flake directory holding it, so a step changes its own flakes and no other.
  A `flake = false` input's target is its repository's latest merged step of those it waits for.
- **Needs:** a step needs, for each flake its inputs pin through an edge with no fixed target, the step changing that flake, the last and only one, so a consumer of one flake of a repository of several steps is bumped once, to that flake's target.
  A `flake = false` input waits for every step of its repository whose flakes lie outside `ignore-paths`, since a step changing only ignored paths moves no target.
  Each step also needs its own repository's steps of earlier rounds, which leaves the rounds as they are, so a repository's steps merge in round order, and the last of them a `flake = false` input waits for to merge is the step of the highest round, the one its `targets` names.
- **A step's targets,** `{dir, input, target}` for each input of each of its flake directories, the target a revision or the repository and branch of the step whose merge it waits for, are what the journal's `snapshot` event holds of it; `steps/input-target` gives the revision each names once the steps it waits for merge.
- **A cycle** among the flakes with steps stops `plan` with exit 1, naming its edges, until `cut` names one.
  A cut cycle never settles: the cut edge's input stays at the snapshot tip while the step at its other end merges past it, so deriving again after the run finds it behind and gives a step again.
- **A transitive node** naming a repository `inputs` takes is unreachable when its parent is unreached, at every depth: a parent that is a direct input that is a self-input, names an ignored directory, is pinned, is cut or names another ref, or a transitive parent naming no such repository or unreachable itself; no step updates it, and `plan` lists it.
- **`plan --plan <file> [--snapshot <file>]`** reads a live snapshot from the forge, or takes one from `--snapshot <file>`.
  - It prints each round as `Round <n>`, each of its steps as `<id> on <branch>`, each input as `<dir>: <name> from <repository>: <locked> → <target> (<reasons>)`, the target a revision or `the merge of <step>`, and each step's `needs:`.
  - After the rounds come `Cut edges`, each `<flake> <dir> -> <repository> (input <name>)`, and `Unreachable nodes`, each `<flake> <dir>: <path> names <repository> at <locked>`; with no step, it prints `No step: no input is behind.`
  - `--json` prints the same as data: `rounds`, `steps`, each with its `id`, `repository`, `number`, `round`, `dirs`, `inputs`, `flakes`, `needs`, `branch` and `targets`, `cut` and `unreachable`.
  - A cycle prints its edges and a `cut:` entry naming one of them, and exits 1.
  - A snapshot of the wrong shape exits 1, one line each: one that isn't a JSON object, `repositories` not an object, a repository with no `tip`, `refs` not mapping a ref to its tip, a `flakes` key that isn't a relative directory, a lock with no `nodes`, no root node or an input naming a node it lacks, or a compare lacking `repository`, `base`, `head` or `files`.
  - A snapshot lacking a manifest repository, the tip of a ref an input names, the lock of a directory `flakes` lists, or a compare an input needs exits 1, one line each, such as `the snapshot has no compare of octo/d from d0 to d1, which the input d of octo/c . needs`.
  - A snapshot that is missing, isn't JSON, or is named by a path holding a NUL byte, and a step branch the plan's template makes invalid or shared, are usage errors, exit 2.
- **Limits:**
  - Compares carry no `status`, GitHub's `ahead`, `behind`, `diverged` or `identical`, so the derivation reads only their files.
  - An input locked at a head that diverged from its repository's tip, such as an orphaned head after a force-push, is measured by the compare's files as though it were behind.
- **A step's phases:** a worktree on a new branch from the fetched default branch, `nix flake update --refresh <inputs>` in each flake directory, the check, one commit, a plain push, and the pull request through the PR body program's `sync`.

### The six commands

Each takes `--plan <file>`.

| Command                       | Does                                                                                                                                                                                        |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `plan`                        | prints the rounds, each step's flakes, inputs and needs, the cut edges and the unreachable nodes                                                                                            |
| `run`                         | takes the snapshot when the journal has none, reads merges from the forge, and advances every step                                                                                          |
| `status`                      | prints one line a step: its state, kind, pull request, worktree and log, and whether a run is alive                                                                                         |
| `skip <step> --reason <text>` | leaves a step out; the steps that need it go on with its repository's tip as it is                                                                                                          |
| `retry <step>`                | removes the step's worktree, not its branch, and makes it runnable from the default branch's tip; an open pull request is kept, and the rerun's commit goes to it with `--force-with-lease` |
| `verify`                      | reads every in-scope lock again, and exits 0 with `all green` or 1 listing each input short of target                                                                                       |

`run` exits 0 when every step is merged or skipped, 10 when a step is `failed`, 3 when all that remains waits on merges, and 1 on an error of its own; 10 comes before 3.

### The journal

`${XDG_STATE_HOME:-~/.local/state}/nix-flake-bump-cascade/<name>/` holds `journal.jsonl`, `run.lock`, `run.json`, `logs/<step>/<phase>.log`, `merge-list.txt` and `report.md`.

- **The journal** is one JSON object a line, each written whole under an exclusive OS lock and read under a shared one, so no reader sees a line half written.
- **A last line cut short** lacks its newline: a writer holding the exclusive lock finds it left by one that died, ends it and writes a `skipped` event naming its `line` before its own; a garbled line that ends in a newline is corruption.
- **Reading:** any command reads the journal without writing to it; the run holding the run lock reports a cut line and marks it, and stops at any other unreadable line or any event the journal can't hold, naming the line.
- **Events:** `snapshot` (the derivation it begins: each step's `id`, `repository`, `branch` and `targets`, each flake directory's inputs and the target it brings each to, a revision or the `repository` and `branch` of the step whose merge it waits for), `phase` (a step's `worktree`, `rewrite`, `update`, `check`, `commit`, `push` or `pr`, `started` by a run's process id and process start time, or `done`), `opened` (with the commit), `merged` (with the merge commit), `failed`, `skipped`, `retried` and `adopted`.
- **A step's state** is a fold over its events, never stored: `pending`, `running`, `opened`, `merged`, `failed`, `blocked` or `skipped`.
  - `pending` waits to run, with the phase it runs next, and is `ready` once each step it needs is `merged` or `skipped`.
  - `running` is a phase started by the run holding the run lock; a phase any other run started and never finished runs again.
  - `opened` comes only from an `opened` event, which the runner's `pr` phase writes naming the pull request the body program synced or opened, and holds through the step's phases; a step whose `pr` phase is done and that never opened runs that phase again.
  - The step's pull request is the one its latest `opened` event names; the fold can't tell an open pull request from a closed one, the runner's `opened` event does, so the `reuse-pr` a waiting step shows is only a hint for its branch.
  - `blocked` is a waiting step that needs one `failed` or `blocked`.
  - `merged` holds whatever follows; `skipped` and `failed` hold until `retried`, which starts the step again from its `worktree` phase, keeping its pull request as the hint the rerun's commit is pushed to with `--force-with-lease`, or, for `failed`, an `adopted` fix commit, which runs the rewrite and update again after an `update` failure, judging "changes nothing" against the step's base, and is checked again after any other.
- **A new `snapshot`** derives the steps again, and carries each step's history to the step of the new derivation with the same repository and branch, compared without case:
  - a merge carries only when the inputs and their targets are the same;
  - a skip and its reason always carry;
  - an open pull request always carries: with the same targets the step keeps its state, `opened`, `failed` with its kind, or between or in its phases; else it runs again from its `worktree` phase on its branch, and its state names the pull request, `reuse-pr`, as the hint its amended commit goes to;
  - every other step starts afresh.
- **Failure kinds:** `update`, `check`, `push`, `pr`, `merge` and `conflict`.
- **`run.lock`** is held as an OS lock for its run's life, and the OS frees it when the run's process ends; a run is live while that lock is held, and `run.json` gives its details: the process id, that process's start time, the plan file, the command and the start of the run.
  A `run.lock` held while no `run.json` names a live process may be another command testing it, so it is tried again after 200 ms before it counts as a run with no details.
  A run refused the lock names the holder's process from `run.json`.
- **Check slots** are OS locks on the files in `.checks/` under the state root, at most 2 held at once by the runs under that state root, counted and taken under the folder's `guard.lock`; a slot's file names the check command its holder started, and the slot stays held while that command runs.
  The limit covers one state root, not checks run by hand.
  The slots are counted through the real path of `.checks`, so a symbolic link to it counts the same slots.
- **A lock attempt that fails** closes the channel it opened, but for a lock this process already holds outside its registry, a fault: that channel stays open, as closing it would free the lock held.
- **`merge-list.txt`** holds one `owner/repo#N` a line, the opened pull requests whose needs are merged, for the merge command.
