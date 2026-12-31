//! Synchronizes Clojure `deps.edn` and `deps-lock.json` Git dependencies in
//! lockstep with bumped GitHub inputs in `flake.lock`.
//!
//! Pure core functions diff `flake.lock` JSON, normalize GitHub repository
//! coordinates (explicit `:git/url` including SCP syntax and inferred
//! `io.github.<owner>/<repo>` symbols), and update `deps-lock.json`
//! `git-deps[].{rev,hash}` via `serde_json`. The thin shell delegates round-trip
//! comment-preserving `deps.edn` AST rewriting to the standalone Babashka
//! script `scripts/sync-clj-git-deps.bb` (`rewrite-clj.zip`) and invokes
//! `deps-lock` when upstream `deps.edn` changed (falling back cleanly to
//! offline JSON sync when unavailable or failing).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::ser::Formatter;
use serde_json::{Value, json};

use crate::flake_ref;
use crate::lock;

const SYNC_SCRIPT_ENV: &str = "NIX_FLAKE_BUMP_CASCADE_SYNC_CLJ_SCRIPT";
const SYNC_SCRIPT_REL_SHARE: &str = "../share/nix-flake-bump-cascade/sync-clj-git-deps.bb";
const SYNC_SCRIPT_REL_SRC: &str = "scripts/sync-clj-git-deps.bb";
const GITHUB_HOST: &str = "github.com";

/// A direct GitHub flake input whose locked revision or `narHash` changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpedInput {
    pub repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_rev: Option<String>,
    pub new_rev: String,
    #[serde(rename = "narHash")]
    pub nar_hash: String,
}

/// One `:git/sha` rewrite reported by `scripts/sync-clj-git-deps.bb`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepsEdnUpdate {
    pub lib: String,
    pub repository: String,
    pub old_sha: String,
    pub new_sha: String,
}

/// Result returned by `scripts/sync-clj-git-deps.bb`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepsEdnSyncResult {
    pub changed: bool,
    pub updated: Vec<DepsEdnUpdate>,
}

/// Summary of pure `deps-lock.json` `git-deps` synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepsLockSyncResult {
    pub changed: bool,
    pub updated_repos: Vec<String>,
}

/// Summary of synchronizing Clojure dependency files for one flake directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClojureSyncResult {
    /// Worktree-relative forward-slash paths of modified files to stage.
    pub modified_files: Vec<String>,
    /// Human-readable log appended to the step's `update` phase log.
    pub log: String,
}

impl ClojureSyncResult {
    /// Returns an empty no-op synchronization result.
    #[must_use]
    pub fn noop() -> Self {
        Self::default()
    }
}

/// Machine-readable JSON summary printed by the `sync-clojure-deps` CLI subcommand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectClojureSyncReport {
    pub changed: bool,
    pub deps_edn_changed: bool,
    pub deps_lock_changed: bool,
    pub updated: Vec<DepsEdnUpdate>,
    pub updated_lock_repos: Vec<String>,
}

/// Full outcome returned by [`sync_project_clojure_deps`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectClojureSyncOutcome {
    pub report: ProjectClojureSyncReport,
    pub modified_files: Vec<String>,
    pub log: String,
    pub warnings: Vec<String>,
}

impl ProjectClojureSyncOutcome {
    /// Returns an empty no-op project sync outcome.
    #[must_use]
    pub fn noop() -> Self {
        Self::default()
    }
}

fn locked_nar_hash(node: &Value) -> Option<&str> {
    node.get("locked")?.get("narHash")?.as_str()
}

