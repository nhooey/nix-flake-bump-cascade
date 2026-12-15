//! Pure fold from journal events to each cascade step's derived state across
//! snapshot epochs.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::journal;
use crate::steps::{StepTarget, TargetRef};

/// Minimal step descriptor required by the state fold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldStep {
    pub id: String,
    pub needs: Vec<String>,
    pub repository: String,
    pub branch: String,
    pub targets: Vec<StepTarget>,
}

/// Identity of a live run process holding `run.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunIdentity {
    pub pid: i64,
    #[serde(rename = "process-start")]
    pub process_start: String,
}

/// Result of isolating failed steps and pruning only their transitive
/// dependents in the DAG, leaving independent branches continuable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockerPartition {
    /// Step IDs whose own execution failed.
    pub failed: BTreeSet<String>,
    /// Transitive dependents of `failed`, mapped to their direct failed/pruned
    /// upstream dependencies.
    pub pruned: BTreeMap<String, Vec<String>>,
    /// Independent step IDs neither failed nor transitively dependent on any failure.
    pub independent: BTreeSet<String>,
}

/// Partitions `steps` into `failed`, their transitive dependents (`pruned`),
/// and `independent` DAG branches that can continue advancing.
pub fn partition_dag_blockers(
    steps: &[FoldStep],
    failed_ids: &BTreeSet<String>,
) -> BlockerPartition {
    let failed: BTreeSet<String> = steps
        .iter()
        .filter(|s| failed_ids.contains(&s.id))
        .map(|s| s.id.clone())
        .collect();

    let mut pruned_ids: BTreeSet<String> = BTreeSet::new();
    loop {
        let stopped: BTreeSet<&str> = failed
            .iter()
            .chain(pruned_ids.iter())
            .map(String::as_str)
            .collect();
        let added: Vec<String> = steps
            .iter()
            .filter(|s| {
                !failed.contains(&s.id)
                    && !pruned_ids.contains(&s.id)
                    && s.needs.iter().any(|n| stopped.contains(n.as_str()))
            })
            .map(|s| s.id.clone())
            .collect();
        if added.is_empty() {
            break;
        }
        pruned_ids.extend(added);
    }

    let stopped: BTreeSet<&str> = failed
        .iter()
        .chain(pruned_ids.iter())
        .map(String::as_str)
        .collect();
    let pruned: BTreeMap<String, Vec<String>> = steps
        .iter()
        .filter(|s| pruned_ids.contains(&s.id))
        .map(|s| {
            let blockers = s
                .needs
                .iter()
                .filter(|n| stopped.contains(n.as_str()))
                .cloned()
                .collect();
            (s.id.clone(), blockers)
        })
        .collect();

    let independent: BTreeSet<String> = steps
        .iter()
        .filter(|s| !failed.contains(&s.id) && !pruned_ids.contains(&s.id))
        .map(|s| s.id.clone())
        .collect();

    BlockerPartition {
        failed,
        pruned,
        independent,
    }
}

/// Derived state of one step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepState {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<bool>,
    #[serde(rename = "next-phase", skip_serializing_if = "Option::is_none")]
    pub next_phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(rename = "failed-phase", skip_serializing_if = "Option::is_none")]
    pub failed_phase: Option<String>,
    #[serde(rename = "blocked-by", skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "reuse-pr", skip_serializing_if = "Option::is_none")]
    pub reuse_pr: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(rename = "merge-commit", skip_serializing_if = "Option::is_none")]
    pub merge_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub logs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Fresh,
    Started,
    Between,
    Opened,
    Failed,
    Skipped,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StepRecord {
    mode: Mode,
    done: BTreeSet<String>,
    phase: Option<String>,
    run: Option<RunIdentity>,
    kind: Option<String>,
    failed_phase: Option<String>,
    pr: Option<i64>,
    url: Option<String>,
    commit: Option<String>,
    merge_commit: Option<String>,
    reason: Option<String>,
    worktree: Option<String>,
    logs: BTreeMap<String, String>,
}

impl StepRecord {
    fn fresh() -> Self {
        Self {
            mode: Mode::Fresh,
            done: BTreeSet::new(),
            phase: None,
            run: None,
            kind: None,
            failed_phase: None,
            pr: None,
            url: None,
            commit: None,
            merge_commit: None,
            reason: None,
            worktree: None,
            logs: BTreeMap::new(),
        }
    }

