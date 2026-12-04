//! State folder layout, OS-locked `run.lock` / `run.json`, and bounded
//! cross-run `.checks/` slot locks (at most 2 concurrent checks per state root).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sysinfo::{Pid, ProcessesToUpdate, System};

use crate::journal;
use crate::step_states::RunIdentity;

/// Program state directory name under `XDG_STATE_HOME`.
pub const PROGRAM: &str = "nix-flake-bump-cascade";

/// Maximum number of concurrent check commands allowed under one state root.
pub const MACHINE_CHECKS: usize = 2;

const PROBE_PAUSE: Duration = Duration::from_millis(200);

static LOCK_REGISTRY: LazyLock<Mutex<BTreeMap<PathBuf, File>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Paths for a single plan's run folder under the state root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFiles {
    pub dir: PathBuf,
    pub journal: PathBuf,
    pub run_lock: PathBuf,
    pub run_json: PathBuf,
    pub merge_list: PathBuf,
    pub report: PathBuf,
    pub logs: PathBuf,
}

/// Process details stored in `run.json` or a check slot file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessDetails {
    pub pid: i64,
    #[serde(rename = "process-start")]
    pub process_start: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child: Option<RunIdentity>,
}

/// An error acquiring the run lock or check slot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct StateLockError {
    pub message: String,
    pub holder_pid: Option<i64>,
}

/// Computes the state root from environment variables (`XDG_STATE_HOME` or
/// `$HOME/.local/state`).
pub fn state_root(env: &BTreeMap<String, String>) -> PathBuf {
    let base = env
        .get("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env.get("HOME").map(String::as_str).unwrap_or("");
            Path::new(home).join(".local").join("state")
        });
    base.join(PROGRAM)
}

/// Computes all run file paths for `plan_name` under `root`.
pub fn run_files(root: &Path, plan_name: &str) -> RunFiles {
    let dir = root.join(plan_name);
    RunFiles {
        journal: dir.join("journal.jsonl"),
        run_lock: dir.join("run.lock"),
        run_json: dir.join("run.json"),
        merge_list: dir.join("merge-list.txt"),
        report: dir.join("report.md"),
        logs: dir.join("logs"),
        dir,
    }
}

/// Log file path for `step`'s `phase` under a run folder `dir`.
pub fn log_path(dir: &Path, step: &str, phase: &str) -> PathBuf {
    dir.join("logs").join(step).join(format!("{phase}.log"))
}

/// The `.checks` directory under `root`.
pub fn checks_dir(root: &Path) -> PathBuf {
    root.join(".checks")
}

/// Parses `run.json` or a check slot file's JSON details.
pub fn parse_details(text: &str) -> Option<ProcessDetails> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// Returns the start time of process `pid` as a string, or `None` if no such
/// process exists.
pub fn process_start(pid: i64) -> Option<String> {
    let u32_pid = u32::try_from(pid).ok()?;
    let target = Pid::from_u32(u32_pid);
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[target]), true);
    let proc_info = sys.process(target)?;
    Some(proc_info.start_time().to_string())
}

/// Builds a `RunIdentity` for `pid`.
pub fn process_id(pid: i64) -> RunIdentity {
    RunIdentity {
        pid,
        process_start: process_start(pid).unwrap_or_default(),
    }
}

/// Returns the current process's `RunIdentity`.
pub fn run_id() -> RunIdentity {
    process_id(i64::from(std::process::id()))
}

/// Checks whether the process described by `id` is still alive with the same
/// start time.
pub fn is_alive(id: &RunIdentity) -> bool {
    !id.process_start.is_empty() && process_start(id.pid).as_deref() == Some(&id.process_start)
}

fn lock_key(path: &Path) -> Result<PathBuf, StateLockError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let parent = abs.parent().unwrap_or_else(|| Path::new("/"));
    fs::create_dir_all(parent).map_err(|e| StateLockError {
        message: format!("failed to create lock directory {}: {e}", parent.display()),
        holder_pid: None,
    })?;
    let real_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let file_name = abs.file_name().unwrap_or_default();
    Ok(real_parent.join(file_name))
}

fn open_rw(path: &Path) -> Result<File, StateLockError> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| StateLockError {
            message: format!("failed to open lock file {}: {e}", path.display()),
            holder_pid: None,
        })
}