fn normalize_owner_repo(owner: &str, raw_repo: &str) -> Option<String> {
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if owner.is_empty() || repo.is_empty() || owner.contains('/') || repo.contains('/') {
        return None;
    }
    Some(format!(
        "{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

fn parse_scp_github_repo(raw_url: &str) -> Option<String> {
    let (user_host, path) = raw_url.split_once(':')?;
    if user_host.contains('/') || user_host.is_empty() {
        return None;
    }
    let host = user_host
        .split_once('@')
        .map_or(user_host, |(_, after_at)| after_at);
    if !host.eq_ignore_ascii_case(GITHUB_HOST) {
        return None;
    }
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let (owner, repo) = trimmed.split_once('/')?;
    normalize_owner_repo(owner, repo)
}

/// Parses a Git URL pointing at GitHub (including SCP-style
/// `git@github.com:owner/repo(.git)` and standard URL schemes handled by
/// [`flake_ref::parse_git_url`]) into a lowercased `owner/repo` string.
pub fn parse_github_repo_from_git_url(raw_url: &str) -> Option<String> {
    if let Some(parsed) = flake_ref::parse_git_url(raw_url) {
        return Some(parsed.repository.to_ascii_lowercase());
    }
    parse_scp_github_repo(raw_url)
}

/// Infers a lowercased `owner/repo` string from an `io.github.<owner>/<repo>`
/// Clojure library coordinate symbol, returning `None` otherwise.
pub fn parse_github_repo_from_lib(lib: &str) -> Option<String> {
    let (ns, repo) = lib.split_once('/')?;
    let owner = ns.strip_prefix("io.github.")?;
    normalize_owner_repo(owner, repo)
}

/// Returns direct GitHub flake inputs whose `locked.rev` or `locked.narHash`
/// changed (or were newly added) between `before_lock` and `after_lock`.
///
/// The returned map is keyed by lowercased `owner/repo`.
pub fn bumped_github_inputs(
    before_lock: &Value,
    after_lock: &Value,
) -> BTreeMap<String, BumpedInput> {
    let before_by_name: BTreeMap<String, &Value> = lock::direct_inputs(before_lock)
        .into_iter()
        .map(|d| (d.name, d.node))
        .collect();

    let mut bumped: BTreeMap<String, BumpedInput> = BTreeMap::new();
    for after_inp in lock::direct_inputs(after_lock) {
        let Some(flake_ref) = lock::reference(after_inp.node) else {
            continue;
        };
        let Some(new_rev) = lock::locked_rev(after_inp.node) else {
            continue;
        };
        let Some(nar_hash) = locked_nar_hash(after_inp.node) else {
            continue;
        };
        let before_node = before_by_name.get(&after_inp.name).copied();
        let old_rev = before_node.and_then(lock::locked_rev);
        let old_hash = before_node.and_then(locked_nar_hash);
        if before_node.is_some() && old_rev == Some(new_rev) && old_hash == Some(nar_hash) {
            continue;
        }
        let repo_key = flake_ref.repository.to_ascii_lowercase();
        let entry = BumpedInput {
            repository: repo_key.clone(),
            old_rev: old_rev.map(str::to_owned),
            new_rev: new_rev.to_owned(),
            nar_hash: nar_hash.to_owned(),
        };
        match bumped.get(&repo_key) {
            None => {
                bumped.insert(repo_key, entry);
            }
            Some(existing) => {
                let existing_rev_changed = existing.old_rev.as_deref() != Some(&existing.new_rev);
                let current_rev_changed = entry.old_rev.as_deref() != Some(&entry.new_rev);
                if !existing_rev_changed && current_rev_changed {
                    bumped.insert(repo_key, entry);
                }
            }
        }
    }
    bumped
}

/// Returns every direct GitHub flake input in `after_lock` as a sync candidate
/// (with `old_rev: None`), keyed by lowercased `owner/repo`.
pub fn all_github_inputs(after_lock: &Value) -> BTreeMap<String, BumpedInput> {
    bumped_github_inputs(&json!({}), after_lock)
}

/// Parses optional previous `flake.lock` JSON text, treating empty or
/// whitespace-only input cleanly as no prior lock (`Ok(None)`).
pub fn parse_optional_before_lock(raw: &str) -> Result<Option<Value>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("before-lock isn't valid JSON: {e}"))?;
    if !val.is_object() {
        return Err("before-lock JSON root value must be an object".to_owned());
    }
    Ok(Some(val))
}

/// Synchronizes `git-deps[].{rev,hash}` entries in a `clj-nix` `deps-lock.json`
/// document against `updates`, preserving every other field verbatim.
pub fn sync_deps_lock_json(
    lock_json: &Value,
    updates: &BTreeMap<String, BumpedInput>,
) -> Result<(Value, DepsLockSyncResult), String> {
    if updates.is_empty() {
        return Ok((
            lock_json.clone(),
            DepsLockSyncResult {
                changed: false,
                updated_repos: Vec::new(),
            },
        ));
    }
    let Some(root_obj) = lock_json.as_object() else {
        return Err("deps-lock.json root value must be a JSON object".to_owned());
    };
    let mut updated_obj = root_obj.clone();
    let mut changed = false;
    let mut updated_repos = BTreeSet::new();

    if let Some(git_deps) = updated_obj.get_mut("git-deps")
        && let Some(items) = git_deps.as_array_mut()
    {
        for item in items.iter_mut() {
            let Some(entry) = item.as_object_mut() else {
                continue;
            };
            let repo = match entry.get("url").and_then(Value::as_str) {
                Some(url) => parse_github_repo_from_git_url(url),
                None => entry
                    .get("lib")
                    .and_then(Value::as_str)
                    .and_then(parse_github_repo_from_lib),
            };
            let Some(repo_key) = repo else {
                continue;
            };
            let Some(bumped) = updates.get(&repo_key) else {
                continue;
            };
            let mut entry_changed = false;
            if entry.get("rev").and_then(Value::as_str) != Some(bumped.new_rev.as_str()) {
                entry.insert("rev".to_owned(), Value::String(bumped.new_rev.clone()));
                entry_changed = true;
            }
            if entry.get("hash").and_then(Value::as_str) != Some(bumped.nar_hash.as_str()) {
                entry.insert("hash".to_owned(), Value::String(bumped.nar_hash.clone()));
                entry_changed = true;
            }
            if entry_changed {
                changed = true;
                updated_repos.insert(repo_key);
            }
        }
    }

    Ok((
        Value::Object(updated_obj),
        DepsLockSyncResult {
            changed,
            updated_repos: updated_repos.into_iter().collect(),
        },
    ))
}

fn matched_repos_in_deps_lock(
    lock_json: &Value,
    updates: &BTreeMap<String, BumpedInput>,
) -> BTreeSet<String> {
    let mut matched = BTreeSet::new();
    let Some(items) = lock_json.get("git-deps").and_then(Value::as_array) else {
        return matched;
    };
    for item in items {
        let Some(entry) = item.as_object() else {
            continue;
        };
        let repo = match entry.get("url").and_then(Value::as_str) {
            Some(url) => parse_github_repo_from_git_url(url),
            None => entry
                .get("lib")
                .and_then(Value::as_str)
                .and_then(parse_github_repo_from_lib),
        };
        if let Some(repo_key) = repo
            && updates.contains_key(&repo_key)
        {
            matched.insert(repo_key);
        }
    }
    matched
}

fn relative_forward_slash(worktree: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(worktree).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn find_in_path(bin: &str, child_env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let path_var = child_env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Locates the standalone `scripts/sync-clj-git-deps.bb` script.
///
/// Lookup order:
/// 1. `NIX_FLAKE_BUMP_CASCADE_SYNC_CLJ_SCRIPT` (in `child_env`, then process env)
/// 2. `<exe-dir>/../share/nix-flake-bump-cascade/sync-clj-git-deps.bb`
/// 3. `$CARGO_MANIFEST_DIR/scripts/sync-clj-git-deps.bb` (for test/dev runs)
pub fn resolve_sync_script_path(child_env: &BTreeMap<String, String>) -> Result<PathBuf, String> {
    if let Some(explicit) = child_env.get(SYNC_SCRIPT_ENV) {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "{SYNC_SCRIPT_ENV} points to missing script: {}",
            path.display()
        ));
    }
    if let Some(explicit) = std::env::var_os(SYNC_SCRIPT_ENV) {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "{SYNC_SCRIPT_ENV} points to missing script: {}",
            path.display()
        ));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let installed = parent.join(SYNC_SCRIPT_REL_SHARE);
        if installed.is_file() {
            return Ok(installed);
        }
    }
    if let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") {
        let local = PathBuf::from(manifest_dir).join(SYNC_SCRIPT_REL_SRC);
        if local.is_file() {
            return Ok(local);
        }
    }
    Err(format!(
        "could not locate {SYNC_SCRIPT_REL_SRC}; set {SYNC_SCRIPT_ENV} or install it alongside the binary"
    ))
}

