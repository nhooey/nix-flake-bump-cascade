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

use jiff::Timestamp;
use nix_flake_bump_cascade::orchestrator::{self, RunRequest};
use nix_flake_bump_cascade::progress_sidecar::{self, ProgressPayload, SidecarStatus, TOOL_NAME};
use nix_flake_bump_cascade::{plan_files, state_folder};
use serde_json::Value;
use tempfile::TempDir;

const SIDECAR_PLAN_YAML: &str = include_str!("fixtures/progress-sidecar/plan.yaml");
const CAPTURE_NIX_STUB_SH: &str = include_str!("fixtures/progress-sidecar/capture-nix-stub.sh");
const CAPTURE_CHECK_STUB_SH: &str = include_str!("fixtures/progress-sidecar/capture-check-stub.sh");
const CAPTURE_MARSHAL_STUB_SH: &str =
    include_str!("fixtures/progress-sidecar/capture-marshal-stub.sh");
const CAPTURE_MERGE_STUB_SH: &str = include_str!("fixtures/progress-sidecar/capture-merge-stub.sh");

const INTEGRATION_PLAN_YAML: &str = include_str!("fixtures/orchestrator/integration-plan.yaml");
const NIX_REWRITE_LOCK_STUB_SH: &str =
    include_str!("fixtures/orchestrator/nix-rewrite-lock-stub.sh");
const MARSHAL_STUB_SH: &str = include_str!("fixtures/orchestrator/git-marshal-stub.sh");
const MERGE_STUB_SH: &str = include_str!("fixtures/orchestrator/git-merge-train-stub.sh");

struct TestWorkspace {
    leaf_checkout: PathBuf,
    consumer_checkout: PathBuf,
    bin_dir: PathBuf,
}

fn setup_workspace(root: &Path) -> TestWorkspace {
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
    TestWorkspace {
        leaf_checkout,
        consumer_checkout,
        bin_dir,
    }
}

fn auth_snapshot_value() -> Value {
    serde_json::from_str(git_fixture::AUTH_SNAPSHOT_JSON).unwrap_or(Value::Null)
}

fn read_captured_sidecar(
    capture_file: &Path,
    count_file: &Path,
    expected_step: &str,
    expected_completed: usize,
    expected_total: usize,
) -> ProgressPayload {
    let count_text = fs::read_to_string(count_file).unwrap_or_default();
    assert_eq!(
        count_text.trim(),
        "1",
        "expected exactly 1 file (no stray temp files) during {expected_step} phase, count file: {}",
        count_file.display()
    );

    let raw = fs::read_to_string(capture_file).unwrap_or_default();
    let val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let obj = val.as_object();
    assert!(
        obj.is_some(),
        "expected JSON object during {expected_step}: {raw}"
    );
    if let Some(map) = obj {
        assert!(
            map.contains_key("deadline_at"),
            "deadline_at key must be explicitly present during {expected_step}: {raw}"
        );
        assert_eq!(map.get("deadline_at"), Some(&Value::Null));
    }

    let parsed: Result<ProgressPayload, _> = serde_json::from_str(&raw);
    assert!(
        parsed.is_ok(),
        "failed to deserialize sidecar during {expected_step}: {parsed:?}\nraw: {raw}"
    );
    let payload = parsed.unwrap_or_else(|_| ProgressPayload::running("", "", "", 0, "", 0, 0));

    assert_eq!(
        payload.run_id,
        progress_sidecar::make_run_id("sidecar-test", std::process::id())
    );
    assert_eq!(payload.tool, TOOL_NAME);
    assert_eq!(payload.repo, "octo/consumer");
    assert_eq!(payload.step, expected_step);
    assert_eq!(payload.pid, std::process::id());
    assert!(
        payload.started_at.parse::<Timestamp>().is_ok(),
        "invalid RFC 3339 started_at: {:?}",
        payload.started_at
    );
    assert_eq!(payload.deadline_at, None);
    assert_eq!(payload.completed, expected_completed);
    assert_eq!(payload.total, expected_total);
    assert_eq!(payload.status, SidecarStatus::Running);
    payload
}

