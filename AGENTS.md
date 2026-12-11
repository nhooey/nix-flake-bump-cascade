# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

The program, `nix-flake-bump-cascade`, is a compiled Rust CLI structured as a pure functional core wrapped in a thin effectful shell, packaged with `crane` and `flake-parts`.

## Layout

- `flake.nix`: `crane` package build, `checks` (`package`, `package-runs`, `crate-tests`, `crate-clippy`, `treefmt`), and the Rust dev shell.
- `Cargo.toml` / `Cargo.lock`: crate manifest with `#![forbid(unsafe_code)]` and Clippy denials (`unwrap_used`, `expect_used`, `panic`, `wildcard_enum_match_arm`).
- `src/`: the Rust modules, pure core and effectful shell separated:
  - `auth.rs`: pure 4-layer SecretSpec GitHub token resolution planner (`GH_TOKEN`/`GITHUB_TOKEN` -> CLI flags -> layered YAML/env config from `defaults.yaml`, `${XDG_CONFIG_HOME:-~/.config}/nix-flake-bump-cascade/config.yaml`, plan YAML, and `NIX_FLAKE_BUMP_CASCADE_AUTH_SECRETSPEC_*` -> `secretspec.toml` / `~/.config/secretspec/github.toml` auto-discovery), `NIX_CONFIG` `access-tokens` merging, and thin `PATH`-based `secretspec` subprocess edge.
  - `flake_ref.rs`: parses `github` and `git` `flake.lock` references with `url::Url` into normalized GitHub repository references.
  - `forge.rs`: live GitHub forge snapshot reader backed by `gh api` (repository tips, recursive `flake.lock` discovery and decoding, non-default refs, and compares) separated behind the `ForgeApi` trait.
  - `lock.rs`: reads `flake.lock` JSON through each node's `inputs`, skipping `follows` paths, validating structure, and traversing transitive nodes depth-first.
  - `template.rs`: parses and renders `{field}` plan templates with `{{` / `}}` literal braces.
  - `plan.rs`: pure plan schema, strict YAML 1.2 parsing (`yaml-rust2`, rejecting anchors, aliases, tags, merge keys, duplicate keys, complex keys, and multi-document streams), layer merging over shipped defaults with leaf provenance, validation, and step branch clash checks.
  - `plan_files.rs`: reads embedded `resources/nix-flake-bump-cascade/defaults.yaml`, optional XDG user `config.yaml`, the plan file, any `repositories-from` manifest file, and environment/CLI auth overrides.
  - `steps.rs`: pure DAG derivation of cascade steps, leaves-first topological rounds, cut edges, unreachable transitive nodes, SCC cycle diagnostics, target resolution, and human/JSON rendering.
  - `journal.rs`: append-only JSONL event validation, cut-line recovery, and OS-locked file reader/writer.
  - `step_states.rs`: pure fold from journal events across snapshot epochs to each step's derived state (`pending`, `running`, `opened`, `merged`, `failed`, `blocked`, `skipped`).
  - `state_folder.rs`: XDG state root paths, OS-locked `run.lock` / `run.json`, and `.checks/` bounded concurrency slots (at most 2 concurrent checks per state root).
  - `orchestrator.rs`: thin effectful shell for step execution, `git-marshal sync` PR creation/body syncing, `merge-list.txt` generation, and `git-merge-train` (or configured `merge.command`) wave merging.
  - `cli.rs` / `main.rs`: `clap` CLI exposing `plan`, `run`, `status`, `skip`, `retry`, `verify`, `audit`, and `config show`.
- `resources/nix-flake-bump-cascade/defaults.yaml`: the shipped defaults file embedded at compile time, every key documented with a comment.
- `tests/`: offline Rust integration tests (`plan_tests.rs`, `steps_tests.rs`, `journal_and_states_tests.rs`, `orchestrator_integration_tests.rs`) using local bare Git repositories, fixtures under `test/resources/`, and stubbed `git-marshal` / `git-merge-train` binaries.

## Build and test

- `nix develop`: enters the dev shell with `cargo`, `clippy`, `rustc`, `rustfmt`, `git`, `nixfmt`, and `treefmt`.
- `cargo test`: runs all unit and offline integration tests.
- `cargo clippy --all-targets -- --deny warnings`: runs Clippy with warnings denied.
- `nix fmt`: formats Nix (`nixfmt`), Rust (`rustfmt`), and Markdown/JSON/YAML (`prettier`), leaving `test/resources/**` untouched.
- `nix flake check`: builds the `crane` package and runs `package`, `package-runs`, `crate-tests`, `crate-clippy`, and `treefmt`.

## Commands

| Command                       | Does                                                                                                                                                                                                   |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `plan`                        | derives and prints the leaves-first rounds, cut edges, and unreachable nodes (fetching a live forge snapshot via `gh api` when `--snapshot` is omitted), or prints `--show-config` / `--show-defaults` |
| `run`                         | acquires `run.lock`, journals the snapshot (live via `gh api` when `--snapshot` is omitted), advances ready steps via `git-marshal sync`, and optionally runs `--merge` via `git-merge-train`          |
| `status`                      | folds the journal and prints each step's state and whether a run is alive                                                                                                                              |
| `skip <step> --reason <text>` | records a `skipped` event so downstream steps proceed with the repository's current tip                                                                                                                |
| `retry <step>`                | records a `retried` event so the next `run` retries the step from its `worktree` phase                                                                                                                 |
| `verify`                      | checks every in-scope lock in a snapshot (live via `gh api` when `--snapshot` is omitted) and exits 0 with `all green` or 1 listing steps still behind                                                 |
| `config show`                 | prints the effective merged configuration with per-key layer provenance comments (`Defaults -> User -> Plan -> Env -> CLI`), or the shipped defaults file with `--defaults`                            |

`run` exits 0 when every step is merged or skipped, 10 when any step is `failed`, 3 when remaining steps wait on merges, 2 on usage or plan errors, and 1 on runtime errors.