/// Runs `bb scripts/sync-clj-git-deps.bb <deps_edn>` to rewrite matching
/// `:git/sha` values round-trip while preserving comments and formatting.
pub fn run_deps_edn_sync(
    deps_edn: &Path,
    updates: &BTreeMap<String, BumpedInput>,
    child_env: &BTreeMap<String, String>,
) -> Result<DepsEdnSyncResult, String> {
    let script = resolve_sync_script_path(child_env)?;
    let payload_obj: serde_json::Map<String, Value> = updates
        .iter()
        .map(|(repo, input)| {
            (
                repo.clone(),
                json!({
                    "rev": input.new_rev,
                    "narHash": input.nar_hash,
                }),
            )
        })
        .collect();
    let payload = serde_json::to_vec(&Value::Object(payload_obj))
        .map_err(|e| format!("failed to serialize Clojure dep updates: {e}"))?;

    let mut cmd = Command::new("bb");
    cmd.arg(&script)
        .arg(deps_edn)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !child_env.is_empty() {
        cmd.envs(child_env);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn bb {}: {e}", script.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&payload)
            .map_err(|e| format!("failed to write updates to bb stdin: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait for bb: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "sync-clj-git-deps.bb exited {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| {
        format!(
            "failed to parse sync-clj-git-deps.bb JSON output: {e} (stdout: {})",
            String::from_utf8_lossy(&output.stdout).trim()
        )
    })
}

fn upstream_deps_edn_changed(input: &BumpedInput, child_env: &BTreeMap<String, String>) -> bool {
    let Some(ref old_rev) = input.old_rev else {
        return false;
    };
    let endpoint = format!(
        "repos/{}/compare/{old_rev}...{}",
        input.repository, input.new_rev
    );
    let mut cmd = Command::new("gh");
    cmd.args([
        "api",
        &endpoint,
        "--jq",
        r#"[.files[]?.filename] | any(. == "deps.edn")"#,
    ]);
    if !child_env.is_empty() {
        cmd.envs(child_env);
    }
    let Ok(output) = cmd.output() else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    String::from_utf8_lossy(&output.stdout).trim() == "true"
}

fn run_deps_lock_cmd(flake_dir: &Path, child_env: &BTreeMap<String, String>) -> Result<(), String> {
    let mut cmd = Command::new("deps-lock");
    cmd.current_dir(flake_dir);
    if !child_env.is_empty() {
        cmd.envs(child_env);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run deps-lock: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Err(format!(
            "deps-lock exited {}: {}",
            output.status,
            combined.trim()
        ))
    }
}

/// Custom `serde_json` formatter matching `clj-nix` `deps-lock` output:
/// 2-space indentation for non-empty arrays/objects and compact `[]` / `{}`
/// for empty collections.
struct CompactEmptyPrettyFormatter {
    current_indent: usize,
    has_value: bool,
}

impl CompactEmptyPrettyFormatter {
    const INDENT: &'static [u8] = b"  ";

    fn new() -> Self {
        Self {
            current_indent: 0,
            has_value: false,
        }
    }

    fn write_indent<W: Write + ?Sized>(&self, writer: &mut W) -> io::Result<()> {
        for _ in 0..self.current_indent {
            writer.write_all(Self::INDENT)?;
        }
        Ok(())
    }
}

impl Formatter for CompactEmptyPrettyFormatter {
    fn begin_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.current_indent += 1;
        self.has_value = false;
        writer.write_all(b"[")
    }

    fn end_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.current_indent = self.current_indent.saturating_sub(1);
        if self.has_value {
            writer.write_all(b"\n")?;
            self.write_indent(writer)?;
        }
        writer.write_all(b"]")
    }

    fn begin_array_value<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        writer.write_all(if first { b"\n" } else { b",\n" })?;
        self.write_indent(writer)
    }

    fn end_array_value<W: Write + ?Sized>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }

    fn begin_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.current_indent += 1;
        self.has_value = false;
        writer.write_all(b"{")
    }

    fn end_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.current_indent = self.current_indent.saturating_sub(1);
        if self.has_value {
            writer.write_all(b"\n")?;
            self.write_indent(writer)?;
        }
        writer.write_all(b"}")
    }

    fn begin_object_key<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        writer.write_all(if first { b"\n" } else { b",\n" })?;
        self.write_indent(writer)
    }

    fn begin_object_value<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn end_object_value<W: Write + ?Sized>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }
}

