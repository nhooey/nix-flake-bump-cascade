# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

The program, `nix-flake-bump-cascade`, is a compiled Rust CLI structured as a pure functional core wrapped in a thin effectful shell, packaged with `crane` and `flake-parts`.

## Layout

- `flake.nix`: `crane` package build, `checks` (`package`, `package-runs`, `crate-tests`, `crate-clippy`, `treefmt`), and the Rust dev shell.
- `Cargo.toml` / `Cargo.lock`: crate manifest with `#![forbid(unsafe_code)]`, Clippy denials (`unwrap_used`, `expect_used`, `panic`, `wildcard_enum_match_arm`), and `nhooey/cli-plugins` (`cli-plugin-config`, `cli-auth-traits`, `cli-plugin-env`, `cli-plugin-secretspec`).
- `src/`: the Rust modules, pure core and effectful shell separated:
  - `auth.rs`: authentication plugin wiring over `cli-plugin-config`, `cli-auth-traits`, `cli-plugin-env`, and `cli-plugin-secretspec`.
    Composes `cli_plugin_env::DEFAULTS_YAML` and `cli_plugin_secretspec::DEFAULTS_YAML` beneath `config/auth.default.yaml` via `LoadSpec::with_defaults_fragments`, loads pure YAML (`$XDG_CONFIG_HOME/nix-flake-bump-cascade/config.yaml`) with top-level `plugins:` and `capabilities:`, enforces the plan-file trust boundary (rejecting `capabilities.*`, `plugins.*.file`, `plugins.credentinel.*`, and `plugins.env.reject-values`), requires explicit `[none]` for anonymous runs, flushes transparency notices to stderr before invoking `secretspec`, strips `GH_TOKEN` when injecting `GITHUB_TOKEN`, rejects inherited `credentinel-placeholder`, and merges `NIX_CONFIG` `access-tokens` through `cli-auth-traits`.
  - `clojure_deps.rs`: diffs direct GitHub inputs between `flake.lock` snapshots (or collects all direct GitHub inputs when no prior lock is given), delegates comment-preserving `:git/sha` rewrites in `deps.edn` to `scripts/sync-clj-git-deps.bb`, and keeps `clj-nix` `deps-lock.json` aligned with key-order preservation and compact `[]` / `{}` formatting.
  - `consumers.rs`: pure reverse-dependent consumer selection from the plan's `flake.lock` graph, bounded `nix-fast-build` argument construction (`--dry-run --no-nom --fail-fast --eval-workers 4 --eval-max-memory-size 2048 --override-input`), and stale-`follows` stderr gating (`follows a non-existent input`).
  - `flake_ref.rs`: parses `github` and `git` `flake.lock` references with `url::Url` into normalized GitHub repository references.
  - `forge.rs`: live GitHub forge snapshot reader backed by `gh api` (repository tips, recursive `flake.lock` discovery and decoding, non-default refs, and compares) separated behind the `ForgeApi` trait.
  - `lock.rs`: reads `flake.lock` JSON through each node's `inputs`, skipping `follows` paths, validating structure, and traversing transitive nodes depth-first.
  - `template.rs`: parses and renders `{field}` plan templates with `{{` / `}}` literal braces.
  - `subject.rs`: pure commit subject (and so pull request title) rendering that keeps the full `{inputs}` list within `pull-request.subject-max-length` characters (72 by default), otherwise lists as many leading names as fit followed by `, and N more`, and otherwise falls back to `N flake inputs`.
  - `plan.rs`: pure plan schema, strict YAML parsing (`serde_yaml_ng` with hygiene checks rejecting anchors, aliases, tags, merge keys, duplicate keys, complex keys, and multi-document streams), layer merging over shipped defaults, validation, and step branch clash checks.
  - `plan_files.rs`: reads embedded `config/defaults.yaml`, optional XDG user `config.yaml` via `cli-plugin-config`, the plan file, any `repositories-from` manifest file, and `NIX_FLAKE_BUMP_CASCADE__*` env / `--set` CLI overrides.
  - `steps.rs`: pure DAG derivation of cascade steps, leaves-first topological rounds, cut edges, unreachable transitive nodes, SCC cycle diagnostics, target resolution, and human/JSON rendering.
  - `journal.rs`: append-only JSONL event validation, cut-line recovery, and OS-locked file reader/writer.
  - `step_states.rs`: pure fold from journal events across snapshot epochs to each step's derived state (`pending`, `running`, `opened`, `merged`, `failed`, `blocked`, `skipped`).
  - `state_folder.rs`: XDG state root paths, OS-locked `run.lock` / `run.json`, and `.checks/` bounded concurrency slots (at most 2 concurrent checks per state root).
  - `orchestrator.rs`: thin effectful shell for step execution (resolving partition-only input sub-flakes such as `dev/` to root worktree checks and deduplicating check directories per step), `git-marshal sync` PR creation/body syncing, `merge-list.txt` generation, and configured `merge.command` wave merging (`null` by default).
  - `cli.rs` / `main.rs`: `clap` CLI exposing `plan`, `run`, `status`, `skip`, `retry`, `verify`, `verify-consumers`, `audit`, `sync-clojure-deps`, and `config {show, check, print-default}` with global `--set <key.path=yaml_value>` and `--quiet`.
