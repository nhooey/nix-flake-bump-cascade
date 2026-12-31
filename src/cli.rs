//! Command-line interface for `nix-flake-bump-cascade`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use cli_auth_traits::AuthError;
use serde_json::{Value, json};

use crate::auth::{self, AuthConfig, ProcessEffects};
use crate::clojure_deps;
use crate::consumers::{self, ConsumerEvalConfig};
use crate::convergence::{self, AuditAllowlist, AuditReport, PinMap};
use crate::forge;
use crate::journal;
use crate::orchestrator;
use crate::plan::{self, StepBranchInput};
use crate::plan_files;
use crate::progress_sidecar;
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
struct GlobalArgs {
    /// Override a configuration key (`key.path=yaml_value`), repeatable.
    #[arg(long = "set", global = true)]
    set: Vec<String>,

    /// Suppress auth transparency notices on stderr.
    #[arg(long, global = true)]
    quiet: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "nix-flake-bump-cascade",
    version,
    about = "Flake-input bump cascade DAG orchestrator across Nix repositories"
)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,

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

        /// Cascade lane (`all`, `first-party`, or `external`).
        #[arg(long, value_enum, default_value_t = steps::CascadeLane::All)]
        lane: steps::CascadeLane,
    },

    /// Advance ready cascade steps and optionally invoke the wave merge command.
    Run {
        /// Path to the YAML plan file.
        #[arg(long)]
        plan: String,

        /// Path to a JSON forge snapshot file (fetches live from GitHub via `gh api` when omitted).
        #[arg(long)]
        snapshot: Option<String>,

        /// Hand ready opened pull requests to the configured `merge.command`.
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

        /// Cascade lane (`all`, `first-party`, or `external`).
        #[arg(long, value_enum, default_value_t = steps::CascadeLane::All)]
        lane: steps::CascadeLane,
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

        /// Also run `nix flake metadata --no-write-lock-file` across local manifest checkouts
        /// and fail if Nix emits `follows a non-existent input`.
        #[arg(long)]
        check_follows: bool,

        /// Cascade lane (`all`, `first-party`, or `external`).
        #[arg(long, value_enum, default_value_t = steps::CascadeLane::All)]
        lane: steps::CascadeLane,
    },

    /// Smoke-evaluate direct reverse-dependent consumer flakes against a local library worktree
    /// using bounded `nix-fast-build` and a stale-`follows` stderr gate.
    VerifyConsumers {
        /// Path to the YAML plan file whose manifest checkouts define the lock graph.
        #[arg(long)]
        plan: String,

        /// Target library repository (`owner/name`) whose direct consumers will be evaluated.
        #[arg(long)]
        target: String,

        /// Local path to the candidate library worktree passed to `--override-input`.
        #[arg(long)]
        worktree: String,

        /// Target flake subdirectory within the library repository (defaults to `.`).
        #[arg(long, default_value = ".")]
        target_dir: String,

        /// Explicit consumer repository filter (`owner/name`, bare repo name, or `owner/name:dir`),
        /// repeatable or comma-separated. Defaults to all direct consumers in the plan manifest.
        #[arg(long = "consumer", alias = "consumers", value_delimiter = ',')]
        consumers: Vec<String>,

        /// Override the flake input name passed to `--override-input` instead of deriving
        /// each consumer's direct input name from its `flake.lock`.
        #[arg(long)]
        input_name: Option<String>,

        /// Flake attribute evaluated in each consumer (defaults to `checks`).
        #[arg(long, default_value = "checks")]
        flake_attr: String,

        /// Maximum `nix-eval-jobs` evaluation workers (defaults to 4).
        #[arg(long, default_value_t = consumers::DEFAULT_EVAL_WORKERS)]
        eval_workers: usize,

        /// Maximum memory in MiB per `nix-eval-jobs` worker (defaults to 2048).
        #[arg(long, default_value_t = consumers::DEFAULT_EVAL_MAX_MEMORY_MB)]
        eval_max_memory_size: usize,

        /// Set `NIX_ABORT_ON_WARN=1` in addition to inspecting stderr for stale `follows`.
        #[arg(long)]
        abort_on_warn: bool,

        /// Perform full builds instead of eval-only `--dry-run`.
        #[arg(long)]
        build: bool,

        /// Print the consumer evaluation report as JSON.
        #[arg(long)]
        json: bool,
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

        /// Allowlist an intentional input pin (e.g. Crane `buildDepsOnly` cache-alignment
        /// `nixpkgs`/`crane` pins), repeatable. Accepts `[owner/repo[@dir]:](crane|<owner/repo>|node=<key>[,input=<owner/repo>])`.
        #[arg(long = "allow-input")]
        allow_inputs: Vec<String>,

        /// Print the audit report as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Synchronize Clojure `deps.edn` (`:git/sha`) and `deps-lock.json`
    /// (`git-deps[].{rev,hash}`) against direct GitHub inputs in `flake.lock`.
    SyncClojureDeps {
        /// Path to the updated `flake.lock` file.
        #[arg(long)]
        flake_lock: String,

        /// Path to the Clojure project directory containing `deps.edn` (and optional `deps-lock.json`).
        #[arg(long)]
        project_dir: String,

        /// Path to the previous `flake.lock` JSON to diff against.
        #[arg(long, conflicts_with = "before_lock_stdin")]
        before_lock: Option<String>,

        /// Read the previous `flake.lock` JSON from stdin (empty stdin treated as no prior lock).
        #[arg(long, conflicts_with = "before_lock")]
        before_lock_stdin: bool,
    },

    /// Inspect effective layered configuration and shipped defaults.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Print the effective merged YAML configuration.
    Show {
        /// Optional path to an explicit user YAML config file (overrides XDG default).
        #[arg(long)]
        config: Option<String>,

        /// Optional path to a YAML plan file to merge over user config.
        #[arg(long)]
        plan: Option<String>,
    },

    /// Validate the effective YAML configuration and exit 0 on success or 2 on error.
    Check {
        /// Optional path to an explicit user YAML config file (overrides XDG default).
        #[arg(long)]
        config: Option<String>,

        /// Optional path to a YAML plan file to validate alongside user config.
        #[arg(long)]
        plan: Option<String>,
    },

    /// Print the shipped default YAML configuration verbatim.
    PrintDefault,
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

fn resolve_explicit_config(
    cwd: &str,
    home: &str,
    raw: Option<&str>,
) -> Result<Option<PathBuf>, CliOutput> {
    let Some(path) = raw else {
        return Ok(None);
    };
    let Some(abs) = plan::absolute_path(cwd, home, path) else {
        return Err(CliOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: format!("config: \"{path}\" isn't a path\n"),
        });
    };
    Ok(Some(PathBuf::from(abs)))
}

