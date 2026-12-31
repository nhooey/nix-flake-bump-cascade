mod common;
#[path = "common/exec.rs"]
mod exec;
#[path = "common/git.rs"]
mod git_fixture;
#[path = "common/json.rs"]
mod json_fixture;
#[path = "common/template.rs"]
mod template;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nix_flake_bump_cascade::orchestrator::RunRequest;
use nix_flake_bump_cascade::plan::EffectivePlan;
use nix_flake_bump_cascade::{journal, orchestrator, plan_files, state_folder, steps};
use serde_json::{Value, json};
use tempfile::TempDir;

const INTEGRATION_PLAN_YAML: &str = include_str!("fixtures/orchestrator/integration-plan.yaml");
const CORRUPT_JOURNAL_PLAN_YAML: &str =
    include_str!("fixtures/orchestrator/corrupt-journal-plan.yaml");
const RETRY_PLAN_YAML: &str = include_str!("fixtures/orchestrator/retry-plan.yaml");
const GUARD_PLAN_YAML: &str = include_str!("fixtures/orchestrator/guard-plan.yaml");
const DAG_ISOLATION_PLAN_YAML: &str = include_str!("fixtures/orchestrator/dag-isolation-plan.yaml");
const PLACEMENT_PLAN_YAML: &str = include_str!("fixtures/orchestrator/placement-plan.yaml");
const PARTITION_CHECK_PLAN_YAML: &str =
    include_str!("fixtures/orchestrator/partition-check-plan.yaml");
const CHECK_LOG_PWD_SH: &str = include_str!("fixtures/orchestrator/check-log-pwd.sh");
const PARTITION_ROOT_FLAKE_NIX: &str =
    include_str!("fixtures/orchestrator/partition-root-flake.nix");
const PARTITION_DEV_FLAKE_NIX: &str = include_str!("fixtures/orchestrator/partition-dev-flake.nix");
const STANDALONE_SUB_FLAKE_NIX: &str =
    include_str!("fixtures/orchestrator/standalone-sub-flake.nix");
const MARSHAL_STUB_SH: &str = include_str!("fixtures/orchestrator/git-marshal-stub.sh");
const MARSHAL_ARGS_STUB_SH: &str = include_str!("fixtures/orchestrator/git-marshal-args-stub.sh");
const MERGE_STUB_SH: &str = include_str!("fixtures/orchestrator/git-merge-train-stub.sh");
const NIX_SED_STUB_SH: &str = include_str!("fixtures/orchestrator/nix-sed-stub.sh");
const NIX_DIRTY_ONCE_STUB_SH: &str = include_str!("fixtures/orchestrator/nix-dirty-once-stub.sh");
const MARSHAL_FAIL_ONCE_STUB_SH: &str =
    include_str!("fixtures/orchestrator/git-marshal-fail-once-stub.sh");
const CHECK_FAIL_ONCE_SH: &str = include_str!("fixtures/orchestrator/check-fail-once.sh");
const NIX_APPEND_STUB_SH: &str = include_str!("fixtures/orchestrator/nix-append-stub.sh");
const MARSHAL_DAG_STUB_SH: &str = include_str!("fixtures/orchestrator/git-marshal-dag-stub.sh");
const NIX_REWRITE_LOCK_STUB_SH: &str =
    include_str!("fixtures/orchestrator/nix-rewrite-lock-stub.sh");

struct ConsumerWorkspace {
    leaf_checkout: PathBuf,
    consumer_checkout: PathBuf,
    bin_dir: PathBuf,
}

fn setup_consumer_workspace(root: &Path) -> ConsumerWorkspace {
    let bare = root.join("origin/consumer.git");
    let consumer_checkout = root.join("checkouts/consumer");
    let leaf_checkout = root.join("checkouts/leaf");
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    git_fixture::init_origin_and_checkout(
        &bare,
        &consumer_checkout,
        git_fixture::CONSUMER_FLAKE_LOCK,
    );
    ConsumerWorkspace {
        leaf_checkout,
        consumer_checkout,
        bin_dir,
    }
}

fn auth_snapshot_value() -> Value {
    serde_json::from_str(git_fixture::AUTH_SNAPSHOT_JSON).unwrap_or(Value::Null)
}

fn state_env(root: &Path) -> (BTreeMap<String, String>, PathBuf) {
    let state_home = root.join("state");
    let env = BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]);
    let state_root = state_folder::state_root(&env);
    (env, state_root)
}

