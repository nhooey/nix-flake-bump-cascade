//! Command-line interface for `nix-flake-bump-cascade`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::auth::{self, AuthError, AuthFlags};
use crate::convergence::{self, AuditReport, PinMap};
use crate::forge;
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

#[derive(Debug, Clone, Default, Args)]
struct SecretSpecArgs {
    /// Path to a SecretSpec TOML file used when GH_TOKEN/GITHUB_TOKEN is unset
    /// (pass `""` to unset).
    #[arg(long, global = true)]
    secretspec_file: Option<String>,

    /// SecretSpec profile to read when falling back to SecretSpec.
    #[arg(long, global = true)]
    secretspec_profile: Option<String>,

    /// SecretSpec secret key name to read (defaults to GITHUB_TOKEN).
    #[arg(long, global = true)]
    secretspec_secret: Option<String>,

    /// Suppress the SecretSpec transparency notice on stderr.
    #[arg(long, global = true)]
    quiet: bool,
}

impl SecretSpecArgs {
    fn to_auth_flags(&self) -> AuthFlags {
        AuthFlags {
            secretspec_file: self.secretspec_file.as_deref().map(PathBuf::from),
            secretspec_profile: self.secretspec_profile.clone(),
            secretspec_secret: self.secretspec_secret.clone(),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "nix-flake-bump-cascade",
    version,
    about = "Flake-input bump cascade DAG orchestrator across Nix repositories"
)]
struct Cli {
    #[command(flatten)]
    auth: SecretSpecArgs,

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

        /// Path to a JSON forge snapshot file (fetches live from GitHub via `gh api` when omitted).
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

        /// Path to a reference `flake.lock` whose revisions pin shared external inputs.
        #[arg(long)]
        pin_from: Option<String>,

        /// Explicit external-input pin (`owner/repo[#ref]=rev`), repeatable.
        #[arg(long = "pin")]
        pins: Vec<String>,
    },

    /// Advance ready cascade steps and optionally invoke the wave merge command.
    Run {
        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,

        /// Path to a JSON forge snapshot file (fetches live from GitHub via `gh api` when omitted).
        #[arg(long)]
        snapshot: Option<String>,

        /// Hand ready opened pull requests to the configured merge command (`git-merge-train` by default).
        #[arg(long)]
        merge: bool,

        /// Preview derived steps without touching worktrees, journal, or pull requests.
        #[arg(long)]
        dry_run: bool,

        /// Path to a reference `flake.lock` whose revisions pin shared external inputs.
        #[arg(long)]
        pin_from: Option<String>,

        /// Explicit external-input pin (`owner/repo[#ref]=rev`), repeatable.
        #[arg(long = "pin")]
        pins: Vec<String>,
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

        /// Path to a JSON forge snapshot file (fetches live from GitHub via `gh api` when omitted).
        #[arg(long)]
        snapshot: Option<String>,

        /// Print verification result as JSON.
        #[arg(long)]
        json: bool,

        /// Path to a reference `flake.lock` whose revisions pin shared external inputs.
        #[arg(long)]
        pin_from: Option<String>,

        /// Explicit external-input pin (`owner/repo[#ref]=rev`), repeatable.
        #[arg(long = "pin")]
        pins: Vec<String>,
    },

