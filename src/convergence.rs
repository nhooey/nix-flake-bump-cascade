//! Reference-lock pinning and convergence auditing across Nix `flake.lock` files.
//!
//! Extracts canonical `{ (repository, ref) -> rev }` baselines from a reference
//! `flake.lock` (or explicit `--pin` overrides), checks individual locks for
//! duplicate `(owner/repo, ref)` nodes caused by missing `follows` wiring, and
//! checks locks across repositories for revision drift against the baseline.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::flake_ref;
use crate::lock;
use crate::plan;

/// A canonical external-input revision pinned from a reference lock or `--pin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferencePin {
    pub repository: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub rev: String,
}

/// Lookup table of canonical external-input pins keyed by `(repo_lower, ref)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinMap {
    entries: BTreeMap<(String, Option<String>), ReferencePin>,
}

impl PinMap {
    /// Whether no pins are configured.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of configured pins.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Inserts a pin, overwriting any previous entry with the same `(repo, ref)`.
    pub fn insert(&mut self, pin: ReferencePin) {
        let key = (pin.repository.to_ascii_lowercase(), pin.git_ref.clone());
        self.entries.insert(key, pin);
    }

    /// Merges all pins from `other` over `self`.
    pub fn extend_from(&mut self, other: PinMap) {
        for (k, v) in other.entries {
            self.entries.insert(k, v);
        }
    }

    /// Looks up a pin matching `repository` and `git_ref`, falling back to a
    /// ref-less pin `(repo_lower, None)` when present.
    pub fn lookup(&self, repository: &str, git_ref: Option<&str>) -> Option<&ReferencePin> {
        let repo_lower = repository.to_ascii_lowercase();
        if let Some(exact) = self
            .entries
            .get(&(repo_lower.clone(), git_ref.map(str::to_owned)))
        {
            return Some(exact);
        }
        if git_ref.is_some() {
            return self.entries.get(&(repo_lower, None));
        }
        None
    }

    /// Builds a `PinMap` from every reachable GitHub node in a reference `flake.lock`.
    ///
    /// Returns an error if the reference lock itself is structurally invalid or
    /// locks two different revisions for the same `(repository, ref)`.
    pub fn from_lock(lock_data: &Value) -> Result<Self, String> {
        let probs = lock::problems(lock_data);
        if !probs.is_empty() {
            return Err(format!("reference lock {}", probs.join("; ")));
        }

        let mut map = Self::default();
        let reachable = collect_reachable_nodes(lock_data);
        for (node_key, node_val) in reachable {
            let Some(fref) = lock::reference(node_val) else {
                continue;
            };
            let Some(rev) = lock::locked_rev(node_val) else {
                continue;
            };
            let map_key = (fref.repository.to_ascii_lowercase(), fref.git_ref.clone());
            if let Some(existing) = map.entries.get(&map_key) {
                if existing.rev != rev {
                    let ref_label = fref
                        .git_ref
                        .as_deref()
                        .map(|r| format!("#{r}"))
                        .unwrap_or_default();
                    return Err(format!(
                        "reference lock has conflicting revisions for {}{ref_label}: {} vs {} (node {node_key}); consolidate the reference lock first",
                        fref.repository, existing.rev, rev
                    ));
                }
            } else {
                map.entries.insert(
                    map_key,
                    ReferencePin {
                        repository: fref.repository,
                        git_ref: fref.git_ref,
                        rev: rev.to_owned(),
                    },
                );
            }
        }
        Ok(map)
    }

    /// Parses a CLI `--pin` specification of the form `owner/repo[#ref]=rev`.
    pub fn parse_override(spec: &str) -> Result<ReferencePin, String> {
        let Some((lhs, rev)) = spec.split_once('=') else {
            return Err(format!(
                "pin \"{spec}\" must have the form owner/repo[#ref]=rev"
            ));
        };
        let rev = rev.trim();
        if rev.is_empty() || rev.contains(char::is_whitespace) {
            return Err(format!("pin \"{spec}\" has an invalid revision \"{rev}\""));
        }
        let (repo, git_ref) = match lhs.split_once('#') {
            Some((r, rf)) => {
                let rf = rf.trim();
                if rf.is_empty() {
                    return Err(format!("pin \"{spec}\" has an empty ref after '#'"));
                }
                (r.trim(), Some(flake_ref::short_ref(rf)))
            }
            None => (lhs.trim(), None),
        };
        if !plan::is_repository_name(repo) {
            return Err(format!("pin \"{spec}\": \"{repo}\" isn't an owner/name"));
        }
        Ok(ReferencePin {
            repository: repo.to_owned(),
            git_ref,
            rev: rev.to_owned(),
        })
    }

