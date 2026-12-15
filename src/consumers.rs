//! Reverse-dependent consumer smoke evaluation and stale-`follows` stderr gate.
//!
//! Pure core functions select direct reverse-dependent consumers from the plan's
//! `flake.lock` graph, construct bounded `nix-fast-build` invocations, and
//! inspect Nix evaluation stderr for `follows a non-existent input` warnings.
//! The thin effectful shell executes `nix-fast-build` (and `nix flake metadata`
//! for `--check-follows`) against local checkouts and fails fast on the first
//! evaluation or stale-`follows` error.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::convergence;
use crate::flake_ref;
use crate::lock;
use crate::plan::{EffectivePlan, FlakeDirsConfig};
use crate::resource_gate;

/// Default `nix-eval-jobs` worker cap (safe on Apple Silicon).
pub const DEFAULT_EVAL_WORKERS: usize = 4;

/// Default per-worker `nix-eval-jobs` memory cap in MiB.
pub const DEFAULT_EVAL_MAX_MEMORY_MB: usize = 2048;

/// Substring Nix emits to stderr when a `flake.nix` declares a `follows`
/// target that no longer exists in the upstream flake's inputs.
pub const STALE_FOLLOWS_MARKER: &str = "follows a non-existent input";

/// A discovered `flake.lock` entry from a plan manifest checkout.
#[derive(Debug, Clone, PartialEq)]
pub struct FlakeLockEntry {
    pub repository: String,
    pub dir: String,
    pub checkout: PathBuf,
    pub lock: Value,
}

/// A direct downstream consumer flake selected for smoke evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerTarget {
    pub repository: String,
    pub dir: String,
    pub checkout: PathBuf,
    /// Direct input name(s) in this consumer's `flake.lock` referencing the target.
    pub input_names: Vec<String>,
}

/// Bounded evaluation parameters for `nix-fast-build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerEvalConfig {
    pub eval_workers: usize,
    pub eval_max_memory_size: usize,
    pub flake_attr: String,
    pub dry_run: bool,
    pub abort_on_warn: bool,
    pub nix_fast_build_bin: String,
}

impl Default for ConsumerEvalConfig {
    fn default() -> Self {
        Self {
            eval_workers: DEFAULT_EVAL_WORKERS,
            eval_max_memory_size: DEFAULT_EVAL_MAX_MEMORY_MB,
            flake_attr: "checks".to_owned(),
            dry_run: true,
            abort_on_warn: false,
            nix_fast_build_bin: "nix-fast-build".to_owned(),
        }
    }
}

/// Evaluation outcome for a single consumer flake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerEvalOutcome {
    pub repository: String,
    pub dir: String,
    pub input_names: Vec<String>,
    pub args: Vec<String>,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_follows: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
}

/// Aggregate result of running `verify-consumers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerSmokeReport {
    pub green: bool,
    pub target: String,
    pub target_dir: String,
    pub worktree: String,
    pub results: Vec<ConsumerEvalOutcome>,
}

impl ConsumerSmokeReport {
    /// Renders a concise human-readable summary of the consumer smoke run.
    pub fn format_human(&self) -> String {
        let mut lines = Vec::new();
        for res in &self.results {
            let label = if res.dir == "." {
                res.repository.clone()
            } else {
                format!("{} ({})", res.repository, res.dir)
            };
            let inputs = res.input_names.join(", ");
            if res.passed {
                lines.push(format!("PASS {label} (input: {inputs})"));
            } else {
                let reason = res.error.as_deref().unwrap_or("consumer evaluation failed");
                lines.push(format!("FAIL {label} (input: {inputs}): {reason}"));
                for warning in &res.stale_follows {
                    lines.push(format!("  stale-follows: {warning}"));
                }
            }
        }
        if self.green {
            lines.push(format!(
                "all green: {} consumer(s) evaluated cleanly against {}",
                self.results.len(),
                self.target
            ));
        }
        format!("{}\n", lines.join("\n"))
    }
}

