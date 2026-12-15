#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;

use nix_flake_bump_cascade::resource_gate::{
    RESOURCE_GATE_BIN, RESOURCE_GATE_DISABLE_ENV, build_gated_command,
};

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, contents)?;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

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
    write_executable(
        &fake_gate,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"--class\" ] && [ \"$3\" = \"batch\" ] && [ \"$4\" = \"--\" ]; then\n  shift 4\n  exec \"$@\"\nfi\nexit 99\n",
            log_file.display()
        ),
    )?;

    let system_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_with_gate = format!("{}:{system_path}", bin_dir.display());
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
