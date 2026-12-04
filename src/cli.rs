//! Command-line interface for `nix-flake-bump-cascade`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use crate::journal;
use crate::orchestrator;
use crate::plan::{self, StepBranchInput};
use crate::plan_files;
use crate::state_folder;
use crate::step_states;
use crate::steps;

/// Output of running the CLI (used by both `main` and in-process tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Parser)]
#[command(
    name = "nix-flake-bump-cascade",
    version,
    about = "Flake-input bump cascade DAG orchestrator across Nix repositories"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Derive and print cascade rounds, or print the effective plan or defaults.
    Plan {
        /// Path to the YAML plan file.
        #[arg(long)]
        plan: Option<String>,

        /// Path to the JSON forge snapshot file.
        #[arg(long)]
        snapshot: Option<String>,

        /// Print the derived steps as JSON.
        #[arg(long)]
        json: bool,

        /// Print the effective plan with provenance comments.
        #[arg(long)]
        show_config: bool,

        /// Print the shipped defaults file.
        #[arg(long)]
        show_defaults: bool,
    },

    /// Advance ready cascade steps and optionally invoke the wave merge command.
    Run {
        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,

        /// Path to the JSON forge snapshot file.
        #[arg(long)]
        snapshot: String,

        /// Hand ready opened pull requests to the configured merge command (`git-merge-train` by default).
        #[arg(long)]
        merge: bool,

        /// Preview derived steps without touching worktrees, journal, or pull requests.
        #[arg(long)]
        dry_run: bool,
    },

    /// Show each step's state from the run journal.
    Status {
        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,

        /// Path to the JSON forge snapshot file.
        #[arg(long)]
        snapshot: String,

        /// Print step states as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Record a `skipped` event for a step so downstream steps continue.
    Skip {
        /// Step id to skip (e.g. `octo/widgets~1`).
        step: String,

        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,

        /// Reason recorded in the journal.
        #[arg(long)]
        reason: String,
    },

    /// Record a `retried` event for a step so the next run retries it.
    Retry {
        /// Step id to retry (e.g. `octo/widgets~1`).
        step: String,

        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,
    },

    /// Verify every in-scope lock in a snapshot is at target.
    Verify {
        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,

        /// Path to the JSON forge snapshot file.
        #[arg(long)]
        snapshot: String,

        /// Print verification result as JSON.
        #[arg(long)]
        json: bool,
    },
}