/// Extracts every stderr line containing `follows a non-existent input`.
pub fn detect_stale_follows(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| line.contains(STALE_FOLLOWS_MARKER))
        .map(str::to_owned)
        .collect()
}

/// Rejects Nix stderr output containing any stale `follows` warning.
pub fn check_stale_follows_stderr(stderr: &str) -> Result<(), Vec<String>> {
    let warnings = detect_stale_follows(stderr);
    if warnings.is_empty() {
        Ok(())
    } else {
        Err(warnings)
    }
}

/// Formats a clear diagnostic message for stale `follows` warnings.
pub fn format_stale_follows_error(context: &str, warnings: &[String]) -> String {
    let joined = warnings.join("\n  ");
    format!(
        "{context}: stale `follows` detected (Nix emitted `{STALE_FOLLOWS_MARKER}`):\n  {joined}"
    )
}

fn repo_short_name(repository: &str) -> &str {
    repository.rsplit('/').next().unwrap_or(repository)
}

fn consumer_matches_filter(consumer: &ConsumerTarget, raw_filter: &str) -> bool {
    let trimmed = raw_filter.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some((repo_part, dir_part)) = trimmed.split_once(':') {
        let norm_dir = flake_ref::normalize_dir(Some(dir_part));
        let repo_matches = consumer.repository.eq_ignore_ascii_case(repo_part)
            || repo_short_name(&consumer.repository).eq_ignore_ascii_case(repo_part);
        return repo_matches && consumer.dir == norm_dir;
    }
    consumer.repository.eq_ignore_ascii_case(trimmed)
        || repo_short_name(&consumer.repository).eq_ignore_ascii_case(trimmed)
}

/// Selects direct reverse-dependent consumers of `(target_repo, target_dir)` from
/// the manifest's `flake.lock` entries.
///
/// When `filter_consumers` is non-empty, restricts the result to consumers matching
/// those entries (`owner/name`, bare `name`, or `owner/name:dir`) and returns an
/// error if any requested filter matches no direct consumer.
pub fn select_direct_consumers(
    target_repo: &str,
    target_dir: &str,
    entries: &[FlakeLockEntry],
    filter_consumers: &[String],
    input_name_override: Option<&str>,
) -> Result<Vec<ConsumerTarget>, String> {
    let norm_target_dir = flake_ref::normalize_dir(Some(target_dir));
    let mut direct: Vec<ConsumerTarget> = Vec::new();

    for entry in entries {
        let entry_dir = flake_ref::normalize_dir(Some(&entry.dir));
        if entry.repository.eq_ignore_ascii_case(target_repo) && entry_dir == norm_target_dir {
            continue;
        }
        let mut matched_inputs: Vec<String> = lock::direct_inputs(&entry.lock)
            .into_iter()
            .filter_map(|inp| {
                let fref = lock::reference(inp.node)?;
                let fref_dir = flake_ref::normalize_dir(Some(&fref.dir));
                if fref.repository.eq_ignore_ascii_case(target_repo) && fref_dir == norm_target_dir
                {
                    Some(inp.name)
                } else {
                    None
                }
            })
            .collect();

        if matched_inputs.is_empty() {
            continue;
        }
        if let Some(override_name) = input_name_override {
            matched_inputs = vec![override_name.to_owned()];
        } else {
            matched_inputs.sort();
            matched_inputs.dedup();
        }
        direct.push(ConsumerTarget {
            repository: entry.repository.clone(),
            dir: entry_dir,
            checkout: entry.checkout.clone(),
            input_names: matched_inputs,
        });
    }

    direct.sort_by(|a, b| {
        a.repository
            .to_ascii_lowercase()
            .cmp(&b.repository.to_ascii_lowercase())
            .then_with(|| a.dir.cmp(&b.dir))
    });

    if filter_consumers.is_empty() {
        return Ok(direct);
    }

    let mut missing = Vec::new();
    for filter in filter_consumers {
        if !direct.iter().any(|c| consumer_matches_filter(c, filter)) {
            missing.push(filter.clone());
        }
    }
    if !missing.is_empty() {
        let available: Vec<String> = direct
            .iter()
            .map(|c| {
                if c.dir == "." {
                    c.repository.clone()
                } else {
                    format!("{}:{}", c.repository, c.dir)
                }
            })
            .collect();
        let avail_msg = if available.is_empty() {
            "none".to_owned()
        } else {
            available.join(", ")
        };
        return Err(format!(
            "requested consumer(s) not direct dependents of {target_repo}: {} (available direct consumers: {avail_msg})",
            missing.join(", ")
        ));
    }

    let filtered = direct
        .into_iter()
        .filter(|c| {
            filter_consumers
                .iter()
                .any(|f| consumer_matches_filter(c, f))
        })
        .collect();
    Ok(filtered)
}

