# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

The program, `nix-flake-bump-cascade`, written in babashka, comes in this repository's next commits; this file states its design, and its layout so far.

## Layout

- `flake.nix`: the dev shell, the formatter and the checks.
- `LICENSE`: the MIT License.
- `bb.edn`: the source path and the `test` task.
- `src/nix_flake_bump_cascade/journal.clj`: the journal's events, its reader and its writer.
- `src/nix_flake_bump_cascade/step_states.clj`: the fold from the journal's events to each step's state.
- `src/nix_flake_bump_cascade/state_folder.clj`: the state folder's files, the run lock and the check slots.
- `test/`: the tests, one namespace a source namespace, ending `-test`.

## Build and test

- `nix develop`: the dev shell `nix-flake-bump-cascade-devshell`, with babashka, git, gh, jq, nixfmt and the treefmt wrapper.
- `nix fmt`: formats the tree with treefmt, nixfmt for Nix and prettier for Markdown and JSON.
- `bb test`: runs every test namespace under `test/`.
- `nix flake check`: runs `bb test` in the sandbox, with no network, and fails on any file `nix fmt` would change.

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

One JSON file, merged over a defaults file that ships with the program and lists every key; an unknown key is a usage error.

| Key            | Holds                                                                                                               |
| -------------- | ------------------------------------------------------------------------------------------------------------------- |
| `name`         | the run's name, which names its state folder                                                                        |
| `repositories` | the manifest, inline or as `repositories-from: <file>`: each `owner/name`, its checkout path and its default branch |
| `flakes`       | per repository, the flake directories, or `discover`: every `flake.lock` in the tip's tree, less `skip-flakes`      |
| `inputs`       | the predicate as data: `owners`, `types` (`github`, `git`), `include` and `exclude`                                 |
| `ignore-paths` | paths a commit may touch without moving a target, such as a dev shell's sub-flake                                   |
| `self-inputs`  | `ignore`: an input naming its own flake makes no step and counts as current                                         |
| `cut`          | the edges to cut in a cycle the ignored paths leave, each `consumer flake -> input`                                 |
| `check`        | the command run in each flake directory of a step, with a per-repository override                                   |
| `pull-request` | templates for the branch, the subject and the body, over `{inputs}`, `{old}`, `{new}` and `{compare}`               |
| `limits`       | `checks: 2`, machine-wide, and `updates`, for each run                                                              |
| `merge`        | the command template and its working directory                                                                      |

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

- **The journal** is one JSON object a line, each written whole; a last line cut short is skipped and reported, and a `skipped` event naming its `line` keeps it skipped, and any other unreadable line stops the run.
- **Events:** `snapshot`, `phase` (a step's `worktree`, `rewrite`, `update`, `check`, `commit`, `push` or `pr`, `started` by a process id, or `done`), `opened`, `merged`, `failed`, `skipped`, `retried` and `adopted`.
- **A step's state** is a fold over its events since the last `snapshot`, never stored: `pending`, `running`, `opened`, `merged`, `failed`, `blocked` or `skipped`.
  - `pending` waits to run, and is `ready` once each step it needs is `merged` or `skipped`.
  - `running` is a phase started by the process holding the run lock; a phase another process started and never finished runs again.
  - `blocked` is a waiting step that needs one `failed` or `blocked`.
  - `merged` holds whatever follows; `skipped` and `failed` hold until `retried`, which starts the step again, or, for `failed`, an `adopted` fix commit, which is checked again.
- **Failure kinds:** `update`, `check`, `push`, `pr`, `merge` and `conflict`.
- **`run.lock`** and each check slot in `checks/` under the state root hold their holder's process id alone, and are taken over once that process is gone; `run.json` holds the process id, the plan file, the command and the start time.
- **`merge-list.txt`** holds one `owner/repo#N` a line, the opened pull requests whose needs are merged, for the merge command.
