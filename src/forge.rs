//! Live GitHub forge snapshot reader backed by `gh api`.
//!
//! Pure parsing and planning helpers are separated from the thin `ForgeApi`
//! execution boundary so snapshot collection can be tested offline with both
//! in-memory fakes and stubbed `gh` executables.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Map, Value, json};

use crate::lock;
use crate::plan::EffectivePlan;

/// Effectful boundary for GitHub REST API calls (`gh api`).
pub trait ForgeApi {
    /// Executes `gh api` with `args` and returns raw stdout on exit 0.
    fn api_raw(&self, args: &[&str]) -> Result<String, String>;

    /// Executes `gh api` with `args` and parses stdout as JSON.
    fn api_json(&self, args: &[&str]) -> Result<Value, String> {
        let raw = self.api_raw(args)?;
        let endpoint = args.first().copied().unwrap_or("");
        serde_json::from_str(&raw).map_err(|e| format!("gh api {endpoint} returned non-JSON: {e}"))
    }
}

/// Real `ForgeApi` implementation invoking `gh api` as a subprocess.
#[derive(Debug, Clone)]
pub struct GhCli {
    program: PathBuf,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
}

impl GhCli {
    /// Builds a `GhCli` that resolves `gh` from `GH_BIN` or `env["PATH"]`
    /// (falling back to `"gh"` on the process `PATH`) and forwards `env`
    /// (including `GH_TOKEN` / `GITHUB_TOKEN` when set).
    pub fn from_context(cwd: &str, env: &BTreeMap<String, String>) -> Self {
        let program = resolve_gh_program(env);
        Self {
            program,
            cwd: PathBuf::from(cwd),
            env: env.clone(),
        }
    }
}

impl ForgeApi for GhCli {
    fn api_raw(&self, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new(&self.program);
        cmd.arg("api").args(args);
        if self.cwd.is_dir() {
            cmd.current_dir(&self.cwd);
        }
        cmd.envs(&self.env);

        let output = cmd
            .output()
            .map_err(|e| format!("failed to run {} api: {e}", self.program.display()))?;

        if output.status.success() {
            String::from_utf8(output.stdout).map_err(|e| format!("gh api output wasn't UTF-8: {e}"))
        } else {
            let err = String::from_utf8_lossy(&output.stderr);
            let out = String::from_utf8_lossy(&output.stdout);
            let msg = if err.trim().is_empty() {
                out.trim()
            } else {
                err.trim()
            };
            if msg.is_empty() {
                Err(format!("gh api exited {}", output.status))
            } else {
                Err(msg.to_owned())
            }
        }
    }
}

