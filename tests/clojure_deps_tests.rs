#[allow(dead_code)]
mod common;
#[path = "common/exec.rs"]
mod exec;
#[allow(dead_code)]
#[path = "common/git.rs"]
mod git_fixture;
#[path = "common/template.rs"]
mod template;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nix_flake_bump_cascade::cli;
use nix_flake_bump_cascade::orchestrator::RunRequest;
use nix_flake_bump_cascade::plan::EffectivePlan;
use nix_flake_bump_cascade::{clojure_deps, orchestrator, plan_files, state_folder};
use serde_json::{Value, json};
use tempfile::TempDir;

const DEPS_COMMENTED_EDN: &str = include_str!("fixtures/clojure/deps-commented.edn");
const DEPS_COMMENTED_EXPECTED_EDN: &str =
    include_str!("fixtures/clojure/deps-commented-expected.edn");
const DEPS_LOCK_JSON: &str = include_str!("fixtures/clojure/deps-lock.json");
const DEPS_LOCK_EXPECTED_JSON: &str = include_str!("fixtures/clojure/deps-lock-expected.json");
const DEPS_LOCK_EMPTY_COLLECTIONS_JSON: &str =
    include_str!("fixtures/clojure/deps-lock-empty-collections.json");
const DEPS_LOCK_EMPTY_COLLECTIONS_EXPECTED_JSON: &str =
    include_str!("fixtures/clojure/deps-lock-empty-collections-expected.json");
const FLAKE_LOCK_BEFORE: &str = include_str!("fixtures/clojure/flake-lock-before.json");
const FLAKE_LOCK_AFTER: &str = include_str!("fixtures/clojure/flake-lock-after.json");
const PLAN_YAML: &str = include_str!("fixtures/clojure/plan.yaml");
const NIX_BUMP_STUB_SH: &str = include_str!("fixtures/clojure/nix-bump-lock-stub.sh");
const GH_COMPARE_STUB_SH: &str = include_str!("fixtures/clojure/gh-compare-changed-stub.sh");
const DEPS_LOCK_STUB_SH: &str = include_str!("fixtures/clojure/deps-lock-stub.sh");
const MARSHAL_STUB_SH: &str = include_str!("fixtures/orchestrator/git-marshal-stub.sh");

fn bump_updates() -> BTreeMap<String, clojure_deps::BumpedInput> {
    let before: Value = serde_json::from_str(FLAKE_LOCK_BEFORE).unwrap_or(Value::Null);
    let after: Value = serde_json::from_str(FLAKE_LOCK_AFTER).unwrap_or(Value::Null);
    clojure_deps::bumped_github_inputs(&before, &after)
}

fn snapshot_value() -> Value {
    let before: Value = serde_json::from_str(FLAKE_LOCK_BEFORE).unwrap_or(Value::Null);
    json!({
        "repositories": {
            "octo/widgets": {
                "tip": "2222222222222222222222222222222222222222",
                "default-branch": "main",
                "flakes": {}
            },
            "octo/gears": {
                "tip": "4444444444444444444444444444444444444444",
                "default-branch": "main",
                "flakes": {}
            },
            "octo/consumer": {
                "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "default-branch": "main",
                "flakes": {
                    ".": before
                }
            }
        },
        "compares": [
            {
                "repository": "octo/widgets",
                "base": "1111111111111111111111111111111111111111",
                "head": "2222222222222222222222222222222222222222",
                "files": ["src/core.clj"]
            },
            {
                "repository": "octo/gears",
                "base": "3333333333333333333333333333333333333333",
                "head": "4444444444444444444444444444444444444444",
                "files": ["src/core.clj"]
            }
        ]
    })
}