fn load_plan_for(root: &Path, plan_path: &Path) -> Option<EffectivePlan> {
    let root_str = root.to_string_lossy();
    let plan_str = plan_path.to_string_lossy();
    let effective = plan_files::load_plan(&root_str, &root_str, &plan_str);
    assert!(effective.is_ok(), "plan load failed: {effective:?}");
    effective.ok()
}

fn run_cascade_with_bin(
    plan: &EffectivePlan,
    plan_path: &Path,
    snapshot: &Value,
    state_root: &Path,
    marshal_stub: &Path,
    bin_dir: &Path,
) -> orchestrator::RunOutcome {
    let child_env = BTreeMap::from([("PATH".to_owned(), exec::prepend_path(bin_dir))]);
    let plan_str = plan_path.to_string_lossy();
    let marshal_str = marshal_stub.to_string_lossy();
    let request = RunRequest::new(plan, &plan_str, snapshot, state_root, &marshal_str)
        .with_child_env(&child_env);
    orchestrator::run_cascade(&request)
}

fn dep_lock(dep_repo: &str, dep_rev: &str) -> Value {
    json!({
        "nodes": {
            "root": { "inputs": { "dep": "dep" } },
            "dep": {
                "original": { "type": "github", "owner": "octo", "repo": dep_repo },
                "locked": {
                    "type": "github",
                    "owner": "octo",
                    "repo": dep_repo,
                    "rev": dep_rev,
                    "lastModified": 1_700_000_000,
                    "narHash": "sha256-AAAA"
                }
            }
        },
        "root": "root",
        "version": 7
    })
}

#[test]
fn end_to_end_cascade_delegates_to_git_marshal_and_git_merge_train() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let ws = setup_consumer_workspace(root);

    let marshal_log = root.join("marshal-calls.log");
    let merge_log = root.join("merge-calls.log");
    let marshal_stub = ws.bin_dir.join("git-marshal");
    let merge_stub = ws.bin_dir.join("git-merge-train");

    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &marshal_log.to_string_lossy()),
                ("__PR_NUM__", "7"),
            ],
        ),
    );
    exec::write_executable(
        &merge_stub,
        &template::render_template(
            MERGE_STUB_SH,
            &[("__LOG_FILE__", &merge_log.to_string_lossy())],
        ),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            INTEGRATION_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &ws.leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &ws.consumer_checkout.to_string_lossy(),
                ),
                ("__MERGE_STUB__", &merge_stub.to_string_lossy()),
            ],
        ),
    );

    let snapshot = auth_snapshot_value();
    let snapshot_path = root.join("snapshot.json");
    json_fixture::write_json(&snapshot_path, &snapshot);

    // 1. Test `git-marshal sync` helper directly.
    let sync_res = orchestrator::run_git_marshal_sync(
        &ws.consumer_checkout,
        "octo/consumer",
        "main",
        "bump-flake-inputs-integration-root",
        &marshal_stub.to_string_lossy(),
    );
    assert!(sync_res.is_ok(), "git-marshal sync failed: {sync_res:?}");
    if let Ok(pr) = sync_res {
        assert_eq!(pr.pr, 7);
        assert_eq!(pr.url, "https://github.com/octo/consumer/pull/7");
    }
    let marshal_calls = fs::read_to_string(&marshal_log).unwrap_or_default();
    assert!(
        marshal_calls.contains(
            "sync --repo octo/consumer --base main --head bump-flake-inputs-integration-root --range origin/main..HEAD"
        ),
        "unexpected git-marshal invocation: {marshal_calls}"
    );

    // 2. Dry-run, verify, skip, status, and retry round-trip through CLI.
    let state_home = root.join("state");
    let env = BTreeMap::from([
        (
            "XDG_STATE_HOME".to_owned(),
            state_home.to_string_lossy().into_owned(),
        ),
        (
            "GIT_MARSHAL_BIN".to_owned(),
            marshal_stub.to_string_lossy().into_owned(),
        ),
    ]);
    let plan_str = plan_path.to_string_lossy().into_owned();
    let snap_str = snapshot_path.to_string_lossy().into_owned();

    let dry_out = common::run_cli(
        &[
            "run",
            "--plan",
            &plan_str,
            "--snapshot",
            &snap_str,
            "--dry-run",
        ],
        root,
        root,
        &env,
    );
    assert_eq!(dry_out.exit_code, 0, "stderr: {}", dry_out.stderr);
    assert!(dry_out.stdout.contains("octo/consumer~1"));

    let verify_out = common::run_cli(
        &["verify", "--plan", &plan_str, "--snapshot", &snap_str],
        root,
        root,
        &env,
    );
    assert_eq!(verify_out.exit_code, 1);

    let Some(plan) = load_plan_for(root, &plan_path) else {
        return;
    };
    let deriv = steps::derive_steps(&plan, &snapshot);
    let sroot = state_folder::state_root(&env);
    let files = state_folder::run_files(&sroot, plan.name());
    assert!(journal::append(&files.journal, &orchestrator::snapshot_event(&deriv)).is_ok());

    let skip_out = common::run_cli(
        &[
            "skip",
            "octo/consumer~1",
            "--plan",
            &plan_str,
            "--reason",
            "upstream broken",
        ],
        root,
        root,
        &env,
    );
    assert_eq!(skip_out.exit_code, 0);

    let status_out = common::run_cli(
        &["status", "--plan", &plan_str, "--snapshot", &snap_str],
        root,
        root,
        &env,
    );
    assert_eq!(status_out.exit_code, 0);
    assert!(status_out.stdout.contains("skipped"));

    let retry_out = common::run_cli(
        &["retry", "octo/consumer~1", "--plan", &plan_str],
        root,
        root,
        &env,
    );
    assert_eq!(retry_out.exit_code, 0);

    // 3. Direct merge command delegation to git-merge-train.
    let mlist = root.join("merge-list.txt");
    let report = root.join("report.md");
    assert!(orchestrator::write_merge_list(&mlist, &[("octo/consumer".to_owned(), 7)]).is_ok());
    let merge_res = orchestrator::run_merge_command(&plan, &mlist, &report);
    assert!(merge_res.is_ok(), "merge command failed: {merge_res:?}");
    let merge_calls = fs::read_to_string(&merge_log).unwrap_or_default();
    assert!(merge_calls.contains("--from"));
    assert!(merge_calls.contains("--report"));
}