- `config/auth.default.yaml`: shipped capability defaults embedded at compile time and composed over `cli-plugins` `DEFAULTS_YAML` fragments via `cli-plugin-config`.
- `config/defaults.yaml`: the complete shipped plan defaults file embedded at compile time, every key documented with a comment and kept in sync with the composed plugin defaults.
- `tests/`: offline Rust integration tests (`auth_tests.rs`, `clojure_deps_tests.rs`, `convergence_tests.rs`, `forge_tests.rs`, `plan_tests.rs`, `steps_tests.rs`, `journal_and_states_tests.rs`, `orchestrator_integration_tests.rs`) using local bare Git repositories, fixtures under `tests/fixtures/`, and stubbed `gh` / `nix` / `secretspec` / `git-marshal` binaries.

## Build and test

- `nix develop`: enters the dev shell with `cargo`, `clippy`, `rustc`, `rustfmt`, `git`, `nixfmt`, and `treefmt`.
- `cargo test --workspace`: runs all unit and offline integration tests.
- `cargo clippy --all-targets -- -D warnings`: runs Clippy with warnings denied.
- `nix fmt`: formats Nix (`nixfmt`), Rust (`rustfmt`), and Markdown/JSON/YAML (`prettier`), leaving `tests/fixtures/**` untouched.
- `nix flake check`: builds the `crane` package and runs `package`, `package-runs`, `crate-tests`, `crate-clippy`, and `treefmt`.

## Commands

| Command                          | Does                                                                                                                                                                                                                                                                                         |
| -------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `plan`                           | derives and prints the leaves-first rounds, cut edges, and unreachable nodes (fetching a live forge snapshot via `gh api` when `--snapshot` is omitted; supports `--lane all\|first-party\|external`), or prints `--show-config` / `--show-defaults`                                         |
| `run`                            | acquires `run.lock`, journals the snapshot (live via `gh api` when `--snapshot` is omitted), advances ready steps via `git-marshal sync` (pruning only transitive dependents of failed steps so independent branches continue), and optionally runs `--merge` via configured `merge.command` |
| `status`                         | folds the journal and prints each step's state and whether a run is alive                                                                                                                                                                                                                    |
| `skip <step> --reason <text>`    | records a `skipped` event so downstream steps proceed with the repository's current tip                                                                                                                                                                                                      |
| `retry <step>`                   | records a `retried` event so the next `run` retries the step from its `worktree` phase                                                                                                                                                                                                       |
| `verify`                         | checks every in-scope lock in a snapshot (live via `gh api` when `--snapshot` is omitted) and exits 0 with `all green` or 1 listing steps still behind (with optional `--check-follows` stale-`follows` gate and `--lane`)                                                                   |
| `verify-consumers`               | smoke-evaluates direct reverse-dependent consumers from the plan manifest against a local library worktree with bounded `nix-fast-build` and a stale-`follows` stderr gate                                                                                                                   |
| `audit`                          | audits `flake.lock` files (including explicit `extra-locks`) for intra-lock duplicates (`follows` gaps) and cross-repository drift against a reference lock or `--pin` overrides, with declarative `audit.allow-inputs` / `--allow-input` exemptions                                         |
| `sync-clojure-deps`              | synchronizes Clojure `deps.edn` (`:git/sha`) and `deps-lock.json` (`git-deps[].{rev,hash}`) against direct GitHub inputs in `--flake-lock` (`--project-dir <dir>`, optional `--before-lock <path>` or `--before-lock-stdin`), printing a single-line JSON summary                            |
| `config show [--config <path>]`  | prints the effective merged YAML configuration with per-key provenance comments (over optional `--plan <file>`, `NIX_FLAKE_BUMP_CASCADE__*` env vars, and `--set` CLI overrides)                                                                                                             |
| `config check [--config <path>]` | validates the effective YAML configuration (and optional `--plan <file>`) and exits 0 on success or 2 on schema/trust-boundary error                                                                                                                                                         |
| `config print-default`           | prints the shipped `defaults.yaml` file verbatim                                                                                                                                                                                                                                             |

`run` exits 0 when every step is merged or skipped, 10 when any step is `failed`, 3 when remaining steps wait on merges, 2 on usage or plan errors, and 1 on runtime errors.
