//! Integration tests for `verify-consumers` reverse-dependent smoke evaluation
//! and the stale-`follows` stderr gate.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nix_flake_bump_cascade::cli;
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_executable(path: &Path, content: &str) {
    assert!(fs::write(path, content).is_ok());
    let perms = fs::Permissions::from_mode(0o755);
    assert!(fs::set_permissions(path, perms).is_ok());
}

fn lock_with_direct_inputs(inputs: &[(&str, &str, &str)]) -> Value {
    let mut root_inputs = serde_json::Map::new();
    let mut nodes = serde_json::Map::new();
    for (input_name, owner, repo) in inputs {
        root_inputs.insert(
            (*input_name).to_owned(),
            Value::String((*input_name).to_owned()),
        );
        nodes.insert(
            (*input_name).to_owned(),
            json!({
                "original": { "type": "github", "owner": owner, "repo": repo },
                "locked": {
                    "type": "github",
                    "owner": owner,
                    "repo": repo,
                    "rev": "1111111111111111111111111111111111111111",
                    "lastModified": 1_700_000_000,
                    "narHash": "sha256-AAAA"
                }
            }),
        );
    }
    nodes.insert(
        "root".to_owned(),
        json!({ "inputs": Value::Object(root_inputs) }),
    );
    json!({ "root": "root", "nodes": Value::Object(nodes), "version": 7 })
}

struct SmokeFixture {
    _dir: TempDir,
    root: std::path::PathBuf,
    plan_path: std::path::PathBuf,
    worktree_path: std::path::PathBuf,
    bin_dir: std::path::PathBuf,
    call_log: std::path::PathBuf,
}

fn setup_fixture() -> Option<SmokeFixture> {
    let dir = TempDir::new().ok()?;
    let root = dir.path().to_path_buf();
    let bin_dir = root.join("bin");
    let lib_co = root.join("checkouts/lib");
    let consumer_a_co = root.join("checkouts/consumer-a");
    let consumer_b_co = root.join("checkouts/consumer-b");
    let unrelated_co = root.join("checkouts/unrelated");
    let worktree_path = root.join("worktrees/lib-candidate");

    for p in [
        &bin_dir,
        &lib_co,
        &consumer_a_co,
        &consumer_b_co,
        &unrelated_co,
        &worktree_path,
    ] {
        assert!(fs::create_dir_all(p).is_ok());
    }

    let write_lock = |dir: &Path, val: &Value| {
        let text = serde_json::to_string_pretty(val).unwrap_or_default();
        assert!(fs::write(dir.join("flake.lock"), text).is_ok());
    };
    write_lock(
        &lib_co,
        &lock_with_direct_inputs(&[("nixpkgs", "NixOS", "nixpkgs")]),
    );
    write_lock(
        &consumer_a_co,
        &lock_with_direct_inputs(&[("lib", "octo", "lib")]),
    );
    write_lock(
        &consumer_b_co,
        &lock_with_direct_inputs(&[("lib-alias", "octo", "lib")]),
    );
    write_lock(
        &unrelated_co,
        &lock_with_direct_inputs(&[("nixpkgs", "NixOS", "nixpkgs")]),
    );

    let plan_yaml = format!(
        "name: smoke-test\n\
         repositories:\n\
         \x20\x20octo/lib:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n\
         \x20\x20octo/consumer-a:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n\
         \x20\x20octo/consumer-b:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n\
         \x20\x20octo/unrelated:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n",
        lib_co.display(),
        consumer_a_co.display(),
        consumer_b_co.display(),
        unrelated_co.display(),
    );
    let plan_path = root.join("plan.yaml");
    assert!(fs::write(&plan_path, plan_yaml).is_ok());

    let call_log = root.join("calls.log");
    Some(SmokeFixture {
        _dir: dir,
        root,
        plan_path,
        worktree_path,
        bin_dir,
        call_log,
    })
}

fn base_env(fixture: &SmokeFixture) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let existing_path = std::env::var("PATH").unwrap_or_default();
    env.insert(
        "PATH".to_owned(),
        format!("{}:{existing_path}", fixture.bin_dir.display()),
    );
    env.insert(
        "HOME".to_owned(),
        fixture.root.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        fixture
            .root
            .join("xdg-config")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "CALL_LOG".to_owned(),
        fixture.call_log.to_string_lossy().into_owned(),
    );
    env
}