#[test]
fn run_git_marshal_sync_passes_explicit_origin_range() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let marshal_log = root.join("marshal-args.log");
    let marshal_stub = root.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_ARGS_STUB_SH,
            &[("__LOG_FILE__", &marshal_log.to_string_lossy())],
        ),
    );

    let sync_res = orchestrator::run_git_marshal_sync(
        root,
        "octo/app",
        "master",
        "bump-flake-inputs",
        &marshal_stub.to_string_lossy(),
    );
    assert!(sync_res.is_ok(), "git-marshal sync failed: {sync_res:?}");

    let logged = fs::read_to_string(&marshal_log).unwrap_or_default();
    let args: Vec<&str> = logged.lines().collect();
    assert_eq!(
        args,
        vec![
            "sync",
            "--repo",
            "octo/app",
            "--base",
            "master",
            "--head",
            "bump-flake-inputs",
            "--range",
            "origin/master..HEAD",
        ]
    );
}

#[test]
fn run_cascade_exits_nonzero_when_journal_is_corrupted_during_step() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let ws = setup_consumer_workspace(root);

    exec::write_executable(&ws.bin_dir.join("nix"), NIX_SED_STUB_SH);
    let marshal_stub = ws.bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &root.join("marshal.log").to_string_lossy()),
                ("__PR_NUM__", "11"),
            ],
        ),
    );

    let state_root = root.join("state");
    let files = state_folder::run_files(&state_root, "corrupt-journal");

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            CORRUPT_JOURNAL_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &ws.leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &ws.consumer_checkout.to_string_lossy(),
                ),
                ("__JOURNAL_PATH__", &files.journal.to_string_lossy()),
            ],
        ),
    );

    let Some(plan) = load_plan_for(root, &plan_path) else {
        return;
    };
    let snapshot = auth_snapshot_value();
    let outcome = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snapshot,
        &state_root,
        &marshal_stub,
        &ws.bin_dir,
    );
    assert_eq!(
        outcome.exit_code, 1,
        "corrupted journal must exit 1, got {} (stdout: {}, stderr: {})",
        outcome.exit_code, outcome.stdout, outcome.stderr
    );
    assert!(
        outcome.stderr.contains("isn't a JSON object"),
        "expected journal corruption error on stderr, got: {}",
        outcome.stderr
    );
}

