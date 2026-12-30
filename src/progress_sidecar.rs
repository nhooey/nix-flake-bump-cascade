//! Atomic structured progress sidecar writer for `$XDG_STATE_HOME/agent-runs/<run-id>.json`.
//!
//! Pure core functions handle run-id sanitization, path construction, environment-snapshot
//! resolution, and immutable payload transitions. The thin effectful shell performs POSIX XDG
//! directory lookup via `etcetera`, atomic write-and-rename via `tempfile::NamedTempFile`,
//! and RAII cleanup on `Drop`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use etcetera::base_strategy::{BaseStrategy, Xdg};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

/// Subdirectory under `$XDG_STATE_HOME` storing live agent run sidecars.
pub const AGENT_RUNS_DIR: &str = "agent-runs";

/// Tool identifier recorded in emitted progress sidecars.
pub const TOOL_NAME: &str = "nix-flake-bump-cascade";

/// Errors returned while resolving, serializing, or persisting a progress sidecar.
#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    /// Failed to determine the POSIX XDG state directory.
    #[error("could not resolve XDG state directory: {0}")]
    Xdg(String),

    /// Filesystem I/O error creating directories, writing temp files, or removing the sidecar.
    #[error("progress sidecar I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Failed to atomically rename the temporary file to the sidecar target path.
    #[error("failed to atomically persist progress sidecar at {path}: {source}")]
    Persist {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Failed to serialize the sidecar payload as JSON.
    #[error("failed to serialize progress sidecar: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Lifecycle status written in the sidecar's `status` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SidecarStatus {
    Running,
    Completed,
    Failed,
}

/// Structured JSON schema written to `$XDG_STATE_HOME/agent-runs/<run-id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressPayload {
    pub run_id: String,
    pub tool: String,
    pub repo: String,
    pub step: String,
    pub pid: u32,
    pub started_at: String,
    pub deadline_at: Option<String>,
    pub completed: usize,
    pub total: usize,
    pub status: SidecarStatus,
}

impl ProgressPayload {
    /// Builds an initial `running` sidecar payload with `deadline_at: None`.
    #[must_use]
    pub fn running(
        run_id: impl Into<String>,
        repo: impl Into<String>,
        step: impl Into<String>,
        pid: u32,
        started_at: impl Into<String>,
        completed: usize,
        total: usize,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            tool: TOOL_NAME.to_owned(),
            repo: repo.into(),
            step: step.into(),
            pid,
            started_at: started_at.into(),
            deadline_at: None,
            completed,
            total,
            status: SidecarStatus::Running,
        }
    }

    /// Returns a copy of this payload with `deadline_at` updated.
    #[must_use]
    pub fn with_deadline_at(mut self, deadline_at: Option<String>) -> Self {
        self.deadline_at = deadline_at;
        self
    }

    /// Returns a new `running` payload advancing `repo`, `step`, `completed`, `total`,
    /// and `deadline_at` while preserving `run_id`, `tool`, `pid`, and `started_at`.
    #[must_use]
    pub fn with_progress(
        &self,
        repo: impl Into<String>,
        step: impl Into<String>,
        completed: usize,
        total: usize,
        deadline_at: Option<String>,
    ) -> Self {
        Self {
            run_id: self.run_id.clone(),
            tool: self.tool.clone(),
            repo: repo.into(),
            step: step.into(),
            pid: self.pid,
            started_at: self.started_at.clone(),
            deadline_at,
            completed,
            total,
            status: SidecarStatus::Running,
        }
    }

    /// Returns a copy of this payload with `status` set to `status`.
    #[must_use]
    pub fn with_status(&self, status: SidecarStatus) -> Self {
        let mut next = self.clone();
        next.status = status;
        next
    }

    /// Serializes this payload as pretty-printed JSON terminated by a newline.
    pub fn to_json_string(&self) -> Result<String, SidecarError> {
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        Ok(text)
    }
}

// ---------------------------------------------------------------------------
// Pure path and identifier helpers
// ---------------------------------------------------------------------------