fn resolve_online_env<W: Write>(
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    auth_config: &AuthConfig,
    quiet: bool,
    reason: &str,
    notice_sink: &mut W,
) -> Result<BTreeMap<String, String>, CliOutput> {
    let mut fx = ProcessEffects::new(env.clone(), quiet, notice_sink);
    match auth::resolve_online_env(auth_config, Path::new(cwd), home, env, reason, &mut fx) {
        Ok(resolved) => Ok(resolved),
        Err(err @ AuthError::InvalidConfig(_)) => Err(CliOutput {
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

struct CliContext<'a> {
    cwd: &'a str,
    home: &'a str,
    env: &'a BTreeMap<String, String>,
    sets: &'a [String],
    quiet: bool,
}

fn cli_err(exit_code: i32, message: impl Into<String>) -> CliOutput {
    CliOutput {
        exit_code,
        stdout: String::new(),
        stderr: message.into(),
    }
}

fn load_plan_or_err(
    ctx: &CliContext<'_>,
    plan_file: &str,
) -> Result<(plan::EffectivePlan, AuthConfig), CliOutput> {
    plan_files::load_plan_with_auth(ctx.cwd, ctx.home, ctx.env, None, ctx.sets, plan_file)
        .map_err(|errs| cli_err(2, format!("{}\n", errs.join("\n"))))
}

struct CascadeInputsRequest<'a> {
    subcommand: &'a str,
    snapshot: Option<&'a str>,
    force_online: bool,
    pin_from: Option<&'a str>,
    pin_specs: &'a [String],
}

struct LoadedCascadeInputs {
    online_env: BTreeMap<String, String>,
    snapshot: Value,
    pin_map: PinMap,
}

fn load_cascade_inputs<W: Write>(
    ctx: &CliContext<'_>,
    effective: &plan::EffectivePlan,
    auth_config: &AuthConfig,
    req: &CascadeInputsRequest<'_>,
    notice_sink: &mut W,
) -> Result<LoadedCascadeInputs, CliOutput> {
    let reason = format!(
        "nix-flake-bump-cascade {} {}",
        req.subcommand,
        effective.name()
    );
    let online_env = if req.snapshot.is_none() || req.force_online {
        resolve_online_env(
            ctx.cwd,
            ctx.home,
            ctx.env,
            auth_config,
            ctx.quiet,
            &reason,
            notice_sink,
        )?
    } else {
        ctx.env.clone()
    };
    let snapshot = load_or_fetch_snapshot(ctx.cwd, ctx.home, &online_env, effective, req.snapshot)
        .map_err(SnapshotError::into_output)?;
    let pin_map = load_pins_or_err(ctx, req.pin_from, req.pin_specs)?;
    Ok(LoadedCascadeInputs {
        online_env,
        snapshot,
        pin_map,
    })
}

fn load_pins_or_err(
    ctx: &CliContext<'_>,
    pin_from: Option<&str>,
    pin_specs: &[String],
) -> Result<PinMap, CliOutput> {
    load_pin_map(ctx.cwd, ctx.home, pin_from, pin_specs)
        .map_err(|err| cli_err(2, format!("{err}\n")))
}

fn derive_checked_steps(
    effective: &plan::EffectivePlan,
    snap: &Value,
    pin_map: &PinMap,
    lane: steps::CascadeLane,
) -> Result<steps::Derivation, CliOutput> {
    let probs = steps::snapshot_problems(snap);
    if !probs.is_empty() {
        return Err(cli_err(1, format!("{}\n", probs.join("\n"))));
    }
    let derivation = steps::derive_steps_with_options(effective, snap, pin_map, lane);
    if !derivation.errors.is_empty() {
        return Err(cli_err(1, format!("{}\n", derivation.errors.join("\n"))));
    }
    if !derivation.cycles.is_empty() {
        return Err(cli_err(1, steps::show_cycles(&derivation.cycles)));
    }
    Ok(derivation)
}

fn load_and_derive_steps<W: Write>(
    ctx: &CliContext<'_>,
    effective: &plan::EffectivePlan,
    auth_config: &AuthConfig,
    req: &CascadeInputsRequest<'_>,
    lane: steps::CascadeLane,
    notice_sink: &mut W,
) -> Result<(BTreeMap<String, String>, steps::Derivation), CliOutput> {
    let inputs = load_cascade_inputs(ctx, effective, auth_config, req, notice_sink)?;
    let derivation = derive_checked_steps(effective, &inputs.snapshot, &inputs.pin_map, lane)?;
    Ok((inputs.online_env, derivation))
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

enum StdinSource<'a> {
    ProcessStdin,
    Provided(&'a str),
}

impl StdinSource<'_> {
    fn read_to_string(&self) -> Result<String, String> {
        match self {
            Self::Provided(text) => Ok((*text).to_owned()),
            Self::ProcessStdin => {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("failed to read stdin: {e}"))?;
                Ok(buf)
            }
        }
    }
}

/// Runs the CLI with explicit `args`, `cwd`, `home`, and `env` for testability.
pub fn run_with_context(
    args: &[String],
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
) -> CliOutput {
    run_with_context_and_stdin(args, cwd, home, env, None)
}

/// Runs the CLI with explicit `args`, `cwd`, `home`, `env`, and optional
/// `stdin_data` for in-process testing of stdin-reading subcommands.
pub fn run_with_context_and_stdin(
    args: &[String],
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    stdin_data: Option<&str>,
) -> CliOutput {
    let mut captured_notices: Vec<u8> = Vec::new();
    let stdin_src = StdinSource::Provided(stdin_data.unwrap_or(""));
    let mut out = run_with_notice_sink(args, cwd, home, env, &stdin_src, &mut captured_notices);
    let notice_text = String::from_utf8_lossy(&captured_notices);
    if !notice_text.is_empty() {
        out.stderr = format!("{notice_text}{}", out.stderr);
    }
    out
}

fn run_with_notice_sink<W: Write>(
    args: &[String],
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    stdin_src: &StdinSource<'_>,
    notice_sink: &mut W,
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

    let global = cli.global;
    let ctx = CliContext {
        cwd,
        home,
        env,
        sets: &global.set,
        quiet: global.quiet,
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
            pin_from,
            pins: pin_specs,
            lane,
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
            let (effective, auth_config) = match load_plan_or_err(&ctx, &plan_path) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            if show_config {
                return CliOutput {
                    exit_code: 0,
                    stdout: effective.show_config(),
                    stderr: String::new(),
                };
            }
            let (_, derivation) = match load_and_derive_steps(
                &ctx,
                &effective,
                &auth_config,
                &CascadeInputsRequest {
                    subcommand: "plan",
                    snapshot: snapshot.as_deref(),
                    force_online: false,
                    pin_from: pin_from.as_deref(),
                    pin_specs: &pin_specs,
                },
                lane,
                notice_sink,
            ) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            let branch_errs = check_step_branches_formatted(&effective, &derivation);
            if !branch_errs.is_empty() {
                return cli_err(2, format!("{}\n", branch_errs.join("\n")));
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
            pin_from,
            pins: pin_specs,
            lane,
        } => {
            let (effective, auth_config) = match load_plan_or_err(&ctx, &plan_file) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            let inputs = match load_cascade_inputs(
                &ctx,
                &effective,
                &auth_config,
                &CascadeInputsRequest {
                    subcommand: "run",
                    snapshot: snapshot.as_deref(),
                    force_online: !dry_run,
                    pin_from: pin_from.as_deref(),
                    pin_specs: &pin_specs,
                },
                notice_sink,
            ) {
                Ok(loaded) => loaded,
                Err(out) => return out,
            };
            let sidecar_dir = progress_sidecar::agent_runs_dir_from_env(env);
            let mut request = orchestrator::RunRequest::new(
                &effective,
                &plan_file,
                &inputs.snapshot,
                &state_root,
                marshal_bin,
            )
            .with_pins(&inputs.pin_map)
            .with_lane(lane)
            .with_merge(merge)
            .with_dry_run(dry_run)
            .with_child_env(&inputs.online_env);
            if let Some(ref dir) = sidecar_dir {
                request = request.with_sidecar_dir(dir);
            }
            let outcome = orchestrator::run_cascade(&request);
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
            let (effective, _) = match load_plan_or_err(&ctx, &plan_file) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            let snap = match read_snapshot(cwd, home, &snapshot) {
                Ok(v) => v,
                Err(err) => return cli_err(2, format!("{err}\n")),
            };
            let derivation = steps::derive_steps(&effective, &snap);
            if !derivation.errors.is_empty() {
                return cli_err(1, format!("{}\n", derivation.errors.join("\n")));
            }
            let files = state_folder::run_files(&state_root, effective.name());
            let read = match journal::read_events(&files.journal) {
                Ok(r) => r,
                Err(err) => return cli_err(1, format!("{err}\n")),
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
                Err(err) => return cli_err(1, format!("{err}\n")),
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
            let (effective, _) = match load_plan_or_err(&ctx, &plan_file) {
                Ok(pair) => pair,
                Err(out) => return out,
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
            let (effective, _) = match load_plan_or_err(&ctx, &plan_file) {
                Ok(pair) => pair,
                Err(out) => return out,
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
            check_follows,
            lane,
        } => {
            let (effective, auth_config) = match load_plan_or_err(&ctx, &plan_file) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            let (online_env, derivation) = match load_and_derive_steps(
                &ctx,
                &effective,
                &auth_config,
                &CascadeInputsRequest {
                    subcommand: "verify",
                    snapshot: snapshot.as_deref(),
                    force_online: false,
                    pin_from: pin_from.as_deref(),
                    pin_specs: &pin_specs,
                },
                lane,
                notice_sink,
            ) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            if check_follows
                && let Err(follows_errs) =
                    consumers::check_manifest_follows_metadata(&effective, "nix", &online_env)
            {
                if as_json {
                    let out = format!(
                        "{}\n",
                        serde_json::to_string_pretty(&json!({
                            "green": false,
                            "steps": derivation.steps,
                            "stale_follows_errors": follows_errs,
                        }))
                        .unwrap_or_else(|_| "{}".to_owned())
                    );
                    return CliOutput {
                        exit_code: 1,
                        stdout: out,
                        stderr: String::new(),
                    };
                }
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", follows_errs.join("\n")),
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
        Command::VerifyConsumers {
            plan: plan_file,
            target,
            worktree,
            target_dir,
            consumers: filter_consumers,
            input_name,
            flake_attr,
            eval_workers,
            eval_max_memory_size,
            abort_on_warn,
            build,
            json: as_json,
        } => {
            if eval_workers == 0 {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: "verify-consumers: --eval-workers must be at least 1\n".to_owned(),
                };
            }
            if eval_max_memory_size == 0 {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: "verify-consumers: --eval-max-memory-size must be at least 1\n"
                        .to_owned(),
                };
            }
            let Some(abs_worktree) = plan::absolute_path(cwd, home, &worktree) else {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: format!("verify-consumers: \"{worktree}\" isn't a path\n"),
                };
            };
            let worktree_path = PathBuf::from(&abs_worktree);
            if !worktree_path.is_dir() {
                return CliOutput {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: format!(
                        "verify-consumers: worktree does not exist or is not a directory: {abs_worktree}\n"
                    ),
                };
            }
            let worktree_path = consumers::canonicalize_path(&worktree_path);
            let (effective, _) = match load_plan_or_err(&ctx, &plan_file) {
                Ok(pair) => pair,
                Err(out) => return out,
            };
            let entries = match consumers::load_manifest_locks(&effective) {
                Ok(e) => e,
                Err(err) => {
                    return CliOutput {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("verify-consumers: {err}\n"),
                    };
                }
            };
            let selected = match consumers::select_direct_consumers(
                &target,
                &target_dir,
                &entries,
                &filter_consumers,
                input_name.as_deref(),
            ) {
                Ok(list) => list,
                Err(err) => {
                    return CliOutput {
                        exit_code: 2,
                        stdout: String::new(),
                        stderr: format!("verify-consumers: {err}\n"),
                    };
                }
            };
            if selected.is_empty() {
                return CliOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!(
                        "verify-consumers: no direct consumers of {target} found in plan manifest\n"
                    ),
                };
            }
            let nix_fast_build_bin = env
                .get("NIX_FLAKE_BUMP_CASCADE_NIX_FAST_BUILD_BIN")
                .cloned()
                .unwrap_or_else(|| "nix-fast-build".to_owned());
            let eval_cfg = ConsumerEvalConfig {
                eval_workers,
                eval_max_memory_size,
                flake_attr,
                dry_run: !build,
                abort_on_warn,
                nix_fast_build_bin,
            };
            let report = consumers::run_consumer_smoke(
                &selected,
                &target,
                &target_dir,
                &worktree_path,
                &eval_cfg,
                env,
            );
            let out = if as_json {
                format!(
                    "{}\n",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
                )
            } else {
                report.format_human()
            };
            CliOutput {
                exit_code: if report.green { 0 } else { 1 },
                stdout: out,
                stderr: String::new(),
            }
        }
        Command::Audit {
            plan: plan_file,
            locks,
            pin_from,
            pins: pin_specs,
            allow_inputs,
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
            let pin_map = match load_pins_or_err(&ctx, pin_from.as_deref(), &pin_specs) {
                Ok(m) => m,
                Err(out) => return out,
            };
            let mut allowlist = AuditAllowlist::default();
            for spec in &allow_inputs {
                match AuditAllowlist::parse_spec(spec) {
                    Ok(entry) => allowlist.push(entry),
                    Err(err) => {
                        return CliOutput {
                            exit_code: 2,
                            stdout: String::new(),
                            stderr: format!("audit: {err}\n"),
                        };
                    }
                }
            }
            let mut report = AuditReport::default();
            if let Some(ref pf) = plan_file {
                let (effective, _) = match load_plan_or_err(&ctx, pf) {
                    Ok(pair) => pair,
                    Err(out) => return out,
                };
                allowlist.extend(effective.audit_allow_inputs());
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
                    let mut dirs_set: std::collections::BTreeSet<String> =
                        match effective.flake_directories(repo_name) {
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
                            plan::FlakeDirsConfig::Explicit(listed) => listed.into_iter().collect(),
                        };
                    for extra_dir in effective.extra_locks(repo_name) {
                        dirs_set.insert(extra_dir);
                    }
                    for dir in dirs_set {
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
                        if let Err(err) = convergence::audit_lock_with_allowlist(
                            repo_name,
                            &dir,
                            &lock_val,
                            &pin_map,
                            &allowlist,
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
                if let Err(err) = convergence::audit_lock_with_allowlist(
                    lock_arg,
                    ".",
                    &lock_val,
                    &pin_map,
                    &allowlist,
                    &mut report,
                ) {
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
        Command::SyncClojureDeps {
            flake_lock,
            project_dir,
            before_lock,
            before_lock_stdin,
        } => {
            let Some(abs_lock) = plan::absolute_path(cwd, home, &flake_lock) else {
                return cli_err(
                    2,
                    format!("sync-clojure-deps: \"{flake_lock}\" isn't a path\n"),
                );
            };
            let lock_path = Path::new(&abs_lock);
            if !lock_path.is_file() {
                return cli_err(2, format!("sync-clojure-deps: {abs_lock}: no such file\n"));
            }
            let Some(abs_project) = plan::absolute_path(cwd, home, &project_dir) else {
                return cli_err(
                    2,
                    format!("sync-clojure-deps: \"{project_dir}\" isn't a path\n"),
                );
            };
            let project_path = Path::new(&abs_project);
            if !project_path.is_dir() {
                return cli_err(
                    2,
                    format!(
                        "sync-clojure-deps: project directory does not exist or is not a directory: {abs_project}\n"
                    ),
                );
            }
            let after_lock = match convergence::read_lock_file(lock_path) {
                Ok(v) => v,
                Err(err) => return cli_err(2, format!("sync-clojure-deps: {err}\n")),
            };
            let before_val = if let Some(ref before_arg) = before_lock {
                let Some(abs_before) = plan::absolute_path(cwd, home, before_arg) else {
                    return cli_err(
                        2,
                        format!("sync-clojure-deps: \"{before_arg}\" isn't a path\n"),
                    );
                };
                let before_path = Path::new(&abs_before);
                if !before_path.is_file() {
                    return cli_err(
                        2,
                        format!("sync-clojure-deps: {abs_before}: no such file\n"),
                    );
                }
                let raw = match fs::read_to_string(before_path) {
                    Ok(s) => s,
                    Err(e) => {
                        return cli_err(
                            1,
                            format!("sync-clojure-deps: failed to read {abs_before}: {e}\n"),
                        );
                    }
                };
                match clojure_deps::parse_optional_before_lock(&raw) {
                    Ok(v) => v,
                    Err(err) => return cli_err(2, format!("sync-clojure-deps: {err}\n")),
                }
            } else if before_lock_stdin {
                let raw = match stdin_src.read_to_string() {
                    Ok(s) => s,
                    Err(err) => return cli_err(1, format!("sync-clojure-deps: {err}\n")),
                };
                match clojure_deps::parse_optional_before_lock(&raw) {
                    Ok(v) => v,
                    Err(err) => return cli_err(2, format!("sync-clojure-deps: {err}\n")),
                }
            } else {
                None
            };

            match clojure_deps::sync_project_clojure_deps(
                project_path,
                before_val.as_ref(),
                &after_lock,
                env,
            ) {
                Ok(outcome) => {
                    let stdout = match serde_json::to_string(&outcome.report) {
                        Ok(s) => format!("{s}\n"),
                        Err(e) => {
                            return cli_err(
                                1,
                                format!("sync-clojure-deps: failed to serialize report: {e}\n"),
                            );
                        }
                    };
                    let stderr = if outcome.warnings.is_empty() {
                        String::new()
                    } else {
                        format!("{}\n", outcome.warnings.join("\n"))
                    };
                    CliOutput {
                        exit_code: 0,
                        stdout,
                        stderr,
                    }
                }
                Err(err) => cli_err(1, format!("sync-clojure-deps: {err}\n")),
            }
        }
        Command::Config { action } => match action {
            ConfigAction::PrintDefault => CliOutput {
                exit_code: 0,
                stdout: plan_files::DEFAULTS_TEXT.to_owned(),
                stderr: String::new(),
            },
            ConfigAction::Show {
                config,
                plan: plan_file,
            } => {
                let explicit_cfg = match resolve_explicit_config(cwd, home, config.as_deref()) {
                    Ok(p) => p,
                    Err(out) => return out,
                };
                match plan_file {
                    Some(ref pf) => match plan_files::load_plan_with_auth(
                        cwd,
                        home,
                        env,
                        explicit_cfg.as_deref(),
                        &global.set,
                        pf,
                    ) {
                        Ok((eff, _)) => CliOutput {
                            exit_code: 0,
                            stdout: eff.show_config(),
                            stderr: String::new(),
                        },
                        Err(errs) => CliOutput {
                            exit_code: 2,
                            stdout: String::new(),
                            stderr: format!("{}\n", errs.join("\n")),
                        },
                    },
                    None => match plan_files::load_auth_config(
                        home,
                        env,
                        explicit_cfg.as_deref(),
                        &global.set,
                    ) {
                        Ok(auth_cfg) => match serde_yaml_ng::to_string(&auth_cfg) {
                            Ok(yaml) => CliOutput {
                                exit_code: 0,
                                stdout: yaml,
                                stderr: String::new(),
                            },
                            Err(err) => CliOutput {
                                exit_code: 1,
                                stdout: String::new(),
                                stderr: format!("{err}\n"),
                            },
                        },
                        Err(errs) => CliOutput {
                            exit_code: 2,
                            stdout: String::new(),
                            stderr: format!("{}\n", errs.join("\n")),
                        },
                    },
                }
            }
            ConfigAction::Check {
                config,
                plan: plan_file,
            } => {
                let explicit_cfg = match resolve_explicit_config(cwd, home, config.as_deref()) {
                    Ok(p) => p,
                    Err(out) => return out,
                };
                let result = match plan_file {
                    Some(ref pf) => plan_files::load_plan_with_auth(
                        cwd,
                        home,
                        env,
                        explicit_cfg.as_deref(),
                        &global.set,
                        pf,
                    )
                    .map(|_| ()),
                    None => plan_files::load_auth_config(
                        home,
                        env,
                        explicit_cfg.as_deref(),
                        &global.set,
                    )
                    .map(|_| ()),
                };
                match result {
                    Ok(()) => CliOutput {
                        exit_code: 0,
                        stdout: String::new(),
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

    let mut stderr = std::io::stderr();
    let output = run_with_notice_sink(
        &args,
        &cwd,
        &home,
        &env,
        &StdinSource::ProcessStdin,
        &mut stderr,
    );
    if !output.stdout.is_empty() {
        print!("{}", output.stdout);
    }
    if !output.stderr.is_empty() {
        eprint!("{}", output.stderr);
    }
    output.exit_code
}