#[test]
fn retry_resets_dirty_worktree_and_force_pushes_clean_single_commit() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let ws = setup_consumer_workspace(root);

    let nix_marker = root.join("nix-ran-once");
    exec::write_executable(
        &ws.bin_dir.join("nix"),
        &template::render_template(
            NIX_DIRTY_ONCE_STUB_SH,
            &[("__MARKER__", &nix_marker.to_string_lossy())],
        ),
    );

    let pr_marker = root.join("pr-failed-once");
    let marshal_stub = ws.bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_FAIL_ONCE_STUB_SH,
            &[("__MARKER__", &pr_marker.to_string_lossy())],
        ),
    );

    let check_marker = root.join("check-failed-once");
    let check_script = root.join("check.sh");
    exec::write_executable(
        &check_script,
        &template::render_template(
            CHECK_FAIL_ONCE_SH,
            &[("__MARKER__", &check_marker.to_string_lossy())],
        ),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            RETRY_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &ws.leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &ws.consumer_checkout.to_string_lossy(),
                ),
                ("__CHECK_SCRIPT__", &check_script.to_string_lossy()),
            ],
        ),
    );

    let Some(plan) = load_plan_for(root, &plan_path) else {
        return;
    };
    let snapshot = auth_snapshot_value();
    let (env, state_root) = state_env(root);
    let plan_str = plan_path.to_string_lossy().into_owned();

    // Attempt 1: fails in `check` after modifying flake.lock and creating stale-artifact.txt.
    let first = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snapshot,
        &state_root,
        &marshal_stub,
        &ws.bin_dir,
    );
    assert_eq!(first.exit_code, 10, "stderr: {}", first.stderr);
    let wt_path = root.join("checkouts/consumer.worktrees/retry-test-step-1");
    assert!(wt_path.join("stale-artifact.txt").exists());

    // Retry after `check` failure.
    let retry_1 = common::run_cli(
        &["retry", "octo/consumer~1", "--plan", &plan_str],
        root,
        root,
        &env,
    );
    assert_eq!(retry_1.exit_code, 0, "stderr: {}", retry_1.stderr);

    // Attempt 2: worktree is cleanly reset, check passes, commit + push succeed, pr fails.
    let second = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snapshot,
        &state_root,
        &marshal_stub,
        &ws.bin_dir,
    );
    assert_eq!(second.exit_code, 10, "stderr: {}", second.stderr);
    assert!(
        !wt_path.join("stale-artifact.txt").exists(),
        "stale untracked file from prior attempt must be removed on retry"
    );

    // Retry after `pr` failure (branch already pushed to origin).
    let retry_2 = common::run_cli(
        &["retry", "octo/consumer~1", "--plan", &plan_str],
        root,
        root,
        &env,
    );
    assert_eq!(retry_2.exit_code, 0, "stderr: {}", retry_2.stderr);

    // Attempt 3: resets worktree again, commits cleanly, force-with-lease pushes, opens PR #19.
    let third = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snapshot,
        &state_root,
        &marshal_stub,
        &ws.bin_dir,
    );
    assert_eq!(third.exit_code, 3, "stderr: {}", third.stderr);
    assert!(third.stdout.contains("opened octo/consumer~1"));

    let count_out = Command::new("git")
        .args(["rev-list", "--count", "origin/main..HEAD"])
        .current_dir(&wt_path)
        .output();
    assert!(count_out.is_ok());
    if let Ok(out) = count_out {
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
    }
}