    /// Builds the `github:` flake URL passed to `nix flake update --override-input`.
    pub fn override_url(repository: &str, rev: &str, dir: &str) -> String {
        if dir.is_empty() || dir == "." {
            format!("github:{repository}/{rev}")
        } else {
            format!("github:{repository}/{rev}?dir={dir}")
        }
    }
}

/// Collects every distinct node reachable from `root` in deterministic order.
fn collect_reachable_nodes(lock_data: &Value) -> Vec<(String, &Value)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for direct in lock::direct_inputs(lock_data) {
        if seen.insert(direct.key.clone()) {
            out.push((direct.key, direct.node));
        }
    }
    for trans in lock::transitive_nodes(lock_data) {
        if seen.insert(trans.key.clone())
            && let Some(n) = lock::node(lock_data, &trans.key)
        {
            out.push((trans.key, n));
        }
    }
    out
}

/// A single node entry reported inside a `DuplicateNodeFinding`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeEntry {
    pub key: String,
    pub locked: Option<String>,
}

/// Two or more distinct nodes in one `flake.lock` pointing at the same
/// `(owner/repo, ref)` — usually caused by a missing `follows` declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateNodeFinding {
    pub repository: String,
    pub dir: String,
    pub target_repo: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub nodes: Vec<NodeEntry>,
}

/// A lock node whose locked revision differs from the reference `PinMap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftFinding {
    pub repository: String,
    pub dir: String,
    pub node_key: String,
    pub target_repo: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub locked: Option<String>,
    pub expected: String,
}

fn short_rev(rev: &str) -> String {
    rev.chars().take(12).collect()
}

/// An allowlist rule exempting intentional input pins (such as Crane/Rust
/// `buildDepsOnly` cache-alignment `nixpkgs`/`crane` pins) from `audit`
/// intra-lock duplicate and reference pin drift findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditAllowEntry {
    /// Optional consumer repository (`owner/name`, case-insensitive).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Optional flake directory relative to the repository root (`"."` for root).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Optional lock node key (e.g. `"crane"`, `"nixpkgs_2"`, `"nixpkgs-crane"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Optional target input repository (`owner/name`, case-insensitive,
    /// e.g. `"ipetkov/crane"` or `"NixOS/nixpkgs"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// Optional human-readable rationale (e.g. `"Crane buildDepsOnly cache alignment"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AuditAllowEntry {
    /// Returns whether this rule matches a lock node in `(repository, dir)`
    /// with lock key `node_key` pointing at `target_repo`.
    pub fn matches(&self, repository: &str, dir: &str, node_key: &str, target_repo: &str) -> bool {
        if self.node.is_none() && self.input.is_none() {
            return false;
        }
        if let Some(ref repo) = self.repository
            && !repo.eq_ignore_ascii_case(repository)
        {
            return false;
        }
        if let Some(ref rule_dir) = self.dir
            && flake_ref::normalize_dir(Some(rule_dir)) != flake_ref::normalize_dir(Some(dir))
        {
            return false;
        }
        if let Some(ref rule_node) = self.node
            && rule_node != node_key
        {
            return false;
        }
        if let Some(ref rule_input) = self.input
            && !rule_input.eq_ignore_ascii_case(target_repo)
        {
            return false;
        }
        true
    }
}

/// Collection of declarative `audit` allowlist entries from plan config and/or CLI flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditAllowlist {
    entries: Vec<AuditAllowEntry>,
}

impl AuditAllowlist {
    /// Constructs an allowlist from a list of entries.
    pub fn new(entries: Vec<AuditAllowEntry>) -> Self {
        Self { entries }
    }