fn resolve_gh_program(env: &BTreeMap<String, String>) -> PathBuf {
    if let Some(explicit) = env.get("GH_BIN").filter(|s| !s.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(path_var) = env.get("PATH") {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join("gh");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("gh")
}

// ---------------------------------------------------------------------------
// Pure URL encoding and response parsing
// ---------------------------------------------------------------------------

/// Percent-encodes a single URL path segment (RFC 3986 unreserved characters
/// are preserved).
pub fn encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Percent-encodes each `/`-separated segment of a path or Git ref name.
pub fn encode_path(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// Extracts the commit SHA from a GitHub `GET /repos/{owner}/{repo}/commits/{ref}`
/// JSON response.
pub fn parse_commit_sha(commit_json: &Value) -> Result<String, String> {
    commit_json
        .get("sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "commit response lacked a sha string".to_owned())
}

/// Extracts every directory holding a `flake.lock` blob from a GitHub recursive
/// git tree JSON response (`GET /repos/{owner}/{repo}/git/trees/{sha}?recursive=1`).
///
/// Root `flake.lock` is normalized to `"."`; nested paths drop `"/flake.lock"`.
pub fn parse_lock_dirs(tree_json: &Value) -> Vec<String> {
    let Some(entries) = tree_json.get("tree").and_then(Value::as_array) else {
        return Vec::new();
    };
    let dirs: BTreeSet<String> = entries
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("blob"))
        .filter_map(|item| item.get("path").and_then(Value::as_str))
        .filter_map(|path| {
            if path == "flake.lock" {
                Some(".".to_owned())
            } else {
                path.strip_suffix("/flake.lock").map(str::to_owned)
            }
        })
        .collect();
    dirs.into_iter().collect()
}

/// Extracts deduplicated changed file paths (including `previous_filename` for
/// renames) from a GitHub compare JSON response
/// (`GET /repos/{owner}/{repo}/compare/{base}...{head}`).
pub fn parse_compare_files(compare_json: &Value) -> Vec<String> {
    let Some(files) = compare_json.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for file in files {
        for key in ["filename", "previous_filename"] {
            if let Some(name) = file.get(key).and_then(Value::as_str)
                && seen.insert(name.to_owned())
            {
                out.push(name.to_owned());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Direct edge input analysis for extra refs and compares
// ---------------------------------------------------------------------------

/// A direct flake input across the collected snapshot repositories that maps
/// to an in-scope edge repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectEdgeInput {
    pub consumer: String,
    pub dir: String,
    pub repository: String,
    pub renamed_from: Option<String>,
    pub git_ref: Option<String>,
    pub input_dir: String,
    pub pinned: bool,
    pub locked: Option<String>,
}

/// A unique `(repository, base, head)` compare request needed by the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareSpec {
    pub repository: String,
    pub renamed_from: Option<String>,
    pub base: String,
    pub head: String,
}

fn is_active_edge(plan: &EffectivePlan, input: &DirectEdgeInput) -> bool {
    let is_self = plan.self_inputs_ignore()
        && input.repository.eq_ignore_ascii_case(&input.consumer)
        && input.input_dir == input.dir;
    !(is_self || plan.ignored_path(&input.input_dir) || input.pinned)
}

/// Collects every direct input from `repos_map` that `plan.edge_repository`
/// accepts.
pub fn collect_direct_edge_inputs(
    plan: &EffectivePlan,
    repos_map: &Map<String, Value>,
) -> Vec<DirectEdgeInput> {
    let mut out = Vec::new();
    for (consumer, entry) in repos_map {
        let Some(flakes) = entry.get("flakes").and_then(Value::as_object) else {
            continue;
        };
        for (dir, lock_data) in flakes {
            for direct in lock::direct_inputs(lock_data) {
                let Some(fref) = lock::reference(direct.node) else {
                    continue;
                };
                let Some(edge) = plan.edge_repository(&fref.ref_type, &fref.repository) else {
                    continue;
                };
                out.push(DirectEdgeInput {
                    consumer: consumer.clone(),
                    dir: dir.clone(),
                    repository: edge.repository,
                    renamed_from: edge.renamed_from,
                    git_ref: fref.git_ref,
                    input_dir: fref.dir,
                    pinned: lock::pinned_rev(direct.node).is_some(),
                    locked: lock::locked_rev(direct.node).map(str::to_owned),
                });
            }
        }
    }
    out
}

/// Returns the deduplicated `(repository, ref)` pairs for non-default refs
/// named by active direct edge inputs.
pub fn collect_other_refs(
    plan: &EffectivePlan,
    inputs: &[DirectEdgeInput],
) -> Vec<(String, String)> {
    let refs: BTreeSet<(String, String)> = inputs
        .iter()
        .filter(|input| is_active_edge(plan, input))
        .filter_map(|input| {
            let git_ref = input.git_ref.as_deref()?;
            let default_branch = plan.default_branch(&input.repository);
            if default_branch.as_deref() == Some(git_ref) {
                None
            } else {
                Some((input.repository.clone(), git_ref.to_owned()))
            }
        })
        .collect();
    refs.into_iter().collect()
}

/// Returns the deduplicated compare requests from each active input's locked
/// revision to its resolved target tip.
pub fn collect_compare_specs(
    plan: &EffectivePlan,
    repos_map: &Map<String, Value>,
    inputs: &[DirectEdgeInput],
) -> Vec<CompareSpec> {
    let mut unique: BTreeMap<(String, String, String), CompareSpec> = BTreeMap::new();
    for input in inputs {
        if !is_active_edge(plan, input) {
            continue;
        }
        let Some(locked) = input.locked.as_deref() else {
            continue;
        };
        let default_branch = plan.default_branch(&input.repository);
        let other_ref = input
            .git_ref
            .as_deref()
            .filter(|r| default_branch.as_deref() != Some(*r));
        let entry = repos_map
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&input.repository))
            .map(|(_, v)| v);
        let tip = if let Some(oref) = other_ref {
            entry
                .and_then(|e| e.get("refs"))
                .and_then(|r| r.get(oref))
                .and_then(Value::as_str)
        } else {
            entry.and_then(|e| e.get("tip")).and_then(Value::as_str)
        };
        let Some(tip) = tip else {
            continue;
        };
        if locked == tip {
            continue;
        }
        let key = (
            input.repository.to_ascii_lowercase(),
            locked.to_owned(),
            tip.to_owned(),
        );
        unique.entry(key).or_insert_with(|| CompareSpec {
            repository: input.repository.clone(),
            renamed_from: input.renamed_from.clone(),
            base: locked.to_owned(),
            head: tip.to_owned(),
        });
    }
    unique.into_values().collect()
}

// ---------------------------------------------------------------------------
// Snapshot collection
// ---------------------------------------------------------------------------

fn is_empty_repository_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("git repository is empty")
}

fn read_tip_optional(
    api: &dyn ForgeApi,
    repo: &str,
    git_ref: &str,
) -> Result<Option<String>, String> {
    let endpoint = format!("repos/{repo}/commits/{}", encode_path(git_ref));
    let json = match api.api_json(&[&endpoint]) {
        Ok(json) => json,
        Err(e) if is_empty_repository_error(&e) => return Ok(None),
        Err(e) => return Err(format!("could not read tip of {repo} at {git_ref}: {e}")),
    };
    parse_commit_sha(&json)
        .map(Some)
        .map_err(|e| format!("could not read tip of {repo} at {git_ref}: {e}"))
}

fn read_tip(api: &dyn ForgeApi, repo: &str, git_ref: &str) -> Result<String, String> {
    let endpoint = format!("repos/{repo}/commits/{}", encode_path(git_ref));
    let json = api
        .api_json(&[&endpoint])
        .map_err(|e| format!("could not read tip of {repo} at {git_ref}: {e}"))?;
    parse_commit_sha(&json).map_err(|e| format!("could not read tip of {repo} at {git_ref}: {e}"))
}

fn discover_lock_dirs(api: &dyn ForgeApi, repo: &str, tip: &str) -> Result<Vec<String>, String> {
    let endpoint = format!("repos/{repo}/git/trees/{tip}?recursive=1");
    let json = api
        .api_json(&[&endpoint])
        .map_err(|e| format!("could not read tree of {repo} at {tip}: {e}"))?;
    Ok(parse_lock_dirs(&json))
}

fn read_lock(api: &dyn ForgeApi, repo: &str, tip: &str, dir: &str) -> Result<Value, String> {
    let path = if dir == "." {
        "flake.lock".to_owned()
    } else {
        format!("{dir}/flake.lock")
    };
    let endpoint = format!("repos/{repo}/contents/{}?ref={tip}", encode_path(&path));
    let raw = api
        .api_raw(&[
            &endpoint,
            "--header",
            "Accept: application/vnd.github.raw+json",
        ])
        .map_err(|e| format!("could not read {path} of {repo} at {tip}: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("{path} of {repo} at {tip} isn't JSON: {e}"))
}

fn compare_files(
    api: &dyn ForgeApi,
    repo: &str,
    base: &str,
    head: &str,
) -> Result<Vec<String>, String> {
    let endpoint = format!("repos/{repo}/compare/{base}...{head}");
    let json = api.api_json(&[&endpoint])?;
    Ok(parse_compare_files(&json))
}

/// Collects a live forge snapshot for every manifest repository in `plan` using
/// the supplied `ForgeApi`.
///
/// 1. Reads each manifest repository's default-branch `tip` SHA, discovers all
///    `flake.lock` files in the tree at `tip` (so `steps::changes_flake` knows
///    every flake directory), and decodes each `flake.lock` JSON.
/// 2. Reads any non-default `ref` named by a direct edge input (leaving an
///    unresolved ref absent so `steps::derive_steps` reports it by input).
/// 3. Reads changed file lists for each compare from a locked revision to its
///    resolved target tip (falling back to `renamed_from` or an empty file list
///    when a renamed repository shares no git history).
pub fn take_snapshot_with(plan: &EffectivePlan, api: &dyn ForgeApi) -> Result<Value, String> {
    let manifest = plan.manifest();
    let mut repos: Vec<(String, String)> = manifest
        .into_iter()
        .map(|(repo, entry)| (repo, entry.default_branch))
        .collect();
    repos.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });

    // 1. Read each repository's tip, tree, and flake.lock files.
    let mut repos_map = Map::new();
    for (repo, default_branch) in &repos {
        let Some(tip) = read_tip_optional(api, repo, default_branch)? else {
            repos_map.insert(
                repo.clone(),
                json!({
                    "tip": "",
                    "flakes": {},
                }),
            );
            continue;
        };
        let mut dirs: BTreeSet<String> = discover_lock_dirs(api, repo, &tip)?.into_iter().collect();
        for extra_dir in plan.extra_locks(repo) {
            dirs.insert(extra_dir);
        }
        let mut flakes_map = Map::new();
        for dir in &dirs {
            let lock_json = read_lock(api, repo, &tip, dir)?;
            flakes_map.insert(dir.clone(), lock_json);
        }
        repos_map.insert(
            repo.clone(),
            json!({
                "tip": tip,
                "flakes": Value::Object(flakes_map),
            }),
        );
    }

    let inputs = collect_direct_edge_inputs(plan, &repos_map);

    // 2. Read any non-default ref an edge input names.
    for (repo, git_ref) in collect_other_refs(plan, &inputs) {
        if let Ok(sha) = read_tip(api, &repo, &git_ref)
            && let Some(entry) = repos_map.get_mut(&repo).and_then(Value::as_object_mut)
        {
            let refs = entry
                .entry("refs".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(refs_obj) = refs.as_object_mut() {
                refs_obj.insert(git_ref, Value::String(sha));
            }
        }
    }

    // 3. Read compares from each locked rev to its target tip.
    let mut compares = Vec::new();
    for spec in collect_compare_specs(plan, &repos_map, &inputs) {
        match compare_files(api, &spec.repository, &spec.base, &spec.head) {
            Ok(files) => {
                compares.push(json!({
                    "repository": spec.repository,
                    "base": spec.base,
                    "head": spec.head,
                    "files": files,
                }));
            }
            Err(_) => {
                if let Some(ref old_repo) = spec.renamed_from {
                    match compare_files(api, old_repo, &spec.base, &spec.head) {
                        Ok(files) => {
                            compares.push(json!({
                                "repository": old_repo,
                                "base": spec.base,
                                "head": spec.head,
                                "files": files,
                            }));
                        }
                        Err(_) => {
                            compares.push(json!({
                                "repository": spec.repository,
                                "base": spec.base,
                                "head": spec.head,
                                "files": [],
                            }));
                        }
                    }
                }
            }
        }
    }

    Ok(json!({
        "repositories": Value::Object(repos_map),
        "compares": Value::Array(compares),
    }))
}

/// Fetches a live forge snapshot via `gh api` using the provided CLI context.
pub fn take_snapshot(
    plan: &EffectivePlan,
    cwd: &str,
    env: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let gh = GhCli::from_context(cwd, env);
    take_snapshot_with(plan, &gh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_path_percent_encodes_special_chars_and_preserves_slashes() {
        assert_eq!(encode_path("main"), "main");
        assert_eq!(encode_path("release/v1.0"), "release/v1.0");
        assert_eq!(encode_path("feat/my branch+1"), "feat/my%20branch%2B1");
        assert_eq!(encode_path("sub dir/flake.lock"), "sub%20dir/flake.lock");
    }

    #[test]
    fn parse_lock_dirs_finds_root_and_nested_locks_only() {
        let tree = json!({
            "tree": [
                { "path": "flake.lock", "type": "blob" },
                { "path": "flake.nix", "type": "blob" },
                { "path": "skills-devshell", "type": "tree" },
                { "path": "skills-devshell/flake.lock", "type": "blob" },
                { "path": "nested/sub/flake.lock", "type": "blob" },
                { "path": "not-a-flake.lock", "type": "blob" },
                { "path": "dir-named/flake.lock", "type": "tree" }
            ]
        });
        assert_eq!(
            parse_lock_dirs(&tree),
            vec![
                ".".to_owned(),
                "nested/sub".to_owned(),
                "skills-devshell".to_owned(),
            ]
        );
    }

    #[test]
    fn parse_compare_files_includes_renames_and_deduplicates() {
        let compare = json!({
            "files": [
                { "filename": "src/lib.rs" },
                { "filename": "src/new.rs", "previous_filename": "src/old.rs" },
                { "filename": "src/lib.rs" }
            ]
        });
        assert_eq!(
            parse_compare_files(&compare),
            vec![
                "src/lib.rs".to_owned(),
                "src/new.rs".to_owned(),
                "src/old.rs".to_owned(),
            ]
        );
    }

    #[test]
    fn parse_commit_sha_rejects_missing_or_empty_sha() {
        assert_eq!(
            parse_commit_sha(&json!({ "sha": "abc123" })),
            Ok("abc123".to_owned())
        );
        assert!(parse_commit_sha(&json!({ "sha": "" })).is_err());
        assert!(parse_commit_sha(&json!({})).is_err());
    }

    #[test]
    fn is_empty_repository_error_detects_github_409_message() {
        assert!(is_empty_repository_error(
            "gh: Git Repository is empty. (HTTP 409)"
        ));
        assert!(!is_empty_repository_error("gh: Not Found (HTTP 404)"));
    }
}