    /// Audit `flake.lock` files for intra-lock duplicates (`follows` gaps) and
    /// cross-repository drift against a reference `flake.lock` or `--pin` flags.
    Audit {
        /// Path to the YAML plan file whose manifest checkouts will be scanned.
        #[arg(long)]
        plan: Option<String>,

        /// Explicit `flake.lock` file path(s) to audit (repeatable).
        #[arg(long = "lock")]
        locks: Vec<String>,

        /// Path to a reference `flake.lock` whose revisions define the convergence baseline.
        #[arg(long)]
        pin_from: Option<String>,

        /// Explicit external-input pin (`owner/repo[#ref]=rev`), repeatable.
        #[arg(long = "pin")]
        pins: Vec<String>,

        /// Print the audit report as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Inspect effective layered configuration and shipped defaults.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Print the effective merged configuration with per-key provenance
    /// comments, or the shipped defaults file when `--defaults` is given.
    Show {
        /// Print the shipped defaults file verbatim.
        #[arg(long)]
        defaults: bool,

        /// Optional path to a YAML plan file to merge over user config.
        #[arg(long)]
        plan: Option<String>,
    },
}

fn load_pin_map(
    cwd: &str,
    home: &str,
    pin_from: Option<&str>,
    overrides: &[String],
) -> Result<PinMap, String> {
    let mut map = PinMap::default();
    if let Some(ref_path) = pin_from {
        let Some(abs) = plan::absolute_path(cwd, home, ref_path) else {
            return Err(format!("pin-from: \"{ref_path}\" isn't a path"));
        };
        let p = Path::new(&abs);
        if !p.is_file() {
            return Err(format!("pin-from: {abs}: no such file"));
        }
        let lock_val = convergence::read_lock_file(p)?;
        let from_lock = PinMap::from_lock(&lock_val)?;
        map.extend_from(from_lock);
    }
    for spec in overrides {
        let pin = PinMap::parse_override(spec)?;
        map.insert(pin);
    }
    Ok(map)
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

enum SnapshotError {
    Usage(String),
    Runtime(String),
}

impl SnapshotError {
    fn into_output(self) -> CliOutput {
        match self {
            Self::Usage(err) => CliOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: format!("{err}\n"),
            },
            Self::Runtime(err) => CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{err}\n"),
            },
        }
    }
}

fn resolve_online_env(
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    effective: &plan::EffectivePlan,
    quiet: bool,
    reason: &str,
) -> Result<(BTreeMap<String, String>, String), CliOutput> {
    match auth::resolve_optional_github_token_with_plan(
        Path::new(cwd),
        home,
        env,
        effective,
        reason,
        quiet,
    ) {
        Ok((Some(token), notice)) => Ok((auth::child_env_with_token(env, &token), notice)),
        Ok((None, notice)) => Ok((env.clone(), notice)),
        Err(err @ AuthError::InvalidConfig { .. }) => Err(CliOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: format!("{err}\n"),
        }),
        Err(err) => Err(CliOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{err}\n"),
        }),
    }
}

fn prepend_notice(notice: &str, stderr: String) -> String {
    if notice.is_empty() {
        stderr
    } else {
        format!("{notice}{stderr}")
    }
}

