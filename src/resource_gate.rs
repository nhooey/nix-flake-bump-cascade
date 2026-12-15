//! Optional `resource-gate run --class batch --` wrapping and task-epoch
//! propagation for heavy Nix builds and checks.
//!
//! Pure planning logic decides whether a command should be wrapped with
//! `resource-gate run --class batch --` or executed directly, and resolves the
//! batch environment (`RESOURCE_GATE_CLASS=batch`, `RESOURCE_GATE_TASK_EPOCH`).
//! Filesystem `PATH` probing and environment reads live in thin edge helpers.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Executable name probed on `PATH`.
pub const RESOURCE_GATE_BIN: &str = "resource-gate";
/// Environment variable selecting the scheduling priority class.
pub const RESOURCE_GATE_CLASS_ENV: &str = "RESOURCE_GATE_CLASS";
/// Environment variable carrying the task start epoch in milliseconds.
pub const RESOURCE_GATE_TASK_EPOCH_ENV: &str = "RESOURCE_GATE_TASK_EPOCH";
/// Environment variable that disables automatic `resource-gate` wrapping.
pub const RESOURCE_GATE_DISABLE_ENV: &str = "RESOURCE_GATE_DISABLE";
/// Priority class used for bump-cascade batch builds and checks.
pub const BATCH_CLASS: &str = "batch";

/// Planned process invocation for a build or check command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatedInvocation {
    /// Executable to spawn (`resource-gate` path when wrapped, otherwise target program).
    pub program: PathBuf,
    /// Arguments passed to `program`.
    pub args: Vec<String>,
    /// Whether the invocation wraps the command with `resource-gate run --class batch --`.
    pub wrapped: bool,
}

/// Returns whether a `RESOURCE_GATE_DISABLE` environment value disables wrapping.
#[must_use]
pub fn is_disabled_value(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Resolves a task epoch in milliseconds: inherits a valid positive integer
/// from `inherited` when present, otherwise returns `fallback_ms`.
#[must_use]
pub fn resolve_task_epoch_ms(inherited: Option<&str>, fallback_ms: u64) -> u64 {
    inherited
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .unwrap_or(fallback_ms)
}

/// Returns the current Unix timestamp in milliseconds.
#[must_use]
pub fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |dur| dur.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Resolves the task epoch once for a cascade run, preferring `child_env`, then
/// ambient `RESOURCE_GATE_TASK_EPOCH`, then `current_epoch_ms()`.
#[must_use]
pub fn resolve_run_task_epoch_ms(child_env: &BTreeMap<String, String>) -> u64 {
    let inherited = child_env
        .get(RESOURCE_GATE_TASK_EPOCH_ENV)
        .cloned()
        .or_else(|| std::env::var(RESOURCE_GATE_TASK_EPOCH_ENV).ok());
    resolve_task_epoch_ms(inherited.as_deref(), current_epoch_ms())
}

/// Returns a copy of `base` with `RESOURCE_GATE_CLASS=batch` and
/// `RESOURCE_GATE_TASK_EPOCH=<task_epoch_ms>` set.
#[must_use]
pub fn batch_env(base: &BTreeMap<String, String>, task_epoch_ms: u64) -> BTreeMap<String, String> {
    let mut env = base.clone();
    env.insert(RESOURCE_GATE_CLASS_ENV.to_owned(), BATCH_CLASS.to_owned());
    if task_epoch_ms > 0 {
        env.insert(
            RESOURCE_GATE_TASK_EPOCH_ENV.to_owned(),
            task_epoch_ms.to_string(),
        );
    }
    env
}

/// Plans how to execute `program` with `args`, wrapping through
/// `resource-gate run --class batch --` when `resource_gate_bin` is available,
/// wrapping is not disabled, and `program` is not already `resource-gate`.
#[must_use]
pub fn plan_gated_invocation(
    program: &str,
    args: &[String],
    resource_gate_bin: Option<&Path>,
    disabled: bool,
) -> GatedInvocation {
    let already_gate = Path::new(program)
        .file_name()
        .is_some_and(|name| name == OsStr::new(RESOURCE_GATE_BIN));

    match resource_gate_bin {
        Some(gate_bin) if !disabled && !already_gate => {
            let mut gated_args = Vec::with_capacity(args.len() + 5);
            gated_args.push("run".to_owned());
            gated_args.push("--class".to_owned());
            gated_args.push(BATCH_CLASS.to_owned());
            gated_args.push("--".to_owned());
            gated_args.push(program.to_owned());
            gated_args.extend(args.iter().cloned());
            GatedInvocation {
                program: gate_bin.to_path_buf(),
                args: gated_args,
                wrapped: true,
            }
        }
        Some(_) | None => GatedInvocation {
            program: PathBuf::from(program),
            args: args.to_vec(),
            wrapped: false,
        },
    }
}

/// Searches `path_var` for the first executable file named `binary`.
#[must_use]
pub fn find_in_path(binary: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    std::env::split_paths(path_var)
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable_file(candidate))
}

