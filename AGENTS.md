# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

The program, `nix-flake-bump-cascade`, is written in babashka; this file states its design, and its layout so far.

## Layout

- `flake.nix`: the dev shell, the formatter and the checks.
- `bb.edn`: the classpath, `src/`, `resources/` and `test/`, and the `test` task.
- `src/nix_flake_bump_cascade/`: the program, namespaces under `nix-flake-bump-cascade.`, pure functions in a core and side effects at the edges.
  - `main.clj`: the command line, `bb -m nix-flake-bump-cascade.main <command>`, each command's options parsed by babashka.cli.
  - `plan.clj`: pure: the plan file's schema, its YAML reading, its merge over the defaults, its validation, and `value`, the one accessor the program reads plan keys through, each key a literal string.
  - `plan_files.clj`: reads the defaults, the plan file and its manifest file, and hands their texts to `plan.clj`.
  - `flake_ref.clj`: a lock's `github` or `git` input reference read into the GitHub repository it names.
  - `template.clj`: the plan's `{field}` templates.
  - `journal.clj`: the journal's events, its reader and its writer.
  - `step_states.clj`: the fold from the journal's events to each step's state.
  - `state_folder.clj`: the state folder's files, the run lock and the check slots.
- `resources/nix-flake-bump-cascade/defaults.yaml`: the plan file's shipped defaults, every key with a comment.
- `test/nix_flake_bump_cascade/`: the tests, one namespace a source namespace, ending `-test`, each file ending in `_test.clj` and found by `test_runner.clj` with no list to edit.
- `test/nix_flake_bump_cascade/harness/`: the test harness, described under [Tests](#tests).
- `LICENSE`: the MIT License.

## Build and test

- `nix develop`: the dev shell `nix-flake-bump-cascade-devshell`, with babashka, git, gh, jq, nixfmt and the treefmt wrapper.
- `bb test`: runs every test namespace under `test/`, exiting 1 on a failure, an error or no test at all; `bb test <namespace>...` runs those named.
- `nix fmt`: formats the tree with treefmt, nixfmt for Nix and prettier for Markdown and JSON.
- `nix flake check`: runs `bb test` in the sandbox, with no network, and fails on any file `nix fmt` would change.

## Tests

The program's tests run it against a world of bare repositories with real git, and stubs of everything that reaches the network, first on `PATH`.

- **`harness.forge`:** `world!` builds a world from a table of repositories, each with its flakes and their inputs, into a temporary directory; `with-world` gives each test its own copy of a world built once a run, and removes the copy after.
  Each repository is a bare repository, `forge/<owner>/<name>.git`, with a checkout whose origin it is.
  Each flake is committed after the flakes its inputs name, with the `flake.lock` the `nix` stub writes, pinning each input at that moment's tip.
  An input may follow another, or be `:external`, outside the forge at a fixed revision.
  `run` and `start` run a command in the world's environment: the stubs first on `PATH`, `STUB_ROOT`, a temporary `HOME` and `XDG_STATE_HOME`, a git identity, `GIT_ALLOW_PROTOCOL=file`, and no global git configuration or other `GIT_*` and `GH_*` variables.
  `commit!`, `push-branch!`, `open-pull-request!`, `update-pull-request!` and `refuse-pushes!` change the world; `tip`, `lock-at`, `locked-rev`, `pull-requests`, `calls` and `max-concurrent-checks` read it.
  `hold!` holds a lever, `nix-flake-update`, `nix-flake-check`, `sync`, `merge` or `push`, where each process that reaches it waits; `await-started` waits until enough have, and `release!` lets them go, so a test can kill a run mid-phase or run checks at once.
- **`harness.lock` and `harness.flake-nix`:** inputs, `flake.lock` files keyed as Nix keys their nodes, and `flake.nix` files, written and read back with a parser.
- **`harness.cases`:** the world of each test case: nothing behind, one leaf behind, a three-level chain, the dev shell cycle through an aggregator with a shared leaf, a self-input, a cycle that needs `cut`, a `git+ssh` input, a sub-flake, a transitive node with an out-of-scope parent, a commit touching only an ignored path, four steps ready at once, an input to rename, an input that follows another, and an external input.
- **`gh` stub:** answers `api` reads of repositories, commits, contents, compares, trees and branches from the bare repositories, in GitHub's REST shapes, and `pr view`, `pr list` and the pull request endpoints from `stub/pull-requests.json`.
- **`nix` stub:** `flake update` writes the lock for the inputs `flake.nix` declares, each named, new or changed input at its tip in its bare repository; `flake check` records its start, with how many run at once, and its end in `stub/checks.jsonl`.
  The marker file `nix-stub-update-fails` or `nix-stub-check-fails` in a flake's directory fails the update or the check with its text.
- **`merge-pull-requests` stub:** merges each listed pull request in its bare repository with a merge commit and marks it merged, but those `$STUB_MERGE_LEAVE` names and those that conflict.
- **`create-or-update-pull-request.sh` stub:** takes the real program's modes, options and exit codes, renders the range's commits, and prints `created`, `synced` or `in sync:` with the pull request's URL, or fails with `$STUB_SYNC_FAIL`.
- **Every stub** records its arguments and directory in `stub/calls.jsonl`, and fails on a call it doesn't answer, naming it.

## Design

### What the program guarantees

- **Declared:** one plan file states the scope, the target and the rules, and holds no step.
- **Derived:** the steps, their order and their pull requests come from the plan file and a snapshot of the forge.
- **Marked:** each step's state is read from an append-only journal.
- **Resumable:** `run` after a stop goes on from the journal and the forge, and repeats no update, check, push or pull request that still holds.
- **Supervised:** a stop that needs judgement exits 10, naming the step, its failure kind, its worktree and its log, and the next `run` takes the agent's fix from the worktree.
- **No merge token:** the program merges nothing itself; it hands a list of pull requests to a configured merge command.
- **Bounded:** at most 2 `nix flake check` runs are alive machine-wide.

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
  - a repeated key, an anchor, an alias, a tag or a second document;
  - a bad value, a repeated item in a list of distinct items, and two keys or items that name one repository.
- **Repository names,** `owner/name`, compare without case everywhere.

| Key                 | Holds                                                                                                  |
| ------------------- | ------------------------------------------------------------------------------------------------------ |
| `name`              | the run's name, which names its state folder                                                           |
| `repositories`      | the manifest: each `owner/name`, its checkout path and its default branch, no checkout shared          |
| `repositories-from` | the manifest as a YAML file of its own, in place of `repositories`                                     |
| `flakes`            | per repository, the flake directories, or `discover`: every `flake.lock` in the tip's tree             |
| `skip-flakes`       | per repository, the directories `discover` leaves out                                                  |
| `inputs`            | the predicate as data: `owners`, `types` (`github`, `git`), `include` and `exclude`                    |
| `ignore-paths`      | paths a commit may touch without moving a target, such as a dev shell's sub-flake                      |
| `self-inputs`       | `ignore`: an input naming its own flake makes no step and counts as current                            |
| `cut`               | the edges to cut in a cycle the ignored paths leave, each a consumer flake and the repository it names |
| `rewrite-inputs`    | renamed repositories, old `owner/name` to the new one and the renamed input names                      |
| `check`             | the command run in each flake directory of a step, with a per-repository override                      |
| `pull-request`      | templates for the branch, the subject and each input's body line                                       |
| `limits`            | `updates`, alive at once in one run; the machine-wide check limit is no plan key                       |
| `merge`             | the command, as a list of arguments over `{list}` and `{report}`, and its working directory            |

- **A renamed repository:** a flake whose lock names an old name of `rewrite-inputs` gets a step even when nothing is behind, and the step points the input at the new repository under its new input name; `inputs`' predicate applies to the new name.
- **A step's branch** renders `{name}`, `{step}`, `{dirs}` and `{inputs}`, and must be a valid branch name, unique among its repository's steps.
- **A `git` input** with a URL such as `ssh://git@github.com/octo/widgets` is read with a URL parser into the same `owner/name`, `ref` and `dir` a `github` input gives, `dir` `.` for the top.
- **The program reads each plan key through `plan/value`** with literal keys. A test parses the sources and fails when the defaults file lacks a key they read, through `plan/value`, `get` or `get-in`, or when they name `plan/value` other than as the head of a call; others fail when the defaults file and the schema differ, or a key in it lacks a comment.
- **`plan --plan <file> --show-config`** prints the effective plan as YAML, each value with the file it came from in a comment; `plan --show-defaults` prints the defaults file.

The target is a snapshot: every in-scope repository's tip and lock files, read once when a run starts and journaled.

### Steps

- **Nodes are flakes,** a repository and a directory; an edge runs from a flake to each in-scope repository a direct input of its lock names.
- **Behind:** an input is behind when the compare from its locked revision to its target changes a file outside `ignore-paths`.
- **A flake gets a step** when a direct input is behind, or when the flake of a direct input has a step.
- **Rounds:** a topological order, leaves first; a step is one repository's flakes in one round, and one pull request.
- **A cycle** that `ignore-paths` leaves stops `plan` with exit 1, naming its edges, until `cut` names one.
- **A step's phases:** a worktree on a new branch from the fetched default branch, `nix flake update --refresh <inputs>` in each flake directory, the check, one commit, a plain push, and the pull request through the PR body program's `sync`.

### The six commands

Each takes `--plan <file>`.

| Command                       | Does                                                                                                  |
| ----------------------------- | ----------------------------------------------------------------------------------------------------- |
| `plan`                        | prints the rounds, each step's flakes, inputs and needs, the cut edges and the unreachable nodes      |
| `run`                         | takes the snapshot when the journal has none, reads merges from the forge, and advances every step    |
| `status`                      | prints one line a step: its state, kind, pull request, worktree and log, and whether a run is alive   |
| `skip <step> --reason <text>` | leaves a step out; the steps that need it go on with its repository's tip as it is                    |
| `retry <step>`                | removes the step's worktree and branch and makes it runnable from the default branch's tip            |
| `verify`                      | reads every in-scope lock again, and exits 0 with `all green` or 1 listing each input short of target |

`run` exits 0 when every step is merged or skipped, 10 when a step is `failed`, 3 when all that remains waits on merges, and 1 on an error of its own; 10 comes before 3.

### The journal

`${XDG_STATE_HOME:-~/.local/state}/nix-flake-bump-cascade/<name>/` holds `journal.jsonl`, `run.lock`, `run.json`, `logs/<step>/<phase>.log`, `merge-list.txt` and `report.md`.

- **The journal** is one JSON object a line, each written whole under an exclusive OS lock and read under a shared one, so no reader sees a line half written.
- **A last line cut short** lacks its newline: a writer holding the exclusive lock finds it left by one that died, ends it and writes a `skipped` event naming its `line` before its own; a garbled line that ends in a newline is corruption.
- **Reading:** any command reads the journal without writing to it; the run holding the run lock reports a cut line and marks it, and stops at any other unreadable line or any event the journal can't hold, naming the line.
- **Events:** `snapshot` (the derivation it begins: each step's `id`, `repository`, `branch` and `targets`, the inputs and the revisions it brings them to), `phase` (a step's `worktree`, `rewrite`, `update`, `check`, `commit`, `push` or `pr`, `started` by a run's process id and process start time, or `done`), `opened` (with the commit), `merged` (with the merge commit), `failed`, `skipped`, `retried` and `adopted`.
- **A step's state** is a fold over its events, never stored: `pending`, `running`, `opened`, `merged`, `failed`, `blocked` or `skipped`.
  - `pending` waits to run, with the phase it runs next, and is `ready` once each step it needs is `merged` or `skipped`.
  - `running` is a phase started by the run holding the run lock; a phase any other run started and never finished runs again.
  - `opened` holds through the step's phases; a step whose `pr` phase is done and that never opened runs that phase again.
  - `blocked` is a waiting step that needs one `failed` or `blocked`.
  - `merged` holds whatever follows; `skipped` and `failed` hold until `retried`, which starts the step again, or, for `failed`, an `adopted` fix commit, which runs the rewrite and update again after an `update` failure, judging "changes nothing" against the step's base, and is checked again after any other.
- **A new `snapshot`** derives the steps again, and carries each step's history to the step of the new derivation with the same repository and branch, compared without case:
  - a merge carries only when the inputs and their targets are the same;
  - a skip and its reason always carry;
  - an open pull request always carries: with the same targets the step stays `opened`; else it runs again from its worktree on its branch, and its state names the pull request, `reuse-pr`, its amended commit goes to;
  - every other step starts afresh.
- **Failure kinds:** `update`, `check`, `push`, `pr`, `merge` and `conflict`.
- **`run.lock`** is held as an OS lock for its run's life, and the OS frees it when the run's process ends; a run is live while that lock is held, and `run.json` gives its details: the process id, that process's start time, the plan file, the command and the start of the run.
- **Check slots** are OS locks on the files in `.checks/` under the state root, at most 2 held at once by the runs under that state root, counted and taken under the folder's `guard.lock`; a slot's file names the check command its holder started, and the slot stays held while that command runs.
  The limit covers one state root, not checks run by hand.
- **`merge-list.txt`** holds one `owner/repo#N` a line, the opened pull requests whose needs are merged, for the merge command.