    /// Appends an entry to the allowlist.
    pub fn push(&mut self, entry: AuditAllowEntry) {
        self.entries.push(entry);
    }

    /// Appends all entries from `other`.
    pub fn extend(&mut self, other: impl IntoIterator<Item = AuditAllowEntry>) {
        self.entries.extend(other);
    }

    /// Whether no allowlist rules are configured.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the first allowlist rule matching `(repository, dir, node_key, target_repo)`.
    pub fn matching_rule(
        &self,
        repository: &str,
        dir: &str,
        node_key: &str,
        target_repo: &str,
    ) -> Option<&AuditAllowEntry> {
        self.entries
            .iter()
            .find(|rule| rule.matches(repository, dir, node_key, target_repo))
    }

    /// Parses a CLI `--allow-input` specification:
    /// - `[owner/repo[@dir]:]<target-owner/repo>` (e.g. `ipetkov/crane`, `octo/app:NixOS/nixpkgs`)
    /// - `[owner/repo[@dir]:]node=<key>[,input=<owner/repo>]` (e.g. `octo/app:node=nixpkgs_2`)
    /// - `[owner/repo[@dir]:]crane` (shorthand for `input=ipetkov/crane`)
    pub fn parse_spec(spec: &str) -> Result<AuditAllowEntry, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("allow-input cannot be empty".to_owned());
        }
        let (scope, selector) = match trimmed.split_once(':') {
            Some((lhs, rhs)) => (Some(lhs.trim()), rhs.trim()),
            None => (None, trimmed),
        };
        if selector.is_empty() {
            return Err(format!(
                "allow-input \"{spec}\" is missing an input or node selector"
            ));
        }

        let (repository, dir) = match scope {
            None => (None, None),
            Some("") => {
                return Err(format!(
                    "allow-input \"{spec}\" has an empty repository scope before ':'"
                ));
            }
            Some(s) => match s.split_once('@') {
                Some((repo_part, dir_part)) => {
                    let repo = repo_part.trim();
                    if !plan::is_repository_name(repo) {
                        return Err(format!(
                            "allow-input \"{spec}\": \"{repo}\" isn't an owner/name"
                        ));
                    }
                    let Some(norm_dir) = plan::normalize_lock_dir(dir_part.trim()) else {
                        return Err(format!(
                            "allow-input \"{spec}\": \"{dir_part}\" isn't a relative flake directory"
                        ));
                    };
                    (Some(repo.to_owned()), Some(norm_dir))
                }
                None => {
                    if !plan::is_repository_name(s) {
                        return Err(format!(
                            "allow-input \"{spec}\": \"{s}\" isn't an owner/name"
                        ));
                    }
                    (Some(s.to_owned()), None)
                }
            },
        };

        let mut node: Option<String> = None;
        let mut input: Option<String> = None;
        let mut reason: Option<String> = None;

        if selector.eq_ignore_ascii_case("crane") {
            input = Some("ipetkov/crane".to_owned());
        } else if selector.contains('=') {
            for part in selector.split(',') {
                let part = part.trim();
                let Some((k, v)) = part.split_once('=') else {
                    return Err(format!(
                        "allow-input \"{spec}\": invalid selector clause \"{part}\""
                    ));
                };
                let v = v.trim();
                if v.is_empty() {
                    return Err(format!("allow-input \"{spec}\": empty value for \"{k}\""));
                }
                match k.trim() {
                    "node" => node = Some(v.to_owned()),
                    "input" => {
                        if !plan::is_repository_name(v) {
                            return Err(format!(
                                "allow-input \"{spec}\": \"{v}\" isn't an owner/name"
                            ));
                        }
                        input = Some(v.to_owned());
                    }
                    "reason" => reason = Some(v.to_owned()),
                    other => {
                        return Err(format!(
                            "allow-input \"{spec}\": unknown selector key \"{other}\" (expected node, input, or reason)"
                        ));
                    }
                }
            }
        } else if plan::is_repository_name(selector) {
            input = Some(selector.to_owned());
        } else {
            return Err(format!(
                "allow-input \"{spec}\": selector must be \"crane\", an owner/name, or key=value pairs (node=..., input=...)"
            ));
        }

        if node.is_none() && input.is_none() {
            return Err(format!(
                "allow-input \"{spec}\" must specify at least node=... or input=..."
            ));
        }

        Ok(AuditAllowEntry {
            repository,
            dir,
            node,
            input,
            reason,
        })
    }
}

