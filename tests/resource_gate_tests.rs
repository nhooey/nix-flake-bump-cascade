#![forbid(unsafe_code)]

#[cfg(unix)]
#[path = "common/exec.rs"]
mod exec;
#[cfg(unix)]
#[path = "common/template.rs"]
mod template;

#[cfg(unix)]
use std::collections::BTreeMap;

#[cfg(unix)]
use nix_flake_bump_cascade::resource_gate::{
    RESOURCE_GATE_BIN, RESOURCE_GATE_DISABLE_ENV, build_gated_command,
};

#[cfg(unix)]
const RESOURCE_GATE_STUB_SH: &str = include_str!("fixtures/resource-gate/resource-gate-stub.sh");

#[cfg(unix)]
#[test]
fn build_gated_command_wraps_with_batch_class_and_epoch_and_falls_back()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let bin_dir = dir.path().join("bin");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&work_dir)?;

    let log_file = dir.path().join("gate.log");
    let fake_gate = bin_dir.join(RESOURCE_GATE_BIN);
    exec::write_executable(
        &fake_gate,
        &template::render_template(
            RESOURCE_GATE_STUB_SH,
            &[("__LOG_FILE__", &log_file.to_string_lossy())],
        ),
    );

    let path_with_gate = exec::prepend_path(&bin_dir);
    let epoch = 1_700_000_888_999_u64;

    // 1. Present on PATH: wraps with `resource-gate run --class batch --` and exports env vars.
    let mut env_with_gate = BTreeMap::new();
    env_with_gate.insert("PATH".to_owned(), path_with_gate.clone());
    let args = vec![
        "-c".to_owned(),
        "printf '%s:%s' \"$RESOURCE_GATE_CLASS\" \"$RESOURCE_GATE_TASK_EPOCH\"".to_owned(),
    ];
    let wrapped = build_gated_command("sh", &args, &work_dir, &env_with_gate, epoch).output()?;
    assert!(wrapped.status.success());
    assert_eq!(String::from_utf8(wrapped.stdout)?, format!("batch:{epoch}"));
    let log_contents = std::fs::read_to_string(&log_file)?;
    assert_eq!(log_contents.lines().count(), 1);
    assert!(log_contents.starts_with("run --class batch -- sh -c "));

    // 2. Absent from PATH: falls back directly while preserving batch env vars.
    let mut env_without_gate = BTreeMap::new();
    env_without_gate.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
    let direct = build_gated_command("sh", &args, &work_dir, &env_without_gate, epoch).output()?;
    assert!(direct.status.success());
    assert_eq!(String::from_utf8(direct.stdout)?, format!("batch:{epoch}"));
    assert_eq!(std::fs::read_to_string(&log_file)?.lines().count(), 1);

    // 3. Disabled explicitly: bypasses wrapper even when on PATH.
    let mut env_disabled = BTreeMap::new();
    env_disabled.insert("PATH".to_owned(), path_with_gate);
    env_disabled.insert(RESOURCE_GATE_DISABLE_ENV.to_owned(), "1".to_owned());
    let disabled = build_gated_command("sh", &args, &work_dir, &env_disabled, epoch).output()?;
    assert!(disabled.status.success());
    assert_eq!(
        String::from_utf8(disabled.stdout)?,
        format!("batch:{epoch}")
    );
    assert_eq!(std::fs::read_to_string(&log_file)?.lines().count(), 1);

    Ok(())
}
