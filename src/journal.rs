//! Append-only JSONL run journal with OS-level exclusive/shared file locking
//! and pure validation/parsing core.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use jiff::Timestamp;
use serde_json::{Map, Value, json};

/// A step's execution phases in order.
pub const PHASES: &[&str] = &[
    "worktree", "rewrite", "update", "check", "commit", "push", "pr",
];

/// Valid failure kinds for a `failed` journal event.
pub const FAILURE_KINDS: &[&str] = &["update", "check", "push", "pr", "merge", "conflict"];

const CUT_REASON: &str = "not a JSON object: a writer stopped partway through it";

static JOURNAL_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// A malformed event found while reading a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedEvent {
    pub line: usize,
    pub problems: Vec<String>,
}

/// Result of parsing a journal's text.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalRead {
    pub events: Vec<Value>,
    pub cut: Option<usize>,
    pub bad: Option<usize>,
    pub malformed: Option<MalformedEvent>,
}

/// An error loading or appending to a journal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct JournalError {
    pub message: String,
    pub line: Option<usize>,
}

/// Current UTC timestamp formatted as RFC 3339.
pub fn now_iso8601() -> String {
    Timestamp::now().to_string()
}

fn is_valid_target(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    let has_dir = obj.get("dir").is_some_and(Value::is_string);
    let has_input = obj.get("input").is_some_and(Value::is_string);
    let valid_target = obj.get("target").is_some_and(|t| {
        t.is_string()
            || t.as_object().is_some_and(|m| {
                m.get("repository").is_some_and(Value::is_string)
                    && m.get("branch").is_some_and(Value::is_string)
            })
    });
    has_dir && has_input && valid_target
}

fn derivation_problems(steps_val: &Value) -> Vec<String> {
    let Some(steps) = steps_val.as_array() else {
        return vec!["snapshot steps isn't a list of steps".to_owned()];
    };
    if !steps.iter().all(Value::is_object) {
        return vec!["snapshot steps isn't a list of steps".to_owned()];
    }

    let mut problems = Vec::new();
    let mut ids = BTreeSet::new();
    let mut repo_branches = BTreeSet::new();
    let mut dup_id = false;
    let mut dup_repo_branch = false;

    for step in steps {
        let id = step.get("id").and_then(Value::as_str);
        let repo = step.get("repository").and_then(Value::as_str);
        let branch = step.get("branch").and_then(Value::as_str);
        if id.is_none() || repo.is_none() || branch.is_none() {
            problems.push(format!(
                "snapshot step {step} lacks an id, a repository or a branch"
            ));
        }
        let targets_ok = step
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(is_valid_target));
        if !targets_ok {
            problems.push(format!(
                "snapshot step {}'s targets aren't a list of targets, each a dir, an input, and a target that is a revision or a repository and branch",
                id.unwrap_or("null")
            ));
        }
        if let Some(id_str) = id
            && !ids.insert(id_str.to_owned())
        {
            dup_id = true;
        }
        if let (Some(r), Some(b)) = (repo, branch)
            && !repo_branches.insert((r.to_ascii_lowercase(), b.to_ascii_lowercase()))
        {
            dup_repo_branch = true;
        }
    }

    if dup_id {
        problems.push("snapshot steps repeat an id".to_owned());
    }
    if dup_repo_branch {
        problems.push(
            "snapshot steps repeat a branch of one repository, compared without case".to_owned(),
        );
    }
    problems
}