/// Sanitizes `raw` to `[A-Za-z0-9._-]`, stripping leading dots and falling back
/// to `"run"` so the result is always a safe single filename stem.
#[must_use]
pub fn sanitize_run_id(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = mapped.trim_start_matches('.');
    if trimmed.is_empty() {
        "run".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Builds the canonical bump run identifier (`bump-<sanitized-plan>-<pid>`).
#[must_use]
pub fn make_run_id(plan_name: &str, pid: u32) -> String {
    format!("bump-{}-{pid}", sanitize_run_id(plan_name))
}

/// Computes `<agent_runs_dir>/<sanitized-run-id>.json`.
#[must_use]
pub fn sidecar_path(agent_runs_dir: &Path, run_id: &str) -> PathBuf {
    agent_runs_dir.join(format!("{}.json", sanitize_run_id(run_id)))
}

/// Pure resolution of `<state-home>/agent-runs` from an environment snapshot
/// (`XDG_STATE_HOME`, then `HOME/.local/state`).
#[must_use]
pub fn resolve_agent_runs_dir_pure(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(xdg) = env.get("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg).join(AGENT_RUNS_DIR));
    }
    if let Some(home) = env.get("HOME").filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join(AGENT_RUNS_DIR),
        );
    }
    None
}

// ---------------------------------------------------------------------------
// Thin effectful shell
// ---------------------------------------------------------------------------

/// Resolves `$XDG_STATE_HOME/agent-runs` (or `$HOME/.local/state/agent-runs`) using
/// [`etcetera::base_strategy::Xdg`], enforcing POSIX XDG conventions even on macOS.
pub fn default_agent_runs_dir() -> Result<PathBuf, SidecarError> {
    let strategy = Xdg::new().map_err(|err| SidecarError::Xdg(err.to_string()))?;
    let state_dir = strategy
        .state_dir()
        .ok_or_else(|| SidecarError::Xdg("XDG state directory is unavailable".to_owned()))?;
    Ok(state_dir.join(AGENT_RUNS_DIR))
}

/// Resolves the `agent-runs` directory from an environment snapshot (`XDG_STATE_HOME`,
/// then `HOME/.local/state`), falling back to [`default_agent_runs_dir`].
#[must_use]
pub fn agent_runs_dir_from_env(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    resolve_agent_runs_dir_pure(env).or_else(|| default_agent_runs_dir().ok())
}

