//! Thin effectful shell that executes cascade steps, delegates PR creation and
//! commit-mirrored body syncing to `git-marshal sync`, and delegates wave
//! merging to the configured `merge.command`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::clojure_deps;
use crate::consumers;
use crate::convergence::PinMap;
use crate::journal;
use crate::plan::EffectivePlan;
use crate::progress_sidecar::{self, ProgressSidecar};
use crate::resource_gate;
use crate::state_folder::{self, RunFiles};
use crate::step_states::{self, FoldStep, RunIdentity, StepState};
use crate::steps::{self, Derivation, Step, StepFlake};
use crate::subject;
use crate::template;

/// Result parsed from a `git-marshal sync` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSyncResult {
    pub pr: i64,
    pub url: String,
    pub output: String,
}

/// Result of running a cascade wave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Converts derived steps into `FoldStep` descriptors for `step_states`.
pub fn fold_steps(derivation: &Derivation) -> Vec<FoldStep> {
    derivation
        .steps
        .iter()
        .map(|s| FoldStep {
            id: s.id.clone(),
            needs: s.needs.clone(),
            repository: s.repository.clone(),
            branch: s.branch.clone(),
            targets: s.targets.clone(),
        })
        .collect()
}

/// Builds a `snapshot` journal event from a `Derivation`.
pub fn snapshot_event(derivation: &Derivation) -> Value {
    let steps_json: Vec<Value> = derivation
        .steps
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "repository": s.repository,
                "branch": s.branch,
                "targets": s.targets,
            })
        })
        .collect();
    json!({
        "event": "snapshot",
        "steps": steps_json,
    })
}

/// Extracts a pull request number and URL from `git-marshal sync` output.
pub fn parse_pr_sync_output(output: &str) -> Option<PrSyncResult> {
    let url = output
        .split_whitespace()
        .find(|tok| tok.starts_with("https://") && tok.contains("/pull/"))
        .map(|tok| tok.trim_end_matches(['.', ',', ';', ')']).to_owned())?;
    let pr = url.rsplit("/pull/").next()?.parse::<i64>().ok()?;
    Some(PrSyncResult {
        pr,
        url,
        output: output.trim().to_owned(),
    })
}

/// Delegates pull request creation and commit-mirrored body syncing to
/// `git-marshal sync`.
pub fn run_git_marshal_sync(
    worktree: &Path,
    repo: &str,
    base: &str,
    head: &str,
    marshal_bin: &str,
) -> Result<PrSyncResult, String> {
    run_git_marshal_sync_with_env(worktree, repo, base, head, marshal_bin, &BTreeMap::new())
}

/// Delegates pull request creation and commit-mirrored body syncing to
/// `git-marshal sync`, forwarding `child_env` when non-empty.
pub fn run_git_marshal_sync_with_env(
    worktree: &Path,
    repo: &str,
    base: &str,
    head: &str,
    marshal_bin: &str,
    child_env: &BTreeMap<String, String>,
) -> Result<PrSyncResult, String> {
    let range = format!("origin/{base}..HEAD");
    let mut cmd = Command::new(marshal_bin);
    cmd.args([
        "sync", "--repo", repo, "--base", base, "--head", head, "--range", &range,
    ])
    .current_dir(worktree);
    if !child_env.is_empty() {
        cmd.envs(child_env);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run {marshal_bin} sync: {e}"))?;

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        return Err(format!(
            "{marshal_bin} sync exited {}: {}",
            output.status,
            combined.trim()
        ));
    }
    parse_pr_sync_output(&combined).ok_or_else(|| {
        format!(
            "{marshal_bin} sync succeeded but printed no pull request URL: {}",
            combined.trim()
        )
    })
}

/// Writes `merge-list.txt` with one `owner/repo#N` entry per line.
pub fn write_merge_list(path: &Path, entries: &[(String, i64)]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let body: String = entries
        .iter()
        .map(|(repo, pr)| format!("{repo}#{pr}\n"))
        .collect();
    fs::write(path, body).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

/// Renders and executes the plan's configured `merge.command` (`null` by default).
pub fn run_merge_command(
    plan: &EffectivePlan,
    merge_list: &Path,
    report: &Path,
) -> Result<String, String> {
    let Some(cmd_templates) = plan.merge_command() else {
        return Err(
            "merge.command is null; configure merge.command in the plan to run --merge".to_owned(),
        );
    };
    let values = BTreeMap::from([
        ("list".to_owned(), merge_list.to_string_lossy().into_owned()),
        ("report".to_owned(), report.to_string_lossy().into_owned()),
    ]);
    let rendered: Vec<String> = cmd_templates
        .iter()
        .map(|arg| {
            let segs = template::parse(arg).unwrap_or_default();
            template::render(&segs, &values)
        })
        .collect();
    let Some((program, args)) = rendered.split_first() else {
        return Err("merge.command must list at least one argument".to_owned());
    };
    let output = Command::new(program)
        .args(args)
        .current_dir(plan.merge_cwd())
        .output()
        .map_err(|e| format!("failed to run merge command {program}: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(format!(
            "merge command {program} exited {}: {}{}",
            output.status, stdout, stderr
        ));
    }
    Ok(stdout)
}

fn write_phase_log(files: &RunFiles, step_id: &str, phase: &str, text: &str) -> PathBuf {
    let log = state_folder::log_path(&files.dir, step_id, phase);
    if let Some(parent) = log.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&log, text);
    log
}

fn render_commit_message(plan: &EffectivePlan, step: &Step) -> String {
    let subject_segs = template::parse(plan.subject_template()).unwrap_or_default();
    let subject = subject::render(&subject_segs, &step.inputs, plan.subject_max_length());
    let body_segs = template::parse(plan.body_template()).unwrap_or_default();
    let body_lines: Vec<String> = step
        .flakes
        .iter()
        .flat_map(|sf| {
            sf.inputs.iter().map(|i| {
                let old = i.locked.as_deref().unwrap_or("unknown");
                let new = i.tip.as_deref().unwrap_or("latest");
                let compare = format!("https://github.com/{}/compare/{old}...{new}", i.repository);
                template::render(
                    &body_segs,
                    &BTreeMap::from([
                        ("input".to_owned(), i.name.clone()),
                        ("old".to_owned(), old.to_owned()),
                        ("new".to_owned(), new.to_owned()),
                        ("compare".to_owned(), compare),
                    ]),
                )
            })
        })
        .collect();
    if body_lines.is_empty() {
        subject
    } else {
        format!("{subject}\n\n{}", body_lines.join("\n"))
    }
}