#[test]
fn verify_consumers_selects_direct_dependents_and_passes_bounded_args() {
    let Some(fx) = setup_fixture() else {
        return;
    };
    write_executable(
        &fx.bin_dir.join("nix-fast-build"),
        "#!/bin/sh\nprintf '%s | %s\\n' \"$PWD\" \"$*\" >> \"$CALL_LOG\"\nexit 0\n",
    );

    let env = base_env(&fx);
    let args = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        fx.worktree_path.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    let out = cli::run_with_context(
        &args,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

    let parsed: Result<Value, _> = serde_json::from_str(&out.stdout);
    assert!(parsed.is_ok(), "invalid JSON: {}", out.stdout);
    if let Ok(report) = parsed {
        assert_eq!(report["green"], json!(true));
        let results = report["results"].as_array();
        assert!(results.is_some());
        if let Some(items) = results {
            assert_eq!(items.len(), 2);
            assert_eq!(items[0]["repository"], json!("octo/consumer-a"));
            assert_eq!(items[0]["input_names"], json!(["lib"]));
            assert_eq!(items[1]["repository"], json!("octo/consumer-b"));
            assert_eq!(items[1]["input_names"], json!(["lib-alias"]));

            let canonical_wt =
                fs::canonicalize(&fx.worktree_path).unwrap_or_else(|_| fx.worktree_path.clone());
            let expected_override = format!("path:{}", canonical_wt.display());
            assert_eq!(
                items[0]["args"],
                json!([
                    "--dry-run",
                    "--no-nom",
                    "--fail-fast",
                    "--eval-workers",
                    "4",
                    "--eval-max-memory-size",
                    "2048",
                    "--override-input",
                    "lib",
                    expected_override,
                    "--flake",
                    ".#checks"
                ])
            );
        }
    }
}

#[test]
fn verify_consumers_filters_by_consumer_flag_and_custom_caps() {
    let Some(fx) = setup_fixture() else {
        return;
    };
    write_executable(
        &fx.bin_dir.join("nix-fast-build"),
        "#!/bin/sh\nprintf '%s | %s\\n' \"$PWD\" \"$*\" >> \"$CALL_LOG\"\nexit 0\n",
    );

    let env = base_env(&fx);
    let args = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        fx.worktree_path.to_string_lossy().into_owned(),
        "--consumers".to_owned(),
        "consumer-b".to_owned(),
        "--eval-workers".to_owned(),
        "2".to_owned(),
        "--eval-max-memory-size".to_owned(),
        "1024".to_owned(),
    ];
    let out = cli::run_with_context(
        &args,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert!(
        out.stdout
            .contains("PASS octo/consumer-b (input: lib-alias)")
    );
    assert!(!out.stdout.contains("consumer-a"));

    let logged = fs::read_to_string(&fx.call_log).unwrap_or_default();
    assert!(logged.contains("--eval-workers 2 --eval-max-memory-size 1024"));
    assert_eq!(logged.lines().count(), 1);
}

#[test]
fn verify_consumers_fails_fast_on_consumer_eval_failure() {
    let Some(fx) = setup_fixture() else {
        return;
    };
    write_executable(
        &fx.bin_dir.join("nix-fast-build"),
        "#!/bin/sh\n\
         printf '%s\\n' \"$PWD\" >> \"$CALL_LOG\"\n\
         echo 'error: attribute removedOutput missing' >&2\n\
         exit 1\n",
    );

    let env = base_env(&fx);
    let args = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        fx.worktree_path.to_string_lossy().into_owned(),
    ];
    let out = cli::run_with_context(
        &args,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 1);
    assert!(out.stdout.contains("FAIL octo/consumer-a"));
    assert!(out.stdout.contains("attribute removedOutput missing"));

    // Fail-fast: consumer-b must not have been evaluated after consumer-a failed.
    let logged = fs::read_to_string(&fx.call_log).unwrap_or_default();
    assert_eq!(logged.lines().count(), 1);
}