/// A lock node exempted from duplicate and drift findings by an `AuditAllowEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowlistedFinding {
    pub repository: String,
    pub dir: String,
    pub node_key: String,
    pub target_repo: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub locked: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Combined convergence audit report over one or more `flake.lock` files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub flakes_checked: usize,
    pub duplicates: Vec<DuplicateNodeFinding>,
    pub drift: Vec<DriftFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlisted: Vec<AllowlistedFinding>,
}

impl AuditReport {
    /// Whether zero duplicates and zero drift findings were reported.
    pub fn is_clean(&self) -> bool {
        self.duplicates.is_empty() && self.drift.is_empty()
    }

    /// Formats the report for human terminal reading.
    pub fn format_human(&self) -> String {
        if self.is_clean() {
            if self.allowlisted.is_empty() {
                return format!("all green ({} flakes checked)\n", self.flakes_checked);
            }
            return format!(
                "all green ({} flakes checked, {} allowlisted)\n",
                self.flakes_checked,
                self.allowlisted.len()
            );
        }
        let mut out = String::new();
        if !self.duplicates.is_empty() {
            out.push_str(&format!(
                "Intra-lock duplicates ({}):\n",
                self.duplicates.len()
            ));
            for dup in &self.duplicates {
                let ref_label = dup
                    .git_ref
                    .as_deref()
                    .map(|r| format!("#{r}"))
                    .unwrap_or_default();
                let nodes: Vec<String> = dup
                    .nodes
                    .iter()
                    .map(|n| {
                        let rev = n.locked.as_deref().unwrap_or("none");
                        let short = short_rev(rev);
                        format!("{} ({short})", n.key)
                    })
                    .collect();
                out.push_str(&format!(
                    "  {} [{}]: {}{ref_label} -> {}\n",
                    dup.repository,
                    dup.dir,
                    dup.target_repo,
                    nodes.join(", ")
                ));
            }
        }
        if !self.drift.is_empty() {
            out.push_str(&format!("Reference pin drift ({}):\n", self.drift.len()));
            for d in &self.drift {
                let ref_label = d
                    .git_ref
                    .as_deref()
                    .map(|r| format!("#{r}"))
                    .unwrap_or_default();
                let locked = d.locked.as_deref().unwrap_or("none");
                let short_locked = short_rev(locked);
                let short_expected = short_rev(&d.expected);
                out.push_str(&format!(
                    "  {} [{}] ({}): {}{ref_label} locked {short_locked}, expected {short_expected}\n",
                    d.repository, d.dir, d.node_key, d.target_repo
                ));
            }
        }
        out
    }
}

/// Audits a single `flake.lock` for intra-lock duplicates and drift against `pins`.
pub fn audit_lock(
    repository: &str,
    dir: &str,
    lock_data: &Value,
    pins: &PinMap,
    report: &mut AuditReport,
) -> Result<(), String> {
    audit_lock_with_allowlist(
        repository,
        dir,
        lock_data,
        pins,
        &AuditAllowlist::default(),
        report,
    )
}