fn run_cmd_capture(program: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
    run_cmd_capture_with_env(program, args, cwd, &BTreeMap::new())
}

fn capture_command_output(
    cmd: &mut Command,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run {program}: {e}"))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(combined)
    } else {
        Err(format!(
            "{program} {} exited {}:\n{combined}",
            args.join(" "),
            output.status
        ))
    }
}

fn run_gated_cmd_capture_with_env(
    program: &str,
    args: &[&str],
    cwd: &Path,
    child_env: &BTreeMap<String, String>,
    task_epoch_ms: u64,
) -> Result<String, String> {
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut cmd =
        resource_gate::build_gated_command(program, &owned_args, cwd, child_env, task_epoch_ms);
    capture_command_output(&mut cmd, program, args)
}

fn run_cmd_capture_with_env(
    program: &str,
    args: &[&str],
    cwd: &Path,
    child_env: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    if !child_env.is_empty() {
        cmd.envs(child_env);
    }
    capture_command_output(&mut cmd, program, args)
}

fn is_nix_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '\'')
}

/// Strips Nix `#` line comments, `/* ... */` block comments, and string literal
/// contents (`"..."` and `''...''`), preserving surrounding structure so token
/// matching never triggers inside comments or string values.
fn strip_nix_comments_and_strings(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '#' => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev_star = false;
                for c in chars.by_ref() {
                    if prev_star && c == '/' {
                        break;
                    }
                    prev_star = c == '*';
                }
                out.push(' ');
            }
            '"' => {
                out.push_str("\"\"");
                let mut escaped = false;
                for c in chars.by_ref() {
                    if escaped {
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        break;
                    }
                }
            }
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                out.push_str("''''");
                while let Some(c) = chars.next() {
                    if c == '\'' && chars.peek() == Some(&'\'') {
                        chars.next();
                        match chars.peek().copied() {
                            Some('\'') | Some('$') => {
                                chars.next();
                            }
                            Some('\\') => {
                                chars.next();
                                chars.next();
                            }
                            _ => break,
                        }
                    }
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn find_nix_keyword_assignments<'a>(stripped: &'a str, keyword: &str) -> Vec<&'a str> {
    let mut results = Vec::new();
    let mut offset = 0;
    while let Some(rel) = stripped[offset..].find(keyword) {
        let start = offset + rel;
        let end = start + keyword.len();
        let before_ok = stripped[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_nix_ident_char(c));
        let after = &stripped[end..];
        let after_ok = after.chars().next().is_none_or(|c| !is_nix_ident_char(c));
        if before_ok && after_ok {
            let trimmed = after.trim_start();
            if let Some(rhs) = trimmed.strip_prefix('=')
                && !rhs.starts_with('=')
            {
                results.push(rhs.trim_start());
            }
        }
        offset = end;
    }
    results
}

fn skip_nix_ident(s: &str) -> Option<&str> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut byte_len = first.len_utf8();
    for ch in chars {
        if is_nix_ident_char(ch) {
            byte_len += ch.len_utf8();
        } else {
            break;
        }
    }
    Some(&s[byte_len..])
}

fn skip_balanced_braces(s: &str) -> Option<&str> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if first != '{' {
        return None;
    }
    let mut depth: usize = 1;
    for (idx, ch) in chars {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[idx + ch.len_utf8()..]);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_empty_lambda_body(rhs: &str) -> bool {
    let after_param = if rhs.starts_with('{') {
        let Some(after_set) = skip_balanced_braces(rhs) else {
            return false;
        };
        let after_set = after_set.trim_start();
        if let Some(after_at) = after_set.strip_prefix('@') {
            let Some(rest) = skip_nix_ident(after_at.trim_start()) else {
                return false;
            };
            rest
        } else {
            after_set
        }
    } else if let Some(after_ident) = skip_nix_ident(rhs) {
        let after_ident = after_ident.trim_start();
        if let Some(after_at) = after_ident.strip_prefix('@') {
            let Some(rest) = skip_balanced_braces(after_at.trim_start()) else {
                return false;
            };
            rest
        } else {
            after_ident
        }
    } else {
        return false;
    };

    let Some(after_colon) = after_param.trim_start().strip_prefix(':') else {
        return false;
    };
    let Some(after_open) = after_colon.trim_start().strip_prefix('{') else {
        return false;
    };
    let Some(after_close) = after_open.trim_start().strip_prefix('}') else {
        return false;
    };
    matches!(
        after_close.trim_start().chars().next(),
        None | Some(';' | '}')
    )
}

/// Returns `true` when `flake_src` defines an empty `outputs` function
/// (e.g. `outputs = _: { };` or `outputs = { ... }: { };`), as used by
/// `flake-parts` partition-only input flakes.
pub fn has_empty_flake_outputs(flake_src: &str) -> bool {
    let stripped = strip_nix_comments_and_strings(flake_src);
    find_nix_keyword_assignments(&stripped, "outputs")
        .into_iter()
        .any(is_empty_lambda_body)
}

/// Returns `true` when `root_src` references `dir` via `extraInputsFlake = ./<dir>`.
pub fn root_references_extra_inputs_flake(root_src: &str, dir: &str) -> bool {
    let norm = dir.trim_start_matches("./").trim_end_matches('/');
    if norm.is_empty() || norm == "." {
        return false;
    }
    let stripped = strip_nix_comments_and_strings(root_src);
    find_nix_keyword_assignments(&stripped, "extraInputsFlake")
        .into_iter()
        .any(|rhs| {
            let Some(after_dot) = rhs.strip_prefix("./") else {
                return false;
            };
            let Some(after_dir) = after_dot.strip_prefix(norm) else {
                return false;
            };
            let after_slash = after_dir.strip_prefix('/').unwrap_or(after_dir);
            after_slash
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '}' | ')' | ','))
        })
}