fn load_or_fetch_snapshot(
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    effective: &plan::EffectivePlan,
    snapshot: Option<&str>,
) -> Result<Value, SnapshotError> {
    match snapshot {
        Some(path) => read_snapshot(cwd, home, path).map_err(SnapshotError::Usage),
        None => forge::take_snapshot(effective, cwd, env).map_err(SnapshotError::Runtime),
    }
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

    let auth_args = cli.auth;
    let auth_flags = auth_args.to_auth_flags();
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
            pin_from,
            pins: pin_specs,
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
            let effective =
                match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, &plan_path) {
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
            let (online_env, auth_notice) = if snapshot.is_none() {
                let reason = format!("nix-flake-bump-cascade plan {}", effective.name());
                match resolve_online_env(cwd, home, env, &effective, auth_args.quiet, &reason) {
                    Ok(pair) => pair,
                    Err(out) => return out,
                }
            } else {
                (env.clone(), String::new())
            };
            let snap = match load_or_fetch_snapshot(
                cwd,
                home,
                &online_env,
                &effective,
                snapshot.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => {
                    let mut out = err.into_output();
                    out.stderr = prepend_notice(&auth_notice, out.stderr);
                    return out;
                }
            };
            let probs = steps::snapshot_problems(&snap);
            if !probs.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: prepend_notice(&auth_notice, format!("{}\n", probs.join("\n"))),
                };
            }
            let pin_map = match load_pin_map(cwd, home, pin_from.as_deref(), &pin_specs) {
                Ok(m) => m,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: prepend_notice(&auth_notice, format!("{err}\n")),
                    };
                }
            };
            let derivation = steps::derive_steps_with_pins(&effective, &snap, &pin_map);
            if !derivation.errors.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: prepend_notice(
                        &auth_notice,
                        format!("{}\n", derivation.errors.join("\n")),
                    ),
                };
            }
            if !derivation.cycles.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: prepend_notice(&auth_notice, steps::show_cycles(&derivation.cycles)),
                };
            }
            let branch_errs = check_step_branches_formatted(&effective, &derivation);
            if !branch_errs.is_empty() {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: prepend_notice(&auth_notice, format!("{}\n", branch_errs.join("\n"))),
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
                stderr: auth_notice,
            }
        }
        Command::Run {
            plan: plan_file,
            snapshot,
            merge,
            dry_run,
            pin_from,
            pins: pin_specs,
        } => {
            let effective =
                match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, &plan_file) {
                    Ok(p) => p,
                    Err(errs) => {
                        return CliOutput {
                            exit_code: 2,
                            stdout: String::new(),
                            stderr: format!("{}\n", errs.join("\n")),
                        };
                    }
                };
            let (online_env, auth_notice) = if snapshot.is_none() || !dry_run {
                let reason = format!("nix-flake-bump-cascade run {}", effective.name());
                match resolve_online_env(cwd, home, env, &effective, auth_args.quiet, &reason) {
                    Ok(pair) => pair,
                    Err(out) => return out,
                }
            } else {
                (env.clone(), String::new())
            };
            let snap = match load_or_fetch_snapshot(
                cwd,
                home,
                &online_env,
                &effective,
                snapshot.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => {
                    let mut out = err.into_output();
                    out.stderr = prepend_notice(&auth_notice, out.stderr);
                    return out;
                }
            };
            let pin_map = match load_pin_map(cwd, home, pin_from.as_deref(), &pin_specs) {
                Ok(m) => m,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: prepend_notice(&auth_notice, format!("{err}\n")),
                    };
                }
            };
            let outcome = orchestrator::run_cascade_with_env(
                &effective,
                &plan_file,
                &snap,
                &pin_map,
                &state_root,
                merge,
                dry_run,
                marshal_bin,
                &online_env,
            );
            CliOutput {
                exit_code: outcome.exit_code,
                stdout: outcome.stdout,
                stderr: prepend_notice(&auth_notice, outcome.stderr),
            }
        }
        Command::Status {
            plan: plan_file,
            snapshot,
            json: as_json,
        } => {
            let effective =
                match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, &plan_file) {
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
            let effective =
                match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, &plan_file) {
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
            mutate_step_journal(
                &files,
                &plan_file,
                effective.name(),
                "skip",
                &step,
                &json!({
                    "event": "skipped",
                    "step": step,
                    "reason": reason,
                }),
                format!("skipped {step}\n"),
            )
        }
        Command::Retry {
            step,
            plan: plan_file,
        } => {
            let effective =
                match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, &plan_file) {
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
            mutate_step_journal(
                &files,
                &plan_file,
                effective.name(),
                "retry",
                &step,
                &json!({
                    "event": "retried",
                    "step": step,
                }),
                format!("retried {step}\n"),
            )
        }
        Command::Verify {
            plan: plan_file,
            snapshot,
            json: as_json,
            pin_from,
            pins: pin_specs,
        } => {
            let effective =
                match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, &plan_file) {
                    Ok(p) => p,
                    Err(errs) => {
                        return CliOutput {
                            exit_code: 2,
                            stdout: String::new(),
                            stderr: format!("{}\n", errs.join("\n")),
                        };
                    }
                };
            let (online_env, auth_notice) = if snapshot.is_none() {
                let reason = format!("nix-flake-bump-cascade verify {}", effective.name());
                match resolve_online_env(cwd, home, env, &effective, auth_args.quiet, &reason) {
                    Ok(pair) => pair,
                    Err(out) => return out,
                }
            } else {
                (env.clone(), String::new())
            };
            let snap = match load_or_fetch_snapshot(
                cwd,
                home,
                &online_env,
                &effective,
                snapshot.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => {
                    let mut out = err.into_output();
                    out.stderr = prepend_notice(&auth_notice, out.stderr);
                    return out;
                }
            };
            let pin_map = match load_pin_map(cwd, home, pin_from.as_deref(), &pin_specs) {
                Ok(m) => m,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: prepend_notice(&auth_notice, format!("{err}\n")),
                    };
                }
            };
            let probs = steps::snapshot_problems(&snap);
            if !probs.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: prepend_notice(&auth_notice, format!("{}\n", probs.join("\n"))),
                };
            }
            let derivation = steps::derive_steps_with_pins(&effective, &snap, &pin_map);
            if !derivation.errors.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: prepend_notice(
                        &auth_notice,
                        format!("{}\n", derivation.errors.join("\n")),
                    ),
                };
            }
            if !derivation.cycles.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: prepend_notice(&auth_notice, steps::show_cycles(&derivation.cycles)),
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
                    stderr: auth_notice,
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
                    stderr: auth_notice,
                }
            }
        }
        Command::Audit {
            plan: plan_file,
            locks,
            pin_from,
            pins: pin_specs,
            json: as_json,
        } => {
            if plan_file.is_none() && locks.is_empty() {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr:
                        "nix-flake-bump-cascade: audit needs --plan <file> and/or --lock <file>\n"
                            .to_owned(),
                };
            }
            let pin_map = match load_pin_map(cwd, home, pin_from.as_deref(), &pin_specs) {
                Ok(m) => m,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            };
            let mut report = AuditReport::default();
            if let Some(ref pf) = plan_file {
                let effective =
                    match plan_files::load_plan_with_context(cwd, home, env, &auth_flags, pf) {
                        Ok(p) => p,
                        Err(errs) => {
                            return CliOutput {
                                exit_code: 2,
                                stdout: String::new(),
                                stderr: format!("{}\n", errs.join("\n")),
                            };
                        }
                    };
                let manifest = effective.manifest();
                let mut repos: Vec<(&String, &plan::RepoEntry)> = manifest.iter().collect();
                repos.sort_by_key(|a| a.0.to_ascii_lowercase());
                for (repo_name, entry) in repos {
                    let checkout = Path::new(&entry.checkout);
                    if !checkout.is_dir() {
                        return CliOutput {
                            exit_code: 1,
                            stdout: String::new(),
                            stderr: format!(
                                "audit: checkout for {repo_name} does not exist: {}\n",
                                entry.checkout
                            ),
                        };
                    }
                    let skipped: std::collections::BTreeSet<String> =
                        effective.skipped_flakes(repo_name).into_iter().collect();
                    let dirs = match effective.flake_directories(repo_name) {
                        plan::FlakeDirsConfig::Discover => {
                            match convergence::discover_lock_dirs(checkout) {
                                Ok(found) => {
                                    found.into_iter().filter(|d| !skipped.contains(d)).collect()
                                }
                                Err(err) => {
                                    return CliOutput {
                                        exit_code: 1,
                                        stdout: String::new(),
                                        stderr: format!("audit: {repo_name}: {err}\n"),
                                    };
                                }
                            }
                        }
                        plan::FlakeDirsConfig::Explicit(listed) => listed,
                    };
                    for dir in dirs {
                        let lock_path = if dir == "." {
                            checkout.join("flake.lock")
                        } else {
                            checkout.join(&dir).join("flake.lock")
                        };
                        let lock_val = match convergence::read_lock_file(&lock_path) {
                            Ok(v) => v,
                            Err(err) => {
                                return CliOutput {
                                    exit_code: 1,
                                    stdout: String::new(),
                                    stderr: format!("audit: {err}\n"),
                                };
                            }
                        };
                        if let Err(err) = convergence::audit_lock(
                            repo_name,
                            &dir,
                            &lock_val,
                            &pin_map,
                            &mut report,
                        ) {
                            return CliOutput {
                                exit_code: 1,
                                stdout: String::new(),
                                stderr: format!("audit: {err}\n"),
                            };
                        }
                    }
                }
            }
            for lock_arg in &locks {
                let Some(abs) = plan::absolute_path(cwd, home, lock_arg) else {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("audit: \"{lock_arg}\" isn't a path\n"),
                    };
                };
                let p = Path::new(&abs);
                let lock_val = match convergence::read_lock_file(p) {
                    Ok(v) => v,
                    Err(err) => {
                        return CliOutput {
                            exit_code: 1,
                            stdout: String::new(),
                            stderr: format!("audit: {err}\n"),
                        };
                    }
                };
                if let Err(err) =
                    convergence::audit_lock(lock_arg, ".", &lock_val, &pin_map, &mut report)
                {
                    return CliOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("audit: {err}\n"),
                    };
                }
            }
            let out = if as_json {
                format!(
                    "{}\n",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
                )
            } else {
                report.format_human()
            };
            CliOutput {
                exit_code: if report.is_clean() { 0 } else { 1 },
                stdout: out,
                stderr: String::new(),
            }
        }
        Command::Config { action } => match action {
            ConfigAction::Show {
                defaults,
                plan: plan_file,
            } => {
                if defaults {
                    if plan_file.is_some() {
                        return CliOutput {
                            exit_code: 2,
                            stdout: String::new(),
                            stderr:
                                "nix-flake-bump-cascade: config show --defaults takes no --plan\n"
                                    .to_owned(),
                        };
                    }
                    return CliOutput {
                        exit_code: 0,
                        stdout: plan_files::DEFAULTS_TEXT.to_owned(),
                        stderr: String::new(),
                    };
                }
                let effective = match plan_file {
                    Some(ref pf) => {
                        plan_files::load_plan_with_context(cwd, home, env, &auth_flags, pf)
                    }
                    None => plan_files::load_config(home, env, &auth_flags),
                };
                match effective {
                    Ok(eff) => CliOutput {
                        exit_code: 0,
                        stdout: eff.show_config(),
                        stderr: String::new(),
                    },
                    Err(errs) => CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("{}\n", errs.join("\n")),
                    },
                }
            }
        },
    }
}