#[test]
fn verify_consumers_rejects_stale_follows_warning_even_on_zero_exit() {
    let Some(fx) = setup_fixture() else {
        return;
    };
    write_executable(
        &fx.bin_dir.join("nix-fast-build"),
        "#!/bin/sh\n\
         echo \"warning: input 'lib/old-input' follows a non-existent input 'removed-dep'\" >&2\n\
         exit 0\n",
    );

    let env = base_env(&fx);
    let args = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        fx.worktree_path.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    let out = cli::run_with_context(
        &args,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 1);

    let parsed: Result<Value, _> = serde_json::from_str(&out.stdout);
    assert!(parsed.is_ok(), "invalid JSON: {}", out.stdout);
    if let Ok(report) = parsed {
        assert_eq!(report["green"], json!(false));
        assert_eq!(report["results"][0]["passed"], json!(false));
        assert_eq!(
            report["results"][0]["stale_follows"],
            json!(["warning: input 'lib/old-input' follows a non-existent input 'removed-dep'"])
        );
    }
}

#[test]
fn verify_with_check_follows_rejects_stale_follows_warning() {
    let Some(fx) = setup_fixture() else {
        return;
    };
    write_executable(
        &fx.bin_dir.join("nix"),
        "#!/bin/sh\n\
         echo \"warning: input 'consumer-a/old' follows a non-existent input 'gone'\" >&2\n\
         echo '{}'\n\
         exit 0\n",
    );

    let snapshot = json!({
        "repositories": {
            "octo/lib": {
                "tip": "1111111111111111111111111111111111111111",
                "flakes": {
                    ".": lock_with_direct_inputs(&[("nixpkgs", "NixOS", "nixpkgs")])
                }
            },
            "octo/consumer-a": {
                "tip": "2222222222222222222222222222222222222222",
                "flakes": {
                    ".": lock_with_direct_inputs(&[("lib", "octo", "lib")])
                }
            },
            "octo/consumer-b": {
                "tip": "3333333333333333333333333333333333333333",
                "flakes": {
                    ".": lock_with_direct_inputs(&[("lib-alias", "octo", "lib")])
                }
            },
            "octo/unrelated": {
                "tip": "4444444444444444444444444444444444444444",
                "flakes": {
                    ".": lock_with_direct_inputs(&[("nixpkgs", "NixOS", "nixpkgs")])
                }
            }
        },
        "compares": []
    });
    let snap_path = fx.root.join("snapshot.json");
    assert!(
        fs::write(
            &snap_path,
            serde_json::to_string_pretty(&snapshot).unwrap_or_default()
        )
        .is_ok()
    );

    let env = base_env(&fx);
    let args = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--snapshot".to_owned(),
        snap_path.to_string_lossy().into_owned(),
        "--check-follows".to_owned(),
    ];
    let out = cli::run_with_context(
        &args,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 1);
    assert!(out.stderr.contains("follows a non-existent input"));
}

#[test]
fn verify_consumers_rejects_zero_eval_workers_or_missing_worktree() {
    let Some(fx) = setup_fixture() else {
        return;
    };
    let env = base_env(&fx);

    let zero_workers = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        fx.worktree_path.to_string_lossy().into_owned(),
        "--eval-workers".to_owned(),
        "0".to_owned(),
    ];
    let out = cli::run_with_context(
        &zero_workers,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 2);
    assert!(out.stderr.contains("--eval-workers must be at least 1"));

    let missing_wt = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        fx.plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        fx.root
            .join("does-not-exist")
            .to_string_lossy()
            .into_owned(),
    ];
    let out2 = cli::run_with_context(
        &missing_wt,
        &fx.root.to_string_lossy(),
        &fx.root.to_string_lossy(),
        &env,
    );
    assert_eq!(out2.exit_code, 2);
    assert!(out2.stderr.contains("worktree does not exist"));
}