#[test]
fn run_cascade_emits_live_sidecar_across_phases_and_cleans_up_on_exit() {
    let Ok(dir) = TempDir::new() else { return };
    let root = dir.path();
    let ws = setup_workspace(root);

    let state_home = root.join("state");
    let agent_runs = state_home.join("agent-runs");
    let captures = root.join("captures");
    assert!(fs::create_dir_all(&captures).is_ok());

    let update_capture = captures.join("update.json");
    let update_count = captures.join("update.count");
    let check_capture = captures.join("check.json");
    let check_count = captures.join("check.count");
    let pr_capture = captures.join("pr.json");
    let pr_count = captures.join("pr.count");
    let merge_capture = captures.join("merge.json");
    let merge_count = captures.join("merge.count");

    let agent_runs_str = agent_runs.to_string_lossy().into_owned();
    exec::write_executable(
        &ws.bin_dir.join("nix"),
        &template::render_template(
            CAPTURE_NIX_STUB_SH,
            &[
                ("__AGENT_RUNS_DIR__", &agent_runs_str),
                ("__COUNT_FILE__", &update_count.to_string_lossy()),
                ("__CAPTURE_FILE__", &update_capture.to_string_lossy()),
            ],
        ),
    );
    let check_script = root.join("check.sh");
    exec::write_executable(
        &check_script,
        &template::render_template(
            CAPTURE_CHECK_STUB_SH,
            &[
                ("__AGENT_RUNS_DIR__", &agent_runs_str),
                ("__COUNT_FILE__", &check_count.to_string_lossy()),
                ("__CAPTURE_FILE__", &check_capture.to_string_lossy()),
                ("__EXIT_CODE__", "0"),
            ],
        ),
    );
    let marshal_stub = ws.bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            CAPTURE_MARSHAL_STUB_SH,
            &[
                ("__AGENT_RUNS_DIR__", &agent_runs_str),
                ("__COUNT_FILE__", &pr_count.to_string_lossy()),
                ("__CAPTURE_FILE__", &pr_capture.to_string_lossy()),
                ("__PR_NUM__", "77"),
            ],
        ),
    );
    let merge_stub = ws.bin_dir.join("git-merge-train");
    exec::write_executable(
        &merge_stub,
        &template::render_template(
            CAPTURE_MERGE_STUB_SH,
            &[
                ("__AGENT_RUNS_DIR__", &agent_runs_str),
                ("__COUNT_FILE__", &merge_count.to_string_lossy()),
                ("__CAPTURE_FILE__", &merge_capture.to_string_lossy()),
            ],
        ),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            SIDECAR_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &ws.leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &ws.consumer_checkout.to_string_lossy(),
                ),
                ("__CHECK_SCRIPT__", &check_script.to_string_lossy()),
                ("__MERGE_STUB__", &merge_stub.to_string_lossy()),
            ],
        ),
    );

    let root_str = root.to_string_lossy();
    let plan_str = plan_path.to_string_lossy();
    let loaded = plan_files::load_plan(&root_str, &root_str, &plan_str);
    assert!(loaded.is_ok(), "plan load failed: {loaded:?}");
    let Ok(plan) = loaded else { return };

    let snapshot = auth_snapshot_value();
    let env = BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]);
    let state_root = state_folder::state_root(&env);
    let mut child_env = BTreeMap::from([("PATH".to_owned(), exec::prepend_path(&ws.bin_dir))]);
    git_fixture::insert_git_identity(&mut child_env);

    let marshal_str = marshal_stub.to_string_lossy();
    let request = RunRequest::new(&plan, &plan_str, &snapshot, &state_root, &marshal_str)
        .with_merge(true)
        .with_child_env(&child_env)
        .with_sidecar_dir(&agent_runs);
    let outcome = orchestrator::run_cascade(&request);
    assert_eq!(outcome.exit_code, 3, "stderr: {}", outcome.stderr);
    assert!(outcome.stdout.contains("opened octo/consumer~1"));

    let p_update = read_captured_sidecar(&update_capture, &update_count, "update", 0, 1);
    let p_check = read_captured_sidecar(&check_capture, &check_count, "check", 0, 1);
    let p_pr = read_captured_sidecar(&pr_capture, &pr_count, "pr", 0, 1);
    let p_merge = read_captured_sidecar(&merge_capture, &merge_count, "merge", 1, 1);

    // `started_at` remains constant across all phase updates of one cascade run.
    assert_eq!(p_update.started_at, p_check.started_at);
    assert_eq!(p_check.started_at, p_pr.started_at);
    assert_eq!(p_pr.started_at, p_merge.started_at);

    // Sidecar is cleaned up automatically on exit.
    let remaining: Vec<PathBuf> = fs::read_dir(&agent_runs)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        remaining.is_empty(),
        "expected sidecar directory to be clean on exit, found: {remaining:?}"
    );
}