fn is_partition_input_flake(dir: &str, root_flake_nix: &str, sub_flake_nix: Option<&str>) -> bool {
    if dir == "." || dir.is_empty() {
        return false;
    }
    root_references_extra_inputs_flake(root_flake_nix, dir)
        || sub_flake_nix.is_some_and(has_empty_flake_outputs)
}

/// Resolves check working directories for a step's flake directories.
///
/// Sub-flakes that are partition-only input flakes (referenced by root
/// `flake.nix` via `extraInputsFlake` or declaring empty `outputs = ...: { };`)
/// resolve to `"."` whenever a root `flake.nix` is present so `check` evaluates
/// the root flake's partitioned `checks` instead of an empty sub-flake.
/// Standalone non-partition sub-flakes continue to run checks in their own
/// directory. Resolved directories are deduplicated in first-seen order.
pub fn resolve_check_dirs(
    flake_dirs: &[&str],
    root_flake_nix: Option<&str>,
    sub_flake_nix: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::new();
    for raw_dir in flake_dirs {
        let candidate = if *raw_dir == "." || raw_dir.is_empty() {
            ".".to_owned()
        } else if let Some(root_src) = root_flake_nix
            && is_partition_input_flake(
                raw_dir,
                root_src,
                sub_flake_nix.get(*raw_dir).map(String::as_str),
            )
        {
            ".".to_owned()
        } else {
            (*raw_dir).to_owned()
        };
        if seen.insert(candidate.clone()) {
            resolved.push(candidate);
        }
    }
    resolved
}

fn resolve_step_check_dirs(worktree: &Path, flakes: &[StepFlake]) -> Vec<String> {
    let root_flake_nix = fs::read_to_string(worktree.join("flake.nix")).ok();
    let mut sub_flake_nix = BTreeMap::new();
    for sf in flakes {
        if sf.dir != "."
            && !sub_flake_nix.contains_key(&sf.dir)
            && let Ok(text) = fs::read_to_string(worktree.join(&sf.dir).join("flake.nix"))
        {
            sub_flake_nix.insert(sf.dir.clone(), text);
        }
    }
    let dirs: Vec<&str> = flakes.iter().map(|sf| sf.dir.as_str()).collect();
    resolve_check_dirs(&dirs, root_flake_nix.as_deref(), &sub_flake_nix)
}

/// Optional layout-agnostic worktree placement configuration from `plan.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreePlacement<'a> {
    /// Explicit per-repository parent directory (`repositories.<repo>.worktree-dir`).
    pub worktree_dir: Option<&'a Path>,
    /// Paired `(repos-root, workspaces-root)` directories from `worktrees:`.
    pub roots: Option<(&'a Path, &'a Path)>,
}

/// Encodes a branch or workspace name into a single flat directory slug by
/// replacing `/` separators with `--`.
pub fn encode_workspace_slug(raw: &str) -> String {
    raw.trim_matches('/').replace('/', "--")
}

/// Computes the linked worktree path for a cascade step.
///
/// Placement precedence:
/// 1. Explicit per-repository `worktree-dir`: `<worktree-dir>/<flat-slug>`
/// 2. Configured `worktrees.{repos-root, workspaces-root}` when `checkout`
///    lies under `repos-root`: `<workspaces-root>/<relative-path>/<flat-slug>`
/// 3. Neutral sibling fallback: `<parent>/<repo>.worktrees/<plan>-step-<n>`
///
/// Any `/` in `branch` is encoded as `--` so the workspace directory is always
/// a single flat segment.
pub fn step_worktree_path(
    checkout: &Path,
    plan_name: &str,
    step_number: usize,
    branch: &str,
    placement: &WorktreePlacement<'_>,
) -> PathBuf {
    let flat_slug = if branch.trim().is_empty() {
        encode_workspace_slug(&format!("{plan_name}-step-{step_number}"))
    } else {
        encode_workspace_slug(branch)
    };
    if let Some(wt_dir) = placement.worktree_dir {
        return wt_dir.join(flat_slug);
    }
    if let Some((repos_root, workspaces_root)) = placement.roots
        && let Ok(rel) = checkout.strip_prefix(repos_root)
        && rel.components().next().is_some()
    {
        return workspaces_root.join(rel).join(flat_slug);
    }
    let parent = checkout.parent().unwrap_or_else(|| Path::new("."));
    let base_name = checkout
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let legacy_slug = encode_workspace_slug(&format!("{plan_name}-step-{step_number}"));
    parent
        .join(format!("{base_name}.worktrees"))
        .join(legacy_slug)
}