fn write_locked_text(file: &mut File, text: &str) -> Result<(), StateLockError> {
    file.set_len(0).map_err(|e| StateLockError {
        message: format!("failed to truncate lock file: {e}"),
        holder_pid: None,
    })?;
    file.seek(SeekFrom::Start(0)).map_err(|e| StateLockError {
        message: format!("failed to seek lock file: {e}"),
        holder_pid: None,
    })?;
    file.write_all(text.as_bytes())
        .map_err(|e| StateLockError {
            message: format!("failed to write lock file: {e}"),
            holder_pid: None,
        })?;
    file.sync_data().map_err(|e| StateLockError {
        message: format!("failed to sync lock file: {e}"),
        holder_pid: None,
    })?;
    Ok(())
}

fn read_locked_text(file: &mut File) -> String {
    let _ = file.seek(SeekFrom::Start(0));
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    text
}

fn try_take_lock(path: &Path) -> Result<Option<PathBuf>, StateLockError> {
    let key = lock_key(path)?;
    let mut registry = LOCK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if registry.contains_key(&key) {
        return Ok(None);
    }
    let mut file = open_rw(&key)?;
    match file.try_lock() {
        Ok(()) => {
            let line = format!(
                "{}\n",
                serde_json::to_string(&run_id()).unwrap_or_else(|_| "{}".to_owned())
            );
            write_locked_text(&mut file, &line)?;
            registry.insert(key.clone(), file);
            Ok(Some(key))
        }
        Err(_) => Ok(None),
    }
}

fn release_lock(key: &Path) {
    let mut registry = LOCK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(file) = registry.remove(key) {
        let _ = file.set_len(0);
        drop(file);
    }
}

fn is_locked(path: &Path) -> bool {
    let Ok(key) = lock_key(path) else {
        return false;
    };
    let registry = LOCK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if registry.contains_key(&key) {
        return true;
    }
    let Ok(file) = open_rw(&key) else {
        return false;
    };
    file.try_lock().is_err()
}

fn live_details(run_json: &Path) -> Option<ProcessDetails> {
    let text = fs::read_to_string(run_json).ok()?;
    let details = parse_details(&text)?;
    let id = RunIdentity {
        pid: details.pid,
        process_start: details.process_start.clone(),
    };
    is_alive(&id).then_some(details)
}

/// Returns details of the live run holding `run.lock`, or `None` if unlocked.
pub fn live_run(files: &RunFiles) -> Option<ProcessDetails> {
    if !files.run_lock.exists() || !is_locked(&files.run_lock) {
        return None;
    }
    if let Some(details) = live_details(&files.run_json) {
        return Some(details);
    }
    thread::sleep(PROBE_PAUSE);
    if is_locked(&files.run_lock) {
        Some(live_details(&files.run_json).unwrap_or(ProcessDetails {
            pid: 0,
            process_start: String::new(),
            plan: None,
            command: None,
            started: None,
            child: None,
        }))
    } else {
        None
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<(), StateLockError> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, text).map_err(|e| StateLockError {
        message: format!("failed to write {}: {e}", tmp.display()),
        holder_pid: None,
    })?;
    fs::rename(&tmp, path).map_err(|e| StateLockError {
        message: format!(
            "failed to rename {} to {}: {e}",
            tmp.display(),
            path.display()
        ),
        holder_pid: None,
    })?;
    Ok(())
}

/// Runs `f` while holding `run.lock` and publishing `run.json`.
pub fn with_run_lock<T>(
    files: &RunFiles,
    plan_file: &str,
    command: &str,
    f: impl FnOnce() -> T,
) -> Result<T, StateLockError> {
    let me = run_id();
    let mut key = None;
    for attempt in 0..=5 {
        if let Some(k) = try_take_lock(&files.run_lock)? {
            key = Some(k);
            break;
        }
        if attempt < 5 {
            thread::sleep(Duration::from_millis(20));
        }
    }

    let Some(lock_path) = key else {
        let holder = live_details(&files.run_json).or_else(|| live_run(files));
        let pid = holder.as_ref().map(|h| h.pid).filter(|&p| p > 0);
        let pid_note = pid.map(|p| format!(", process {p}")).unwrap_or_default();
        return Err(StateLockError {
            message: format!(
                "another run{pid_note}, holds {}: wait for it to end",
                files.run_lock.display()
            ),
            holder_pid: pid,
        });
    };

    let run_meta = json!({
        "pid": me.pid,
        "process-start": me.process_start,
        "plan": plan_file,
        "command": command,
        "started": journal::now_iso8601(),
    });
    let write_res = write_atomic(
        &files.run_json,
        &format!(
            "{}\n",
            serde_json::to_string(&run_meta).unwrap_or_else(|_| "{}".to_owned())
        ),
    );
    if let Err(err) = write_res {
        release_lock(&lock_path);
        return Err(err);
    }

    let result = f();

    if let Ok(text) = fs::read_to_string(&files.run_json)
        && let Some(details) = parse_details(&text)
        && details.pid == me.pid
        && details.process_start == me.process_start
    {
        let _ = fs::remove_file(&files.run_json);
    }
    release_lock(&lock_path);
    Ok(result)
}