    fn carries(&self) -> bool {
        matches!(self.mode, Mode::Merged | Mode::Skipped) || self.pr.is_some()
    }

    fn is_running(&self, live: Option<&RunIdentity>) -> bool {
        self.mode == Mode::Started && live.is_some() && self.run.as_ref() == live
    }

    fn is_waiting(&self, live: Option<&RunIdentity>) -> bool {
        matches!(self.mode, Mode::Fresh | Mode::Between)
            || (self.mode == Mode::Started && !self.is_running(live))
    }

    fn next_phase(&self) -> String {
        if self.mode == Mode::Started
            && let Some(ref p) = self.phase
        {
            return p.clone();
        }
        let last_done_idx = journal::PHASES
            .iter()
            .enumerate()
            .filter(|(_, p)| self.done.contains(**p))
            .map(|(i, _)| i)
            .next_back();
        match last_done_idx {
            None => journal::PHASES[0].to_owned(),
            Some(idx) => journal::PHASES
                .get(idx + 1)
                .copied()
                .unwrap_or("pr")
                .to_owned(),
        }
    }
}

/// Case-insensitive `(repository, branch)` key that carries a step across
/// snapshots.
pub fn step_key(repository: &str, branch: &str) -> (String, String) {
    (repository.to_ascii_lowercase(), branch.to_ascii_lowercase())
}

/// Whether two target lists represent the same set of targets.
pub fn same_targets(a: &[StepTarget], b: &[StepTarget]) -> bool {
    let sa: BTreeSet<&StepTarget> = a.iter().collect();
    let sb: BTreeSet<&StepTarget> = b.iter().collect();
    sa == sb
}

fn carry_over(
    record: &StepRecord,
    earlier: &[StepTarget],
    current: &[StepTarget],
) -> Option<StepRecord> {
    let same = same_targets(earlier, current);
    match record.mode {
        Mode::Merged => same.then(|| record.clone()),
        Mode::Skipped => Some(record.clone()),
        Mode::Fresh | Mode::Started | Mode::Between | Mode::Opened | Mode::Failed => {
            record.pr.map(|pr| {
                if same {
                    record.clone()
                } else {
                    StepRecord {
                        pr: Some(pr),
                        url: record.url.clone(),
                        ..StepRecord::fresh()
                    }
                }
            })
        }
    }
}

fn phases_before(phase: &str) -> BTreeSet<String> {
    journal::PHASES
        .iter()
        .take_while(|&&p| p != phase)
        .map(|&p| p.to_owned())
        .collect()
}