#[test]
fn cli_run_writes_sidecar_under_xdg_state_home_and_cleans_up_on_check_failure() {
    let Ok(dir) = TempDir::new() else { return };
    let root = dir.path();
    let ws = setup_workspace(root);

    let state_home = root.join("xdg-state");
    let agent_runs = state_home.join("agent-runs");
    let captures = root.join("captures");
    assert!(fs::create_dir_all(&captures).is_ok());

    let check_capture = captures.join("check-fail.json");
    let check_count = captures.join("check-fail.count");
    let agent_runs_str = agent_runs.to_string_lossy().into_owned();

    exec::write_executable(&ws.bin_dir.join("nix"), NIX_REWRITE_LOCK_STUB_SH);
    let check_script = root.join("check-fail.sh");
    exec::write_executable(
        &check_script,
        &template::render_template(
            CAPTURE_CHECK_STUB_SH,
            &[
                ("__AGENT_RUNS_DIR__", &agent_runs_str),
                ("__COUNT_FILE__", &check_count.to_string_lossy()),
                ("__CAPTURE_FILE__", &check_capture.to_string_lossy()),
                ("__EXIT_CODE__", "1"),
            ],
        ),
    );
    let marshal_stub = ws.bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &root.join("marshal.log").to_string_lossy()),
                ("__PR_NUM__", "88"),
            ],
        ),
    );
    let merge_stub = ws.bin_dir.join("git-merge-train");
    exec::write_executable(
        &merge_stub,
        &template::render_template(
            MERGE_STUB_SH,
            &[("__LOG_FILE__", &root.join("merge.log").to_string_lossy())],
        ),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            SIDECAR_PLAN_YAML,
            &[
                ("__LEAF_CHECKOUT__", &ws.leaf_checkout.to_string_lossy()),
                (
                    "__CONSUMER_CHECKOUT__",
                    &ws.consumer_checkout.to_string_lossy(),
                ),
                ("__CHECK_SCRIPT__", &check_script.to_string_lossy()),
                ("__MERGE_STUB__", &merge_stub.to_string_lossy()),
            ],
        ),
    );
    let snapshot_path = root.join("snapshot.json");
    json_fixture::write_json(&snapshot_path, &auth_snapshot_value());

    let mut env = BTreeMap::from([
        (
            "XDG_STATE_HOME".to_owned(),
            state_home.to_string_lossy().into_owned(),
        ),
        (
            "GIT_MARSHAL_BIN".to_owned(),
            marshal_stub.to_string_lossy().into_owned(),
        ),
        ("PATH".to_owned(), exec::prepend_path(&ws.bin_dir)),
        ("GITHUB_TOKEN".to_owned(), "test-token".to_owned()),
    ]);
    git_fixture::insert_git_identity(&mut env);

    let plan_str = plan_path.to_string_lossy().into_owned();
    let snap_str = snapshot_path.to_string_lossy().into_owned();

    // Dry-run must not create any sidecar files.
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
    assert!(
        !agent_runs.exists(),
        "--dry-run must not create agent-runs sidecar directory"
    );

    // Real CLI run emits sidecar under $XDG_STATE_HOME/agent-runs and cleans up even on step failure.
    let run_out = common::run_cli(
        &["run", "--plan", &plan_str, "--snapshot", &snap_str],
        root,
        root,
        &env,
    );
    assert_eq!(run_out.exit_code, 10, "stderr: {}", run_out.stderr);

    let _ = read_captured_sidecar(&check_capture, &check_count, "check", 0, 1);

    let remaining: Vec<PathBuf> = fs::read_dir(&agent_runs)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        remaining.is_empty(),
        "sidecar must be cleaned up after failed cascade step, found: {remaining:?}"
    );
}

#[test]
fn unwritable_sidecar_dir_does_not_abort_cascade() {
    let Ok(dir) = TempDir::new() else { return };
    let root = dir.path();
    let ws = setup_workspace(root);

    exec::write_executable(&ws.bin_dir.join("nix"), NIX_REWRITE_LOCK_STUB_SH);
    let marshal_stub = ws.bin_dir.join("git-marshal");
    exec::write_executable(
        &marshal_stub,
        &template::render_template(
            MARSHAL_STUB_SH,
            &[
                ("__LOG_FILE__", &root.join("marshal.log").to_string_lossy()),
                ("__PR_NUM__", "91"),
            ],
        ),
    );
    let merge_stub = ws.bin_dir.join("git-merge-train");
    exec::write_executable(
        &merge_stub,
        &template::render_template(
            MERGE_STUB_SH,
            &[("__LOG_FILE__", &root.join("merge.log").to_string_lossy())],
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

    let root_str = root.to_string_lossy();
    let plan_str = plan_path.to_string_lossy();
    let loaded = plan_files::load_plan(&root_str, &root_str, &plan_str);
    assert!(loaded.is_ok(), "plan load failed: {loaded:?}");
    let Ok(plan) = loaded else { return };

    // Point sidecar_dir at a regular file so `create_dir_all` fails deterministically.
    let blocking_file = root.join("not-a-directory");
    common::write_text(&blocking_file, "blocker");

    let state_root = root.join("state");
    let snapshot = auth_snapshot_value();
    let mut child_env = BTreeMap::from([("PATH".to_owned(), exec::prepend_path(&ws.bin_dir))]);
    git_fixture::insert_git_identity(&mut child_env);

    let marshal_str = marshal_stub.to_string_lossy();
    let request = RunRequest::new(&plan, &plan_str, &snapshot, &state_root, &marshal_str)
        .with_child_env(&child_env)
        .with_sidecar_dir(&blocking_file);
    let outcome = orchestrator::run_cascade(&request);
    assert_eq!(outcome.exit_code, 3, "stderr: {}", outcome.stderr);
    assert!(outcome.stdout.contains("opened octo/consumer~1"));
}