/// Validates a single journal event object, returning any schema problems.
pub fn event_problems(event: &Value) -> Vec<String> {
    let Some(obj) = event.as_object() else {
        return vec!["event isn't a JSON object".to_owned()];
    };
    let Some(kind) = obj.get("event").and_then(Value::as_str) else {
        return vec!["unknown event null".to_owned()];
    };

    let required: &[&str] = match kind {
        "snapshot" => &["steps"],
        "phase" => &["step", "phase", "status"],
        "opened" => &["step", "pr", "commit"],
        "merged" => &["step", "pr", "merge-commit"],
        "failed" => &["step", "kind"],
        "skipped" => &["reason"],
        "retried" => &["step"],
        "adopted" => &["step", "commit"],
        other => return vec![format!("unknown event \"{other}\"")],
    };

    let mut problems: Vec<String> = required
        .iter()
        .filter(|k| obj.get(**k).is_none_or(Value::is_null))
        .map(|k| format!("{kind} lacks {k}"))
        .collect();

    if kind == "snapshot"
        && let Some(steps) = obj.get("steps")
        && !steps.is_null()
    {
        problems.extend(derivation_problems(steps));
    }

    if kind == "skipped" {
        let has_step = obj.get("step").is_some_and(|v| !v.is_null());
        let has_line = obj.get("line").is_some_and(|v| !v.is_null());
        if has_step == has_line {
            problems.push("skipped names a step or a journal line, one of the two".to_owned());
        }
    }

    if kind == "phase" {
        let phase = obj.get("phase").and_then(Value::as_str);
        if !phase.is_some_and(|p| PHASES.contains(&p)) {
            problems.push(format!("unknown phase {:?}", obj.get("phase")));
        }
        let status = obj.get("status").and_then(Value::as_str);
        if !matches!(status, Some("started" | "done")) {
            problems.push(format!("unknown phase status {:?}", obj.get("status")));
        }
        if status == Some("started") {
            let valid_run = obj.get("pid").is_some_and(Value::is_i64)
                && obj.get("process-start").is_some_and(Value::is_string);
            if !valid_run {
                problems.push(
                    "a started phase lacks the pid and process-start of the run that started it"
                        .to_owned(),
                );
            }
        }
    }

    if kind == "failed" {
        let fkind = obj.get("kind").and_then(Value::as_str);
        if !fkind.is_some_and(|k| FAILURE_KINDS.contains(&k)) {
            problems.push(format!("unknown failure kind {:?}", obj.get("kind")));
        }
    }

    problems
}

/// Serializes one event as a single JSONL line ending in `\n`.
pub fn event_line(event: &Value) -> String {
    let json_text = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_owned());
    format!("{json_text}\n")
}

fn parse_object(line: &str) -> Option<Value> {
    let val: Value = serde_json::from_str(line).ok()?;
    val.is_object().then_some(val)
}

/// Parses journal text into events and detects a cut trailing line, any bad
/// unreadable line, or the first malformed event.
pub fn read_journal(text: &str) -> JournalRead {
    let whole = text.is_empty() || text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines: Vec<&str> = if body.is_empty() {
        Vec::new()
    } else {
        body.split('\n').collect()
    };

    let numbered: Vec<(usize, &str, Option<Value>)> = lines
        .iter()
        .enumerate()
        .map(|(idx, line)| (idx + 1, *line, parse_object(line)))
        .collect();

    let marked: BTreeSet<usize> = numbered
        .iter()
        .filter_map(|(_, _, obj)| {
            let o = obj.as_ref()?;
            if o.get("event").and_then(Value::as_str) == Some("skipped") {
                o.get("line")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
            } else {
                None
            }
        })
        .collect();

    let last_n = lines.len();
    let unreadable: Vec<usize> = numbered
        .iter()
        .filter(|(n, line, obj)| obj.is_none() && !line.trim().is_empty() && !marked.contains(n))
        .map(|(n, _, _)| *n)
        .collect();

    let cut = if whole {
        None
    } else {
        unreadable.iter().copied().find(|&n| n == last_n)
    };
    let bad = unreadable.into_iter().find(|&n| Some(n) != cut);
    let malformed = numbered.iter().find_map(|(n, _, obj)| {
        let o = obj.as_ref()?;
        let probs = event_problems(o);
        (!probs.is_empty()).then_some(MalformedEvent {
            line: *n,
            problems: probs,
        })
    });
    let events = numbered.into_iter().filter_map(|(_, _, obj)| obj).collect();

    JournalRead {
        events,
        cut,
        bad,
        malformed,
    }
}

// ---------------------------------------------------------------------------
// Effectful file operations (OS file locks)
// ---------------------------------------------------------------------------