fn mutate_step_journal(
    files: &state_folder::RunFiles,
    plan_file: &str,
    plan_name: &str,
    command: &str,
    step: &str,
    event: &Value,
    success_stdout: String,
) -> CliOutput {
    let locked = state_folder::with_run_lock(files, plan_file, command, || {
        let mut warnings = Vec::new();
        let events = match journal::load(&files.journal, |w| warnings.push(w.to_owned())) {
            Ok(evs) => evs,
            Err(err) => {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err}\n"),
                };
            }
        };
        let Some(snapshot_steps) = step_states::latest_snapshot_steps(&events) else {
            return CliOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: format!(
                    "no snapshot recorded in journal for plan \"{plan_name}\"; cannot {command} unknown step \"{step}\"\n"
                ),
            };
        };
        let states = match step_states::step_states(&snapshot_steps, &events, None) {
            Ok(s) => s,
            Err(err) => {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err}\n"),
                };
            }
        };
        let Some(current) = states.get(step) else {
            return CliOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: format!("unknown step \"{step}\" in plan \"{plan_name}\"\n"),
            };
        };
        if current.state == "merged" {
            return CliOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: format!(
                    "step \"{step}\" is already merged; cannot {command} a merged step\n"
                ),
            };
        }
        match journal::append(&files.journal, event) {
            Ok(_) => CliOutput {
                exit_code: 0,
                stdout: success_stdout,
                stderr: if warnings.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", warnings.join("\n"))
                },
            },
            Err(err) => CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{err}\n"),
            },
        }
    });

    match locked {
        Ok(out) => out,
        Err(err) => CliOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{err}\n"),
        },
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
