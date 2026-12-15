//! Pure DAG derivation of cascade steps, leaves-first rounds, cut edges,
//! unreachable transitive nodes, and cycle diagnostics from an effective plan
//! and a forge snapshot.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::convergence::PinMap;
use crate::lock;
use crate::plan::{self, EffectivePlan, FlakeDirsConfig, StepBranchInput, YamlValue};

/// Cascade lane selector controlling whether first-party manifest edges,
/// external baselines, or both are bumped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CascadeLane {
    /// Bump both first-party manifest inputs and pinned external baselines (default).
    #[default]
    All,
    /// Bump only first-party manifest inputs while freezing external baselines.
    FirstParty,
    /// Bump only external baselines (fanning out `--pin-from`/`--pin` or refreshing
    /// direct external inputs) while freezing first-party manifest inputs.
    External,
}

/// A target revision or upstream step branch that a step's input tracks.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TargetRef {
    Rev(String),
    StepBranch { repository: String, branch: String },
}

/// One flake input target recorded in a step and persisted in `snapshot`
/// journal events.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StepTarget {
    pub dir: String,
    pub input: String,
    pub target: TargetRef,
}

/// An input included in a derived step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepInput {
    pub name: String,
    #[serde(rename = "old-name", skip_serializing_if = "Option::is_none")]
    pub old_name: Option<String>,
    pub repository: String,
    #[serde(rename = "renamed-from", skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
    pub dir: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(rename = "pin-target", skip_serializing_if = "Option::is_none")]
    pub pin_target: Option<String>,
    #[serde(rename = "non-flake", skip_serializing_if = "Option::is_none")]
    pub non_flake: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<bool>,
    pub locked: Option<String>,
    pub tip: Option<String>,
    pub behind: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(rename = "after-all", skip_serializing_if = "Option::is_none")]
    pub after_all: Option<Vec<String>>,
    pub reasons: Vec<String>,
}

/// One flake directory's inputs inside a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepFlake {
    pub dir: String,
    pub inputs: Vec<StepInput>,
}

/// A single repository's pull-request step in one cascade round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub repository: String,
    pub number: usize,
    pub round: usize,
    pub dirs: Vec<String>,
    pub inputs: Vec<String>,
    pub flakes: Vec<StepFlake>,
    pub needs: Vec<String>,
    pub branch: String,
    pub targets: Vec<StepTarget>,
}

/// One leaves-first wave of steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Round {
    pub round: usize,
    pub steps: Vec<String>,
}

/// An edge explicitly cut by the plan's `cut` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutEdge {
    pub flake: String,
    pub dir: String,
    pub input: String,
    pub name: String,
}

/// A transitive lock node whose repository is in scope but unreachable from
/// any direct edge that moves with the cascade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreachableNode {
    pub flake: String,
    pub dir: String,
    pub path: Vec<String>,
    pub repository: String,
    pub locked: Option<String>,
}

/// An edge participating in a dependency cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleEdge {
    pub flake: String,
    pub dir: String,
    pub name: String,
    pub input: String,
    #[serde(rename = "input-dir")]
    pub input_dir: String,
}

/// Complete output of `derive_steps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Derivation {
    pub steps: Vec<Step>,
    pub rounds: Vec<Round>,
    pub cut: Vec<CutEdge>,
    pub unreachable: Vec<UnreachableNode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cycles: Vec<Vec<CycleEdge>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(skip_serializing)]
    pub tips: BTreeMap<String, String>,
}

/// A merged step's identifier and merge commit SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedStep {
    pub step: String,
    pub merge_commit: String,
}