#[test]
fn skip_and_retry_enforce_run_lock_and_reject_unknown_or_merged_steps() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();

    let leaf_checkout = root.join("checkouts/leaf");
    let consumer_checkout = root.join("checkouts/consumer");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    assert!(fs::create_dir_all(&consumer_checkout).is_ok());

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            GUARD_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &consumer_checkout.to_string_lossy(),
                ),
            ],
        ),
    );
    let plan_str = plan_path.to_string_lossy().into_owned();

    let state_home = root.join("state");
    let env = BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]);
    let state_root = state_folder::state_root(&env);
    let files = state_folder::run_files(&state_root, "guard-test");

    // 1. Before any snapshot exists, skip and retry reject with exit code 2 without creating journal.
    let no_snap_skip = common::run_cli(
        &[
            "skip",
            "octo/consumer~1",
            "--plan",
            &plan_str,
            "--reason",
            "nope",
        ],
        root,
        root,
        &env,
    );
    assert_eq!(no_snap_skip.exit_code, 2);
    assert!(!files.journal.exists());

    // 2. Seed a snapshot with two steps, one pending and one merged.
    assert!(
        journal::append(
            &files.journal,
            &json!({
                "event": "snapshot",
                "steps": [
                    {
                        "id": "octo/consumer~1",
                        "repository": "octo/consumer",
                        "branch": "bump-consumer",
                        "targets": []
                    },
                    {
                        "id": "octo/merged-repo~1",
                        "repository": "octo/merged-repo",
                        "branch": "bump-merged",
                        "targets": []
                    }
                ]
            })
        )
        .is_ok()
    );
    assert!(
        journal::append(
            &files.journal,
            &json!({
                "event": "merged",
                "step": "octo/merged-repo~1",
                "pr": 5,
                "merge-commit": "1111111111111111111111111111111111111111"
            })
        )
        .is_ok()
    );
    let before_journal = fs::read_to_string(&files.journal).unwrap_or_default();

    // 3. Unknown and already-merged step IDs are rejected with exit code 2 and leave journal unchanged.
    let rejection_cases: &[(&[&str], &str)] = &[
        (
            &[
                "skip",
                "nonexistent-step",
                "--plan",
                &plan_str,
                "--reason",
                "typo",
            ],
            "unknown step",
        ),
        (
            &["retry", "nonexistent-step", "--plan", &plan_str],
            "unknown step",
        ),
        (
            &[
                "skip",
                "octo/merged-repo~1",
                "--plan",
                &plan_str,
                "--reason",
                "already done",
            ],
            "already merged",
        ),
        (
            &["retry", "octo/merged-repo~1", "--plan", &plan_str],
            "already merged",
        ),
    ];
    for (args, expected_err) in rejection_cases {
        let out = common::run_cli(args, root, root, &env);
        assert_eq!(out.exit_code, 2, "args: {args:?}");
        assert!(
            out.stderr.contains(expected_err),
            "args: {args:?}, stderr: {}",
            out.stderr
        );
    }
    assert_eq!(
        fs::read_to_string(&files.journal).unwrap_or_default(),
        before_journal,
        "rejected skip/retry calls must not modify journal.jsonl"
    );

    // 4. While run.lock is held by an active run, skip and retry fail with exit code 1.
    let lock_res = state_folder::with_run_lock(&files, &plan_str, "run", || {
        let locked_skip = common::run_cli(
            &[
                "skip",
                "octo/consumer~1",
                "--plan",
                &plan_str,
                "--reason",
                "mid-wave",
            ],
            root,
            root,
            &env,
        );
        let locked_retry = common::run_cli(
            &["retry", "octo/consumer~1", "--plan", &plan_str],
            root,
            root,
            &env,
        );
        (locked_skip, locked_retry)
    });
    assert!(lock_res.is_ok());
    if let Ok((locked_skip, locked_retry)) = lock_res {
        assert_eq!(locked_skip.exit_code, 1);
        assert!(locked_skip.stderr.contains("holds"));
        assert_eq!(locked_retry.exit_code, 1);
        assert!(locked_retry.stderr.contains("holds"));
    }
    assert_eq!(
        fs::read_to_string(&files.journal).unwrap_or_default(),
        before_journal,
        "locked skip/retry calls must not modify journal.jsonl"
    );
}