/// Builds a `std::process::Command` that exports `RESOURCE_GATE_CLASS=batch`
/// and `RESOURCE_GATE_TASK_EPOCH=<task_epoch_ms>` and delegates execution
/// through `resource-gate run --class batch --` when `resource-gate` is on
/// `PATH` and not disabled.
#[must_use]
pub fn build_gated_command(
    program: &str,
    args: &[String],
    cwd: &Path,
    child_env: &BTreeMap<String, String>,
    task_epoch_ms: u64,
) -> Command {
    let effective_path = child_env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    let disable_val = child_env
        .get(RESOURCE_GATE_DISABLE_ENV)
        .cloned()
        .or_else(|| std::env::var(RESOURCE_GATE_DISABLE_ENV).ok());
    let disabled = is_disabled_value(disable_val.as_deref());
    let gate_bin = find_in_path(RESOURCE_GATE_BIN, effective_path.as_deref());
    let invocation = plan_gated_invocation(program, args, gate_bin.as_deref(), disabled);
    let merged_env = batch_env(child_env, task_epoch_ms);

    let mut cmd = Command::new(&invocation.program);
    cmd.args(&invocation.args).current_dir(cwd).envs(merged_env);
    cmd
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_batch_wrapped_invocation_when_gate_present() {
        let gate = Path::new("/usr/local/bin/resource-gate");
        let args = vec!["-c".to_owned(), "nix flake check".to_owned()];
        let inv = plan_gated_invocation("bash", &args, Some(gate), false);
        assert!(inv.wrapped);
        assert_eq!(inv.program, gate);
        assert_eq!(
            inv.args,
            vec![
                "run",
                "--class",
                "batch",
                "--",
                "bash",
                "-c",
                "nix flake check"
            ]
        );
    }

    #[test]
    fn falls_back_when_gate_absent_disabled_or_already_gate() {
        let gate = Path::new("/usr/local/bin/resource-gate");
        let args = vec!["--no-nom".to_owned()];

        let absent = plan_gated_invocation("nix-fast-build", &args, None, false);
        assert!(!absent.wrapped);
        assert_eq!(absent.program, PathBuf::from("nix-fast-build"));
        assert_eq!(absent.args, args);

        let disabled = plan_gated_invocation("nix-fast-build", &args, Some(gate), true);
        assert!(!disabled.wrapped);
        assert_eq!(disabled.program, PathBuf::from("nix-fast-build"));

        let already = plan_gated_invocation("resource-gate", &args, Some(gate), false);
        assert!(!already.wrapped);
    }

    #[test]
    fn batch_env_sets_class_and_task_epoch() {
        let mut base = BTreeMap::new();
        base.insert("FOO".to_owned(), "bar".to_owned());
        base.insert(RESOURCE_GATE_CLASS_ENV.to_owned(), "normal".to_owned());

        let env = batch_env(&base, 1_700_000_123_456);
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(
            env.get(RESOURCE_GATE_CLASS_ENV).map(String::as_str),
            Some("batch")
        );
        assert_eq!(
            env.get(RESOURCE_GATE_TASK_EPOCH_ENV).map(String::as_str),
            Some("1700000123456")
        );
    }

    #[test]
    fn resolves_task_epoch_inheriting_valid_positive_value() {
        assert_eq!(
            resolve_task_epoch_ms(Some("1700000555666"), 999),
            1_700_000_555_666
        );
        assert_eq!(resolve_task_epoch_ms(None, 999), 999);
        assert_eq!(resolve_task_epoch_ms(Some("0"), 999), 999);
        assert_eq!(resolve_task_epoch_ms(Some("invalid"), 999), 999);
    }
}