fn same_repo(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn short_rev(rev: Option<&str>) -> String {
    match rev {
        Some(r) => r.chars().take(12).collect(),
        None => "null".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Snapshot validation
// ---------------------------------------------------------------------------

/// Validates the shape of a snapshot JSON document.
pub fn snapshot_problems(snapshot: &Value) -> Vec<String> {
    let Some(obj) = snapshot.as_object() else {
        return vec!["the snapshot must be a JSON object".to_owned()];
    };
    let mut errors = Vec::new();

    match obj.get("repositories").and_then(Value::as_object) {
        None => {
            errors.push(
                "the snapshot's repositories must be an object, each repository by owner/name"
                    .to_owned(),
            );
        }
        Some(repos) => {
            let sorted: BTreeMap<&str, &Value> =
                repos.iter().map(|(k, v)| (k.as_str(), v)).collect();
            for (repo, entry) in sorted {
                if !plan::is_repository_name(repo) {
                    errors.push(format!(
                        "the snapshot's repository \"{repo}\" isn't an owner/name"
                    ));
                    continue;
                }
                let Some(entry_obj) = entry.as_object() else {
                    errors.push(format!(
                        "the snapshot's repository \"{repo}\" must be an object"
                    ));
                    continue;
                };
                if !entry_obj.get("tip").is_some_and(Value::is_string) {
                    errors.push(format!(
                        "the snapshot's repository \"{repo}\" lacks its tip"
                    ));
                }
                if let Some(refs) = entry_obj.get("refs")
                    && !refs.is_null()
                {
                    let valid_refs = refs
                        .as_object()
                        .is_some_and(|m| m.values().all(Value::is_string));
                    if !valid_refs {
                        errors.push(format!(
                            "the snapshot's repository \"{repo}\" must map each ref to its tip under refs"
                        ));
                    }
                }
                match entry_obj.get("flakes").and_then(Value::as_object) {
                    None => {
                        errors.push(format!(
                            "the snapshot's repository \"{repo}\" must map each flake directory to its lock"
                        ));
                    }
                    Some(locks) => {
                        let sorted_locks: BTreeMap<&str, &Value> =
                            locks.iter().map(|(k, v)| (k.as_str(), v)).collect();
                        for (dir, lock_data) in sorted_locks {
                            if plan::is_relative_directory(dir) {
                                for prob in lock::problems(lock_data) {
                                    errors.push(format!(
                                        "the snapshot's repository \"{repo}\" has a lock in {dir} that {prob}"
                                    ));
                                }
                            } else {
                                errors.push(format!(
                                    "the snapshot's repository \"{repo}\" names the flake directory \"{dir}\", which isn't relative to the repository's top, \".\" for the top"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(compares) = obj.get("compares")
        && !compares.is_null()
    {
        match compares.as_array() {
            None => errors.push("the snapshot's compares must be a list".to_owned()),
            Some(items) => {
                for (i, c) in items.iter().enumerate() {
                    let valid = c.as_object().is_some_and(|m| {
                        m.get("repository").is_some_and(Value::is_string)
                            && m.get("base").is_some_and(Value::is_string)
                            && m.get("head").is_some_and(Value::is_string)
                            && m.get("files")
                                .and_then(Value::as_array)
                                .is_some_and(|files| files.iter().all(Value::is_string))
                    });
                    if !valid {
                        errors.push(format!(
                            "the snapshot's compare {i} must hold a repository, a base, a head and its files"
                        ));
                    }
                }
            }
        }
    }

    errors
}

fn snapshot_entry<'a>(snapshot: &'a Value, repo: &str) -> Option<&'a Value> {
    snapshot
        .get("repositories")?
        .as_object()?
        .iter()
        .find(|(k, _)| same_repo(k, repo))
        .map(|(_, v)| v)
}

type CompareIndex = BTreeMap<(String, String, String), Vec<String>>;

fn build_compare_index(snapshot: &Value) -> CompareIndex {
    snapshot
        .get("compares")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|c| {
                    let repo = c.get("repository")?.as_str()?.to_ascii_lowercase();
                    let base = c.get("base")?.as_str()?.to_owned();
                    let head = c.get("head")?.as_str()?.to_owned();
                    let files: Vec<String> = c
                        .get("files")?
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    Some(((repo, base, head), files))
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Flake ownership & input classification
// ---------------------------------------------------------------------------

fn deepest_flake_dir<'a>(dirs: &[&'a str], path: &str) -> Option<&'a str> {
    dirs.iter()
        .copied()
        .filter(|d| *d == "." || path == *d || path.starts_with(&format!("{d}/")))
        .max_by_key(|d| if *d == "." { 0 } else { d.split('/').count() })
}

/// Whether a change to `path` affects the flake in `dir` of a repository whose
/// flake directories are `dirs`.
pub fn changes_flake(plan: &EffectivePlan, dirs: &[String], dir: &str, path: &str) -> bool {
    if plan.ignored_path(path) {
        return false;
    }
    let all_dirs: Vec<&str> = dirs
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(dir))
        .collect();
    match deepest_flake_dir(&all_dirs, path) {
        None => true,
        Some(owner) => owner == dir,
    }
}

#[derive(Debug, Clone)]
struct ReadInput {
    key: String,
    name: String,
    lock_name: String,
    repository: String,
    renamed_from: Option<String>,
    dir: String,
    git_ref: Option<String>,
    pinned: bool,
    pin_target: Option<String>,
    non_flake: bool,
    locked: Option<String>,
    tip: Option<String>,
    edge: bool,
    cut: bool,
    behind: bool,
    error: Option<String>,
}

impl ReadInput {
    fn fixed_target(&self) -> bool {
        self.cut || self.git_ref.is_some() || self.pinned || self.pin_target.is_some()
    }
}

fn is_cut(plan: &EffectivePlan, repo: &str, dir: &str, input_repo: &str) -> bool {
    plan.cut_entries()
        .iter()
        .any(|c| same_repo(&c.flake, repo) && c.dir == dir && same_repo(&c.input, input_repo))
}

struct ReadContext<'a> {
    plan: &'a EffectivePlan,
    snapshot: &'a Value,
    compares: &'a CompareIndex,
    pins: &'a PinMap,
    lane: CascadeLane,
}

fn read_input(
    ctx: &ReadContext<'_>,
    repo: &str,
    dir: &str,
    direct: &lock::DirectInput<'_>,
) -> Option<ReadInput> {
    let ReadContext {
        plan,
        snapshot,
        compares,
        pins,
        lane,
    } = *ctx;
    let fref = lock::reference(direct.node)?;
    let Some(edge_repo) = plan.edge_repository(&fref.ref_type, &fref.repository) else {
        // External input not in the manifest.
        if lane == CascadeLane::FirstParty {
            return None;
        }
        let locked = lock::locked_rev(direct.node).map(str::to_owned);
        let pinned_rev = lock::pinned_rev(direct.node);
        let non_flake = lock::non_flake(direct.node);
        if let Some(pin) = pins.lookup(&fref.repository, fref.git_ref.as_deref()) {
            let behind = pinned_rev.is_none() && locked.as_deref() != Some(pin.rev.as_str());
            return Some(ReadInput {
                key: direct.key.clone(),
                name: direct.name.clone(),
                lock_name: direct.name.clone(),
                repository: fref.repository,
                renamed_from: None,
                dir: fref.dir,
                git_ref: fref.git_ref,
                pinned: pinned_rev.is_some(),
                pin_target: Some(pin.rev.clone()),
                non_flake,
                locked,
                tip: Some(pin.rev.clone()),
                edge: true,
                cut: false,
                behind,
                error: None,
            });
        }
        if lane == CascadeLane::External
            && pins.is_empty()
            && plan.allows_input_type(&fref.ref_type)
            && pinned_rev.is_none()
        {
            return Some(ReadInput {
                key: direct.key.clone(),
                name: direct.name.clone(),
                lock_name: direct.name.clone(),
                repository: fref.repository,
                renamed_from: None,
                dir: fref.dir,
                git_ref: fref.git_ref,
                pinned: false,
                pin_target: None,
                non_flake,
                locked,
                tip: None,
                edge: true,
                cut: false,
                behind: true,
                error: None,
            });
        }
        return None;
    };

    if lane == CascadeLane::External {
        return None;
    }

    let is_self =
        plan.self_inputs_ignore() && same_repo(&edge_repo.repository, repo) && fref.dir == dir;
    let pinned_rev = lock::pinned_rev(direct.node);
    let non_flake = lock::non_flake(direct.node);
    let edge = !(is_self || plan.ignored_path(&fref.dir) || pinned_rev.is_some());

    let default_branch = plan.default_branch(&edge_repo.repository);
    let other_ref = fref
        .git_ref
        .as_deref()
        .filter(|r| default_branch.as_deref() != Some(*r))
        .map(str::to_owned);

    let entry = snapshot_entry(snapshot, &edge_repo.repository);
    let tip = if let Some(pin) = pinned_rev {
        Some(pin.to_owned())
    } else if let Some(ref oref) = other_ref {
        entry
            .and_then(|e| e.get("refs"))
            .and_then(|r| r.get(oref))
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        entry
            .and_then(|e| e.get("tip"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };

    let locked = lock::locked_rev(direct.node).map(str::to_owned);
    let files = if edge
        && let (Some(l), Some(t)) = (locked.as_deref(), tip.as_deref())
        && l != t
    {
        let candidates =
            std::iter::once(edge_repo.repository.as_str()).chain(edge_repo.renamed_from.as_deref());
        candidates
            .filter_map(|r| compares.get(&(r.to_ascii_lowercase(), l.to_owned(), t.to_owned())))
            .next()
    } else {
        None
    };

    let error = if edge && entry.is_some() {
        if tip.is_none() {
            let ref_label = other_ref.as_deref().unwrap_or("");
            Some(format!(
                "the snapshot has no tip of {}'s ref {ref_label}, which the input {} of {repo} {dir} names",
                edge_repo.repository, direct.name
            ))
        } else if locked.is_none() {
            Some(format!(
                "the input {} of {repo} {dir} has no locked revision",
                direct.name
            ))
        } else if locked != tip && files.is_none() {
            Some(format!(
                "the snapshot has no compare of {} from {} to {}, which the input {} of {repo} {dir} needs",
                edge_repo.repository,
                locked.as_deref().unwrap_or(""),
                tip.as_deref().unwrap_or(""),
                direct.name
            ))
        } else {
            None
        }
    } else {
        None
    };

    let entry_dirs: Vec<String> = entry
        .and_then(|e| e.get("flakes"))
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    let behind = files.is_some_and(|changed_files| {
        changed_files.iter().any(|path| {
            if non_flake {
                !plan.ignored_path(path)
            } else {
                changes_flake(plan, &entry_dirs, &fref.dir, path)
            }
        })
    });

    let mapped_name = edge_repo
        .renamed_from
        .as_deref()
        .and_then(|old| plan.rewrite(old))
        .and_then(|rw| rw.input_names.get(&direct.name).cloned())
        .unwrap_or_else(|| direct.name.clone());

    Some(ReadInput {
        key: direct.key.clone(),
        name: mapped_name,
        lock_name: direct.name.clone(),
        repository: edge_repo.repository.clone(),
        renamed_from: edge_repo.renamed_from,
        dir: fref.dir,
        git_ref: other_ref,
        pinned: pinned_rev.is_some(),
        pin_target: None,
        non_flake,
        locked,
        tip,
        edge,
        cut: edge && is_cut(plan, repo, dir, &edge_repo.repository),
        behind,
        error,
    })
}

fn unreachable_nodes(
    plan: &EffectivePlan,
    repo: &str,
    dir: &str,
    lock_data: &Value,
    edge_keys: &BTreeSet<String>,
) -> Vec<UnreachableNode> {
    let direct_keys: BTreeSet<String> = lock::direct_inputs(lock_data)
        .into_iter()
        .map(|d| d.key)
        .collect();

    let (_, unreachable) = lock::transitive_nodes(lock_data).into_iter().fold(
        (BTreeSet::<String>::new(), Vec::<UnreachableNode>::new()),
        |(mut reached, mut out), tnode| {
            let Some(node_val) = lock::node(lock_data, &tnode.key) else {
                return (reached, out);
            };
            let Some(fref) = lock::reference(node_val) else {
                return (reached, out);
            };
            let Some(taken) = plan.edge_repository(&fref.ref_type, &fref.repository) else {
                return (reached, out);
            };
            let parent_reached = if direct_keys.contains(&tnode.parent) {
                edge_keys.contains(&tnode.parent)
            } else {
                reached.contains(&tnode.parent)
            };
            if parent_reached {
                reached.insert(tnode.key);
            } else {
                out.push(UnreachableNode {
                    flake: repo.to_owned(),
                    dir: dir.to_owned(),
                    path: tnode.path,
                    repository: taken.repository,
                    locked: lock::locked_rev(node_val).map(str::to_owned),
                });
            }
            (reached, out)
        },
    );
    unreachable
}

// ---------------------------------------------------------------------------
// Pure graph algorithms (fixpoint, topological rounds, SCC cycles)
// ---------------------------------------------------------------------------

type FlakeId = (String, String);

fn flake_sort_key(id: &FlakeId) -> (String, String) {
    (id.0.to_ascii_lowercase(), id.1.clone())
}

fn fixpoint(
    start: BTreeSet<FlakeId>,
    all_ids: &[FlakeId],
    deps_of: &impl Fn(&FlakeId) -> Vec<FlakeId>,
) -> BTreeSet<FlakeId> {
    let mut found = start;
    loop {
        let next: BTreeSet<FlakeId> = found
            .iter()
            .cloned()
            .chain(
                all_ids
                    .iter()
                    .filter(|id| deps_of(id).iter().any(|dep| found.contains(dep)))
                    .cloned(),
            )
            .collect();
        if next.len() == found.len() {
            return found;
        }
        found = next;
    }
}

fn topological_layers(
    ids: &BTreeSet<FlakeId>,
    deps_of: &impl Fn(&FlakeId) -> Vec<FlakeId>,
) -> (BTreeMap<FlakeId, usize>, BTreeSet<FlakeId>) {
    let mut rounds: BTreeMap<FlakeId, usize> = BTreeMap::new();
    let mut left: BTreeSet<FlakeId> = ids.clone();
    loop {
        let ready: Vec<FlakeId> = left
            .iter()
            .filter(|id| deps_of(id).iter().all(|dep| rounds.contains_key(dep)))
            .cloned()
            .collect();
        if ready.is_empty() {
            return (rounds, left);
        }
        for id in &ready {
            let max_dep = deps_of(id)
                .iter()
                .filter_map(|dep| rounds.get(dep).copied())
                .max()
                .unwrap_or(0);
            rounds.insert(id.clone(), max_dep + 1);
            left.remove(id);
        }
    }
}

fn reachable_from(
    start: &FlakeId,
    deps_of: &impl Fn(&FlakeId) -> Vec<FlakeId>,
) -> BTreeSet<FlakeId> {
    let mut seen = BTreeSet::new();
    let mut frontier = deps_of(start);
    while let Some(node) = frontier.pop() {
        if seen.insert(node.clone()) {
            frontier.extend(deps_of(&node));
        }
    }
    seen
}

fn strongly_connected(
    ids: &BTreeSet<FlakeId>,
    deps_of: &impl Fn(&FlakeId) -> Vec<FlakeId>,
) -> Vec<BTreeSet<FlakeId>> {
    let reach: BTreeMap<FlakeId, BTreeSet<FlakeId>> = ids
        .iter()
        .map(|id| (id.clone(), reachable_from(id, deps_of)))
        .collect();
    let mut sorted_ids: Vec<FlakeId> = ids.iter().cloned().collect();
    sorted_ids.sort_by_key(flake_sort_key);

    let mut components: Vec<BTreeSet<FlakeId>> = Vec::new();
    for id in &sorted_ids {
        if reach.get(id).is_some_and(|r| r.contains(id)) {
            let comp: BTreeSet<FlakeId> = ids
                .iter()
                .filter(|other| {
                    reach.get(id).is_some_and(|r| r.contains(*other))
                        && reach.get(*other).is_some_and(|r| r.contains(id))
                })
                .cloned()
                .collect();
            if !components.contains(&comp) {
                components.push(comp);
            }
        }
    }
    components
}

// ---------------------------------------------------------------------------
// Derivation
// ---------------------------------------------------------------------------

struct FlakeNode {
    id: FlakeId,
    inputs: Vec<ReadInput>,
    unreachable: Vec<UnreachableNode>,
}

/// Derives cascade steps, rounds, cut edges, unreachable nodes, cycles, and
/// missing-snapshot errors from `plan` and `snapshot`.
pub fn derive_steps(plan: &EffectivePlan, snapshot: &Value) -> Derivation {
    derive_steps_with_options(plan, snapshot, &PinMap::default(), CascadeLane::All)
}

/// Derives cascade steps with optional reference-lock pins for external inputs.
pub fn derive_steps_with_pins(plan: &EffectivePlan, snapshot: &Value, pins: &PinMap) -> Derivation {
    derive_steps_with_options(plan, snapshot, pins, CascadeLane::All)
}

/// Derives cascade steps with optional reference-lock pins and an explicit
/// `CascadeLane` (`all`, `first-party`, or `external`).
pub fn derive_steps_with_options(
    plan: &EffectivePlan,
    snapshot: &Value,
    pins: &PinMap,
    lane: CascadeLane,
) -> Derivation {
    let compares = build_compare_index(snapshot);
    let manifest = plan.manifest();
    let mut repos: Vec<String> = manifest.keys().cloned().collect();
    repos.sort_by_key(|r| r.to_ascii_lowercase());

    let entries: BTreeMap<String, Option<&Value>> = repos
        .iter()
        .map(|r| (r.clone(), snapshot_entry(snapshot, r)))
        .collect();

    let missing_errors: Vec<String> = repos
        .iter()
        .filter(|r| entries.get(*r).and_then(|o| *o).is_none())
        .map(|r| format!("the snapshot lacks {r}, which the manifest lists"))
        .collect();

    let mut dir_errors = Vec::new();
    let mut repo_dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for repo in &repos {
        let Some(Some(entry)) = entries.get(repo) else {
            continue;
        };
        let locks = entry
            .get("flakes")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let tip_str = entry.get("tip").and_then(Value::as_str).unwrap_or("");
        let extra = plan.extra_locks(repo);
        match plan.flake_directories(repo) {
            FlakeDirsConfig::Discover => {
                let skipped: BTreeSet<String> = plan.skipped_flakes(repo).into_iter().collect();
                let mut dirs: BTreeSet<String> = locks
                    .keys()
                    .filter(|d| !skipped.contains(*d))
                    .cloned()
                    .collect();
                for dir in extra {
                    if locks.contains_key(&dir) {
                        dirs.insert(dir);
                    } else {
                        dir_errors.push(format!(
                            "extra-locks names {repo}'s directory {dir}, which has no flake.lock at the snapshot's tip {tip_str}"
                        ));
                    }
                }
                repo_dirs.insert(repo.clone(), dirs.into_iter().collect());
            }
            FlakeDirsConfig::Explicit(listed) => {
                let mut present = Vec::new();
                let mut seen = BTreeSet::new();
                for dir in listed {
                    if !seen.insert(dir.clone()) {
                        continue;
                    }
                    if locks.contains_key(&dir) {
                        present.push(dir);
                    } else {
                        dir_errors.push(format!(
                            "flakes names {repo}'s directory {dir}, which has no flake.lock at the snapshot's tip {tip_str}"
                        ));
                    }
                }
                for dir in extra {
                    if !seen.insert(dir.clone()) {
                        continue;
                    }
                    if locks.contains_key(&dir) {
                        present.push(dir);
                    } else {
                        dir_errors.push(format!(
                            "extra-locks names {repo}'s directory {dir}, which has no flake.lock at the snapshot's tip {tip_str}"
                        ));
                    }
                }
                repo_dirs.insert(repo.clone(), present);
            }
        }
    }

    let read_ctx = ReadContext {
        plan,
        snapshot,
        compares: &compares,
        pins,
        lane,
    };
    let read_ctx_ref = &read_ctx;
    let flakes: Vec<FlakeNode> = repos
        .iter()
        .flat_map(|repo| {
            let entry = entries.get(repo).and_then(|o| *o);
            let dirs = repo_dirs.get(repo).cloned().unwrap_or_default();
            dirs.into_iter().filter_map(move |dir| {
                let lock_data = entry?.get("flakes")?.get(&dir)?;
                let inputs: Vec<ReadInput> = lock::direct_inputs(lock_data)
                    .iter()
                    .filter_map(|d| read_input(read_ctx_ref, repo, &dir, d))
                    .collect();
                let edge_keys: BTreeSet<String> = inputs
                    .iter()
                    .filter(|i| i.edge && !i.fixed_target())
                    .map(|i| i.key.clone())
                    .collect();
                let unreachable = unreachable_nodes(plan, repo, &dir, lock_data, &edge_keys);
                Some(FlakeNode {
                    id: (repo.clone(), dir),
                    inputs,
                    unreachable,
                })
            })
        })
        .collect();

    let by_id: BTreeMap<FlakeId, &FlakeNode> = flakes.iter().map(|f| (f.id.clone(), f)).collect();

    let input_errors = flakes
        .iter()
        .flat_map(|f| f.inputs.iter().filter_map(|i| i.error.clone()));

    let errors: Vec<String> = missing_errors
        .into_iter()
        .chain(dir_errors)
        .chain(input_errors)
        .fold(Vec::new(), |mut acc, err| {
            if !acc.contains(&err) {
                acc.push(err);
            }
            acc
        });

    let cut: Vec<CutEdge> = flakes
        .iter()
        .flat_map(|f| {
            f.inputs.iter().filter(|i| i.cut).map(|i| CutEdge {
                flake: f.id.0.clone(),
                dir: f.id.1.clone(),
                input: i.repository.clone(),
                name: i.lock_name.clone(),
            })
        })
        .collect();

    let unreachable: Vec<UnreachableNode> = flakes
        .iter()
        .flat_map(|f| f.unreachable.iter().cloned())
        .collect();

    let tips: BTreeMap<String, String> = repos
        .iter()
        .filter_map(|r| {
            let tip = entries.get(r)?.as_ref()?.get("tip")?.as_str()?;
            Some((r.clone(), tip.to_owned()))
        })
        .collect();

    if !errors.is_empty() {
        return Derivation {
            steps: Vec::new(),
            rounds: Vec::new(),
            cut,
            unreachable,
            cycles: Vec::new(),
            errors,
            tips,
        };
    }

    let target_flakes = |input: &ReadInput| -> Vec<FlakeId> {
        if input.non_flake {
            by_id
                .keys()
                .filter(|(r, d)| same_repo(r, &input.repository) && !plan.ignored_path(d))
                .cloned()
                .collect()
        } else {
            let key = (input.repository.clone(), input.dir.clone());
            if by_id.contains_key(&key) {
                vec![key]
            } else {
                Vec::new()
            }
        }
    };

    let edges_of = |id: &FlakeId| -> Vec<&ReadInput> {
        by_id
            .get(id)
            .map(|f| {
                f.inputs
                    .iter()
                    .filter(|i| i.edge && !i.fixed_target() && !target_flakes(i).is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };

    let own_start: BTreeSet<FlakeId> = flakes
        .iter()
        .filter(|f| {
            f.inputs
                .iter()
                .any(|i| i.renamed_from.is_some() || (i.edge && i.behind))
        })
        .map(|f| f.id.clone())
        .collect();

    let all_ids: Vec<FlakeId> = flakes.iter().map(|f| f.id.clone()).collect();
    let stepped = fixpoint(own_start, &all_ids, &|id| {
        edges_of(id).into_iter().flat_map(&target_flakes).collect()
    });

    let deps_of = |id: &FlakeId| -> Vec<FlakeId> {
        let mut seen = BTreeSet::new();
        edges_of(id)
            .into_iter()
            .flat_map(&target_flakes)
            .filter(|t| stepped.contains(t) && seen.insert(t.clone()))
            .collect()
    };

    let (flake_rounds, left) = topological_layers(&stepped, &deps_of);

    let cycles: Vec<Vec<CycleEdge>> = strongly_connected(&left, &|id| {
        deps_of(id)
            .into_iter()
            .filter(|dep| left.contains(dep))
            .collect()
    })
    .into_iter()
    .map(|scc| {
        let mut sorted_scc: Vec<FlakeId> = scc.iter().cloned().collect();
        sorted_scc.sort_by_key(flake_sort_key);
        sorted_scc
            .iter()
            .flat_map(|id| {
                edges_of(id)
                    .into_iter()
                    .filter(|i| target_flakes(i).iter().any(|t| scc.contains(t)))
                    .map(|i| CycleEdge {
                        flake: id.0.clone(),
                        dir: id.1.clone(),
                        name: i.lock_name.clone(),
                        input: i.repository.clone(),
                        input_dir: i.dir.clone(),
                    })
            })
            .collect()
    })
    .collect();

    if !cycles.is_empty() {
        return Derivation {
            steps: Vec::new(),
            rounds: Vec::new(),
            cut,
            unreachable,
            cycles,
            errors: Vec::new(),
            tips,
        };
    }

    // Group stepped flakes by (repo, round)
    let groups: BTreeMap<(String, usize), Vec<FlakeId>> =
        stepped.iter().fold(BTreeMap::new(), |mut acc, id| {
            let round = flake_rounds.get(id).copied().unwrap_or(1);
            acc.entry((id.0.clone(), round))
                .or_default()
                .push(id.clone());
            acc
        });

    // Assign per-repository sequential step numbers in round order
    let by_repo_keys: BTreeMap<String, Vec<(String, usize)>> =
        groups.keys().fold(BTreeMap::new(), |mut acc, key| {
            acc.entry(key.0.clone()).or_default().push(key.clone());
            acc
        });
    let numbers: BTreeMap<(String, usize), usize> = by_repo_keys
        .into_values()
        .flat_map(|mut keys| {
            keys.sort_by_key(|(_, round)| *round);
            keys.into_iter()
                .enumerate()
                .map(|(i, k)| (k, i + 1))
                .collect::<Vec<_>>()
        })
        .collect();

    let step_id_of = |key: &(String, usize)| -> String {
        let num = numbers.get(key).copied().unwrap_or(1);
        format!("{}~{num}", key.0)
    };
    let flake_step_id = |id: &FlakeId| -> String {
        let r = flake_rounds.get(id).copied().unwrap_or(1);
        step_id_of(&(id.0.clone(), r))
    };

    let mut ordered_keys: Vec<(String, usize)> = groups.keys().cloned().collect();
    ordered_keys.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()))
    });

    let preliminary_steps: Vec<Step> = ordered_keys
        .iter()
        .map(|key| {
            let (repo, round) = key;
            let mut ids = groups.get(key).cloned().unwrap_or_default();
            ids.sort_by_key(flake_sort_key);

            let step_flakes: Vec<StepFlake> = ids
                .iter()
                .map(|id| {
                    let inputs = by_id
                        .get(id)
                        .map(|f| {
                            f.inputs
                                .iter()
                                .filter_map(|i| {
                                    let waits: Vec<String> = if i.edge && !i.fixed_target() {
                                        let mut stepped_targets: Vec<FlakeId> = target_flakes(i)
                                            .into_iter()
                                            .filter(|t| stepped.contains(t))
                                            .collect();
                                        stepped_targets.sort_by_key(|t| {
                                            flake_rounds.get(t).copied().unwrap_or(0)
                                        });
                                        let mut seen = BTreeSet::new();
                                        stepped_targets
                                            .iter()
                                            .map(&flake_step_id)
                                            .filter(|sid| seen.insert(sid.clone()))
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };
                                    let mut reasons = Vec::new();
                                    if i.pin_target.is_some() && i.behind {
                                        reasons.push("pin".to_owned());
                                    } else if lane == CascadeLane::External && i.edge && i.behind {
                                        reasons.push("external".to_owned());
                                    } else if i.edge && i.behind {
                                        reasons.push("behind".to_owned());
                                    }
                                    if !waits.is_empty() {
                                        reasons.push("step".to_owned());
                                    }
                                    if i.renamed_from.is_some() {
                                        reasons.push("rename".to_owned());
                                    }
                                    if reasons.is_empty() {
                                        return None;
                                    }
                                    Some(StepInput {
                                        name: i.name.clone(),
                                        old_name: (i.name != i.lock_name)
                                            .then(|| i.lock_name.clone()),
                                        repository: i.repository.clone(),
                                        renamed_from: i.renamed_from.clone(),
                                        dir: i.dir.clone(),
                                        git_ref: i.git_ref.clone(),
                                        pinned: i.pinned.then_some(true),
                                        pin_target: i.pin_target.clone(),
                                        non_flake: i.non_flake.then_some(true),
                                        cut: i.cut.then_some(true),
                                        locked: i.locked.clone(),
                                        tip: i.tip.clone(),
                                        behind: i.behind,
                                        after: waits.last().cloned(),
                                        after_all: (i.non_flake && !waits.is_empty())
                                            .then_some(waits),
                                        reasons,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    StepFlake {
                        dir: id.1.clone(),
                        inputs,
                    }
                })
                .collect();

            let number = numbers.get(key).copied().unwrap_or(1);
            let id = step_id_of(key);
            let dirs: Vec<String> = step_flakes.iter().map(|sf| sf.dir.clone()).collect();
            let inputs: Vec<String> = step_flakes
                .iter()
                .flat_map(|sf| sf.inputs.iter().map(|i| i.name.clone()))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            let earlier_same_repo = (1..number).map(|n| format!("{repo}~{n}"));
            let input_deps = step_flakes.iter().flat_map(|sf| {
                sf.inputs.iter().flat_map(|i| {
                    if let Some(ref all) = i.after_all {
                        all.clone()
                    } else if let Some(ref one) = i.after {
                        vec![one.clone()]
                    } else {
                        Vec::new()
                    }
                })
            });
            let needs: Vec<String> = earlier_same_repo
                .chain(input_deps)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            let branch = plan.step_branch(&StepBranchInput {
                id: id.clone(),
                repository: repo.clone(),
                number,
                dirs: dirs.clone(),
                inputs: inputs.clone(),
            });

            Step {
                id,
                repository: repo.clone(),
                number,
                round: *round,
                dirs,
                inputs,
                flakes: step_flakes,
                needs,
                branch,
                targets: Vec::new(),
            }
        })
        .collect();

    let branches: BTreeMap<String, String> = preliminary_steps
        .iter()
        .map(|s| (s.id.clone(), s.branch.clone()))
        .collect();

    let steps: Vec<Step> = preliminary_steps
        .into_iter()
        .map(|mut step| {
            let mut targets: Vec<StepTarget> = step
                .flakes
                .iter()
                .flat_map(|sf| {
                    sf.inputs.iter().map(|i| {
                        let target = if let Some(ref after_id) = i.after {
                            TargetRef::StepBranch {
                                repository: i.repository.clone(),
                                branch: branches.get(after_id).cloned().unwrap_or_default(),
                            }
                        } else {
                            TargetRef::Rev(i.tip.clone().unwrap_or_default())
                        };
                        StepTarget {
                            dir: sf.dir.clone(),
                            input: i.name.clone(),
                            target,
                        }
                    })
                })
                .collect();
            targets.sort();
            step.targets = targets;
            step
        })
        .collect();

    let rounds_map: BTreeMap<usize, Vec<String>> =
        steps.iter().fold(BTreeMap::new(), |mut acc, s| {
            acc.entry(s.round).or_default().push(s.id.clone());
            acc
        });
    let rounds: Vec<Round> = rounds_map
        .into_iter()
        .map(|(round, step_ids)| Round {
            round,
            steps: step_ids,
        })
        .collect();

    Derivation {
        steps,
        rounds,
        cut,
        unreachable,
        cycles: Vec::new(),
        errors: Vec::new(),
        tips,
    }
}

// ---------------------------------------------------------------------------
// Target resolution after merges
// ---------------------------------------------------------------------------

/// The revision an input naming flake `(repository, dir)` targets once `merges`
/// have landed.
pub fn target(
    derivation: &Derivation,
    merges: &[MergedStep],
    repository: &str,
    dir: &str,
) -> Option<String> {
    let changing: BTreeSet<&str> = derivation
        .steps
        .iter()
        .filter(|s| same_repo(&s.repository, repository) && s.dirs.iter().any(|d| d == dir))
        .map(|s| s.id.as_str())
        .collect();
    merges
        .iter()
        .rev()
        .find(|m| changing.contains(m.step.as_str()))
        .map(|m| m.merge_commit.clone())
        .or_else(|| {
            derivation
                .tips
                .iter()
                .find(|(k, _)| same_repo(k, repository))
                .map(|(_, tip)| tip.clone())
        })
}

/// The revision a step's input targets once `merges` have landed.
pub fn input_target(merges: &[MergedStep], input: &StepInput) -> Option<String> {
    let waits: BTreeSet<&str> = if let Some(ref all) = input.after_all {
        all.iter().map(String::as_str).collect()
    } else if let Some(ref one) = input.after {
        BTreeSet::from([one.as_str()])
    } else {
        BTreeSet::new()
    };
    merges
        .iter()
        .rev()
        .find(|m| waits.contains(m.step.as_str()))
        .map(|m| m.merge_commit.clone())
        .or_else(|| input.tip.clone())
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

fn show_input(input: &StepInput) -> String {
    let mut out = input.name.clone();
    if let Some(ref old) = input.old_name {
        out.push_str(&format!(" (was {old})"));
    }
    out.push_str(&format!(" from {}", input.repository));
    if input.dir != "." {
        out.push_str(&format!(" {}", input.dir));
    }
    if let Some(ref git_ref) = input.git_ref {
        out.push_str(&format!(" at ref {git_ref}"));
    }
    if input.non_flake == Some(true) {
        out.push_str(" (flake = false)");
    }
    if input.pinned == Some(true) {
        out.push_str(&format!(" pinned to {}", short_rev(input.tip.as_deref())));
    }
    if let Some(ref renamed) = input.renamed_from {
        out.push_str(&format!(", renamed from {renamed}"));
    }
    out.push_str(&format!(": {}", short_rev(input.locked.as_deref())));
    if let Some(ref all) = input.after_all {
        out.push_str(&format!(" → the last merge of {}", all.join(", ")));
    } else if let Some(ref one) = input.after {
        out.push_str(&format!(" → the merge of {one}"));
    } else if input.tip.is_some() {
        out.push_str(&format!(" → {}", short_rev(input.tip.as_deref())));
    } else {
        out.push_str(" → latest");
    }
    out.push_str(&format!(" ({})", input.reasons.join(", ")));
    out
}

/// Formats detected dependency cycles with a suggested `cut:` entry.
pub fn show_cycles(cycles: &[Vec<CycleEdge>]) -> String {
    let mut out = String::new();
    for edges in cycles {
        out.push_str("A cycle that ignore-paths leaves, with no edge cut:\n");
        for e in edges {
            out.push_str(&format!(
                "  {} {} -> {} {} (input {})\n",
                e.flake, e.dir, e.input, e.input_dir, e.name
            ));
        }
    }
    out.push_str("Name one edge of each in the plan's cut, such as:\n");
    if let Some(first) = cycles.first().and_then(|c| c.first()) {
        out.push_str(&format!(
            "  cut:\n    - flake: {}\n      dir: {}\n      input: {}\n",
            first.flake,
            plan::render_value(&YamlValue::Str(first.dir.clone())),
            first.input
        ));
    }
    out
}

/// Formats a derivation as human-readable text.
pub fn show(derivation: &Derivation) -> String {
    let by_id: BTreeMap<&str, &Step> = derivation
        .steps
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let mut out = String::new();
    if derivation.steps.is_empty() {
        out.push_str("No step: no input is behind.\n");
    } else {
        for round in &derivation.rounds {
            out.push_str(&format!("Round {}\n", round.round));
            for id in &round.steps {
                if let Some(step) = by_id.get(id.as_str()) {
                    out.push_str(&format!("  {} on {}\n", step.id, step.branch));
                    for sf in &step.flakes {
                        for input in &sf.inputs {
                            out.push_str(&format!("    {}: {}\n", sf.dir, show_input(input)));
                        }
                    }
                    let needs = if step.needs.is_empty() {
                        "none".to_owned()
                    } else {
                        step.needs.join(", ")
                    };
                    out.push_str(&format!("    needs: {needs}\n"));
                }
            }
        }
    }

    if !derivation.cut.is_empty() {
        out.push_str("Cut edges\n");
        for c in &derivation.cut {
            out.push_str(&format!(
                "  {} {} -> {} (input {})\n",
                c.flake, c.dir, c.input, c.name
            ));
        }
    }

    if !derivation.unreachable.is_empty() {
        out.push_str("Unreachable nodes\n");
        for u in &derivation.unreachable {
            out.push_str(&format!(
                "  {} {}: {} names {} at {}\n",
                u.flake,
                u.dir,
                u.path.join(" -> "),
                u.repository,
                short_rev(u.locked.as_deref())
            ));
        }
    }

    out
}

/// Serializes the derivation as `plan --json` output.
pub fn as_data(derivation: &Derivation) -> Value {
    serde_json::json!({
        "rounds": derivation.rounds,
        "steps": derivation.steps,
        "cut": derivation.cut,
        "unreachable": derivation.unreachable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_rev_handles_non_ascii_without_panicking() {
        assert_eq!(short_rev(None), "null");
        assert_eq!(short_rev(Some("abc")), "abc");
        assert_eq!(short_rev(Some("αβγδεζηθικλμνξ")), "αβγδεζηθικλμ");
        assert_eq!(
            short_rev(Some("a\u{1F600}bcdefghijklmno")),
            "a\u{1F600}bcdefghijk"
        );
    }
}