#[test]
fn dag_isolated_blocker_continuation_advances_independent_branches() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let root = dir.path();

    let init_repo = |name: &str, lock_val: &Value| {
        let bare = root.join("origin").join(format!("{name}.git"));
        let checkout = root.join("checkouts").join(name);
        let lock_text = serde_json::to_string_pretty(lock_val).unwrap_or_default();
        git_fixture::init_origin_and_checkout(&bare, &checkout, &lock_text);
        checkout
    };

    let base_lock = json!({ "nodes": { "root": {} }, "root": "root", "version": 7 });
    let lib_a_lock = dep_lock("base", "0000000000000000000000000000000000000000");
    let lib_b_lock = dep_lock("base", "0000000000000000000000000000000000000000");
    let app_a_lock = dep_lock("lib-a", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let app_b_lock = dep_lock("lib-b", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

    let base_co = init_repo("base", &base_lock);
    let lib_a_co = init_repo("lib-a", &lib_a_lock);
    let lib_b_co = init_repo("lib-b", &lib_b_lock);
    let app_a_co = init_repo("app-a", &app_a_lock);
    let app_b_co = init_repo("app-b", &app_b_lock);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    exec::write_executable(&bin_dir.join("nix"), NIX_APPEND_STUB_SH);
    let marshal_stub = bin_dir.join("git-marshal");
    exec::write_executable(&marshal_stub, MARSHAL_DAG_STUB_SH);

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            DAG_ISOLATION_PLAN_YAML,
            &[
                ("__BASE_CHECKOUT__", &base_co.to_string_lossy()),
                ("__LIB_A_CHECKOUT__", &lib_a_co.to_string_lossy()),
                ("__LIB_B_CHECKOUT__", &lib_b_co.to_string_lossy()),
                ("__APP_A_CHECKOUT__", &app_a_co.to_string_lossy()),
                ("__APP_B_CHECKOUT__", &app_b_co.to_string_lossy()),
            ],
        ),
    );

    let snapshot_path = root.join("snapshot.json");
    let snapshot = json!({
        "repositories": {
            "octo/base": {
                "tip": "1111111111111111111111111111111111111111",
                "flakes": { ".": base_lock }
            },
            "octo/lib-a": {
                "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "flakes": { ".": lib_a_lock }
            },
            "octo/lib-b": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "flakes": { ".": lib_b_lock }
            },
            "octo/app-a": {
                "tip": "cccccccccccccccccccccccccccccccccccccccc",
                "flakes": { ".": app_a_lock }
            },
            "octo/app-b": {
                "tip": "dddddddddddddddddddddddddddddddddddddddd",
                "flakes": { ".": app_b_lock }
            }
        },
        "compares": [
            {
                "repository": "octo/base",
                "base": "0000000000000000000000000000000000000000",
                "head": "1111111111111111111111111111111111111111",
                "files": ["default.nix"]
            }
        ]
    });
    json_fixture::write_json(&snapshot_path, &snapshot);

    let state_home = root.join("state");
    let mut env = BTreeMap::from([
        (
            "XDG_STATE_HOME".to_owned(),
            state_home.to_string_lossy().into_owned(),
        ),
        (
            "GIT_MARSHAL_BIN".to_owned(),
            marshal_stub.to_string_lossy().into_owned(),
        ),
        ("PATH".to_owned(), exec::prepend_path(&bin_dir)),
        ("GITHUB_TOKEN".to_owned(), "test-token".to_owned()),
    ]);
    git_fixture::insert_git_identity(&mut env);
    let plan_str = plan_path.to_string_lossy().into_owned();
    let snap_str = snapshot_path.to_string_lossy().into_owned();

    // Wave 1: octo/lib-a~1 fails check, octo/app-a~1 is pruned, independent octo/lib-b~1 opens PR #11.
    let wave1 = common::run_cli(
        &["run", "--plan", &plan_str, "--snapshot", &snap_str],
        root,
        root,
        &env,
    );
    assert_eq!(wave1.exit_code, 10, "stderr: {}", wave1.stderr);
    assert!(
        wave1.stdout.contains("opened octo/lib-b~1"),
        "expected independent branch octo/lib-b~1 to open PR; stdout: {}",
        wave1.stdout
    );
    assert!(
        wave1.stderr.contains("pruned octo/app-a~1"),
        "expected dependent octo/app-a~1 to be pruned; stderr: {}",
        wave1.stderr
    );

    let sroot = state_folder::state_root(&env);
    let files = state_folder::run_files(&sroot, "dag-isolation");
    let merge_list = fs::read_to_string(&files.merge_list).unwrap_or_default();
    assert_eq!(merge_list.trim(), "octo/lib-b#11");

    // Record merge of octo/lib-b~1 and run Wave 2: octo/app-b~1 advances while octo/app-a~1 stays blocked.
    assert!(
        journal::append(
            &files.journal,
            &json!({
                "event": "merged",
                "step": "octo/lib-b~1",
                "pr": 11,
                "merge-commit": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            })
        )
        .is_ok()
    );

    let wave2 = common::run_cli(
        &["run", "--plan", &plan_str, "--snapshot", &snap_str],
        root,
        root,
        &env,
    );
    assert_eq!(wave2.exit_code, 10, "stderr: {}", wave2.stderr);
    assert!(
        wave2.stdout.contains("opened octo/app-b~1"),
        "expected independent round-2 step octo/app-b~1 to advance; stdout: {}",
        wave2.stdout
    );

    let status_out = common::run_cli(
        &["status", "--plan", &plan_str, "--snapshot", &snap_str],
        root,
        root,
        &env,
    );
    assert_eq!(status_out.exit_code, 0, "stderr: {}", status_out.stderr);
    assert!(
        status_out.stdout.contains("octo/app-a~1")
            && status_out.stdout.contains("blocked-by=octo/lib-a~1"),
        "expected status to show blocked-by for octo/app-a~1; stdout:\n{}",
        status_out.stdout
    );
    assert!(
        status_out.stdout.contains("octo/app-b~1") && status_out.stdout.contains("opened"),
        "expected status to show octo/app-b~1 opened; stdout:\n{}",
        status_out.stdout
    );
}

