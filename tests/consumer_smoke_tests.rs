//! Integration tests for `verify-consumers` reverse-dependent smoke evaluation
//! and the stale-`follows` stderr gate.

mod common;
#[path = "common/exec.rs"]
mod exec;
#[path = "common/json.rs"]
mod json_fixture;
#[path = "common/template.rs"]
mod template;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nix_flake_bump_cascade::cli::CliOutput;
use serde_json::{Value, json};
use tempfile::TempDir;

const SMOKE_PLAN_YAML: &str = include_str!("fixtures/consumer-smoke/smoke-plan.yaml");
const SYMLINK_SMOKE_PLAN_YAML: &str =
    include_str!("fixtures/consumer-smoke/symlink-smoke-plan.yaml");
const NIX_FAST_BUILD_OK_SH: &str = include_str!("fixtures/consumer-smoke/nix-fast-build-ok.sh");
const NIX_FAST_BUILD_FAIL_SH: &str = include_str!("fixtures/consumer-smoke/nix-fast-build-fail.sh");
const NIX_FAST_BUILD_STALE_FOLLOWS_SH: &str =
    include_str!("fixtures/consumer-smoke/nix-fast-build-stale-follows.sh");
const NIX_STALE_FOLLOWS_SH: &str = include_str!("fixtures/consumer-smoke/nix-stale-follows.sh");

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
    root: PathBuf,
    plan_path: PathBuf,
    worktree_path: PathBuf,
    bin_dir: PathBuf,
    call_log: PathBuf,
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

    for (dir_path, inputs) in [
        (&lib_co, &[("nixpkgs", "NixOS", "nixpkgs")][..]),
        (&consumer_a_co, &[("lib", "octo", "lib")][..]),
        (&consumer_b_co, &[("lib-alias", "octo", "lib")][..]),
        (&unrelated_co, &[("nixpkgs", "NixOS", "nixpkgs")][..]),
    ] {
        json_fixture::write_json(
            &dir_path.join("flake.lock"),
            &lock_with_direct_inputs(inputs),
        );
    }

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            SMOKE_PLAN_YAML,
            &[
                ("__LIB_CHECKOUT__", &lib_co.to_string_lossy()),
                ("__CONSUMER_A_CHECKOUT__", &consumer_a_co.to_string_lossy()),
                ("__CONSUMER_B_CHECKOUT__", &consumer_b_co.to_string_lossy()),
                ("__UNRELATED_CHECKOUT__", &unrelated_co.to_string_lossy()),
            ],
        ),
    );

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

fn build_smoke_env(root: &Path, bin_dir: &Path, call_log: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), exec::prepend_path(bin_dir)),
        ("HOME".to_owned(), root.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME".to_owned(),
            root.join("xdg-config").to_string_lossy().into_owned(),
        ),
        (
            "CALL_LOG".to_owned(),
            call_log.to_string_lossy().into_owned(),
        ),
    ])
}

fn run_verify_consumers(
    root: &Path,
    plan_path: &Path,
    worktree_path: &Path,
    env: &BTreeMap<String, String>,
    extra: &[&str],
) -> CliOutput {
    let plan_str = plan_path.to_string_lossy().into_owned();
    let wt_str = worktree_path.to_string_lossy().into_owned();
    let mut args = vec![
        "verify-consumers",
        "--plan",
        &plan_str,
        "--target",
        "octo/lib",
        "--worktree",
        &wt_str,
    ];
    args.extend_from_slice(extra);
    common::run_cli(&args, root, root, env)
}

fn run_fixture_fast_build(script: &str, extra: &[&str]) -> Option<(SmokeFixture, CliOutput)> {
    let fx = setup_fixture()?;
    exec::write_executable(&fx.bin_dir.join("nix-fast-build"), script);
    let env = build_smoke_env(&fx.root, &fx.bin_dir, &fx.call_log);
    let out = run_verify_consumers(&fx.root, &fx.plan_path, &fx.worktree_path, &env, extra);
    Some((fx, out))
}

#[test]
fn verify_consumers_selects_direct_dependents_and_passes_bounded_args() {
    let Some((fx, out)) = run_fixture_fast_build(NIX_FAST_BUILD_OK_SH, &["--json"]) else {
        return;
    };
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
    let Some((fx, out)) = run_fixture_fast_build(
        NIX_FAST_BUILD_OK_SH,
        &[
            "--consumers",
            "consumer-b",
            "--eval-workers",
            "2",
            "--eval-max-memory-size",
            "1024",
        ],
    ) else {
        return;
    };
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
    let Some((fx, out)) = run_fixture_fast_build(NIX_FAST_BUILD_FAIL_SH, &[]) else {
        return;
    };
    assert_eq!(out.exit_code, 1);
    assert!(out.stdout.contains("FAIL octo/consumer-a"));
    assert!(out.stdout.contains("attribute removedOutput missing"));

    let logged = fs::read_to_string(&fx.call_log).unwrap_or_default();
    assert_eq!(logged.lines().count(), 1);
}

#[test]
fn verify_consumers_rejects_stale_follows_warning_even_on_zero_exit() {
    let Some((_, out)) = run_fixture_fast_build(NIX_FAST_BUILD_STALE_FOLLOWS_SH, &["--json"])
    else {
        return;
    };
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
    exec::write_executable(&fx.bin_dir.join("nix"), NIX_STALE_FOLLOWS_SH);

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
    json_fixture::write_json(&snap_path, &snapshot);

    let env = build_smoke_env(&fx.root, &fx.bin_dir, &fx.call_log);
    let plan_str = fx.plan_path.to_string_lossy().into_owned();
    let snap_str = snap_path.to_string_lossy().into_owned();
    let out = common::run_cli(
        &[
            "verify",
            "--plan",
            &plan_str,
            "--snapshot",
            &snap_str,
            "--check-follows",
        ],
        &fx.root,
        &fx.root,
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
    let env = build_smoke_env(&fx.root, &fx.bin_dir, &fx.call_log);

    let out = run_verify_consumers(
        &fx.root,
        &fx.plan_path,
        &fx.worktree_path,
        &env,
        &["--eval-workers", "0"],
    );
    assert_eq!(out.exit_code, 2);
    assert!(out.stderr.contains("--eval-workers must be at least 1"));

    let missing_wt = fx.root.join("does-not-exist");
    let out2 = run_verify_consumers(&fx.root, &fx.plan_path, &missing_wt, &env, &[]);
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

    json_fixture::write_json(
        &real_lib.join("flake.lock"),
        &lock_with_direct_inputs(&[("nixpkgs", "NixOS", "nixpkgs")]),
    );
    json_fixture::write_json(
        &real_consumer.join("flake.lock"),
        &lock_with_direct_inputs(&[("lib", "octo", "lib")]),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            SYMLINK_SMOKE_PLAN_YAML,
            &[
                ("__LIB_CHECKOUT__", &symlink_lib.to_string_lossy()),
                (
                    "__CONSUMER_A_CHECKOUT__",
                    &symlink_consumer.to_string_lossy(),
                ),
            ],
        ),
    );

    let call_log = root.join("calls.log");
    exec::write_executable(&bin_dir.join("nix-fast-build"), NIX_FAST_BUILD_OK_SH);

    let env = build_smoke_env(root, &bin_dir, &call_log);
    let out = run_verify_consumers(root, &plan_path, &symlink_wt, &env, &["--json"]);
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