/// Resolves symlinks in `path` via `std::fs::canonicalize` before passing it to
/// Nix (`path:<dir>` flake URLs or evaluation working directories), falling
/// back to `path` unchanged if it does not exist on disk.
///
/// Nix's `path:` fetcher rejects paths traversing symlinks (such as symlinked
/// checkouts or view directories), so canonicalizing first prevents
/// `nix eval path:<symlink>` failures.
pub fn canonicalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Returns the filesystem directory containing the consumer's `flake.nix`.
pub fn consumer_flake_dir(consumer: &ConsumerTarget) -> PathBuf {
    if consumer.dir == "." {
        consumer.checkout.clone()
    } else {
        consumer.checkout.join(&consumer.dir)
    }
}

/// Builds the bounded `nix-fast-build` argument list for a consumer flake,
/// canonicalizing `worktree_path` before formatting `path:<dir>` so symlinked
/// paths resolve to their real filesystem target.
pub fn build_nix_fast_build_args(
    consumer: &ConsumerTarget,
    worktree_path: &Path,
    config: &ConsumerEvalConfig,
) -> Vec<String> {
    let mut args = Vec::new();
    if config.dry_run {
        args.push("--dry-run".to_owned());
    }
    args.push("--no-nom".to_owned());
    args.push("--fail-fast".to_owned());
    args.push("--eval-workers".to_owned());
    args.push(config.eval_workers.to_string());
    args.push("--eval-max-memory-size".to_owned());
    args.push(config.eval_max_memory_size.to_string());
    let canonical_worktree = canonicalize_path(worktree_path);
    let override_url = format!("path:{}", canonical_worktree.display());
    for input_name in &consumer.input_names {
        args.push("--override-input".to_owned());
        args.push(input_name.clone());
        args.push(override_url.clone());
    }
    args.push("--flake".to_owned());
    args.push(format!(".#{}", config.flake_attr));
    args
}

/// Loads every in-scope `flake.lock` from the local checkouts declared in `plan`.
pub fn load_manifest_locks(plan: &EffectivePlan) -> Result<Vec<FlakeLockEntry>, String> {
    let manifest = plan.manifest();
    let mut repos: Vec<(&String, &crate::plan::RepoEntry)> = manifest.iter().collect();
    repos.sort_by_key(|a| a.0.to_ascii_lowercase());

    let mut entries = Vec::new();
    for (repo_name, repo_entry) in repos {
        let checkout_raw = Path::new(&repo_entry.checkout);
        if !checkout_raw.is_dir() {
            return Err(format!(
                "checkout for {repo_name} does not exist: {}",
                repo_entry.checkout
            ));
        }
        let checkout = canonicalize_path(checkout_raw);
        let skipped: BTreeSet<String> = plan.skipped_flakes(repo_name).into_iter().collect();
        let mut dirs_set: BTreeSet<String> = match plan.flake_directories(repo_name) {
            FlakeDirsConfig::Discover => convergence::discover_lock_dirs(&checkout)
                .map_err(|err| format!("{repo_name}: {err}"))?
                .into_iter()
                .filter(|d| !skipped.contains(d))
                .collect(),
            FlakeDirsConfig::Explicit(listed) => listed.into_iter().collect(),
        };
        for extra_dir in plan.extra_locks(repo_name) {
            dirs_set.insert(extra_dir);
        }
        let dirs: Vec<String> = dirs_set.into_iter().collect();
        for dir in dirs {
            let lock_path = if dir == "." {
                checkout.join("flake.lock")
            } else {
                checkout.join(&dir).join("flake.lock")
            };
            let lock_val = convergence::read_lock_file(&lock_path)?;
            entries.push(FlakeLockEntry {
                repository: repo_name.clone(),
                dir,
                checkout: checkout.clone(),
                lock: lock_val,
            });
        }
    }
    Ok(entries)
}