fn load_plan_for(root: &Path, plan_path: &Path) -> Option<EffectivePlan> {
    let root_str = root.to_string_lossy();
    let plan_str = plan_path.to_string_lossy();
    let effective = plan_files::load_plan(&root_str, &root_str, &plan_str);
    assert!(effective.is_ok(), "plan load failed: {effective:?}");
    effective.ok()
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("--git-dir=.")
        .args(args)
        .current_dir(dir)
        .output();
    assert!(out.is_ok(), "git {args:?} failed to spawn");
    let output = out.unwrap_or_else(|_| std::process::exit(1));
    assert!(
        output.status.success(),
        "git {args:?} exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

struct ClojureWorkspace {
    widgets_checkout: PathBuf,
    gears_checkout: PathBuf,
    consumer_checkout: PathBuf,
    consumer_bare: PathBuf,
    bin_dir: PathBuf,
    marshal_stub: PathBuf,
    after_lock_path: PathBuf,
}

fn setup_workspace(
    root: &Path,
    deps_edn: Option<&str>,
    deps_lock: Option<&str>,
) -> ClojureWorkspace {
    let widgets_checkout = root.join("checkouts/widgets");
    let gears_checkout = root.join("checkouts/gears");
    let consumer_checkout = root.join("checkouts/consumer");
    let consumer_bare = root.join("origin/consumer.git");
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&widgets_checkout).is_ok());
    assert!(fs::create_dir_all(&gears_checkout).is_ok());
    assert!(fs::create_dir_all(&bin_dir).is_ok());

    git_fixture::init_origin_and_checkout(&consumer_bare, &consumer_checkout, FLAKE_LOCK_BEFORE);
    if let Some(edn) = deps_edn {
        common::write_text(&consumer_checkout.join("deps.edn"), edn);
        git_fixture::run_git(&consumer_checkout, &["add", "deps.edn"]);
    }
    if let Some(lock) = deps_lock {
        common::write_text(&consumer_checkout.join("deps-lock.json"), lock);
        git_fixture::run_git(&consumer_checkout, &["add", "deps-lock.json"]);
    }
    if deps_edn.is_some() || deps_lock.is_some() {
        git_fixture::run_git(&consumer_checkout, &["commit", "-m", "Add Clojure files"]);
        git_fixture::run_git(&consumer_checkout, &["push", "origin", "main"]);
    }

    let after_lock_path = root.join("flake-lock-after.json");
    common::write_text(&after_lock_path, FLAKE_LOCK_AFTER);

    let nix_stub = bin_dir.join("nix");
    exec::write_executable(
        &nix_stub,
        &template::render_template(
            NIX_BUMP_STUB_SH,
            &[("__AFTER_LOCK__", &after_lock_path.to_string_lossy())],
        ),
    );

    let marshal_log = root.join("marshal-calls.log");
    let marshal_stub = bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &marshal_log.to_string_lossy()),
                ("__PR_NUM__", "42"),
            ],
        ),
    );

    ClojureWorkspace {
        widgets_checkout,
        gears_checkout,
        consumer_checkout,
        consumer_bare,
        bin_dir,
        marshal_stub,
        after_lock_path,
    }
}

#[test]
fn deps_edn_rewrite_preserves_comments_and_formatting_round_trip() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let deps_path = dir.path().join("deps.edn");
    common::write_text(&deps_path, DEPS_COMMENTED_EDN);

    let updates = bump_updates();
    let res = clojure_deps::run_deps_edn_sync(&deps_path, &updates, &BTreeMap::new());
    assert!(res.is_ok(), "run_deps_edn_sync failed: {res:?}");
    if let Ok(sync_res) = res {
        assert!(sync_res.changed);
        assert_eq!(sync_res.updated.len(), 6);
    }

    let actual = fs::read_to_string(&deps_path).unwrap_or_default();
    assert_eq!(actual, DEPS_COMMENTED_EXPECTED_EDN);

    // Re-running with the same updates is a zero-change idempotent no-op.
    let second = clojure_deps::run_deps_edn_sync(&deps_path, &updates, &BTreeMap::new());
    assert!(second.is_ok(), "second run failed: {second:?}");
    if let Ok(sync_res2) = second {
        assert!(!sync_res2.changed);
        assert!(sync_res2.updated.is_empty());
    }
}