#[cfg(unix)]
#[test]
fn run_places_worktree_under_configured_workspaces_root_through_symlink() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let root = dir.path();

    let bare = root.join("origin/consumer.git");
    let repos_root = root.join("repos");
    let workspaces_root = root.join("workspaces");
    let real_checkout = repos_root.join("host.example/octo/consumer");
    let leaf_checkout = repos_root.join("host.example/octo/leaf");
    let links_dir = root.join("links/octo");
    let bin_dir = root.join("bin");
    for path in [&leaf_checkout, &links_dir, &bin_dir] {
        assert!(fs::create_dir_all(path).is_ok());
    }

    git_fixture::init_origin_and_checkout(&bare, &real_checkout, git_fixture::CONSUMER_FLAKE_LOCK);
    let symlink_checkout = links_dir.join("consumer");
    assert!(std::os::unix::fs::symlink(&real_checkout, &symlink_checkout).is_ok());

    exec::write_executable(&bin_dir.join("nix"), NIX_REWRITE_LOCK_STUB_SH);
    let marshal_stub = bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &root.join("marshal.log").to_string_lossy()),
                ("__PR_NUM__", "42"),
            ],
        ),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            PLACEMENT_PLAN_YAML,
            &[
                ("__REPOS_ROOT__", &repos_root.to_string_lossy()),
                ("__WORKSPACES_ROOT__", &workspaces_root.to_string_lossy()),
                ("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy()),
                ("__CONSUMER_CHECKOUT__", &symlink_checkout.to_string_lossy()),
            ],
        ),
    );

    let Some(plan) = load_plan_for(root, &plan_path) else {
        return;
    };
    let snapshot = auth_snapshot_value();
    let (_, state_root) = state_env(root);

    let outcome = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snapshot,
        &state_root,
        &marshal_stub,
        &bin_dir,
    );
    assert_eq!(outcome.exit_code, 3, "stderr: {}", outcome.stderr);

    let expected_ws =
        workspaces_root.join("host.example/octo/consumer/cascade--placement-test--root");
    assert!(
        expected_ws.is_dir(),
        "expected configured flat workspace at {}",
        expected_ws.display()
    );
    assert!(
        !repos_root
            .join("host.example/octo/consumer.worktrees")
            .exists(),
        "must not allocate sibling .worktrees directory when worktrees roots are configured"
    );
    assert!(
        !links_dir.join("consumer.worktrees").exists(),
        "must not allocate sibling .worktrees directory beside symlink"
    );
}