#[cfg(unix)]
#[test]
fn verify_consumers_canonicalizes_symlinked_checkout_and_worktree_paths() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let root = dir.path();
    let bin_dir = root.join("bin");
    let real_lib = root.join("repos/host.example/octo/lib");
    let real_consumer = root.join("repos/host.example/octo/consumer-a");
    let real_wt = root.join("workspaces/host.example/octo/lib/feat--candidate");
    let links_dir = root.join("links/octo");
    let views_dir = root.join("views");

    for p in [
        &bin_dir,
        &real_lib,
        &real_consumer,
        &real_wt,
        &links_dir,
        &views_dir,
    ] {
        assert!(fs::create_dir_all(p).is_ok());
    }

    let symlink_lib = links_dir.join("lib");
    let symlink_consumer = links_dir.join("consumer-a");
    let symlink_wt = views_dir.join("lib-candidate");
    assert!(std::os::unix::fs::symlink(&real_lib, &symlink_lib).is_ok());
    assert!(std::os::unix::fs::symlink(&real_consumer, &symlink_consumer).is_ok());
    assert!(std::os::unix::fs::symlink(&real_wt, &symlink_wt).is_ok());

    let write_lock = |d: &Path, val: &Value| {
        let text = serde_json::to_string_pretty(val).unwrap_or_default();
        assert!(fs::write(d.join("flake.lock"), text).is_ok());
    };
    write_lock(
        &real_lib,
        &lock_with_direct_inputs(&[("nixpkgs", "NixOS", "nixpkgs")]),
    );
    write_lock(
        &real_consumer,
        &lock_with_direct_inputs(&[("lib", "octo", "lib")]),
    );

    let plan_yaml = format!(
        "name: symlink-smoke\n\
         repositories:\n\
         \x20\x20octo/lib:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n\
         \x20\x20octo/consumer-a:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n",
        symlink_lib.display(),
        symlink_consumer.display(),
    );
    let plan_path = root.join("plan.yaml");
    assert!(fs::write(&plan_path, plan_yaml).is_ok());

    let call_log = root.join("calls.log");
    write_executable(
        &bin_dir.join("nix-fast-build"),
        "#!/bin/sh\nprintf '%s | %s\\n' \"$PWD\" \"$*\" >> \"$CALL_LOG\"\nexit 0\n",
    );

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let mut env = BTreeMap::new();
    env.insert(
        "PATH".to_owned(),
        format!("{}:{existing_path}", bin_dir.display()),
    );
    env.insert("HOME".to_owned(), root.to_string_lossy().into_owned());
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        root.join("xdg-config").to_string_lossy().into_owned(),
    );
    env.insert(
        "CALL_LOG".to_owned(),
        call_log.to_string_lossy().into_owned(),
    );

    let args = vec![
        "nix-flake-bump-cascade".to_owned(),
        "verify-consumers".to_owned(),
        "--plan".to_owned(),
        plan_path.to_string_lossy().into_owned(),
        "--target".to_owned(),
        "octo/lib".to_owned(),
        "--worktree".to_owned(),
        symlink_wt.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    let out = cli::run_with_context(
        &args,
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

    let canonical_wt = fs::canonicalize(&real_wt).unwrap_or_else(|_| real_wt.clone());
    let canonical_consumer =
        fs::canonicalize(&real_consumer).unwrap_or_else(|_| real_consumer.clone());
    let expected_override = format!("path:{}", canonical_wt.display());

    let parsed: Result<Value, _> = serde_json::from_str(&out.stdout);
    assert!(parsed.is_ok(), "invalid JSON: {}", out.stdout);
    if let Ok(report) = parsed {
        assert_eq!(report["green"], json!(true));
        assert_eq!(
            report["worktree"],
            json!(canonical_wt.display().to_string())
        );
        assert_eq!(report["results"][0]["args"][9], json!(expected_override));
    }

    let logged = fs::read_to_string(&call_log).unwrap_or_default();
    assert!(
        logged.contains(&format!("{} |", canonical_consumer.display())),
        "expected nix-fast-build cwd to be canonical consumer path {}, got: {logged}",
        canonical_consumer.display()
    );
    assert!(
        logged.contains(&expected_override),
        "expected nix-fast-build args to contain {expected_override}, got: {logged}"
    );
    assert!(
        !logged.contains("/views/") && !logged.contains("/links/"),
        "symlink paths leaked into nix-fast-build invocation: {logged}"
    );
}