/// Audits a single `flake.lock` for intra-lock duplicates and drift against `pins`,
/// exempting nodes matched by `allowlist` (e.g. Crane `buildDepsOnly` cache-alignment pins).
pub fn audit_lock_with_allowlist(
    repository: &str,
    dir: &str,
    lock_data: &Value,
    pins: &PinMap,
    allowlist: &AuditAllowlist,
    report: &mut AuditReport,
) -> Result<(), String> {
    let probs = lock::problems(lock_data);
    if !probs.is_empty() {
        return Err(format!("{repository} [{dir}]: lock {}", probs.join("; ")));
    }

    report.flakes_checked += 1;

    let reachable = collect_reachable_nodes(lock_data);
    let mut by_target: BTreeMap<(String, Option<String>), (String, Vec<NodeEntry>)> =
        BTreeMap::new();

    for (node_key, node_val) in reachable {
        let Some(fref) = lock::reference(node_val) else {
            continue;
        };
        let locked = lock::locked_rev(node_val).map(str::to_owned);

        if let Some(rule) = allowlist.matching_rule(repository, dir, &node_key, &fref.repository) {
            report.allowlisted.push(AllowlistedFinding {
                repository: repository.to_owned(),
                dir: dir.to_owned(),
                node_key,
                target_repo: fref.repository,
                git_ref: fref.git_ref,
                locked,
                reason: rule.reason.clone(),
            });
            continue;
        }

        let group_key = (fref.repository.to_ascii_lowercase(), fref.git_ref.clone());
        by_target
            .entry(group_key)
            .or_insert_with(|| (fref.repository.clone(), Vec::new()))
            .1
            .push(NodeEntry {
                key: node_key.clone(),
                locked: locked.clone(),
            });

        if let Some(pin) = pins.lookup(&fref.repository, fref.git_ref.as_deref())
            && locked.as_deref() != Some(pin.rev.as_str())
        {
            report.drift.push(DriftFinding {
                repository: repository.to_owned(),
                dir: dir.to_owned(),
                node_key,
                target_repo: fref.repository,
                git_ref: fref.git_ref,
                locked,
                expected: pin.rev.clone(),
            });
        }
    }

    for ((_, git_ref), (target_repo, nodes)) in by_target {
        if nodes.len() > 1 {
            report.duplicates.push(DuplicateNodeFinding {
                repository: repository.to_owned(),
                dir: dir.to_owned(),
                target_repo,
                git_ref,
                nodes,
            });
        }
    }

    Ok(())
}

/// Directories skipped while discovering `flake.lock` files in a local checkout.
const SKIPPED_SCAN_DIRS: &[&str] = &[
    ".git",
    ".direnv",
    "target",
    "node_modules",
    "result",
    ".agents",
    ".claude",
];

/// Recursively discovers relative flake directories containing `flake.lock`
/// inside `checkout`, returning `"."` for the root directory.
pub fn discover_lock_dirs(checkout: &Path) -> Result<Vec<String>, String> {
    let mut dirs = Vec::new();
    discover_lock_dirs_rec(checkout, checkout, &mut dirs)?;
    dirs.sort();
    Ok(dirs)
}