fn record_phase_started(
    files: &RunFiles,
    step_id: &str,
    phase: &str,
    me: &RunIdentity,
    worktree: Option<&Path>,
) -> Result<(), String> {
    let mut ev = json!({
        "event": "phase",
        "step": step_id,
        "phase": phase,
        "status": "started",
        "pid": me.pid,
        "process-start": me.process_start,
    });
    if let (Some(wt), Some(obj)) = (worktree, ev.as_object_mut()) {
        obj.insert(
            "worktree".to_owned(),
            Value::String(wt.to_string_lossy().into_owned()),
        );
    }
    journal::append(&files.journal, &ev)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn record_phase_done(
    files: &RunFiles,
    step_id: &str,
    phase: &str,
    commit: Option<&str>,
    log: Option<&Path>,
) -> Result<(), String> {
    let mut ev = json!({
        "event": "phase",
        "step": step_id,
        "phase": phase,
        "status": "done",
    });
    if let Some(obj) = ev.as_object_mut() {
        if let Some(c) = commit {
            obj.insert("commit".to_owned(), Value::String(c.to_owned()));
        }
        if let Some(l) = log {
            obj.insert(
                "log".to_owned(),
                Value::String(l.to_string_lossy().into_owned()),
            );
        }
    }
    journal::append(&files.journal, &ev)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn record_failed(
    files: &RunFiles,
    step_id: &str,
    kind: &str,
    phase: &str,
    reason: &str,
    log: &Path,
) -> Result<(), String> {
    journal::append(
        &files.journal,
        &json!({
            "event": "failed",
            "step": step_id,
            "kind": kind,
            "phase": phase,
            "reason": reason,
            "log": log.to_string_lossy(),
        }),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn fail_phase(files: &RunFiles, step_id: &str, kind: &str, phase: &str, err: String) -> String {
    let log = write_phase_log(files, step_id, phase, &err);
    match record_failed(files, step_id, kind, phase, &err, &log) {
        Ok(()) => err,
        Err(jerr) => format!("{err}; failed to record failure in journal: {jerr}"),
    }
}

/// Executes one ready step through worktree creation, `nix flake update`,
/// slot-bounded check, commit, push, and `git-marshal sync`.
pub fn execute_step(
    plan: &EffectivePlan,
    files: &RunFiles,
    checks_root: &Path,
    step: &Step,
    me: &RunIdentity,
    marshal_bin: &str,
) -> Result<PrSyncResult, String> {
    execute_step_with_env(
        plan,
        files,
        checks_root,
        step,
        me,
        marshal_bin,
        &BTreeMap::new(),
    )
}

struct StepExecContext<'a> {
    plan: &'a EffectivePlan,
    files: &'a RunFiles,
    me: &'a RunIdentity,
    marshal_bin: &'a str,
    child_env: &'a BTreeMap<String, String>,
}

/// Executes one ready step, forwarding `child_env` (such as `GITHUB_TOKEN` and
/// `NIX_CONFIG`) to `nix flake update`, the check command, and `git-marshal sync`.
pub fn execute_step_with_env(
    plan: &EffectivePlan,
    files: &RunFiles,
    _checks_root: &Path,
    step: &Step,
    me: &RunIdentity,
    marshal_bin: &str,
    child_env: &BTreeMap<String, String>,
) -> Result<PrSyncResult, String> {
    let ctx = StepExecContext {
        plan,
        files,
        me,
        marshal_bin,
        child_env,
    };
    execute_step_with_phase_hook(&ctx, step, |_| {})
}

fn execute_step_with_phase_hook(
    ctx: &StepExecContext<'_>,
    step: &Step,
    mut on_phase: impl FnMut(&str),
) -> Result<PrSyncResult, String> {
    let StepExecContext {
        plan,
        files,
        me,
        marshal_bin,
        child_env,
    } = *ctx;
    let task_epoch_ms = resource_gate::resolve_run_task_epoch_ms(child_env);
    let batch_child_env = resource_gate::batch_env(child_env, task_epoch_ms);
    let manifest = plan.manifest();
    let Some(repo_entry) = manifest
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&step.repository))
        .map(|(_, v)| v)
    else {
        return Err(format!("repository {} not in manifest", step.repository));
    };

    let checkout = consumers::canonicalize_path(Path::new(&repo_entry.checkout));
    let wt_dir_canon = repo_entry
        .worktree_dir
        .as_deref()
        .map(|p| consumers::canonicalize_path(Path::new(p)));
    let roots_canon = plan.worktrees_roots().map(|(repos_root, workspaces_root)| {
        (
            consumers::canonicalize_path(Path::new(&repos_root)),
            consumers::canonicalize_path(Path::new(&workspaces_root)),
        )
    });
    let placement = WorktreePlacement {
        worktree_dir: wt_dir_canon.as_deref(),
        roots: roots_canon
            .as_ref()
            .map(|(r, w)| (r.as_path(), w.as_path())),
    };
    let worktree = step_worktree_path(
        &checkout,
        plan.name(),
        step.number,
        &step.branch,
        &placement,
    );

    // 1. worktree phase
    record_phase_started(files, &step.id, "worktree", me, Some(&worktree))?;
    on_phase("worktree");
    if let Err(err) = run_cmd_capture(
        "git",
        &["fetch", "origin", &repo_entry.default_branch],
        &checkout,
    ) {
        return Err(fail_phase(files, &step.id, "conflict", "worktree", err));
    }
    let wt_str = worktree.to_string_lossy().into_owned();
    let base_ref = format!("origin/{}", repo_entry.default_branch);
    if worktree.exists() {
        let remove_res = run_cmd_capture(
            "git",
            &["worktree", "remove", "--force", &wt_str],
            &checkout,
        );
        if worktree.exists() {
            if let Err(rm_err) = fs::remove_dir_all(&worktree) {
                let err = match remove_res {
                    Err(wt_err) => {
                        format!(
                            "{wt_err}; failed to remove {}: {rm_err}",
                            worktree.display()
                        )
                    }
                    Ok(_) => format!("failed to remove {}: {rm_err}", worktree.display()),
                };
                return Err(fail_phase(files, &step.id, "conflict", "worktree", err));
            }
            let _ = run_cmd_capture("git", &["worktree", "prune"], &checkout);
        }
    }
    if let Some(parent) = worktree.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return Err(fail_phase(
            files,
            &step.id,
            "conflict",
            "worktree",
            format!("failed to create {}: {err}", parent.display()),
        ));
    }
    if let Err(err) = run_cmd_capture(
        "git",
        &["worktree", "add", "-B", &step.branch, &wt_str, &base_ref],
        &checkout,
    ) {
        return Err(fail_phase(files, &step.id, "conflict", "worktree", err));
    }
    record_phase_done(files, &step.id, "worktree", None, None)?;

    // 2. update phase
    record_phase_started(files, &step.id, "update", me, Some(&worktree))?;
    on_phase("update");
    let mut update_output = String::new();
    let mut extra_stage_paths: Vec<String> = Vec::new();
    for sf in &step.flakes {
        let flake_dir = if sf.dir == "." {
            worktree.clone()
        } else {
            worktree.join(&sf.dir)
        };
        let lock_path = flake_dir.join("flake.lock");
        let before_lock: Option<Value> = fs::read_to_string(&lock_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let mut args: Vec<String> = vec![
            "flake".to_owned(),
            "update".to_owned(),
            "--refresh".to_owned(),
        ];
        for inp in &sf.inputs {
            if let Some(ref rev) = inp.pin_target {
                args.push("--override-input".to_owned());
                args.push(inp.name.clone());
                args.push(PinMap::override_url(&inp.repository, rev, &inp.dir));
            }
        }
        for inp in &sf.inputs {
            args.push(inp.name.clone());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match run_cmd_capture_with_env("nix", &arg_refs, &flake_dir, &batch_child_env) {
            Ok(out) => {
                if let Err(warnings) = consumers::check_stale_follows_stderr(&out) {
                    let msg = consumers::format_stale_follows_error(
                        &format!("{} ({})", step.repository, sf.dir),
                        &warnings,
                    );
                    return Err(fail_phase(files, &step.id, "update", "update", msg));
                }
                update_output.push_str(&out);
                if let Some(after_lock) = fs::read_to_string(&lock_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                {
                    match clojure_deps::sync_clojure_deps(
                        &worktree,
                        &flake_dir,
                        before_lock.as_ref(),
                        &after_lock,
                        &batch_child_env,
                    ) {
                        Ok(sync_res) => {
                            update_output.push_str(&sync_res.log);
                            extra_stage_paths.extend(sync_res.modified_files);
                        }
                        Err(err) => {
                            return Err(fail_phase(files, &step.id, "update", "update", err));
                        }
                    }
                }
            }
            Err(err) => {
                return Err(fail_phase(files, &step.id, "update", "update", err));
            }
        }
    }
    let update_log = write_phase_log(files, &step.id, "update", &update_output);
    record_phase_done(files, &step.id, "update", None, Some(&update_log))?;

    // 3. check phase (delegated to resource-gate batch queue when available)
    record_phase_started(files, &step.id, "check", me, Some(&worktree))?;
    on_phase("check");
    let check_cmd = plan.check_command(&step.repository);
    let check_dirs = resolve_step_check_dirs(&worktree, &step.flakes);
    let check_res: Result<String, String> = (|| {
        let mut combined = String::new();
        for dir in &check_dirs {
            let check_dir = if dir == "." {
                worktree.clone()
            } else {
                worktree.join(dir)
            };
            let out = run_gated_cmd_capture_with_env(
                "bash",
                &["-c", &check_cmd],
                &check_dir,
                &batch_child_env,
                task_epoch_ms,
            )?;
            if let Err(warnings) = consumers::check_stale_follows_stderr(&out) {
                return Err(consumers::format_stale_follows_error(
                    &format!("{} ({dir})", step.repository),
                    &warnings,
                ));
            }
            combined.push_str(&out);
        }
        Ok(combined)
    })();

    match check_res {
        Err(err) => {
            return Err(fail_phase(files, &step.id, "check", "check", err));
        }
        Ok(out) => {
            let check_log = write_phase_log(files, &step.id, "check", &out);
            record_phase_done(files, &step.id, "check", None, Some(&check_log))?;
        }
    }

    // 4. commit phase
    record_phase_started(files, &step.id, "commit", me, Some(&worktree))?;
    on_phase("commit");
    let mut stage_paths: Vec<String> = step
        .flakes
        .iter()
        .map(|sf| {
            if sf.dir == "." {
                "flake.lock".to_owned()
            } else {
                format!("{}/flake.lock", sf.dir)
            }
        })
        .collect();
    for extra in extra_stage_paths {
        if !stage_paths.contains(&extra) {
            stage_paths.push(extra);
        }
    }
    let mut add_args: Vec<&str> = vec!["add", "--"];
    for p in &stage_paths {
        add_args.push(p.as_str());
    }
    if let Err(err) = run_cmd_capture("git", &add_args, &worktree) {
        return Err(fail_phase(files, &step.id, "update", "commit", err));
    }
    let commit_msg = render_commit_message(plan, step);
    if let Err(err) = run_cmd_capture("git", &["commit", "-m", &commit_msg], &worktree) {
        return Err(fail_phase(files, &step.id, "update", "commit", err));
    }
    let commit_sha = match run_cmd_capture("git", &["rev-parse", "HEAD"], &worktree) {
        Ok(s) => s.trim().to_owned(),
        Err(err) => {
            return Err(fail_phase(files, &step.id, "update", "commit", err));
        }
    };
    record_phase_done(files, &step.id, "commit", Some(&commit_sha), None)?;

    // 5. push phase
    record_phase_started(files, &step.id, "push", me, Some(&worktree))?;
    on_phase("push");
    if let Err(err) = run_cmd_capture(
        "git",
        &["push", "--force-with-lease", "origin", &step.branch],
        &worktree,
    ) {
        return Err(fail_phase(files, &step.id, "push", "push", err));
    }
    record_phase_done(files, &step.id, "push", Some(&commit_sha), None)?;

    // 6. pr phase (delegated to `git-marshal sync`)
    record_phase_started(files, &step.id, "pr", me, Some(&worktree))?;
    on_phase("pr");
    match run_git_marshal_sync_with_env(
        &worktree,
        &step.repository,
        &repo_entry.default_branch,
        &step.branch,
        marshal_bin,
        child_env,
    ) {
        Ok(pr_res) => {
            let pr_log = write_phase_log(files, &step.id, "pr", &pr_res.output);
            record_phase_done(files, &step.id, "pr", Some(&commit_sha), Some(&pr_log))?;
            journal::append(
                &files.journal,
                &json!({
                    "event": "opened",
                    "step": step.id,
                    "pr": pr_res.pr,
                    "commit": commit_sha,
                    "url": pr_res.url,
                }),
            )
            .map_err(|e| e.to_string())?;
            Ok(pr_res)
        }
        Err(err) => Err(fail_phase(files, &step.id, "pr", "pr", err)),
    }
}

/// Formats one-line status output for every step in a derivation.
pub fn format_status(
    derivation: &Derivation,
    states: &BTreeMap<String, StepState>,
    live: Option<&state_folder::ProcessDetails>,
) -> String {
    let mut out = String::new();
    if let Some(run) = live {
        out.push_str(&format!("Run: alive (pid {})\n", run.pid));
    } else {
        out.push_str("Run: idle\n");
    }
    if derivation.steps.is_empty() {
        out.push_str("No steps.\n");
        return out;
    }
    for step in &derivation.steps {
        let st = states.get(&step.id);
        let label = st.map(|s| s.state.as_str()).unwrap_or("pending");
        let mut extras = Vec::new();
        if let Some(s) = st {
            if let Some(ref kind) = s.kind {
                extras.push(format!("kind={kind}"));
            }
            if let Some(pr) = s.pr {
                extras.push(format!("pr=#{pr}"));
            }
            if let Some(ref wt) = s.worktree {
                extras.push(format!("worktree={wt}"));
            }
            if let Some(ref reason) = s.reason {
                extras.push(format!("reason={reason}"));
            }
            if let Some(ref blockers) = s.blocked_by
                && !blockers.is_empty()
            {
                extras.push(format!("blocked-by={}", blockers.join(",")));
            }
        }
        if extras.is_empty() {
            out.push_str(&format!("{} ({}): {label}\n", step.id, step.branch));
        } else {
            out.push_str(&format!(
                "{} ({}): {label} [{}]\n",
                step.id,
                step.branch,
                extras.join(", ")
            ));
        }
    }
    out
}

/// Inputs and options for running a cascade wave via [`run_cascade`].
pub struct RunRequest<'a> {
    pub plan: &'a EffectivePlan,
    pub plan_file: &'a str,
    pub snapshot: &'a Value,
    pub pins: Option<&'a PinMap>,
    pub lane: steps::CascadeLane,
    pub state_root: &'a Path,
    pub merge: bool,
    pub dry_run: bool,
    pub marshal_bin: &'a str,
    pub child_env: Option<&'a BTreeMap<String, String>>,
    pub sidecar_dir: Option<&'a Path>,
}

impl<'a> RunRequest<'a> {
    /// Creates a cascade run request with default lane (`All`), no reference pins,
    /// no automatic merge, non-dry-run mode, no extra child environment overrides,
    /// and no progress sidecar directory.
    #[must_use]
    pub fn new(
        plan: &'a EffectivePlan,
        plan_file: &'a str,
        snapshot: &'a Value,
        state_root: &'a Path,
        marshal_bin: &'a str,
    ) -> Self {
        Self {
            plan,
            plan_file,
            snapshot,
            pins: None,
            lane: steps::CascadeLane::All,
            state_root,
            merge: false,
            dry_run: false,
            marshal_bin,
            child_env: None,
            sidecar_dir: None,
        }
    }

    /// Sets optional reference-lock pins for external inputs.
    #[must_use]
    pub fn with_pins(mut self, pins: &'a PinMap) -> Self {
        self.pins = Some(pins);
        self
    }

    /// Sets the cascade lane filter (`All`, `FirstParty`, or `External`).
    #[must_use]
    pub fn with_lane(mut self, lane: steps::CascadeLane) -> Self {
        self.lane = lane;
        self
    }

    /// Controls whether the configured merge command executes after opening PRs.
    #[must_use]
    pub fn with_merge(mut self, merge: bool) -> Self {
        self.merge = merge;
        self
    }

    /// Controls dry-run mode (prints derived steps without mutating checkouts or state).
    #[must_use]
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Sets child process environment overrides (such as `GITHUB_TOKEN` and `NIX_CONFIG`).
    #[must_use]
    pub fn with_child_env(mut self, child_env: &'a BTreeMap<String, String>) -> Self {
        self.child_env = Some(child_env);
        self
    }

    /// Sets the `agent-runs` directory where the structured progress sidecar is emitted.
    #[must_use]
    pub fn with_sidecar_dir(mut self, sidecar_dir: &'a Path) -> Self {
        self.sidecar_dir = Some(sidecar_dir);
        self
    }
}

/// Runs the cascade wave executor from a [`RunRequest`].
pub fn run_cascade(request: &RunRequest<'_>) -> RunOutcome {
    let default_pins = PinMap::default();
    let pins = request.pins.unwrap_or(&default_pins);
    let default_env = BTreeMap::new();
    let child_env = request.child_env.unwrap_or(&default_env);
    let plan = request.plan;
    let plan_file = request.plan_file;
    let snapshot = request.snapshot;
    let lane = request.lane;
    let state_root = request.state_root;
    let merge = request.merge;
    let dry_run = request.dry_run;
    let marshal_bin = request.marshal_bin;
    let probs = steps::snapshot_problems(snapshot);
    if !probs.is_empty() {
        return RunOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{}\n", probs.join("\n")),
        };
    }
    let derivation = steps::derive_steps_with_options(plan, snapshot, pins, lane);
    if !derivation.errors.is_empty() {
        return RunOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{}\n", derivation.errors.join("\n")),
        };
    }
    if !derivation.cycles.is_empty() {
        return RunOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: steps::show_cycles(&derivation.cycles),
        };
    }

    if dry_run {
        return RunOutcome {
            exit_code: 0,
            stdout: steps::show(&derivation),
            stderr: String::new(),
        };
    }

    let files = state_folder::run_files(state_root, plan.name());
    let me = state_folder::run_id();
    let sidecar_dir = request.sidecar_dir;

    let locked = state_folder::with_run_lock(&files, plan_file, "run", || {
        let mut warnings = Vec::new();
        let events = match journal::load(&files.journal, |w| warnings.push(w.to_owned())) {
            Ok(evs) => evs,
            Err(err) => {
                return RunOutcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err}\n"),
                };
            }
        };

        let mut all_events = events;
        let has_snapshot = all_events
            .iter()
            .any(|e| e.get("event").and_then(Value::as_str) == Some("snapshot"));
        if !has_snapshot {
            let snap_ev = snapshot_event(&derivation);
            match journal::append(&files.journal, &snap_ev) {
                Ok(written) => all_events.push(written),
                Err(err) => {
                    return RunOutcome {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("{err}\n"),
                    };
                }
            }
        }

        let fsteps = fold_steps(&derivation);
        let initial_states = match step_states::step_states(&fsteps, &all_events, Some(&me)) {
            Ok(s) => s,
            Err(err) => {
                return RunOutcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{err}\n"),
                };
            }
        };

        let mut stdout = String::new();
        let mut stderr = if warnings.is_empty() {
            String::new()
        } else {
            format!("{}\n", warnings.join("\n"))
        };

        let run_task_epoch_ms = resource_gate::resolve_run_task_epoch_ms(child_env);
        let run_child_env = resource_gate::batch_env(child_env, run_task_epoch_ms);

        let ready_steps: Vec<&Step> = derivation
            .steps
            .iter()
            .filter(|step| {
                initial_states
                    .get(&step.id)
                    .is_some_and(|st| st.state == "pending" && st.ready == Some(true))
            })
            .collect();
        let total = ready_steps.len();
        let mut sidecar = if let (Some(dir), Some(first_step)) = (sidecar_dir, ready_steps.first())
        {
            let run_id = progress_sidecar::make_run_id(plan.name(), std::process::id());
            ProgressSidecar::start(
                dir,
                run_id,
                &first_step.repository,
                "worktree",
                0,
                total,
                None,
            )
            .ok()
        } else {
            None
        };

        let exec_ctx = StepExecContext {
            plan,
            files: &files,
            me: &me,
            marshal_bin,
            child_env: &run_child_env,
        };
        let mut completed = 0usize;
        for step in &ready_steps {
            let step_res = execute_step_with_phase_hook(&exec_ctx, step, |phase| {
                if let Some(sc) = sidecar.as_mut() {
                    let _ = sc.update(&step.repository, phase, completed, total, None);
                }
            });
            completed += 1;
            match step_res {
                Ok(pr_res) => {
                    stdout.push_str(&format!(
                        "opened {} -> {} (#{})\n",
                        step.id, pr_res.url, pr_res.pr
                    ));
                }
                Err(err) => {
                    stderr.push_str(&format!("step {} failed: {err}\n", step.id));
                }
            }
        }

        // Re-read journal and fold final states
        let final_events = match journal::load(&files.journal, |w| {
            stderr.push_str(&format!("{w}\n"));
        }) {
            Ok(evs) => evs,
            Err(err) => {
                return RunOutcome {
                    exit_code: 1,
                    stdout,
                    stderr: format!("{stderr}{err}\n"),
                };
            }
        };
        let final_states = match step_states::step_states(&fsteps, &final_events, None) {
            Ok(states) => states,
            Err(err) => {
                return RunOutcome {
                    exit_code: 1,
                    stdout,
                    stderr: format!("{stderr}{err}\n"),
                };
            }
        };

        for step in &derivation.steps {
            if let Some(st) = final_states.get(&step.id)
                && st.state == "blocked"
            {
                let blockers = st
                    .blocked_by
                    .as_deref()
                    .map(|b| b.join(", "))
                    .unwrap_or_default();
                stderr.push_str(&format!(
                    "pruned {} (blocked by {blockers}); continuing independent branches\n",
                    step.id
                ));
            }
        }

        // Collect opened PRs whose needs are all merged/skipped for merge-list.txt
        let merge_entries: Vec<(String, i64)> = derivation
            .steps
            .iter()
            .filter_map(|step| {
                let st = final_states.get(&step.id)?;
                if st.state != "opened" {
                    return None;
                }
                let needs_done = step.needs.iter().all(|n| {
                    final_states
                        .get(n)
                        .is_some_and(|ns| matches!(ns.state.as_str(), "merged" | "skipped"))
                });
                if needs_done {
                    Some((step.repository.clone(), st.pr?))
                } else {
                    None
                }
            })
            .collect();

        if !merge_entries.is_empty() {
            if let Err(err) = write_merge_list(&files.merge_list, &merge_entries) {
                return RunOutcome {
                    exit_code: 1,
                    stdout,
                    stderr: format!("{stderr}{err}\n"),
                };
            }
            if merge {
                if let Some(sc) = sidecar.as_mut() {
                    let merge_repo = if merge_entries.len() == 1 {
                        merge_entries[0].0.as_str()
                    } else {
                        plan.name()
                    };
                    let _ = sc.update(merge_repo, "merge", completed, total, None);
                }
                match run_merge_command(plan, &files.merge_list, &files.report) {
                    Ok(out) => stdout.push_str(&out),
                    Err(err) => {
                        return RunOutcome {
                            exit_code: 1,
                            stdout,
                            stderr: format!("{stderr}{err}\n"),
                        };
                    }
                }
            }
        }

        let any_failed = final_states.values().any(|s| s.state == "failed");
        let all_done = derivation.steps.iter().all(|step| {
            final_states
                .get(&step.id)
                .is_some_and(|s| matches!(s.state.as_str(), "merged" | "skipped"))
        });
        let exit_code = if any_failed {
            10
        } else if all_done {
            0
        } else {
            3
        };

        RunOutcome {
            exit_code,
            stdout,
            stderr,
        }
    });

    match locked {
        Ok(outcome) => outcome,
        Err(err) => RunOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{err}\n"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_workspace_slug_slashes_as_double_dash() {
        assert_eq!(
            encode_workspace_slug("feat/unified-code-layout"),
            "feat--unified-code-layout"
        );
        assert_eq!(
            encode_workspace_slug("cascade/weekly/sub/flake"),
            "cascade--weekly--sub--flake"
        );
        assert_eq!(encode_workspace_slug("plain-slug"), "plain-slug");
    }

    #[test]
    fn maps_configured_repos_root_to_workspaces_root_with_flat_slug() {
        let repos_root = Path::new("/srv/repos");
        let workspaces_root = Path::new("/srv/workspaces");
        let placement = WorktreePlacement {
            worktree_dir: None,
            roots: Some((repos_root, workspaces_root)),
        };

        let single_ns = Path::new("/srv/repos/host.example/octo/widgets");
        assert_eq!(
            step_worktree_path(single_ns, "weekly", 1, "cascade/weekly/root", &placement),
            PathBuf::from("/srv/workspaces/host.example/octo/widgets/cascade--weekly--root")
        );

        let multi_ns = Path::new("/srv/repos/host.example/org/team/sub/widgets");
        assert_eq!(
            step_worktree_path(multi_ns, "weekly", 2, "feat/bump-deps", &placement),
            PathBuf::from("/srv/workspaces/host.example/org/team/sub/widgets/feat--bump-deps")
        );

        assert_eq!(
            step_worktree_path(single_ns, "weekly", 3, "", &placement),
            PathBuf::from("/srv/workspaces/host.example/octo/widgets/weekly-step-3")
        );
    }

    #[test]
    fn per_repo_worktree_dir_overrides_roots_and_fallback() {
        let placement = WorktreePlacement {
            worktree_dir: Some(Path::new("/srv/custom-wt/widgets")),
            roots: Some((Path::new("/srv/repos"), Path::new("/srv/workspaces"))),
        };
        let checkout = Path::new("/srv/repos/host.example/octo/widgets");
        assert_eq!(
            step_worktree_path(checkout, "weekly", 1, "cascade/weekly/root", &placement),
            PathBuf::from("/srv/custom-wt/widgets/cascade--weekly--root")
        );
    }

    #[test]
    fn retains_neutral_worktrees_fallback_when_unconfigured_or_outside_repos_root() {
        let checkout = Path::new("/srv/checkouts/widgets");
        assert_eq!(
            step_worktree_path(
                checkout,
                "weekly",
                1,
                "cascade/weekly/root",
                &WorktreePlacement::default(),
            ),
            PathBuf::from("/srv/checkouts/widgets.worktrees/weekly-step-1")
        );

        let placement = WorktreePlacement {
            worktree_dir: None,
            roots: Some((Path::new("/srv/repos"), Path::new("/srv/workspaces"))),
        };
        assert_eq!(
            step_worktree_path(checkout, "weekly", 1, "cascade/weekly/root", &placement),
            PathBuf::from("/srv/checkouts/widgets.worktrees/weekly-step-1")
        );
    }

    #[test]
    fn resolves_partition_dev_flake_to_root_and_deduplicates() {
        let root_flake = r#"
{
  outputs = inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ inputs.flake-parts.flakeModules.partitions ];
      partitions.dev = {
        extraInputsFlake = ./dev;
        module.imports = [ ./dev/flake-module.nix ];
      };
    };
}
"#;
        let dev_flake = "{\n  inputs.dev-nixpkgs.url = \"github:NixOS/nixpkgs/nixos-unstable\";\n  outputs = _: { };\n}\n";
        let standalone_flake =
            "{\n  outputs = { self, nixpkgs }: { checks.x86_64-linux.smoke = self; };\n}\n";
        let sub_flakes = BTreeMap::from([
            ("dev".to_owned(), dev_flake.to_owned()),
            ("examples/app".to_owned(), standalone_flake.to_owned()),
        ]);

        // Partition-only dev flake resolves to root `.`.
        assert_eq!(
            resolve_check_dirs(&["dev"], Some(root_flake), &sub_flakes),
            vec![".".to_owned()]
        );

        // Root + dev deduplicates to a single root check in both orders.
        assert_eq!(
            resolve_check_dirs(&[".", "dev"], Some(root_flake), &sub_flakes),
            vec![".".to_owned()]
        );
        assert_eq!(
            resolve_check_dirs(&["dev", "."], Some(root_flake), &sub_flakes),
            vec![".".to_owned()]
        );

        // Standalone non-partition sub-flake stays in its own directory.
        assert_eq!(
            resolve_check_dirs(&["examples/app"], Some(root_flake), &sub_flakes),
            vec!["examples/app".to_owned()]
        );

        // Mixed partition + standalone keeps deterministic order.
        assert_eq!(
            resolve_check_dirs(&["dev", "examples/app"], Some(root_flake), &sub_flakes),
            vec![".".to_owned(), "examples/app".to_owned()]
        );

        // Without a root flake.nix, sub-flakes are never redirected to `.`.
        assert_eq!(
            resolve_check_dirs(&["dev"], None, &sub_flakes),
            vec!["dev".to_owned()]
        );
    }

    #[test]
    fn detects_empty_outputs_and_extra_inputs_flake_without_comment_or_string_false_positives() {
        assert!(has_empty_flake_outputs("{ outputs = _: { }; }"));
        assert!(has_empty_flake_outputs("{ outputs = _: {}; }"));
        assert!(has_empty_flake_outputs("{ outputs = { ... }: { }; }"));
        assert!(has_empty_flake_outputs(
            "{ outputs = inputs@{ self, ... }:\n  {\n  }; }"
        ));
        assert!(has_empty_flake_outputs(
            "{ outputs = { self, ... }@inputs: { }; }"
        ));
        assert!(!has_empty_flake_outputs(
            r#"{ description = "outputs = _: { };"; outputs = { self }: { checks = {}; }; }"#
        ));
        assert!(!has_empty_flake_outputs(
            "# outputs = _: { };\n{ outputs = inputs: flake-parts.lib.mkFlake { inherit inputs; } {}; }"
        ));

        let root_with_comments = r#"
{
  description = "extraInputsFlake = ./fake;";
  # extraInputsFlake = ./commented;
  /* extraInputsFlake = ./block-commented; */
  partitions.dev.extraInputsFlake = ./dev;
  partitions.nested = {
    extraInputsFlake = ./sub/dev/;
  };
}
"#;
        assert!(root_references_extra_inputs_flake(
            root_with_comments,
            "dev"
        ));
        assert!(root_references_extra_inputs_flake(
            root_with_comments,
            "sub/dev"
        ));
        assert!(!root_references_extra_inputs_flake(
            root_with_comments,
            "de"
        ));
        assert!(!root_references_extra_inputs_flake(
            root_with_comments,
            "dev2"
        ));
        assert!(!root_references_extra_inputs_flake(
            root_with_comments,
            "fake"
        ));
        assert!(!root_references_extra_inputs_flake(
            root_with_comments,
            "commented"
        ));
        assert!(!root_references_extra_inputs_flake(
            root_with_comments,
            "block-commented"
        ));
    }
}