fn read_snapshot(cwd: &str, home: &str, path: &str) -> Result<Value, String> {
    let Some(abs) = plan::absolute_path(cwd, home, path) else {
        return Err(format!("snapshot: \"{path}\" isn't a path"));
    };
    let p = Path::new(&abs);
    if !p.is_file() {
        return Err(format!("snapshot: {abs}: no such file"));
    }
    let text = fs::read_to_string(p).map_err(|e| format!("snapshot: {abs}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("snapshot: {abs}: isn't JSON: {e}"))
}

fn check_step_branches_formatted(
    effective: &plan::EffectivePlan,
    derivation: &steps::Derivation,
) -> Vec<String> {
    let inputs: Vec<StepBranchInput> = derivation
        .steps
        .iter()
        .map(|s| StepBranchInput {
            id: s.id.clone(),
            repository: s.repository.clone(),
            number: s.number,
            dirs: s.dirs.clone(),
            inputs: s.inputs.clone(),
        })
        .collect();
    effective
        .check_step_branches(&inputs)
        .into_iter()
        .map(|err| {
            let src = plan::origin_of(&effective.origins, &err.path).unwrap_or("plan");
            format!("{src}: {} {}", plan::path_string(&err.path), err.message)
        })
        .collect()
}

/// Runs the CLI with explicit `args`, `cwd`, `home`, and `env` for testability.
pub fn run_with_context(
    args: &[String],
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
) -> CliOutput {
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(err) => {
            let code = if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                0
            } else {
                2
            };
            return CliOutput {
                exit_code: code,
                stdout: if code == 0 {
                    err.to_string()
                } else {
                    String::new()
                },
                stderr: if code != 0 {
                    err.to_string()
                } else {
                    String::new()
                },
            };
        }
    };

    let state_root = state_folder::state_root(env);
    let marshal_bin = env
        .get("GIT_MARSHAL_BIN")
        .map(String::as_str)
        .unwrap_or("git-marshal");

    match cli.command {
        Command::Plan {
            plan: plan_file,
            snapshot,
            json: as_json,
            show_config,
            show_defaults,
        } => {
            if show_defaults {
                return CliOutput {
                    exit_code: 0,
                    stdout: plan_files::DEFAULTS_TEXT.to_owned(),
                    stderr: String::new(),
                };
            }
            let Some(plan_path) = plan_file else {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: "nix-flake-bump-cascade: plan needs --plan <file>\n".to_owned(),
                };
            };
            if show_config && (snapshot.is_some() || as_json) {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr:
                        "nix-flake-bump-cascade: plan --show-config takes no --snapshot or --json\n"
                            .to_owned(),
                };
            }
            if !show_config && snapshot.is_none() {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr:
                        "nix-flake-bump-cascade: plan needs --snapshot <file>, or --show-config\n"
                            .to_owned(),
                };
            }
            let effective = match plan_files::load_plan(cwd, home, &plan_path) {
                Ok(p) => p,
                Err(errs) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    };
                }
            };
            if show_config {
                return CliOutput {
                    exit_code: 0,
                    stdout: effective.show_config(),
                    stderr: String::new(),
                };
            }
            let snap_path = snapshot.as_deref().unwrap_or("");
            let snap = match read_snapshot(cwd, home, snap_path) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let probs = steps::snapshot_problems(&snap);
            if !probs.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", probs.join("\n")),
                };
            }
            let derivation = steps::derive_steps(&effective, &snap);
            if !derivation.errors.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", derivation.errors.join("\n")),
                };
            }
            if !derivation.cycles.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: steps::show_cycles(&derivation.cycles),
                };
            }
            let branch_errs = check_step_branches_formatted(&effective, &derivation);
            if !branch_errs.is_empty() {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: format!("{}\n", branch_errs.join("\n")),
                };
            }
            let out = if as_json {
                format!(
                    "{}\n",
                    serde_json::to_string_pretty(&steps::as_data(&derivation))
                        .unwrap_or_else(|_| "{}".to_owned())
                )
            } else {
                steps::show(&derivation)
            };
            CliOutput {
                exit_code: 0,
                stdout: out,
                stderr: String::new(),
            }
        }
        Command::Run {
            plan: plan_file,
            snapshot,
            merge,
            dry_run,
        } => {
            let effective = match plan_files::load_plan(cwd, home, &plan_file) {
                Ok(p) => p,
                Err(errs) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    };
                }
            };
            let snap = match read_snapshot(cwd, home, &snapshot) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let outcome = orchestrator::run_cascade(
                &effective,
                &plan_file,
                &snap,
                &state_root,
                merge,
                dry_run,
                marshal_bin,
            );
            CliOutput {
                exit_code: outcome.exit_code,
                stdout: outcome.stdout,
                stderr: outcome.stderr,
            }
        }
        Command::Status {
            plan: plan_file,
            snapshot,
            json: as_json,
        } => {
            let effective = match plan_files::load_plan(cwd, home, &plan_file) {
                Ok(p) => p,
                Err(errs) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    };
                }
            };
            let snap = match read_snapshot(cwd, home, &snapshot) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let derivation = steps::derive_steps(&effective, &snap);
            if !derivation.errors.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", derivation.errors.join("\n")),
                };
            }
            let files = state_folder::run_files(&state_root, effective.name());
            let read = match journal::read_events(&files.journal) {
                Ok(r) => r,
                Err(err) => {
                    return CliOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let live = state_folder::live_run(&files);
            let live_id = live.as_ref().and_then(|d| {
                (d.pid > 0 && !d.process_start.is_empty()).then(|| step_states::RunIdentity {
                    pid: d.pid,
                    process_start: d.process_start.clone(),
                })
            });
            let fsteps = orchestrator::fold_steps(&derivation);
            let states = match step_states::step_states(&fsteps, &read.events, live_id.as_ref()) {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let out = if as_json {
                format!(
                    "{}\n",
                    serde_json::to_string_pretty(&json!({
                        "live": live,
                        "steps": states,
                    }))
                    .unwrap_or_else(|_| "{}".to_owned())
                )
            } else {
                orchestrator::format_status(&derivation, &states, live.as_ref())
            };
            CliOutput {
                exit_code: 0,
                stdout: out,
                stderr: String::new(),
            }
        }
        Command::Skip {
            step,
            plan: plan_file,
            reason,
        } => {
            let effective = match plan_files::load_plan(cwd, home, &plan_file) {
                Ok(p) => p,
                Err(errs) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    };
                }
            };
            let files = state_folder::run_files(&state_root, effective.name());
            match journal::append(
                &files.journal,
                &json!({
                    "event": "skipped",
                    "step": step,
                    "reason": reason,
                }),
            ) {
                Ok(_) => CliOutput {
                    exit_code: 0,
                    stdout: format!("skipped {step}\n"),
                    stderr: String::new(),
                },
                Err(err) => CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err}\n"),
                },
            }
        }
        Command::Retry {
            step,
            plan: plan_file,
        } => {
            let effective = match plan_files::load_plan(cwd, home, &plan_file) {
                Ok(p) => p,
                Err(errs) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    };
                }
            };
            let files = state_folder::run_files(&state_root, effective.name());
            match journal::append(
                &files.journal,
                &json!({
                    "event": "retried",
                    "step": step,
                }),
            ) {
                Ok(_) => CliOutput {
                    exit_code: 0,
                    stdout: format!("retried {step}\n"),
                    stderr: String::new(),
                },
                Err(err) => CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err}\n"),
                },
            }
        }
        Command::Verify {
            plan: plan_file,
            snapshot,
            json: as_json,
        } => {
            let effective = match plan_files::load_plan(cwd, home, &plan_file) {
                Ok(p) => p,
                Err(errs) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    };
                }
            };
            let snap = match read_snapshot(cwd, home, &snapshot) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let probs = steps::snapshot_problems(&snap);
            if !probs.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", probs.join("\n")),
                };
            }
            let derivation = steps::derive_steps(&effective, &snap);
            if !derivation.errors.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", derivation.errors.join("\n")),
                };
            }
            if !derivation.cycles.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: steps::show_cycles(&derivation.cycles),
                };
            }
            if derivation.steps.is_empty() {
                let out = if as_json {
                    "{\"green\":true,\"steps\":[]}\n".to_owned()
                } else {
                    "all green\n".to_owned()
                };
                CliOutput {
                    exit_code: 0,
                    stdout: out,
                    stderr: String::new(),
                }
            } else {
                let out = if as_json {
                    format!(
                        "{}\n",
                        serde_json::to_string_pretty(&json!({
                            "green": false,
                            "steps": derivation.steps,
                        }))
                        .unwrap_or_else(|_| "{}".to_owned())
                    )
                } else {
                    steps::show(&derivation)
                };
                CliOutput {
                    exit_code: 1,
                    stdout: out,
                    stderr: String::new(),
                }
            }
        }
    }
}

/// Entry point invoked from `main.rs`.
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
    let env: BTreeMap<String, String> = std::env::vars().collect();

    let output = run_with_context(&args, &cwd, &home, &env);
    if !output.stdout.is_empty() {
        print!("{}", output.stdout);
    }
    if !output.stderr.is_empty() {
        eprint!("{}", output.stderr);
    }
    output.exit_code
}