fn slot_number(path: &Path) -> Option<usize> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".lock")?;
    stem.strip_prefix("slot-")?.parse::<usize>().ok()
}

/// Acquires one check slot under `dir` if fewer than `min(cap, MACHINE_CHECKS)`
/// slots are held.
pub fn take_check_slot(dir: &Path, cap: usize) -> Result<Option<PathBuf>, StateLockError> {
    let limit = cap.min(MACHINE_CHECKS);
    let guard_path = lock_key(&dir.join("guard.lock"))?;
    let mut registry = LOCK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let guard = open_rw(&guard_path)?;
    guard.lock().map_err(|e| StateLockError {
        message: format!("failed to lock guard {}: {e}", guard_path.display()),
        holder_pid: None,
    })?;

    let real_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut slots: Vec<(usize, PathBuf)> = fs::read_dir(&real_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let p = entry.ok()?.path();
            let num = slot_number(&p)?;
            Some((num, p))
        })
        .collect();
    slots.sort_by_key(|(num, _)| *num);

    let mut held_count = 0usize;
    let mut free_slot: Option<(PathBuf, File)> = None;
    let mut held_probe_files: Vec<File> = Vec::new();

    for (_, slot_path) in &slots {
        let key = real_dir.join(slot_path.file_name().unwrap_or_default());
        if registry.contains_key(&key) {
            held_count += 1;
            continue;
        }
        let mut file = open_rw(&key)?;
        if file.try_lock().is_err() {
            held_count += 1;
            continue;
        }
        let text = read_locked_text(&mut file);
        let child_alive = parse_details(&text)
            .and_then(|d| d.child)
            .is_some_and(|c| is_alive(&c));
        if child_alive {
            held_count += 1;
            drop(file);
        } else if free_slot.is_none() {
            free_slot = Some((key, file));
        } else {
            held_probe_files.push(file);
        }
    }

    let taken = if held_count < limit {
        if let Some((key, mut file)) = free_slot {
            let line = format!(
                "{}\n",
                serde_json::to_string(&run_id()).unwrap_or_else(|_| "{}".to_owned())
            );
            write_locked_text(&mut file, &line)?;
            registry.insert(key.clone(), file);
            Some(key)
        } else {
            let next_n = slots.iter().map(|(n, _)| *n).max().unwrap_or(0) + 1;
            let key = real_dir.join(format!("slot-{next_n}.lock"));
            let mut file = open_rw(&key)?;
            if file.try_lock().is_ok() {
                let line = format!(
                    "{}\n",
                    serde_json::to_string(&run_id()).unwrap_or_else(|_| "{}".to_owned())
                );
                write_locked_text(&mut file, &line)?;
                registry.insert(key.clone(), file);
                Some(key)
            } else {
                None
            }
        }
    } else {
        None
    };

    drop(held_probe_files);
    drop(guard);
    Ok(taken)
}

/// Records the PID of a spawned check child process inside its slot file.
pub fn record_check_child(slot: &Path, child_pid: i64) -> Result<(), StateLockError> {
    let mut registry = LOCK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(file) = registry.get_mut(slot) {
        let me = run_id();
        let payload = json!({
            "pid": me.pid,
            "process-start": me.process_start,
            "child": process_id(child_pid),
        });
        write_locked_text(
            file,
            &format!(
                "{}\n",
                serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
            ),
        )?;
    }
    Ok(())
}

/// Releases a previously acquired check slot.
pub fn release_check_slot(slot: &Path) {
    release_lock(slot);
}

/// Runs `f` while holding a check slot under `dir`. Returns `Ok(None)` if all
/// slots are currently occupied.
pub fn with_check_slot<T>(
    dir: &Path,
    cap: usize,
    f: impl FnOnce(&Path) -> T,
) -> Result<Option<T>, StateLockError> {
    let Some(slot) = take_check_slot(dir, cap)? else {
        return Ok(None);
    };
    let val = f(&slot);
    release_check_slot(&slot);
    Ok(Some(val))
}