#[test]
fn cascade_syncs_and_commits_deps_edn_and_deps_lock_alongside_flake_lock() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let ws = setup_workspace(root, Some(DEPS_COMMENTED_EDN), Some(DEPS_LOCK_JSON));

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            PLAN_YAML,
            &[
                (
                    "__WIDGETS_CHECKOUT__",
                    &ws.widgets_checkout.to_string_lossy(),
                ),
                ("__GEARS_CHECKOUT__", &ws.gears_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &ws.consumer_checkout.to_string_lossy(),
                ),
            ],
        ),
    );
    let Some(plan) = load_plan_for(root, &plan_path) else {
        return;
    };
    let state_home = root.join("state");
    let state_root = state_folder::state_root(&BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]));
    let mut child_env = BTreeMap::from([("PATH".to_owned(), exec::prepend_path(&ws.bin_dir))]);
    git_fixture::insert_git_identity(&mut child_env);

    let plan_str = plan_path.to_string_lossy();
    let marshal_str = ws.marshal_stub.to_string_lossy();
    let snapshot = snapshot_value();
    let req = RunRequest::new(&plan, &plan_str, &snapshot, &state_root, &marshal_str)
        .with_child_env(&child_env);
    let outcome = orchestrator::run_cascade(&req);
    assert_eq!(outcome.exit_code, 3, "stderr: {}", outcome.stderr);

    let branch = "bump-flake-inputs-clj-sync-root";
    let changed_files = git_stdout(
        &ws.consumer_bare,
        &["diff-tree", "--no-commit-id", "--name-only", "-r", branch],
    );
    let mut files: Vec<&str> = changed_files.lines().collect();
    files.sort_unstable();
    assert_eq!(files, vec!["deps-lock.json", "deps.edn", "flake.lock"]);

    let committed_edn = git_stdout(&ws.consumer_bare, &["show", &format!("{branch}:deps.edn")]);
    assert_eq!(committed_edn, DEPS_COMMENTED_EXPECTED_EDN);

    let committed_lock = git_stdout(
        &ws.consumer_bare,
        &["show", &format!("{branch}:deps-lock.json")],
    );
    assert_eq!(committed_lock, DEPS_LOCK_EXPECTED_JSON);
    let actual_lock: Value = serde_json::from_str(&committed_lock).unwrap_or(Value::Null);
    let expected_lock: Value = serde_json::from_str(DEPS_LOCK_EXPECTED_JSON).unwrap_or(Value::Null);
    assert_eq!(actual_lock, expected_lock);

    let committed_flake_lock = git_stdout(
        &ws.consumer_bare,
        &["show", &format!("{branch}:flake.lock")],
    );
    let flake_val: Value = serde_json::from_str(&committed_flake_lock).unwrap_or(Value::Null);
    assert_eq!(
        actual_lock.pointer("/git-deps/0/rev"),
        flake_val.pointer("/nodes/widgets/locked/rev")
    );
    assert_eq!(
        actual_lock.pointer("/git-deps/0/hash"),
        flake_val.pointer("/nodes/widgets/locked/narHash")
    );
    assert_eq!(
        actual_lock.pointer("/git-deps/1/rev"),
        flake_val.pointer("/nodes/gears/locked/rev")
    );
    assert_eq!(
        actual_lock.pointer("/git-deps/1/hash"),
        flake_val.pointer("/nodes/gears/locked/narHash")
    );
    let _ = ws.after_lock_path;
}