fn write_lines(path: &Path, events: &[Value]) -> Result<Option<Value>, JournalError> {
    let _guard = JOURNAL_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| JournalError {
            message: format!(
                "failed to create journal directory {}: {e}",
                parent.display()
            ),
            line: None,
        })?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| JournalError {
            message: format!("failed to open journal {}: {e}", path.display()),
            line: None,
        })?;
    file.lock().map_err(|e| JournalError {
        message: format!("failed to lock journal {}: {e}", path.display()),
        line: None,
    })?;

    let mut existing = Vec::new();
    file.read_to_end(&mut existing).map_err(|e| JournalError {
        message: format!("failed to read journal {}: {e}", path.display()),
        line: None,
    })?;

    let cut = if !existing.is_empty() && existing.last() != Some(&b'\n') {
        let newlines = existing.iter().filter(|&&b| b == b'\n').count();
        Some(newlines + 1)
    } else {
        None
    };

    let marker = cut.map(|line_no| {
        json!({
            "time": now_iso8601(),
            "event": "skipped",
            "line": line_no,
            "reason": CUT_REASON,
        })
    });

    let mut payload = String::new();
    if let Some(ref m) = marker {
        payload.push('\n');
        payload.push_str(&event_line(m));
    }
    for ev in events {
        payload.push_str(&event_line(ev));
    }

    if !payload.is_empty() {
        file.seek(SeekFrom::End(0)).map_err(|e| JournalError {
            message: format!("failed to seek journal {}: {e}", path.display()),
            line: None,
        })?;
        file.write_all(payload.as_bytes())
            .map_err(|e| JournalError {
                message: format!("failed to write journal {}: {e}", path.display()),
                line: None,
            })?;
        file.sync_data().map_err(|e| JournalError {
            message: format!("failed to sync journal {}: {e}", path.display()),
            line: None,
        })?;
    }

    Ok(marker)
}

/// Appends one event (stamping `time` if absent) to `path` under an exclusive
/// OS lock, refusing malformed events without touching disk.
pub fn append(path: &Path, event: &Value) -> Result<Value, JournalError> {
    let stamped = match event {
        Value::Object(map) => {
            let mut merged = Map::new();
            merged.insert("time".to_owned(), Value::String(now_iso8601()));
            for (k, v) in map {
                merged.insert(k.clone(), v.clone());
            }
            Value::Object(merged)
        }
        other @ (Value::Null
        | Value::Bool(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Array(_)) => other.clone(),
    };

    let probs = event_problems(&stamped);
    if !probs.is_empty() {
        return Err(JournalError {
            message: format!("the journal can't hold {stamped}: {}", probs.join("; ")),
            line: None,
        });
    }

    write_lines(path, std::slice::from_ref(&stamped))?;
    Ok(stamped)
}

/// Reads the journal at `path` under a shared OS lock without modifying it.
pub fn read_events(path: &Path) -> Result<JournalRead, JournalError> {
    let _guard = JOURNAL_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !path.exists() {
        return Ok(read_journal(""));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| JournalError {
            message: format!("failed to open journal {}: {e}", path.display()),
            line: None,
        })?;
    file.lock_shared().map_err(|e| JournalError {
        message: format!("failed to lock journal {}: {e}", path.display()),
        line: None,
    })?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| JournalError {
        message: format!("failed to read journal {}: {e}", path.display()),
        line: None,
    })?;
    Ok(read_journal(&text))
}

/// Marks a cut trailing line with a `skipped` event if present.
pub fn mark_cut(path: &Path) -> Result<Option<Value>, JournalError> {
    write_lines(path, &[])
}

/// Loads all events for a run holding the run lock, reporting and marking a
/// trailing cut line, and stopping on any other bad or malformed line.
pub fn load(path: &Path, mut warn: impl FnMut(&str)) -> Result<Vec<Value>, JournalError> {
    let read = read_events(path)?;
    if let Some(bad_line) = read.bad {
        return Err(JournalError {
            message: format!(
                "the journal {}'s line {bad_line} isn't a JSON object; each line is written whole, so something else changed it, and the run stops rather than guess what it held",
                path.display()
            ),
            line: Some(bad_line),
        });
    }
    if let Some(malformed) = read.malformed {
        return Err(JournalError {
            message: format!(
                "the journal {}'s line {} holds an event the journal can't hold: {}; the run stops rather than guess what it meant",
                path.display(),
                malformed.line,
                malformed.problems.join("; ")
            ),
            line: Some(malformed.line),
        });
    }
    let mut events = read.events;
    if let Some(cut_line) = read.cut {
        warn(&format!(
            "the journal {}'s last line, line {cut_line}, isn't a JSON object, as a writer stopped partway through it leaves it; skipping it",
            path.display()
        ));
        if let Some(marker) = mark_cut(path)? {
            events.push(marker);
        }
    }
    Ok(events)
}