/// Formats a `deps-lock.json` JSON value with 2-space indentation, compact
/// `[]` / `{}` empty collections, and a trailing newline.
pub fn format_deps_lock_json(value: &Value) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut buf, CompactEmptyPrettyFormatter::new());
    value
        .serialize(&mut serializer)
        .map_err(|e| format!("failed to serialize deps-lock.json: {e}"))?;
    buf.push(b'\n');
    String::from_utf8(buf).map_err(|e| format!("deps-lock.json output was not UTF-8: {e}"))
}

fn write_deps_lock_json(path: &Path, value: &Value) -> Result<(), String> {
    let rendered = format_deps_lock_json(value)
        .map_err(|e| format!("failed to serialize {}: {e}", path.display()))?;
    fs::write(path, rendered).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn sync_clojure_deps_with_updates(
    worktree: &Path,
    project_dir: &Path,
    updates: &BTreeMap<String, BumpedInput>,
    child_env: &BTreeMap<String, String>,
) -> Result<ProjectClojureSyncOutcome, String> {
    let deps_edn_path = project_dir.join("deps.edn");
    if !deps_edn_path.is_file() || updates.is_empty() {
        return Ok(ProjectClojureSyncOutcome::noop());
    }

    let mut modified_files: BTreeSet<String> = BTreeSet::new();
    let mut log = String::new();
    let mut warnings = Vec::new();

    let edn_res = run_deps_edn_sync(&deps_edn_path, updates, child_env)?;
    let mut matched_repos: BTreeSet<String> = BTreeSet::new();
    for upd in &edn_res.updated {
        matched_repos.insert(upd.repository.clone());
        log.push_str(&format!(
            "clojure-sync: updated {} ({}) {}: {} -> {}\n",
            relative_forward_slash(worktree, &deps_edn_path),
            upd.lib,
            upd.repository,
            upd.old_sha,
            upd.new_sha
        ));
    }
    if edn_res.changed {
        modified_files.insert(relative_forward_slash(worktree, &deps_edn_path));
    }

    let mut deps_lock_changed = false;
    let mut updated_lock_repos = Vec::new();

    let deps_lock_path = project_dir.join("deps-lock.json");
    if deps_lock_path.is_file() {
        let original_bytes = fs::read_to_string(&deps_lock_path)
            .map_err(|e| format!("failed to read {}: {e}", deps_lock_path.display()))?;
        let lock_val: Value = serde_json::from_str(&original_bytes)
            .map_err(|e| format!("failed to parse {}: {e}", deps_lock_path.display()))?;
        matched_repos.extend(matched_repos_in_deps_lock(&lock_val, updates));

        if !matched_repos.is_empty() {
            let mut ran_deps_lock = false;
            if find_in_path("deps-lock", child_env).is_some() {
                let upstream_changed = matched_repos.iter().any(|repo| {
                    updates
                        .get(repo)
                        .is_some_and(|inp| upstream_deps_edn_changed(inp, child_env))
                });
                if upstream_changed {
                    match run_deps_lock_cmd(project_dir, child_env) {
                        Ok(()) => {
                            ran_deps_lock = true;
                            modified_files
                                .insert(relative_forward_slash(worktree, &deps_lock_path));
                            log.push_str(&format!(
                                "clojure-sync: refreshed {} via deps-lock\n",
                                relative_forward_slash(worktree, &deps_lock_path)
                            ));
                        }
                        Err(err) => {
                            let msg = format!(
                                "clojure-sync: deps-lock failed ({err}); falling back to offline JSON sync"
                            );
                            log.push_str(&msg);
                            log.push('\n');
                            warnings.push(msg);
                        }
                    }
                }
            }

            let current_val = if ran_deps_lock {
                let refreshed = fs::read_to_string(&deps_lock_path)
                    .map_err(|e| format!("failed to read {}: {e}", deps_lock_path.display()))?;
                serde_json::from_str(&refreshed)
                    .map_err(|e| format!("failed to parse {}: {e}", deps_lock_path.display()))?
            } else {
                lock_val
            };

            let (synced_val, sync_res) = sync_deps_lock_json(&current_val, updates)?;
            if sync_res.changed {
                write_deps_lock_json(&deps_lock_path, &synced_val)?;
                modified_files.insert(relative_forward_slash(worktree, &deps_lock_path));
                log.push_str(&format!(
                    "clojure-sync: synchronized {} git-deps ({})\n",
                    relative_forward_slash(worktree, &deps_lock_path),
                    sync_res.updated_repos.join(", ")
                ));
            }
            deps_lock_changed = ran_deps_lock || sync_res.changed;
            updated_lock_repos = sync_res.updated_repos;
        }
    }

    let report = ProjectClojureSyncReport {
        changed: edn_res.changed || deps_lock_changed,
        deps_edn_changed: edn_res.changed,
        deps_lock_changed,
        updated: edn_res.updated,
        updated_lock_repos,
    };

    Ok(ProjectClojureSyncOutcome {
        report,
        modified_files: modified_files.into_iter().collect(),
        log,
        warnings,
    })
}

/// Synchronizes `deps.edn` and optional `deps-lock.json` inside `flake_dir`
/// against GitHub flake inputs that changed between `before_lock` and
/// `after_lock`.
///
/// Repositories without `deps.edn` or without bumped GitHub inputs are
/// zero-overhead no-ops.
pub fn sync_clojure_deps(
    worktree: &Path,
    flake_dir: &Path,
    before_lock: Option<&Value>,
    after_lock: &Value,
    child_env: &BTreeMap<String, String>,
) -> Result<ClojureSyncResult, String> {
    if !flake_dir.join("deps.edn").is_file() {
        return Ok(ClojureSyncResult::noop());
    }
    let Some(before) = before_lock else {
        return Ok(ClojureSyncResult::noop());
    };
    let bumped = bumped_github_inputs(before, after_lock);
    let outcome = sync_clojure_deps_with_updates(worktree, flake_dir, &bumped, child_env)?;
    Ok(ClojureSyncResult {
        modified_files: outcome.modified_files,
        log: outcome.log,
    })
}

/// Synchronizes `deps.edn` and optional `deps-lock.json` inside `project_dir`
/// for the standalone `sync-clojure-deps` CLI subcommand.
///
/// When `before_lock` is `Some`, only direct GitHub inputs that changed or were
/// added between `before_lock` and `after_lock` are synced; when `None`, every
/// direct GitHub input in `after_lock` is treated as a sync candidate.
pub fn sync_project_clojure_deps(
    project_dir: &Path,
    before_lock: Option<&Value>,
    after_lock: &Value,
    child_env: &BTreeMap<String, String>,
) -> Result<ProjectClojureSyncOutcome, String> {
    if !project_dir.join("deps.edn").is_file() {
        return Ok(ProjectClojureSyncOutcome::noop());
    }
    let updates = match before_lock {
        Some(before) => bumped_github_inputs(before, after_lock),
        None => all_github_inputs(after_lock),
    };
    sync_clojure_deps_with_updates(project_dir, project_dir, &updates, child_env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flake_lock_with(rev: &str, nar_hash: &str) -> Value {
        json!({
            "nodes": {
                "root": { "inputs": { "widgets": "widgets", "nixpkgs": "nixpkgs" } },
                "widgets": {
                    "original": { "type": "github", "owner": "Octo", "repo": "Widgets" },
                    "locked": {
                        "type": "github",
                        "owner": "Octo",
                        "repo": "Widgets",
                        "rev": rev,
                        "narHash": nar_hash
                    }
                },
                "nixpkgs": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs" },
                    "locked": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "rev": "9999999999999999999999999999999999999999",
                        "narHash": "sha256-NIXPKGS="
                    }
                }
            },
            "root": "root",
            "version": 7
        })
    }

    #[test]
    fn parses_github_repos_from_git_urls_and_lib_symbols() {
        for (url, expected) in [
            ("https://github.com/octo/widgets", Some("octo/widgets")),
            ("https://github.com/Octo/Widgets.git", Some("octo/widgets")),
            ("https://github.com/octo/widgets/", Some("octo/widgets")),
            ("http://github.com/octo/widgets.git", Some("octo/widgets")),
            (
                "ssh://git@github.com/octo/widgets.git",
                Some("octo/widgets"),
            ),
            (
                "git+ssh://git@github.com/octo/widgets",
                Some("octo/widgets"),
            ),
            ("git@github.com:octo/widgets.git", Some("octo/widgets")),
            ("git@GitHub.com:Octo/Widgets", Some("octo/widgets")),
            ("https://gitlab.com/octo/widgets.git", None),
            ("git@gitlab.com:octo/widgets.git", None),
            ("file:///srv/octo/widgets", None),
            ("https://github.com/octo/widgets/extra", None),
        ] {
            assert_eq!(
                parse_github_repo_from_git_url(url).as_deref(),
                expected,
                "{url}"
            );
        }

        assert_eq!(
            parse_github_repo_from_lib("io.github.Octo/Widgets").as_deref(),
            Some("octo/widgets")
        );
        assert_eq!(parse_github_repo_from_lib("org.clojure/clojure"), None);
        assert_eq!(parse_github_repo_from_lib("io.github./widgets"), None);
        assert_eq!(parse_github_repo_from_lib("io.github.octo/"), None);
    }

    #[test]
    fn detects_only_bumped_or_new_github_inputs() {
        let before = flake_lock_with("1111111111111111111111111111111111111111", "sha256-OLD=");
        let same = flake_lock_with("1111111111111111111111111111111111111111", "sha256-OLD=");
        assert!(bumped_github_inputs(&before, &same).is_empty());

        let after = flake_lock_with("2222222222222222222222222222222222222222", "sha256-NEW=");
        let bumped = bumped_github_inputs(&before, &after);
        assert_eq!(bumped.len(), 1);
        assert_eq!(
            bumped.get("octo/widgets"),
            Some(&BumpedInput {
                repository: "octo/widgets".to_owned(),
                old_rev: Some("1111111111111111111111111111111111111111".to_owned()),
                new_rev: "2222222222222222222222222222222222222222".to_owned(),
                nar_hash: "sha256-NEW=".to_owned(),
            })
        );
    }

    #[test]
    fn syncs_deps_lock_json_preserving_mvn_deps_and_other_fields() {
        let original = json!({
            "lock-version": 5,
            "git-deps": [
                {
                    "lib": "io.github.octo/widgets",
                    "url": "https://github.com/octo/widgets.git",
                    "rev": "1111111111111111111111111111111111111111",
                    "git-dir": "https/github.com/octo/widgets",
                    "hash": "sha256-OLD="
                },
                {
                    "lib": "io.github.octo/gears",
                    "rev": "3333333333333333333333333333333333333333",
                    "git-dir": "https/github.com/octo/gears",
                    "hash": "sha256-GEARS-OLD="
                }
            ],
            "mvn-deps": [
                {
                    "mvn-path": "org/clojure/clojure/1.12.0/clojure-1.12.0.jar",
                    "mvn-repo": "https://repo1.maven.org/maven2/",
                    "hash": "sha256-CLJ="
                }
            ]
        });
        let updates = BTreeMap::from([
            (
                "octo/widgets".to_owned(),
                BumpedInput {
                    repository: "octo/widgets".to_owned(),
                    old_rev: Some("1111111111111111111111111111111111111111".to_owned()),
                    new_rev: "2222222222222222222222222222222222222222".to_owned(),
                    nar_hash: "sha256-NEW=".to_owned(),
                },
            ),
            (
                "octo/gears".to_owned(),
                BumpedInput {
                    repository: "octo/gears".to_owned(),
                    old_rev: Some("3333333333333333333333333333333333333333".to_owned()),
                    new_rev: "4444444444444444444444444444444444444444".to_owned(),
                    nar_hash: "sha256-GEARS-NEW=".to_owned(),
                },
            ),
        ]);

        let synced = sync_deps_lock_json(&original, &updates);
        assert!(synced.is_ok(), "sync failed: {synced:?}");
        if let Ok((val, res)) = synced {
            assert!(res.changed);
            assert_eq!(res.updated_repos, vec!["octo/gears", "octo/widgets"]);
            assert_eq!(val.get("lock-version"), original.get("lock-version"));
            assert_eq!(val.get("mvn-deps"), original.get("mvn-deps"));
            assert_eq!(
                val.pointer("/git-deps/0/rev").and_then(Value::as_str),
                Some("2222222222222222222222222222222222222222")
            );
            assert_eq!(
                val.pointer("/git-deps/0/hash").and_then(Value::as_str),
                Some("sha256-NEW=")
            );
            assert_eq!(
                val.pointer("/git-deps/1/rev").and_then(Value::as_str),
                Some("4444444444444444444444444444444444444444")
            );
            assert_eq!(
                val.pointer("/git-deps/1/hash").and_then(Value::as_str),
                Some("sha256-GEARS-NEW=")
            );

            // Second pass is an idempotent no-op.
            let second = sync_deps_lock_json(&val, &updates);
            assert!(second.is_ok());
            if let Ok((_, res2)) = second {
                assert!(!res2.changed);
                assert!(res2.updated_repos.is_empty());
            }
        }
    }

    #[test]
    fn formats_deps_lock_json_with_compact_empty_collections_key_order_and_trailing_newline() {
        let raw = r#"{
  "lock-version": 5,
  "git-deps": [],
  "empty-meta": {},
  "mvn-deps": [
    {
      "mvn-path": "org/clojure/clojure/1.12.0/clojure-1.12.0.jar",
      "mvn-repo": "https://repo1.maven.org/maven2/",
      "hash": "sha256-CLJ=",
      "exclusions": [],
      "extra": {}
    }
  ],
  "nested-empty": [
    [],
    {}
  ]
}
"#;
        let parsed: Result<Value, _> = serde_json::from_str(raw);
        assert!(parsed.is_ok(), "parse failed: {parsed:?}");
        if let Ok(val) = parsed {
            let formatted = format_deps_lock_json(&val);
            assert_eq!(formatted, Ok(raw.to_owned()));
        }
    }

    #[test]
    fn collects_all_direct_github_inputs_and_parses_optional_before_lock() {
        let lock = flake_lock_with("2222222222222222222222222222222222222222", "sha256-NEW=");
        let all = all_github_inputs(&lock);
        assert_eq!(all.len(), 2);
        assert_eq!(
            all.get("octo/widgets"),
            Some(&BumpedInput {
                repository: "octo/widgets".to_owned(),
                old_rev: None,
                new_rev: "2222222222222222222222222222222222222222".to_owned(),
                nar_hash: "sha256-NEW=".to_owned(),
            })
        );
        assert!(all.contains_key("nixos/nixpkgs"));

        assert_eq!(parse_optional_before_lock(""), Ok(None));
        assert_eq!(parse_optional_before_lock("   \n\t "), Ok(None));
        assert_eq!(parse_optional_before_lock("{}"), Ok(Some(json!({}))));
        assert!(parse_optional_before_lock("[]").is_err());
        assert!(parse_optional_before_lock("{bad").is_err());
    }
}