#[test]
fn upstream_deps_edn_change_runs_deps_lock_and_falls_back_when_it_fails() {
    let before: Value = serde_json::from_str(FLAKE_LOCK_BEFORE).unwrap_or(Value::Null);
    let after: Value = serde_json::from_str(FLAKE_LOCK_AFTER).unwrap_or(Value::Null);

    // 1. Successful deps-lock refreshes mvn-deps while keeping git-deps aligned.
    let Some(ok_dir) = TempDir::new().ok() else {
        return;
    };
    let ok_root = ok_dir.path();
    let ok_bin = ok_root.join("bin");
    assert!(fs::create_dir_all(&ok_bin).is_ok());
    common::write_text(&ok_root.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(&ok_root.join("deps-lock.json"), DEPS_LOCK_JSON);
    let gh_log = ok_root.join("gh.log");
    let dl_log = ok_root.join("deps-lock.log");
    exec::write_executable(
        &ok_bin.join("gh"),
        &template::render_template(
            GH_COMPARE_STUB_SH,
            &[("__GH_LOG__", &gh_log.to_string_lossy())],
        ),
    );
    exec::write_executable(
        &ok_bin.join("deps-lock"),
        &template::render_template(
            DEPS_LOCK_STUB_SH,
            &[
                ("__DEPS_LOCK_LOG__", &dl_log.to_string_lossy()),
                ("__FAIL__", "0"),
            ],
        ),
    );
    let ok_env = BTreeMap::from([("PATH".to_owned(), exec::prepend_path(&ok_bin))]);
    let ok_res = clojure_deps::sync_clojure_deps(ok_root, ok_root, Some(&before), &after, &ok_env);
    assert!(ok_res.is_ok(), "ok sync failed: {ok_res:?}");
    if let Ok(res) = ok_res {
        assert_eq!(res.modified_files, vec!["deps-lock.json", "deps.edn"]);
        assert!(res.log.contains("refreshed deps-lock.json via deps-lock"));
    }
    let dl_calls = fs::read_to_string(&dl_log).unwrap_or_default();
    assert!(dl_calls.contains("deps-lock "));
    let refreshed: Value = serde_json::from_str(
        &fs::read_to_string(ok_root.join("deps-lock.json")).unwrap_or_default(),
    )
    .unwrap_or(Value::Null);
    assert_eq!(
        refreshed
            .pointer("/mvn-deps")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        refreshed
            .pointer("/git-deps/0/hash")
            .and_then(Value::as_str),
        Some("sha256-WIDGETS-NEW=")
    );

    // 2. Failing deps-lock falls back cleanly to offline JSON sync.
    let Some(fail_dir) = TempDir::new().ok() else {
        return;
    };
    let fail_root = fail_dir.path();
    let fail_bin = fail_root.join("bin");
    assert!(fs::create_dir_all(&fail_bin).is_ok());
    common::write_text(&fail_root.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(&fail_root.join("deps-lock.json"), DEPS_LOCK_JSON);
    let fail_gh_log = fail_root.join("gh.log");
    let fail_dl_log = fail_root.join("deps-lock.log");
    exec::write_executable(
        &fail_bin.join("gh"),
        &template::render_template(
            GH_COMPARE_STUB_SH,
            &[("__GH_LOG__", &fail_gh_log.to_string_lossy())],
        ),
    );
    exec::write_executable(
        &fail_bin.join("deps-lock"),
        &template::render_template(
            DEPS_LOCK_STUB_SH,
            &[
                ("__DEPS_LOCK_LOG__", &fail_dl_log.to_string_lossy()),
                ("__FAIL__", "1"),
            ],
        ),
    );
    let fail_env = BTreeMap::from([("PATH".to_owned(), exec::prepend_path(&fail_bin))]);
    let fail_res =
        clojure_deps::sync_clojure_deps(fail_root, fail_root, Some(&before), &after, &fail_env);
    assert!(fail_res.is_ok(), "fallback sync failed: {fail_res:?}");
    if let Ok(res) = fail_res {
        assert_eq!(res.modified_files, vec!["deps-lock.json", "deps.edn"]);
        assert!(res.log.contains("falling back to offline JSON sync"));
    }
    let fallback: Value = serde_json::from_str(
        &fs::read_to_string(fail_root.join("deps-lock.json")).unwrap_or_default(),
    )
    .unwrap_or(Value::Null);
    let expected: Value = serde_json::from_str(DEPS_LOCK_EXPECTED_JSON).unwrap_or(Value::Null);
    assert_eq!(fallback, expected);
}

#[test]
fn repos_without_deps_edn_or_matching_coords_are_untouched_noops() {
    let before: Value = serde_json::from_str(FLAKE_LOCK_BEFORE).unwrap_or(Value::Null);
    let after: Value = serde_json::from_str(FLAKE_LOCK_AFTER).unwrap_or(Value::Null);

    // 1. No deps.edn present.
    let Some(empty_dir) = TempDir::new().ok() else {
        return;
    };
    let res_empty = clojure_deps::sync_clojure_deps(
        empty_dir.path(),
        empty_dir.path(),
        Some(&before),
        &after,
        &BTreeMap::new(),
    );
    assert_eq!(res_empty, Ok(clojure_deps::ClojureSyncResult::noop()));

    // 2. deps.edn exists without any matching GitHub coordinates.
    let Some(unrelated_dir) = TempDir::new().ok() else {
        return;
    };
    let unrelated = "{:deps {org.clojure/clojure {:mvn/version \"1.12.8\"}\n        io.github.other/lib {:git/sha \"5555555555555555555555555555555555555555\"}}}\n";
    let deps_path = unrelated_dir.path().join("deps.edn");
    common::write_text(&deps_path, unrelated);
    let res_unrelated = clojure_deps::sync_clojure_deps(
        unrelated_dir.path(),
        unrelated_dir.path(),
        Some(&before),
        &after,
        &BTreeMap::new(),
    );
    assert_eq!(res_unrelated, Ok(clojure_deps::ClojureSyncResult::noop()));
    assert_eq!(
        fs::read_to_string(&deps_path).unwrap_or_default(),
        unrelated
    );
}

#[test]
fn sync_clojure_deps_cli_supports_before_lock_stdin_standalone_noop_and_compact_json() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let before_path = root.join("flake-before.lock");
    let after_path = root.join("flake-after.lock");
    common::write_text(&before_path, FLAKE_LOCK_BEFORE);
    common::write_text(&after_path, FLAKE_LOCK_AFTER);
    let env = BTreeMap::new();

    // 1. `--before-lock <path>`: syncs deps.edn and deps-lock.json with verbatim formatting.
    let proj_before = root.join("proj-before-lock");
    assert!(fs::create_dir_all(&proj_before).is_ok());
    common::write_text(&proj_before.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(&proj_before.join("deps-lock.json"), DEPS_LOCK_JSON);

    let out_before = common::run_cli(
        &[
            "sync-clojure-deps",
            "--flake-lock",
            &after_path.to_string_lossy(),
            "--project-dir",
            &proj_before.to_string_lossy(),
            "--before-lock",
            &before_path.to_string_lossy(),
        ],
        root,
        root,
        &env,
    );
    assert_eq!(out_before.exit_code, 0, "stderr: {}", out_before.stderr);
    assert_eq!(
        out_before.stdout.lines().count(),
        1,
        "CLI summary must be single-line JSON: {}",
        out_before.stdout
    );
    let report_before: Result<clojure_deps::ProjectClojureSyncReport, _> =
        serde_json::from_str(out_before.stdout.trim());
    assert!(
        report_before.is_ok(),
        "invalid JSON report: {}",
        out_before.stdout
    );
    if let Ok(rep) = report_before {
        assert!(rep.changed);
        assert!(rep.deps_edn_changed);
        assert!(rep.deps_lock_changed);
        assert_eq!(rep.updated.len(), 6);
        assert_eq!(
            rep.updated_lock_repos,
            vec!["octo/gears".to_owned(), "octo/widgets".to_owned()]
        );
    }
    assert_eq!(
        fs::read_to_string(proj_before.join("deps.edn")).unwrap_or_default(),
        DEPS_COMMENTED_EXPECTED_EDN
    );
    assert_eq!(
        fs::read_to_string(proj_before.join("deps-lock.json")).unwrap_or_default(),
        DEPS_LOCK_EXPECTED_JSON
    );

    // 2. `--before-lock-stdin` (in-process AND subprocess with piped stdin).
    let proj_stdin = root.join("proj-before-stdin");
    assert!(fs::create_dir_all(&proj_stdin).is_ok());
    common::write_text(&proj_stdin.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(&proj_stdin.join("deps-lock.json"), DEPS_LOCK_JSON);

    let argv_stdin: Vec<String> = vec![
        "nix-flake-bump-cascade".to_owned(),
        "sync-clojure-deps".to_owned(),
        "--flake-lock".to_owned(),
        after_path.to_string_lossy().into_owned(),
        "--project-dir".to_owned(),
        proj_stdin.to_string_lossy().into_owned(),
        "--before-lock-stdin".to_owned(),
    ];
    let out_stdin = cli::run_with_context_and_stdin(
        &argv_stdin,
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
        Some(FLAKE_LOCK_BEFORE),
    );
    assert_eq!(out_stdin.exit_code, 0, "stderr: {}", out_stdin.stderr);
    assert_eq!(
        fs::read_to_string(proj_stdin.join("deps.edn")).unwrap_or_default(),
        DEPS_COMMENTED_EXPECTED_EDN
    );
    assert_eq!(
        fs::read_to_string(proj_stdin.join("deps-lock.json")).unwrap_or_default(),
        DEPS_LOCK_EXPECTED_JSON
    );

    // Subprocess check with real piped stdin and compact empty arrays/objects.
    let proj_subproc = root.join("proj-subproc-stdin");
    assert!(fs::create_dir_all(&proj_subproc).is_ok());
    common::write_text(&proj_subproc.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(
        &proj_subproc.join("deps-lock.json"),
        DEPS_LOCK_EMPTY_COLLECTIONS_JSON,
    );
    let spawned = Command::new(env!("CARGO_BIN_EXE_nix-flake-bump-cascade"))
        .args([
            "sync-clojure-deps",
            "--flake-lock",
            &after_path.to_string_lossy(),
            "--project-dir",
            &proj_subproc.to_string_lossy(),
            "--before-lock-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    assert!(spawned.is_ok(), "failed to spawn CLI binary: {spawned:?}");
    if let Ok(mut child) = spawned {
        if let Some(mut child_stdin) = child.stdin.take() {
            assert!(child_stdin.write_all(FLAKE_LOCK_BEFORE.as_bytes()).is_ok());
        }
        let output = child.wait_with_output();
        assert!(output.is_ok());
        if let Ok(out) = output {
            assert!(
                out.status.success(),
                "subprocess exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(stdout.lines().count(), 1);
            let parsed: Result<clojure_deps::ProjectClojureSyncReport, _> =
                serde_json::from_str(stdout.trim());
            assert!(parsed.is_ok(), "stdout: {stdout}");
            if let Ok(rep) = parsed {
                assert!(rep.changed);
                assert_eq!(rep.updated_lock_repos, vec!["octo/widgets".to_owned()]);
            }
        }
    }
    assert_eq!(
        fs::read_to_string(proj_subproc.join("deps-lock.json")).unwrap_or_default(),
        DEPS_LOCK_EMPTY_COLLECTIONS_EXPECTED_JSON
    );

    // 3. `--before-lock-stdin` with empty stdin -> treats every direct GitHub input as a candidate.
    let proj_empty_stdin = root.join("proj-empty-stdin");
    assert!(fs::create_dir_all(&proj_empty_stdin).is_ok());
    common::write_text(&proj_empty_stdin.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(&proj_empty_stdin.join("deps-lock.json"), DEPS_LOCK_JSON);
    let argv_empty_stdin: Vec<String> = vec![
        "nix-flake-bump-cascade".to_owned(),
        "sync-clojure-deps".to_owned(),
        "--flake-lock".to_owned(),
        after_path.to_string_lossy().into_owned(),
        "--project-dir".to_owned(),
        proj_empty_stdin.to_string_lossy().into_owned(),
        "--before-lock-stdin".to_owned(),
    ];
    let out_empty_stdin = cli::run_with_context_and_stdin(
        &argv_empty_stdin,
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
        Some(""),
    );
    assert_eq!(
        out_empty_stdin.exit_code, 0,
        "stderr: {}",
        out_empty_stdin.stderr
    );
    assert_eq!(
        fs::read_to_string(proj_empty_stdin.join("deps.edn")).unwrap_or_default(),
        DEPS_COMMENTED_EXPECTED_EDN
    );
    assert_eq!(
        fs::read_to_string(proj_empty_stdin.join("deps-lock.json")).unwrap_or_default(),
        DEPS_LOCK_EXPECTED_JSON
    );

    // 4. Standalone without `--before-lock` or `--before-lock-stdin` (and idempotent rerun).
    let proj_standalone = root.join("proj-standalone");
    assert!(fs::create_dir_all(&proj_standalone).is_ok());
    common::write_text(&proj_standalone.join("deps.edn"), DEPS_COMMENTED_EDN);
    common::write_text(
        &proj_standalone.join("deps-lock.json"),
        DEPS_LOCK_EMPTY_COLLECTIONS_JSON,
    );
    let out_standalone = common::run_cli(
        &[
            "sync-clojure-deps",
            "--flake-lock",
            &after_path.to_string_lossy(),
            "--project-dir",
            &proj_standalone.to_string_lossy(),
        ],
        root,
        root,
        &env,
    );
    assert_eq!(
        out_standalone.exit_code, 0,
        "stderr: {}",
        out_standalone.stderr
    );
    assert_eq!(
        fs::read_to_string(proj_standalone.join("deps.edn")).unwrap_or_default(),
        DEPS_COMMENTED_EXPECTED_EDN
    );
    assert_eq!(
        fs::read_to_string(proj_standalone.join("deps-lock.json")).unwrap_or_default(),
        DEPS_LOCK_EMPTY_COLLECTIONS_EXPECTED_JSON
    );

    let out_rerun = common::run_cli(
        &[
            "sync-clojure-deps",
            "--flake-lock",
            &after_path.to_string_lossy(),
            "--project-dir",
            &proj_standalone.to_string_lossy(),
        ],
        root,
        root,
        &env,
    );
    assert_eq!(out_rerun.exit_code, 0, "stderr: {}", out_rerun.stderr);
    assert_eq!(
        out_rerun.stdout,
        "{\"changed\":false,\"deps_edn_changed\":false,\"deps_lock_changed\":false,\"updated\":[],\"updated_lock_repos\":[]}\n"
    );

    // 5. Missing `deps.edn` succeeds cleanly as a no-op.
    let proj_noop = root.join("proj-no-deps-edn");
    assert!(fs::create_dir_all(&proj_noop).is_ok());
    let out_noop = common::run_cli(
        &[
            "sync-clojure-deps",
            "--flake-lock",
            &after_path.to_string_lossy(),
            "--project-dir",
            &proj_noop.to_string_lossy(),
        ],
        root,
        root,
        &env,
    );
    assert_eq!(out_noop.exit_code, 0, "stderr: {}", out_noop.stderr);
    assert_eq!(
        out_noop.stdout,
        "{\"changed\":false,\"deps_edn_changed\":false,\"deps_lock_changed\":false,\"updated\":[],\"updated_lock_repos\":[]}\n"
    );

    // 6. Conflicting `--before-lock` and `--before-lock-stdin` returns exit code 2.
    let out_conflict = common::run_cli(
        &[
            "sync-clojure-deps",
            "--flake-lock",
            &after_path.to_string_lossy(),
            "--project-dir",
            &proj_noop.to_string_lossy(),
            "--before-lock",
            &before_path.to_string_lossy(),
            "--before-lock-stdin",
        ],
        root,
        root,
        &env,
    );
    assert_eq!(out_conflict.exit_code, 2);
}