/// Runs `nix-fast-build` against each selected consumer, failing fast on the
/// first non-zero exit or stale `follows` stderr warning.
pub fn run_consumer_smoke(
    consumers: &[ConsumerTarget],
    target: &str,
    target_dir: &str,
    worktree: &Path,
    config: &ConsumerEvalConfig,
    child_env: &BTreeMap<String, String>,
) -> ConsumerSmokeReport {
    let canonical_worktree = canonicalize_path(worktree);
    let task_epoch_ms = resource_gate::resolve_run_task_epoch_ms(child_env);
    let mut results = Vec::new();
    let mut all_green = true;

    for consumer in consumers {
        let flake_dir = canonicalize_path(&consumer_flake_dir(consumer));
        let args = build_nix_fast_build_args(consumer, &canonical_worktree, config);
        let mut cmd = resource_gate::build_gated_command(
            &config.nix_fast_build_bin,
            &args,
            &flake_dir,
            child_env,
            task_epoch_ms,
        );
        if config.abort_on_warn {
            cmd.env("NIX_ABORT_ON_WARN", "1");
        }

        let outcome = match cmd.output() {
            Err(err) => ConsumerEvalOutcome {
                repository: consumer.repository.clone(),
                dir: consumer.dir.clone(),
                input_names: consumer.input_names.clone(),
                args,
                passed: false,
                exit_code: None,
                stale_follows: Vec::new(),
                error: Some(format!(
                    "failed to spawn {}: {err}",
                    config.nix_fast_build_bin
                )),
                stderr: String::new(),
            },
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let combined_for_scan = if stdout.is_empty() {
                    stderr.clone()
                } else {
                    format!("{stderr}\n{stdout}")
                };
                let stale = detect_stale_follows(&combined_for_scan);
                let exit_code = output.status.code();

                if !output.status.success() {
                    let detail = stderr.trim();
                    let detail = if detail.is_empty() {
                        stdout.trim()
                    } else {
                        detail
                    };
                    let err_msg = if detail.is_empty() {
                        format!(
                            "{} exited with status {}",
                            config.nix_fast_build_bin, output.status
                        )
                    } else {
                        format!(
                            "{} exited with status {}: {detail}",
                            config.nix_fast_build_bin, output.status
                        )
                    };
                    ConsumerEvalOutcome {
                        repository: consumer.repository.clone(),
                        dir: consumer.dir.clone(),
                        input_names: consumer.input_names.clone(),
                        args,
                        passed: false,
                        exit_code,
                        stale_follows: stale,
                        error: Some(err_msg),
                        stderr,
                    }
                } else if !stale.is_empty() {
                    let label = if consumer.dir == "." {
                        consumer.repository.clone()
                    } else {
                        format!("{}:{}", consumer.repository, consumer.dir)
                    };
                    let err_msg = format_stale_follows_error(&label, &stale);
                    ConsumerEvalOutcome {
                        repository: consumer.repository.clone(),
                        dir: consumer.dir.clone(),
                        input_names: consumer.input_names.clone(),
                        args,
                        passed: false,
                        exit_code,
                        stale_follows: stale,
                        error: Some(err_msg),
                        stderr,
                    }
                } else {
                    ConsumerEvalOutcome {
                        repository: consumer.repository.clone(),
                        dir: consumer.dir.clone(),
                        input_names: consumer.input_names.clone(),
                        args,
                        passed: true,
                        exit_code,
                        stale_follows: Vec::new(),
                        error: None,
                        stderr,
                    }
                }
            }
        };

        let passed = outcome.passed;
        results.push(outcome);
        if !passed {
            all_green = false;
            break;
        }
    }

    ConsumerSmokeReport {
        green: all_green,
        target: target.to_owned(),
        target_dir: flake_ref::normalize_dir(Some(target_dir)),
        worktree: canonical_worktree.display().to_string(),
        results,
    }
}