fn write_atomic_json(
    dir: &Path,
    target: &Path,
    payload: &ProgressPayload,
) -> Result<(), SidecarError> {
    fs::create_dir_all(dir).map_err(|source| SidecarError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let json_text = payload.to_json_string()?;
    let mut tmp = NamedTempFile::new_in(dir).map_err(|source| SidecarError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    tmp.as_file_mut()
        .write_all(json_text.as_bytes())
        .map_err(|source| SidecarError::Io {
            path: target.to_path_buf(),
            source,
        })?;
    tmp.as_file_mut()
        .flush()
        .map_err(|source| SidecarError::Io {
            path: target.to_path_buf(),
            source,
        })?;
    tmp.persist(target).map_err(|err| SidecarError::Persist {
        path: target.to_path_buf(),
        source: err.error,
    })?;
    Ok(())
}

/// RAII progress sidecar writer that creates and atomically updates
/// `<agent-runs-dir>/<sanitized-run-id>.json` and removes it on [`Drop`]
/// unless already removed or preserved via [`Self::mark_completed`] / [`Self::mark_failed`].
#[derive(Debug)]
pub struct ProgressSidecar {
    dir: PathBuf,
    path: PathBuf,
    payload: ProgressPayload,
    cleanup_on_drop: bool,
}

impl ProgressSidecar {
    /// Creates `dir` if needed and atomically writes the initial `running` sidecar file.
    pub fn start(
        dir: impl Into<PathBuf>,
        run_id: impl Into<String>,
        repo: impl Into<String>,
        step: impl Into<String>,
        completed: usize,
        total: usize,
        deadline_at: Option<String>,
    ) -> Result<Self, SidecarError> {
        let dir = dir.into();
        let sanitized_id = sanitize_run_id(&run_id.into());
        let path = sidecar_path(&dir, &sanitized_id);
        let payload = ProgressPayload::running(
            sanitized_id,
            repo,
            step,
            std::process::id(),
            Timestamp::now().to_string(),
            completed,
            total,
        )
        .with_deadline_at(deadline_at);
        write_atomic_json(&dir, &path, &payload)?;
        Ok(Self {
            dir,
            path,
            payload,
            cleanup_on_drop: true,
        })
    }

    /// Starts a sidecar in [`default_agent_runs_dir`].
    pub fn start_default(
        run_id: impl Into<String>,
        repo: impl Into<String>,
        step: impl Into<String>,
        completed: usize,
        total: usize,
        deadline_at: Option<String>,
    ) -> Result<Self, SidecarError> {
        let dir = default_agent_runs_dir()?;
        Self::start(dir, run_id, repo, step, completed, total, deadline_at)
    }

    /// Path to the active sidecar JSON file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Most recently persisted sidecar payload.
    #[must_use]
    pub fn payload(&self) -> &ProgressPayload {
        &self.payload
    }

    /// Atomically updates `repo`, `step`, `completed`, `total`, and `deadline_at`
    /// while keeping `status` as `"running"`.
    pub fn update(
        &mut self,
        repo: impl Into<String>,
        step: impl Into<String>,
        completed: usize,
        total: usize,
        deadline_at: Option<String>,
    ) -> Result<(), SidecarError> {
        let next = self
            .payload
            .with_progress(repo, step, completed, total, deadline_at);
        write_atomic_json(&self.dir, &self.path, &next)?;
        self.payload = next;
        self.cleanup_on_drop = true;
        Ok(())
    }

    /// Marks the sidecar `"completed"`, persists it atomically, and preserves the file on drop.
    pub fn mark_completed(&mut self) -> Result<(), SidecarError> {
        self.mark_terminal(SidecarStatus::Completed)
    }

    /// Marks the sidecar `"failed"`, persists it atomically, and preserves the file on drop.
    pub fn mark_failed(&mut self) -> Result<(), SidecarError> {
        self.mark_terminal(SidecarStatus::Failed)
    }

    fn mark_terminal(&mut self, status: SidecarStatus) -> Result<(), SidecarError> {
        let next = self.payload.with_status(status);
        write_atomic_json(&self.dir, &self.path, &next)?;
        self.payload = next;
        self.cleanup_on_drop = false;
        Ok(())
    }

    /// Removes the sidecar file from disk (treating `NotFound` as success) and
    /// suppresses redundant removal on drop.
    pub fn remove(&mut self) -> Result<(), SidecarError> {
        self.cleanup_on_drop = false;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(SidecarError::Io {
                path: self.path.clone(),
                source,
            }),
        }
    }
}

impl Drop for ProgressSidecar {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;

    fn dir_entries(dir: &Path) -> Vec<String> {
        let Ok(read_dir) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = read_dir
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn sanitizes_run_id_and_builds_sidecar_path() {
        assert_eq!(sanitize_run_id("bump-weekly-12345"), "bump-weekly-12345");
        assert_eq!(sanitize_run_id("weekly/foo bar:baz"), "weekly-foo-bar-baz");
        assert_eq!(sanitize_run_id("plan.v2_rc-1"), "plan.v2_rc-1");
        assert_eq!(sanitize_run_id(".."), "run");
        assert_eq!(sanitize_run_id("."), "run");
        assert_eq!(sanitize_run_id(""), "run");
        assert_eq!(sanitize_run_id(".hidden"), "hidden");
        assert_eq!(make_run_id("weekly", 12345), "bump-weekly-12345");
        assert_eq!(
            sidecar_path(Path::new("/srv/state/agent-runs"), "weekly/foo"),
            PathBuf::from("/srv/state/agent-runs/weekly-foo.json")
        );
    }

    #[test]
    fn resolves_xdg_state_home_and_home_fallback_from_env() {
        let with_xdg = BTreeMap::from([
            ("XDG_STATE_HOME".to_owned(), "/srv/xdg-state".to_owned()),
            ("HOME".to_owned(), "/srv/home/alice".to_owned()),
        ]);
        assert_eq!(
            agent_runs_dir_from_env(&with_xdg),
            Some(PathBuf::from("/srv/xdg-state/agent-runs"))
        );

        let with_empty_xdg = BTreeMap::from([
            ("XDG_STATE_HOME".to_owned(), String::new()),
            ("HOME".to_owned(), "/srv/home/alice".to_owned()),
        ]);
        assert_eq!(
            agent_runs_dir_from_env(&with_empty_xdg),
            Some(PathBuf::from("/srv/home/alice/.local/state/agent-runs"))
        );

        let home_only = BTreeMap::from([("HOME".to_owned(), "/srv/home/alice".to_owned())]);
        assert_eq!(
            agent_runs_dir_from_env(&home_only),
            Some(PathBuf::from("/srv/home/alice/.local/state/agent-runs"))
        );

        let empty = BTreeMap::new();
        assert_eq!(resolve_agent_runs_dir_pure(&empty), None);
        assert_eq!(
            agent_runs_dir_from_env(&empty),
            default_agent_runs_dir().ok()
        );
    }

    #[test]
    fn default_agent_runs_dir_enforces_posix_xdg_layout() {
        let resolved = default_agent_runs_dir();
        assert!(
            resolved.is_ok(),
            "default_agent_runs_dir failed: {resolved:?}"
        );
        let Ok(path) = resolved else { return };

        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(AGENT_RUNS_DIR)
        );
        let rendered = path.to_string_lossy();
        assert!(
            !rendered.contains("Library/Application Support"),
            "must enforce POSIX XDG path even on macOS, got: {rendered}"
        );

        let env_xdg = std::env::var_os("XDG_STATE_HOME")
            .filter(|val| !val.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        match env_xdg {
            Some(xdg) => assert_eq!(path, xdg.join(AGENT_RUNS_DIR)),
            None => assert!(
                path.ends_with(Path::new(".local/state/agent-runs")),
                "expected POSIX ~/.local/state/agent-runs fallback, got: {}",
                path.display()
            ),
        }
    }

    #[test]
    fn atomic_write_creates_schema_compliant_json_with_no_stray_temp_files() {
        let Ok(tmp) = TempDir::new() else { return };
        let agent_runs = tmp.path().join("nested/agent-runs");

        let started = ProgressSidecar::start(
            &agent_runs,
            "bump-weekly-42",
            "octo/consumer",
            "worktree",
            0,
            4,
            None,
        );
        assert!(started.is_ok(), "start failed: {started:?}");
        let Ok(sidecar) = started else { return };

        assert_eq!(
            sidecar.path(),
            agent_runs.join("bump-weekly-42.json").as_path()
        );
        assert_eq!(dir_entries(&agent_runs), vec!["bump-weekly-42.json"]);

        let raw = fs::read_to_string(sidecar.path()).unwrap_or_default();
        let parsed: Result<Value, _> = serde_json::from_str(&raw);
        assert!(parsed.is_ok(), "invalid sidecar JSON: {raw}");
        let Ok(val) = parsed else { return };
        let Some(obj) = val.as_object() else {
            return;
        };

        assert_eq!(
            obj.get("run_id").and_then(Value::as_str),
            Some("bump-weekly-42")
        );
        assert_eq!(obj.get("tool").and_then(Value::as_str), Some(TOOL_NAME));
        assert_eq!(
            obj.get("repo").and_then(Value::as_str),
            Some("octo/consumer")
        );
        assert_eq!(obj.get("step").and_then(Value::as_str), Some("worktree"));
        assert_eq!(
            obj.get("pid").and_then(Value::as_u64),
            Some(u64::from(std::process::id()))
        );
        let started_at = obj
            .get("started_at")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            started_at.parse::<Timestamp>().is_ok(),
            "started_at must be valid RFC 3339 UTC: {started_at:?}"
        );
        assert!(
            obj.contains_key("deadline_at"),
            "deadline_at key must always be serialized explicitly"
        );
        assert_eq!(obj.get("deadline_at"), Some(&Value::Null));
        assert_eq!(obj.get("completed").and_then(Value::as_u64), Some(0));
        assert_eq!(obj.get("total").and_then(Value::as_u64), Some(4));
        assert_eq!(obj.get("status").and_then(Value::as_str), Some("running"));

        let roundtrip: Result<ProgressPayload, _> = serde_json::from_str(&raw);
        assert_eq!(roundtrip.ok().as_ref(), Some(sidecar.payload()));
    }

    #[test]
    fn update_advances_progress_and_deadline_without_leaving_temp_files() {
        let Ok(tmp) = TempDir::new() else { return };
        let agent_runs = tmp.path().join("agent-runs");

        let Ok(mut sidecar) = ProgressSidecar::start(
            &agent_runs,
            "bump-weekly-99",
            "octo/lib",
            "worktree",
            0,
            4,
            None,
        ) else {
            return;
        };
        let initial_started_at = sidecar.payload().started_at.clone();

        let upd = sidecar.update(
            "octo/app",
            "check",
            2,
            4,
            Some("2026-12-30T18:00:00Z".to_owned()),
        );
        assert!(upd.is_ok(), "update failed: {upd:?}");
        assert_eq!(dir_entries(&agent_runs), vec!["bump-weekly-99.json"]);

        let raw = fs::read_to_string(sidecar.path()).unwrap_or_default();
        let parsed: Result<ProgressPayload, _> = serde_json::from_str(&raw);
        assert!(parsed.is_ok(), "failed to parse updated sidecar: {raw}");
        let Ok(payload) = parsed else { return };

        assert_eq!(payload.run_id, "bump-weekly-99");
        assert_eq!(payload.repo, "octo/app");
        assert_eq!(payload.step, "check");
        assert_eq!(payload.completed, 2);
        assert_eq!(payload.total, 4);
        assert_eq!(payload.deadline_at.as_deref(), Some("2026-12-30T18:00:00Z"));
        assert_eq!(payload.status, SidecarStatus::Running);
        assert_eq!(payload.started_at, initial_started_at);
    }

    #[test]
    fn drop_cleans_up_active_sidecar_while_mark_completed_and_failed_preserve_it() {
        let Ok(tmp) = TempDir::new() else { return };
        let agent_runs = tmp.path().join("agent-runs");

        let dropped_path = {
            let Ok(sidecar) = ProgressSidecar::start(
                &agent_runs,
                "bump-drop-1",
                "octo/consumer",
                "check",
                0,
                1,
                None,
            ) else {
                return;
            };
            let path = sidecar.path().to_path_buf();
            assert!(path.exists());
            path
        };
        assert!(
            !dropped_path.exists(),
            "active sidecar must be removed on Drop"
        );

        let completed_path = {
            let Ok(mut sidecar) = ProgressSidecar::start(
                &agent_runs,
                "bump-done-2",
                "octo/consumer",
                "pr",
                1,
                1,
                None,
            ) else {
                return;
            };
            let path = sidecar.path().to_path_buf();
            assert!(sidecar.mark_completed().is_ok());
            path
        };
        assert!(
            completed_path.exists(),
            "mark_completed must preserve the sidecar file across Drop"
        );
        let completed_payload: Option<ProgressPayload> = fs::read_to_string(&completed_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        assert_eq!(
            completed_payload.map(|p| p.status),
            Some(SidecarStatus::Completed)
        );

        let failed_path = {
            let Ok(mut sidecar) = ProgressSidecar::start(
                &agent_runs,
                "bump-fail-3",
                "octo/consumer",
                "check",
                0,
                1,
                None,
            ) else {
                return;
            };
            let path = sidecar.path().to_path_buf();
            assert!(sidecar.mark_failed().is_ok());
            assert!(sidecar.remove().is_ok());
            assert!(sidecar.remove().is_ok());
            path
        };
        assert!(!failed_path.exists(), "explicit remove must delete sidecar");

        let preserved_failed_path = {
            let Ok(mut sidecar) = ProgressSidecar::start(
                &agent_runs,
                "bump-fail-4",
                "octo/consumer",
                "check",
                0,
                1,
                None,
            ) else {
                return;
            };
            let path = sidecar.path().to_path_buf();
            assert!(sidecar.mark_failed().is_ok());
            path
        };
        let failed_payload: Option<ProgressPayload> = fs::read_to_string(&preserved_failed_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        assert_eq!(
            failed_payload.map(|p| p.status),
            Some(SidecarStatus::Failed)
        );
    }
}
