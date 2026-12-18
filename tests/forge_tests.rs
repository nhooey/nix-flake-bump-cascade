mod common;
#[path = "common/exec.rs"]
mod exec;
#[path = "common/live_plan.rs"]
mod live_plan;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nix_flake_bump_cascade::forge::{self, ForgeApi};
use nix_flake_bump_cascade::plan::{EffectivePlan, EffectivePlanInput, Layer, parse_yaml};
use nix_flake_bump_cascade::plan_files;
use nix_flake_bump_cascade::steps;
use serde_json::Value;
use tempfile::TempDir;

struct FakeForge {
    responses: BTreeMap<String, Result<String, String>>,
}

impl FakeForge {
    fn from_json_fixture(raw: &str) -> Self {
        let parsed: Result<BTreeMap<String, Value>, _> = serde_json::from_str(raw);
        assert!(parsed.is_ok(), "fixture JSON failed to parse: {parsed:?}");
        let responses = parsed
            .unwrap_or_default()
            .into_iter()
            .map(|(endpoint, value)| {
                (
                    endpoint,
                    Ok(serde_json::to_string(&value).unwrap_or_default()),
                )
            })
            .collect();
        Self { responses }
    }

    fn on_err(mut self, endpoint: &str, message: &str) -> Self {
        self.responses
            .insert(endpoint.to_owned(), Err(message.to_owned()));
        self
    }
}

impl ForgeApi for FakeForge {
    fn api_raw(&self, args: &[&str]) -> Result<String, String> {
        let endpoint = args.first().copied().unwrap_or("");
        match self.responses.get(endpoint) {
            Some(res) => res.clone(),
            None => Err(format!("unexpected endpoint: {endpoint}")),
        }
    }
}

fn build_plan(yaml: &str) -> Option<EffectivePlan> {
    let defaults = plan_files::defaults_layer();
    let parsed = parse_yaml(yaml);
    assert!(parsed.is_ok(), "plan YAML failed to parse: {parsed:?}");
    let plan_layer = parsed.map(|p| Layer {
        source: "plan: test".to_owned(),
        path: Some("/tmp/plan.yaml".to_owned()),
        data: p.data,
    });
    let eff = nix_flake_bump_cascade::plan::effective_plan(EffectivePlanInput {
        defaults,
        user_config: None,
        plan: plan_layer,
        manifest: None,
        extra_layers: Vec::new(),
        plan_path: "/tmp/plan.yaml".to_owned(),
        home: "/tmp".to_owned(),
    });
    assert!(eff.is_ok(), "effective_plan failed: {eff:?}");
    eff.ok()
}

fn run_anonymous_cli(
    subcommand_args: &[&str],
    root: &Path,
    env: &BTreeMap<String, String>,
) -> nix_flake_bump_cascade::cli::CliOutput {
    let mut args = vec![
        "--set",
        "capabilities.child-credentials=[none]",
        "--set",
        "capabilities.nix-access-token=[none]",
    ];
    args.extend_from_slice(subcommand_args);
    common::run_cli(&args, root, root, env)
}

#[test]
fn take_snapshot_collects_tips_locks_extra_refs_and_compares() {
    let Some(plan) = build_plan(include_str!("fixtures/forge/live-plan.yaml")) else {
        return;
    };

    let leaf_release_tip = "dddddddddddddddddddddddddddddddddddddddd";
    let api = FakeForge::from_json_fixture(include_str!("fixtures/forge/live-responses.json"));

    let snap = forge::take_snapshot_with(&plan, &api);
    assert!(snap.is_ok(), "take_snapshot_with failed: {snap:?}");
    let Ok(snap) = snap else { return };

    assert!(steps::snapshot_problems(&snap).is_empty());
    assert_eq!(
        snap.pointer("/repositories/octo~1leaf/refs/release~1v1")
            .and_then(Value::as_str),
        Some(leaf_release_tip)
    );

    let deriv = steps::derive_steps(&plan, &snap);
    assert!(deriv.errors.is_empty(), "errors: {:?}", deriv.errors);
    assert!(deriv.cycles.is_empty());
    assert_eq!(deriv.steps.len(), 1);
    assert_eq!(deriv.steps[0].id, "octo/app~1");
    assert_eq!(deriv.steps[0].dirs, vec![".".to_owned(), "sub".to_owned()]);
}