fn advance(record: &StepRecord, event: &Value) -> StepRecord {
    let mut rec = record.clone();
    let ev_name = event.get("event").and_then(Value::as_str).unwrap_or("");
    let ev_phase = event.get("phase").and_then(Value::as_str);

    if let Some(wt) = event.get("worktree").and_then(Value::as_str) {
        rec.worktree = Some(wt.to_owned());
    }
    if let Some(log) = event.get("log").and_then(Value::as_str) {
        if let Some(p) = ev_phase {
            rec.logs.insert(p.to_owned(), log.to_owned());
        } else if ev_name == "failed" {
            rec.logs.insert("failed".to_owned(), log.to_owned());
        }
    }

    if rec.mode == Mode::Merged {
        return rec;
    }
    if ev_name == "merged" {
        rec.mode = Mode::Merged;
        if let Some(pr) = event.get("pr").and_then(Value::as_i64) {
            rec.pr = Some(pr);
        }
        if let Some(mc) = event.get("merge-commit").and_then(Value::as_str) {
            rec.merge_commit = Some(mc.to_owned());
        }
        if let Some(url) = event.get("url").and_then(Value::as_str) {
            rec.url = Some(url.to_owned());
        }
        return rec;
    }
    if ev_name == "retried" {
        return StepRecord {
            pr: rec.pr,
            url: rec.url,
            ..StepRecord::fresh()
        };
    }
    if rec.mode == Mode::Skipped {
        return rec;
    }
    if ev_name == "skipped" {
        rec.mode = Mode::Skipped;
        rec.reason = event
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return rec;
    }
    if ev_name == "failed" {
        let failed_phase = ev_phase.map(str::to_owned).or_else(|| rec.phase.clone());
        rec.mode = Mode::Failed;
        rec.phase = None;
        rec.run = None;
        rec.kind = event.get("kind").and_then(Value::as_str).map(str::to_owned);
        rec.reason = event
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        rec.failed_phase = failed_phase;
        return rec;
    }
    if ev_name == "adopted" {
        if rec.mode == Mode::Failed {
            let resume = if rec.kind.as_deref() == Some("update") {
                "rewrite"
            } else {
                "check"
            };
            rec.mode = Mode::Between;
            rec.kind = None;
            rec.reason = None;
            rec.failed_phase = None;
            rec.commit = event
                .get("commit")
                .and_then(Value::as_str)
                .map(str::to_owned);
            rec.done = phases_before(resume);
        }
        return rec;
    }
    if rec.mode == Mode::Failed {
        return rec;
    }
    if ev_name == "opened" {
        rec.mode = Mode::Opened;
        rec.url = event.get("url").and_then(Value::as_str).map(str::to_owned);
        if let Some(pr) = event.get("pr").and_then(Value::as_i64) {
            rec.pr = Some(pr);
        }
        if let Some(c) = event.get("commit").and_then(Value::as_str) {
            rec.commit = Some(c.to_owned());
        }
        return rec;
    }
    if rec.mode == Mode::Opened {
        return rec;
    }
    if ev_name == "phase" {
        let status = event.get("status").and_then(Value::as_str);
        if status == Some("started") {
            rec.mode = Mode::Started;
            rec.phase = ev_phase.map(str::to_owned);
            if let (Some(pid), Some(ps)) = (
                event.get("pid").and_then(Value::as_i64),
                event.get("process-start").and_then(Value::as_str),
            ) {
                rec.run = Some(RunIdentity {
                    pid,
                    process_start: ps.to_owned(),
                });
            }
        } else if status == Some("done") {
            rec.mode = Mode::Between;
            if let Some(p) = ev_phase {
                rec.done.insert(p.to_owned());
            }
            rec.phase = None;
            rec.run = None;
            if let Some(c) = event.get("commit").and_then(Value::as_str) {
                rec.commit = Some(c.to_owned());
            }
        }
    }
    rec
}

#[derive(Debug, Clone)]
struct SnapshotStep {
    id: String,
    repository: String,
    branch: String,
    targets: Vec<StepTarget>,
}