fn discover_lock_dirs_rec(
    root: &Path,
    current: &Path,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(current).map_err(|e| format!("failed to read {}: {e}", current.display()))?;
    let mut subdirs = Vec::new();
    let mut has_lock = false;

    for entry in entries {
        let entry =
            entry.map_err(|e| format!("failed to read entry in {}: {e}", current.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == "flake.lock" {
            let ft = entry
                .file_type()
                .map_err(|e| format!("failed to stat {}: {e}", entry.path().display()))?;
            if ft.is_file() {
                has_lock = true;
            }
            continue;
        }
        if SKIPPED_SCAN_DIRS.contains(&name_str) {
            continue;
        }
        let ft = entry
            .file_type()
            .map_err(|e| format!("failed to stat {}: {e}", entry.path().display()))?;
        if ft.is_dir() {
            subdirs.push(entry.path());
        }
    }

    if has_lock {
        let rel = current
            .strip_prefix(root)
            .map_err(|e| format!("strip_prefix failed: {e}"))?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        out.push(flake_ref::normalize_dir(Some(&rel_str)));
    }

    subdirs.sort();
    for subdir in subdirs {
        discover_lock_dirs_rec(root, &subdir, out)?;
    }
    Ok(())
}

/// Loads and parses a `flake.lock` JSON file from disk.
pub fn read_lock_file(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: isn't JSON: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sample_reference_lock() -> Value {
        json!({
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs",
                        "systems": "systems"
                    }
                },
                "nixpkgs": {
                    "original": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "ref": "nixpkgs-unstable"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    }
                },
                "systems": {
                    "original": {
                        "type": "github",
                        "owner": "nix-systems",
                        "repo": "default"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "nix-systems",
                        "repo": "default",
                        "rev": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    }
                }
            }
        })
    }

    #[test]
    fn pin_map_extracts_from_reference_lock_and_rejects_conflicts() {
        let pins = PinMap::from_lock(&sample_reference_lock());
        assert!(pins.is_ok());
        if let Ok(pins) = pins {
            assert_eq!(pins.len(), 2);
            assert_eq!(
                pins.lookup("nixos/nixpkgs", Some("nixpkgs-unstable"))
                    .map(|p| p.rev.as_str()),
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            );
            assert_eq!(
                pins.lookup("nix-systems/default", None)
                    .map(|p| p.rev.as_str()),
                Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            );
            assert!(pins.lookup("nixos/nixpkgs", Some("nixos-25.05")).is_none());
        }

        let conflicting = json!({
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs",
                        "other": "other"
                    }
                },
                "nixpkgs": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                    "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "1111" }
                },
                "other": {
                    "inputs": { "nixpkgs": "nixpkgs_2" },
                    "original": { "type": "github", "owner": "octo", "repo": "other" },
                    "locked": { "type": "github", "owner": "octo", "repo": "other", "rev": "9999" }
                },
                "nixpkgs_2": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                    "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "2222" }
                }
            }
        });
        assert!(PinMap::from_lock(&conflicting).is_err());
    }

    #[test]
    fn parse_override_handles_ref_and_refless_specs() {
        let with_ref = PinMap::parse_override("NixOS/nixpkgs#nixpkgs-unstable=abc123");
        assert_eq!(
            with_ref,
            Ok(ReferencePin {
                repository: "NixOS/nixpkgs".to_owned(),
                git_ref: Some("nixpkgs-unstable".to_owned()),
                rev: "abc123".to_owned(),
            })
        );
        let refless = PinMap::parse_override("nix-systems/default=def456");
        assert_eq!(
            refless,
            Ok(ReferencePin {
                repository: "nix-systems/default".to_owned(),
                git_ref: None,
                rev: "def456".to_owned(),
            })
        );
        assert!(PinMap::parse_override("badspec").is_err());
        assert!(PinMap::parse_override("notarepo=abc").is_err());
    }

    #[test]
    fn audit_lock_detects_intra_lock_duplicates_and_drift() {
        let Ok(pins) = PinMap::from_lock(&sample_reference_lock()) else {
            return;
        };
        let lock_with_issues = json!({
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs",
                        "helper": "helper"
                    }
                },
                "nixpkgs": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                    "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }
                },
                "helper": {
                    "inputs": { "nixpkgs": "nixpkgs_2" },
                    "original": { "type": "github", "owner": "octo", "repo": "helper" },
                    "locked": { "type": "github", "owner": "octo", "repo": "helper", "rev": "cccccccc" }
                },
                "nixpkgs_2": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                    "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "dddddddddddddddddddddddddddddddddddddddd" }
                }
            }
        });

        let mut report = AuditReport::default();
        let res = audit_lock("octo/app", ".", &lock_with_issues, &pins, &mut report);
        assert!(res.is_ok());
        assert_eq!(report.flakes_checked, 1);
        assert_eq!(report.duplicates.len(), 1);
        assert_eq!(report.duplicates[0].nodes.len(), 2);
        assert_eq!(report.drift.len(), 1);
        assert_eq!(report.drift[0].node_key, "nixpkgs_2");
        assert!(!report.is_clean());
    }

    #[test]
    fn format_human_handles_non_ascii_revisions_without_panicking() {
        let report = AuditReport {
            flakes_checked: 1,
            duplicates: vec![DuplicateNodeFinding {
                repository: "octo/app".to_owned(),
                dir: ".".to_owned(),
                target_repo: "NixOS/nixpkgs".to_owned(),
                git_ref: None,
                nodes: vec![
                    NodeEntry {
                        key: "nixpkgs".to_owned(),
                        locked: Some("a\u{1F600}bcdefghijklmno".to_owned()),
                    },
                    NodeEntry {
                        key: "nixpkgs_2".to_owned(),
                        locked: Some("日本語リビジョン文字列テスト".to_owned()),
                    },
                ],
            }],
            drift: vec![DriftFinding {
                repository: "octo/app".to_owned(),
                dir: ".".to_owned(),
                node_key: "nixpkgs".to_owned(),
                target_repo: "NixOS/nixpkgs".to_owned(),
                git_ref: None,
                locked: Some("αβγδεζηθικλμνξ".to_owned()),
                expected: "日本語期待リビジョン文字列".to_owned(),
            }],
            allowlisted: Vec::new(),
        };

        let formatted = report.format_human();
        assert!(formatted.contains("a\u{1F600}bcdefghijk"));
        assert!(formatted.contains("αβγδεζηθικλμ"));
        assert!(formatted.contains("日本語期待リビジョン文字"));
    }

    #[test]
    fn allowlist_parse_spec_supports_crane_shorthand_repo_dir_node_and_input() {
        let crane = AuditAllowlist::parse_spec("crane");
        assert_eq!(
            crane,
            Ok(AuditAllowEntry {
                repository: None,
                dir: None,
                node: None,
                input: Some("ipetkov/crane".to_owned()),
                reason: None,
            })
        );

        let scoped_node =
            AuditAllowlist::parse_spec("octo/rust-app@dev:node=nixpkgs_2,input=NixOS/nixpkgs");
        assert_eq!(
            scoped_node,
            Ok(AuditAllowEntry {
                repository: Some("octo/rust-app".to_owned()),
                dir: Some("dev".to_owned()),
                node: Some("nixpkgs_2".to_owned()),
                input: Some("NixOS/nixpkgs".to_owned()),
                reason: None,
            })
        );

        let repo_input = AuditAllowlist::parse_spec("octo/rust-app:ipetkov/crane");
        assert_eq!(
            repo_input,
            Ok(AuditAllowEntry {
                repository: Some("octo/rust-app".to_owned()),
                dir: None,
                node: None,
                input: Some("ipetkov/crane".to_owned()),
                reason: None,
            })
        );

        assert!(AuditAllowlist::parse_spec("").is_err());
        assert!(AuditAllowlist::parse_spec("octo/rust-app:").is_err());
        assert!(AuditAllowlist::parse_spec("badrepo:crane").is_err());
        assert!(AuditAllowlist::parse_spec("reason=only-reason").is_err());
    }

    #[test]
    fn audit_lock_with_allowlist_exempts_crane_and_nixpkgs_pins_without_false_positives() {
        let Ok(mut pins) = PinMap::from_lock(&sample_reference_lock()) else {
            return;
        };
        pins.insert(ReferencePin {
            repository: "ipetkov/crane".to_owned(),
            git_ref: None,
            rev: "cccccccccccccccccccccccccccccccccccccccc".to_owned(),
        });

        let crane_lock = json!({
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs",
                        "crane": "crane"
                    }
                },
                "nixpkgs": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                    "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }
                },
                "crane": {
                    "inputs": { "nixpkgs": "nixpkgs_crane" },
                    "original": { "type": "github", "owner": "ipetkov", "repo": "crane" },
                    "locked": { "type": "github", "owner": "ipetkov", "repo": "crane", "rev": "dddddddddddddddddddddddddddddddddddddddd" }
                },
                "nixpkgs_crane": {
                    "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                    "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee" }
                }
            }
        });

        let allowlist = AuditAllowlist::new(vec![
            AuditAllowEntry {
                repository: Some("octo/rust-app".to_owned()),
                dir: None,
                node: None,
                input: Some("ipetkov/crane".to_owned()),
                reason: Some("Crane buildDepsOnly cache alignment".to_owned()),
            },
            AuditAllowEntry {
                repository: Some("octo/rust-app".to_owned()),
                dir: Some(".".to_owned()),
                node: Some("nixpkgs_crane".to_owned()),
                input: Some("NixOS/nixpkgs".to_owned()),
                reason: Some("Crane buildDepsOnly cache alignment".to_owned()),
            },
        ]);

        let mut report = AuditReport::default();
        let res = audit_lock_with_allowlist(
            "octo/rust-app",
            ".",
            &crane_lock,
            &pins,
            &allowlist,
            &mut report,
        );
        assert!(res.is_ok());
        assert!(report.is_clean(), "expected clean report, got: {report:?}");
        assert_eq!(report.allowlisted.len(), 2);
        assert!(
            report
                .format_human()
                .contains("all green (1 flakes checked, 2 allowlisted)")
        );
    }
}