/// Evaluates `nix flake metadata --no-write-lock-file --json` across all
/// in-scope flake directories of a plan's local checkouts and fails if any
/// emits `follows a non-existent input` on stderr.
pub fn check_manifest_follows_metadata(
    plan: &EffectivePlan,
    nix_bin: &str,
    child_env: &BTreeMap<String, String>,
) -> Result<(), Vec<String>> {
    let entries = load_manifest_locks(plan).map_err(|e| vec![e])?;
    let mut failures = Vec::new();
    for entry in entries {
        let flake_dir = canonicalize_path(&if entry.dir == "." {
            entry.checkout.clone()
        } else {
            entry.checkout.join(&entry.dir)
        });
        let label = if entry.dir == "." {
            entry.repository.clone()
        } else {
            format!("{}:{}", entry.repository, entry.dir)
        };
        let mut cmd = Command::new(nix_bin);
        cmd.args(["flake", "metadata", "--no-write-lock-file", "--json"])
            .current_dir(&flake_dir);
        if !child_env.is_empty() {
            cmd.envs(child_env);
        }
        match cmd.output() {
            Err(err) => failures.push(format!("{label}: failed to spawn {nix_bin}: {err}")),
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if let Err(warnings) = check_stale_follows_stderr(&stderr) {
                    failures.push(format_stale_follows_error(&label, &warnings));
                } else if !output.status.success() {
                    failures.push(format!(
                        "{label}: {nix_bin} flake metadata exited {}: {}",
                        output.status,
                        stderr.trim()
                    ));
                }
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_lock_with_inputs(inputs: &[(&str, &str, &str, Option<&str>)]) -> Value {
        let mut root_inputs = serde_json::Map::new();
        let mut nodes = serde_json::Map::new();
        for (input_name, owner, repo, dir) in inputs {
            root_inputs.insert(
                (*input_name).to_owned(),
                Value::String((*input_name).to_owned()),
            );
            let mut orig = serde_json::Map::new();
            orig.insert("type".to_owned(), Value::String("github".to_owned()));
            orig.insert("owner".to_owned(), Value::String((*owner).to_owned()));
            orig.insert("repo".to_owned(), Value::String((*repo).to_owned()));
            if let Some(d) = dir {
                orig.insert("dir".to_owned(), Value::String((*d).to_owned()));
            }
            nodes.insert(
                (*input_name).to_owned(),
                json!({
                    "original": Value::Object(orig.clone()),
                    "locked": Value::Object(orig),
                }),
            );
        }
        nodes.insert(
            "root".to_owned(),
            json!({ "inputs": Value::Object(root_inputs) }),
        );
        json!({ "root": "root", "nodes": Value::Object(nodes) })
    }

    #[test]
    fn selects_direct_reverse_dependents_and_filters() {
        let entries = vec![
            FlakeLockEntry {
                repository: "octo/lib".to_owned(),
                dir: ".".to_owned(),
                checkout: PathBuf::from("/tmp/lib"),
                lock: sample_lock_with_inputs(&[("nixpkgs", "NixOS", "nixpkgs", None)]),
            },
            FlakeLockEntry {
                repository: "octo/consumer-b".to_owned(),
                dir: ".".to_owned(),
                checkout: PathBuf::from("/tmp/consumer-b"),
                lock: sample_lock_with_inputs(&[("my-lib", "octo", "lib", None)]),
            },
            FlakeLockEntry {
                repository: "octo/consumer-a".to_owned(),
                dir: ".".to_owned(),
                checkout: PathBuf::from("/tmp/consumer-a"),
                lock: sample_lock_with_inputs(&[("lib", "OCTO", "LIB", None)]),
            },
            FlakeLockEntry {
                repository: "octo/unrelated".to_owned(),
                dir: ".".to_owned(),
                checkout: PathBuf::from("/tmp/unrelated"),
                lock: sample_lock_with_inputs(&[("nixpkgs", "NixOS", "nixpkgs", None)]),
            },
        ];

        let selected = select_direct_consumers("octo/lib", ".", &entries, &[], None);
        assert!(selected.is_ok());
        if let Ok(list) = selected {
            assert_eq!(list.len(), 2);
            assert_eq!(list[0].repository, "octo/consumer-a");
            assert_eq!(list[0].input_names, vec!["lib".to_owned()]);
            assert_eq!(list[1].repository, "octo/consumer-b");
            assert_eq!(list[1].input_names, vec!["my-lib".to_owned()]);
        }

        let filtered =
            select_direct_consumers("octo/lib", ".", &entries, &["consumer-b".to_owned()], None);
        assert!(filtered.is_ok());
        if let Ok(list) = filtered {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].repository, "octo/consumer-b");
        }

        let bad_filter = select_direct_consumers(
            "octo/lib",
            ".",
            &entries,
            &["octo/unrelated".to_owned()],
            None,
        );
        assert!(bad_filter.is_err());
    }

    #[test]
    fn builds_bounded_nix_fast_build_args() {
        let consumer = ConsumerTarget {
            repository: "octo/consumer-a".to_owned(),
            dir: ".".to_owned(),
            checkout: PathBuf::from("/tmp/consumer-a"),
            input_names: vec!["agent-skills-nix".to_owned()],
        };
        let cfg = ConsumerEvalConfig::default();
        let args = build_nix_fast_build_args(&consumer, Path::new("/tmp/lib-wt"), &cfg);
        assert_eq!(
            args,
            vec![
                "--dry-run",
                "--no-nom",
                "--fail-fast",
                "--eval-workers",
                "4",
                "--eval-max-memory-size",
                "2048",
                "--override-input",
                "agent-skills-nix",
                "path:/tmp/lib-wt",
                "--flake",
                ".#checks",
            ]
        );
    }

    #[test]
    fn detects_stale_follows_warnings_in_stderr() {
        let clean = "evaluating flake...\nwarning: Git tree '/tmp/x' is dirty\n";
        assert!(check_stale_follows_stderr(clean).is_ok());

        let dirty = "warning: Git tree '/tmp/x' is dirty\nwarning: input 'foo/bar' follows a non-existent input 'baz'\n";
        let err = check_stale_follows_stderr(dirty);
        assert!(err.is_err());
        if let Err(warnings) = err {
            assert_eq!(
                warnings,
                vec!["warning: input 'foo/bar' follows a non-existent input 'baz'".to_owned()]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn canonicalizes_symlinked_worktree_before_building_path_url() {
        let Ok(tmp) = tempfile::TempDir::new() else {
            return;
        };
        let real_wt = tmp.path().join("workspaces/org/lib/feat--candidate");
        assert!(std::fs::create_dir_all(&real_wt).is_ok());
        let links_dir = tmp.path().join("links/org");
        assert!(std::fs::create_dir_all(&links_dir).is_ok());
        let symlink_wt = links_dir.join("lib-candidate");
        assert!(std::os::unix::fs::symlink(&real_wt, &symlink_wt).is_ok());

        let consumer = ConsumerTarget {
            repository: "octo/consumer-a".to_owned(),
            dir: ".".to_owned(),
            checkout: tmp.path().join("repos/org/consumer-a"),
            input_names: vec!["lib".to_owned()],
        };
        let cfg = ConsumerEvalConfig::default();
        let args = build_nix_fast_build_args(&consumer, &symlink_wt, &cfg);
        let canonical_real = std::fs::canonicalize(&real_wt).unwrap_or_else(|_| real_wt.clone());
        let expected = format!("path:{}", canonical_real.display());
        assert!(
            args.contains(&expected),
            "expected canonical override URL {expected}, got args: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains("links/org")),
            "override URL must not pass through symlink: {args:?}"
        );
    }
}