fn parse_snapshot_steps(ev: &Value) -> Vec<SnapshotStep> {
    ev.get("steps")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|s| {
                    let id = s.get("id")?.as_str()?.to_owned();
                    let repository = s.get("repository")?.as_str()?.to_owned();
                    let branch = s.get("branch")?.as_str()?.to_owned();
                    let targets = s
                        .get("targets")?
                        .as_array()?
                        .iter()
                        .filter_map(|t| {
                            let dir = t.get("dir")?.as_str()?.to_owned();
                            let input = t.get("input")?.as_str()?.to_owned();
                            let target_val = t.get("target")?;
                            let target = if let Some(rev) = target_val.as_str() {
                                TargetRef::Rev(rev.to_owned())
                            } else {
                                TargetRef::StepBranch {
                                    repository: target_val.get("repository")?.as_str()?.to_owned(),
                                    branch: target_val.get("branch")?.as_str()?.to_owned(),
                                }
                            };
                            Some(StepTarget { dir, input, target })
                        })
                        .collect();
                    Some(SnapshotStep {
                        id,
                        repository,
                        branch,
                        targets,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Extracts `FoldStep` descriptors from the latest `snapshot` event in `events`,
/// or returns `None` if no `snapshot` event has been recorded yet.
pub fn latest_snapshot_steps(events: &[Value]) -> Option<Vec<FoldStep>> {
    let last_snapshot = events
        .iter()
        .rev()
        .find(|ev| ev.get("event").and_then(Value::as_str) == Some("snapshot"))?;
    let steps = parse_snapshot_steps(last_snapshot)
        .into_iter()
        .map(|s| FoldStep {
            id: s.id,
            needs: Vec::new(),
            repository: s.repository,
            branch: s.branch,
            targets: s.targets,
        })
        .collect();
    Some(steps)
}

struct Epoch<'a> {
    steps: Option<Vec<SnapshotStep>>,
    events: Vec<&'a Value>,
}

fn split_epochs(events: &[Value]) -> Vec<Epoch<'_>> {
    events.iter().fold(
        vec![Epoch {
            steps: None,
            events: Vec::new(),
        }],
        |mut acc, ev| {
            if ev.get("event").and_then(Value::as_str) == Some("snapshot") {
                acc.push(Epoch {
                    steps: Some(parse_snapshot_steps(ev)),
                    events: Vec::new(),
                });
            } else if let Some(last) = acc.last_mut() {
                last.events.push(ev);
            }
            acc
        },
    )
}

fn fold_records(
    initial: BTreeMap<String, StepRecord>,
    events: &[&Value],
) -> BTreeMap<String, StepRecord> {
    events.iter().fold(initial, |mut acc, ev| {
        if let Some(step_id) = ev.get("step").and_then(Value::as_str)
            && let Some(rec) = acc.get(step_id)
        {
            let next = advance(rec, ev);
            acc.insert(step_id.to_owned(), next);
        }
        acc
    })
}

/// Folds `events` over `steps` (the current snapshot's steps) and `live` (the
/// identity of the run currently holding `run.lock`, if any) into a map of
/// `step_id -> StepState`.
pub fn step_states(
    steps: &[FoldStep],
    events: &[Value],
    live: Option<&RunIdentity>,
) -> Result<BTreeMap<String, StepState>, String> {
    for ev in events {
        let probs = journal::event_problems(ev);
        if !probs.is_empty() {
            return Err(format!("the fold can't read {ev}: {}", probs.join("; ")));
        }
    }

    let epochs = split_epochs(events);
    let carried: BTreeMap<(String, String), (StepRecord, Vec<StepTarget>)> = epochs
        [..epochs.len().saturating_sub(1)]
        .iter()
        .fold(BTreeMap::new(), |mut acc, epoch| {
            if let Some(ref epoch_steps) = epoch.steps {
                let initial: BTreeMap<String, StepRecord> = epoch_steps
                    .iter()
                    .map(|s| {
                        let key = step_key(&s.repository, &s.branch);
                        let rec = acc
                            .get(&key)
                            .and_then(|(r, prev_targets)| carry_over(r, prev_targets, &s.targets))
                            .unwrap_or_else(StepRecord::fresh);
                        (s.id.clone(), rec)
                    })
                    .collect();
                let folded = fold_records(initial, &epoch.events);
                for s in epoch_steps {
                    let key = step_key(&s.repository, &s.branch);
                    if let Some(rec) = folded.get(&s.id) {
                        if rec.carries() {
                            acc.insert(key, (rec.clone(), s.targets.clone()));
                        } else {
                            acc.remove(&key);
                        }
                    }
                }
            }
            acc
        });

    let last_events = epochs.last().map(|e| e.events.as_slice()).unwrap_or(&[]);

    let current_initial: BTreeMap<String, StepRecord> = steps
        .iter()
        .map(|s| {
            let key = step_key(&s.repository, &s.branch);
            let rec = carried
                .get(&key)
                .and_then(|(r, prev_targets)| carry_over(r, prev_targets, &s.targets))
                .unwrap_or_else(StepRecord::fresh);
            (s.id.clone(), rec)
        })
        .collect();

    let by_id = fold_records(current_initial, last_events);

    // Fixpoint for blocked steps: prune only transitive dependents of failed steps
    // while leaving independent DAG branches free to advance.
    let failed_ids: BTreeSet<String> = by_id
        .iter()
        .filter(|(_, r)| r.mode == Mode::Failed)
        .map(|(id, _)| id.clone())
        .collect();
    let waiting_ids: BTreeSet<&str> = steps
        .iter()
        .filter(|s| by_id.get(&s.id).is_some_and(|r| r.is_waiting(live)))
        .map(|s| s.id.as_str())
        .collect();

    let waiting_or_failed: Vec<FoldStep> = steps
        .iter()
        .filter(|s| failed_ids.contains(&s.id) || waiting_ids.contains(s.id.as_str()))
        .cloned()
        .collect();
    let blocked_ids: BTreeSet<String> = partition_dag_blockers(&waiting_or_failed, &failed_ids)
        .pruned
        .into_keys()
        .collect();

    let state_of = |id: &str| -> &'static str {
        if blocked_ids.contains(id) {
            return "blocked";
        }
        match by_id.get(id) {
            None => "pending",
            Some(r) if r.is_waiting(live) => "pending",
            Some(r) => match r.mode {
                Mode::Started => "running",
                Mode::Opened => "opened",
                Mode::Merged => "merged",
                Mode::Failed => "failed",
                Mode::Skipped => "skipped",
                Mode::Fresh | Mode::Between => "pending",
            },
        }
    };

    let result = steps
        .iter()
        .map(|s| {
            let rec = by_id.get(&s.id).cloned().unwrap_or_else(StepRecord::fresh);
            let st = state_of(&s.id);
            let show_pr = matches!(st, "opened" | "merged");
            let reuse_pr = if matches!(st, "pending" | "running" | "failed" | "blocked") {
                rec.pr
            } else {
                None
            };

            let (ready, next_phase, phase, kind, failed_phase, blocked_by) = match st {
                "pending" => {
                    let is_ready = s
                        .needs
                        .iter()
                        .all(|n| matches!(state_of(n), "merged" | "skipped"));
                    (
                        Some(is_ready),
                        Some(rec.next_phase()),
                        None,
                        None,
                        None,
                        None,
                    )
                }
                "running" => (None, None, rec.phase.clone(), None, None, None),
                "failed" => (
                    None,
                    None,
                    None,
                    rec.kind.clone(),
                    rec.failed_phase.clone(),
                    None,
                ),
                "blocked" => {
                    let blockers: Vec<String> = s
                        .needs
                        .iter()
                        .filter(|n| matches!(state_of(n), "failed" | "blocked"))
                        .cloned()
                        .collect();
                    (None, None, None, None, None, Some(blockers))
                }
                _ => (None, None, None, None, None, None),
            };

            (
                s.id.clone(),
                StepState {
                    state: st.to_owned(),
                    ready,
                    next_phase,
                    phase,
                    kind,
                    failed_phase,
                    blocked_by,
                    pr: show_pr.then_some(rec.pr).flatten(),
                    url: show_pr.then_some(rec.url).flatten(),
                    reuse_pr,
                    commit: rec.commit,
                    merge_commit: rec.merge_commit,
                    reason: rec.reason,
                    worktree: rec.worktree,
                    logs: rec.logs,
                },
            )
        })
        .collect();

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_step(id: &str, needs: &[&str]) -> FoldStep {
        FoldStep {
            id: id.to_owned(),
            needs: needs.iter().map(|s| (*s).to_owned()).collect(),
            repository: id.split('~').next().unwrap_or(id).to_owned(),
            branch: format!("bump-{id}"),
            targets: Vec::new(),
        }
    }

    #[test]
    fn partition_dag_blockers_prunes_only_transitive_dependents() {
        let steps = vec![
            mk_step("octo/a-leaf~1", &[]),
            mk_step("octo/a-mid~1", &["octo/a-leaf~1"]),
            mk_step("octo/a-top~1", &["octo/a-mid~1"]),
            mk_step("octo/b-leaf~1", &[]),
            mk_step("octo/b-mid~1", &["octo/b-leaf~1"]),
            mk_step("octo/b-top~1", &["octo/b-mid~1"]),
        ];
        let failed = BTreeSet::from(["octo/a-leaf~1".to_owned()]);
        let part = partition_dag_blockers(&steps, &failed);

        assert_eq!(part.failed, BTreeSet::from(["octo/a-leaf~1".to_owned()]));
        assert_eq!(
            part.pruned,
            BTreeMap::from([
                ("octo/a-mid~1".to_owned(), vec!["octo/a-leaf~1".to_owned()]),
                ("octo/a-top~1".to_owned(), vec!["octo/a-mid~1".to_owned()]),
            ])
        );
        assert_eq!(
            part.independent,
            BTreeSet::from([
                "octo/b-leaf~1".to_owned(),
                "octo/b-mid~1".to_owned(),
                "octo/b-top~1".to_owned(),
            ])
        );
    }
}