#[test]
fn take_snapshot_handles_unrelated_history_on_renamed_repo() {
    let Some(plan) = build_plan(include_str!("fixtures/forge/rename-plan.yaml")) else {
        return;
    };

    let new_tip = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let old_rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    let api = FakeForge::from_json_fixture(include_str!("fixtures/forge/rename-responses.json"))
        .on_err(
            &format!("repos/octo/new-leaf/compare/{old_rev}...{new_tip}"),
            "404 Not Found",
        )
        .on_err(
            &format!("repos/octo/old-leaf/compare/{old_rev}...{new_tip}"),
            "404 Not Found",
        );

    let snap = forge::take_snapshot_with(&plan, &api);
    assert!(snap.is_ok(), "take_snapshot_with failed: {snap:?}");
    let Ok(snap) = snap else { return };

    assert!(steps::snapshot_problems(&snap).is_empty());
    let deriv = steps::derive_steps(&plan, &snap);
    assert!(deriv.errors.is_empty(), "errors: {:?}", deriv.errors);
    assert_eq!(deriv.steps.len(), 1);
    assert_eq!(deriv.steps[0].id, "octo/consumer~1");
}

#[test]
fn cli_plan_run_dry_run_and_verify_fetch_live_snapshot_when_omitted() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let (plan_path, _, _) = live_plan::setup_live_cli_plan(root);
    let plan_str = plan_path.to_string_lossy().into_owned();

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let gh_stub = bin_dir.join("gh");
    let gh_log = root.join("gh-calls.log");
    let gh_responses = root.join("gh-stub-responses.json");
    common::write_text(
        &gh_responses,
        include_str!("fixtures/forge/gh-stub-responses.json"),
    );
    exec::write_executable(&gh_stub, include_str!("fixtures/forge/gh-stub.sh"));

    let env = BTreeMap::from([
        ("PATH".to_owned(), exec::prepend_path(&bin_dir)),
        (
            "GH_STUB_LOG".to_owned(),
            gh_log.to_string_lossy().into_owned(),
        ),
        (
            "GH_STUB_RESPONSES".to_owned(),
            gh_responses.to_string_lossy().into_owned(),
        ),
        (
            "XDG_STATE_HOME".to_owned(),
            root.join("state").to_string_lossy().into_owned(),
        ),
    ]);

    // 1. `plan` without `--snapshot` and without credentials fails closed unless `[none]` is set.
    let unauth_out = common::run_cli(&["plan", "--plan", &plan_str], root, root, &env);
    assert_eq!(unauth_out.exit_code, 1, "stderr: {}", unauth_out.stderr);
    assert!(
        unauth_out.stderr.contains("no provider can serve"),
        "stderr: {}",
        unauth_out.stderr
    );

    // 2. `plan` without `--snapshot` with explicit `[none]`.
    let plan_out = run_anonymous_cli(&["plan", "--plan", &plan_str], root, &env);
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    assert!(plan_out.stdout.contains("octo/consumer~1"));

    // 3. `run --dry-run` without `--snapshot` with explicit `[none]`.
    let run_out = run_anonymous_cli(&["run", "--plan", &plan_str, "--dry-run"], root, &env);
    assert_eq!(run_out.exit_code, 0, "stderr: {}", run_out.stderr);
    assert!(run_out.stdout.contains("octo/consumer~1"));

    // 4. `verify` without `--snapshot` exits 1 when behind.
    let verify_out = run_anonymous_cli(&["verify", "--plan", &plan_str], root, &env);
    assert_eq!(verify_out.exit_code, 1, "stderr: {}", verify_out.stderr);
    assert!(verify_out.stdout.contains("octo/consumer~1"));

    // 5. Failing `gh` exits 1 with clear runtime error.
    let failing_gh = bin_dir.join("gh-fail");
    exec::write_executable(&failing_gh, include_str!("fixtures/forge/gh-fail.sh"));
    let fail_env = BTreeMap::from([(
        "GH_BIN".to_owned(),
        failing_gh.to_string_lossy().into_owned(),
    )]);
    let fail_out = run_anonymous_cli(&["plan", "--plan", &plan_str], root, &fail_env);
    assert_eq!(fail_out.exit_code, 1);
    assert!(fail_out.stderr.contains("auth required"));

    let calls = fs::read_to_string(&gh_log).unwrap_or_default();
    assert!(calls.contains("api repos/octo/leaf/commits/main"));
    assert!(calls.contains("Accept: application/vnd.github.raw+json"));
}