#[test]
fn partition_dev_check_runs_at_root_deduplicated_while_standalone_subflake_checks_locally() {
    let Ok(dir) = TempDir::new() else {
        return;
    };
    let root = dir.path();

    let bare = root.join("origin/consumer.git");
    let consumer_checkout = root.join("checkouts/consumer");
    let leaf_checkout = root.join("checkouts/leaf");
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    assert!(fs::create_dir_all(&bin_dir).is_ok());

    git_fixture::init_origin_and_checkout(
        &bare,
        &consumer_checkout,
        git_fixture::CONSUMER_FLAKE_LOCK,
    );
    common::write_text(
        &consumer_checkout.join("flake.nix"),
        PARTITION_ROOT_FLAKE_NIX,
    );
    assert!(fs::create_dir_all(consumer_checkout.join("dev")).is_ok());
    common::write_text(
        &consumer_checkout.join("dev/flake.nix"),
        PARTITION_DEV_FLAKE_NIX,
    );
    common::write_text(
        &consumer_checkout.join("dev/flake.lock"),
        git_fixture::CONSUMER_FLAKE_LOCK,
    );
    assert!(fs::create_dir_all(consumer_checkout.join("examples/app")).is_ok());
    common::write_text(
        &consumer_checkout.join("examples/app/flake.nix"),
        STANDALONE_SUB_FLAKE_NIX,
    );
    common::write_text(
        &consumer_checkout.join("examples/app/flake.lock"),
        git_fixture::CONSUMER_FLAKE_LOCK,
    );
    git_fixture::run_git(
        &consumer_checkout,
        &[
            "add",
            "flake.nix",
            "dev/flake.nix",
            "dev/flake.lock",
            "examples/app/flake.nix",
            "examples/app/flake.lock",
        ],
    );
    git_fixture::run_git(
        &consumer_checkout,
        &[
            "commit",
            "-m",
            "Add partitioned dev and standalone sub-flake",
        ],
    );
    git_fixture::run_git(&consumer_checkout, &["push", "origin", "main"]);

    exec::write_executable(&bin_dir.join("nix"), NIX_REWRITE_LOCK_STUB_SH);
    let marshal_stub = bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &root.join("marshal.log").to_string_lossy()),
                ("__PR_NUM__", "55"),
            ],
        ),
    );

    let pwd_log = root.join("check-pwds.log");
    let check_script = root.join("check-pwd.sh");
    exec::write_executable(
        &check_script,
        &template::render_template(
            CHECK_LOG_PWD_SH,
            &[("__PWD_LOG__", &pwd_log.to_string_lossy())],
        ),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            PARTITION_CHECK_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &consumer_checkout.to_string_lossy(),
                ),
                ("__CHECK_SCRIPT__", &check_script.to_string_lossy()),
            ],
        ),
    );
    let Some(plan) = load_plan_for(root, &plan_path) else {
        return;
    };

    let consumer_lock: Value =
        serde_json::from_str(git_fixture::CONSUMER_FLAKE_LOCK).unwrap_or(Value::Null);
    let canonical_wt = |state_suffix: &str| {
        let p = root.join("checkouts/consumer.worktrees/partition-check-step-1");
        let _ = state_suffix;
        fs::canonicalize(&p).unwrap_or(p)
    };

    // Case 1: Only `dev/` is behind -> check runs at root worktree once.
    let snap_dev_only = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "2222222222222222222222222222222222222222",
                "default-branch": "main",
                "flakes": {}
            },
            "octo/consumer": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "default-branch": "main",
                "flakes": {
                    "dev": consumer_lock
                }
            }
        },
        "compares": [
            {
                "repository": "octo/leaf",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "2222222222222222222222222222222222222222",
                "files": ["default.nix"]
            }
        ]
    });
    let state_1 = root.join("state-dev-only");
    let out_1 = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snap_dev_only,
        &state_1,
        &marshal_stub,
        &bin_dir,
    );
    assert_eq!(out_1.exit_code, 3, "stderr: {}", out_1.stderr);
    let wt_canon = canonical_wt("dev-only");
    let logged_1: Vec<String> = fs::read_to_string(&pwd_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        logged_1,
        vec![wt_canon.to_string_lossy().into_owned()],
        "dev/ partition bump must run check at root worktree"
    );

    // Case 2: Both `.` and `dev/` plus standalone `examples/app` in the same step
    // -> root check runs once (deduplicated) and standalone sub-flake runs in `examples/app`.
    let _ = fs::remove_file(&pwd_log);
    let snap_mixed = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "2222222222222222222222222222222222222222",
                "default-branch": "main",
                "flakes": {}
            },
            "octo/consumer": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "default-branch": "main",
                "flakes": {
                    ".": consumer_lock,
                    "dev": consumer_lock,
                    "examples/app": consumer_lock
                }
            }
        },
        "compares": [
            {
                "repository": "octo/leaf",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "2222222222222222222222222222222222222222",
                "files": ["default.nix"]
            }
        ]
    });
    let state_2 = root.join("state-mixed");
    let out_2 = run_cascade_with_bin(
        &plan,
        &plan_path,
        &snap_mixed,
        &state_2,
        &marshal_stub,
        &bin_dir,
    );
    assert_eq!(out_2.exit_code, 3, "stderr: {}", out_2.stderr);
    let logged_2: Vec<String> = fs::read_to_string(&pwd_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        logged_2,
        vec![
            wt_canon.to_string_lossy().into_owned(),
            wt_canon.join("examples/app").to_string_lossy().into_owned(),
        ],
        "root + dev must deduplicate to one root check while standalone sub-flake runs locally"
    );
}
