use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nix_flake_bump_cascade::cli;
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

fn write_executable(path: &Path, content: &str) {
    assert!(fs::write(path, content).is_ok());
    let perms = fs::Permissions::from_mode(0o755);
    assert!(fs::set_permissions(path, perms).is_ok());
}

#[test]
fn take_snapshot_collects_tips_locks_extra_refs_and_compares() {
    let Some(plan) = build_plan(include_str!("../test/resources/forge/live-plan.yaml")) else {
        return;
    };

    let leaf_release_tip = "dddddddddddddddddddddddddddddddddddddddd";
    let api =
        FakeForge::from_json_fixture(include_str!("../test/resources/forge/live-responses.json"));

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
    let Some(plan) = build_plan(include_str!("../test/resources/forge/rename-plan.yaml")) else {
        return;
    };

    let new_tip = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let old_rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    let api = FakeForge::from_json_fixture(include_str!(
        "../test/resources/forge/rename-responses.json"
    ))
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
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let root = dir.path();

    let leaf_checkout = root.join("checkouts/leaf");
    let consumer_checkout = root.join("checkouts/consumer");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    assert!(fs::create_dir_all(&consumer_checkout).is_ok());

    let plan_path = root.join("plan.yaml");
    let plan_yaml = include_str!("../test/resources/forge/live-cli-plan.yaml")
        .replace("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy())
        .replace(
            "__CONSUMER_CHECKOUT__",
            &consumer_checkout.to_string_lossy(),
        );
    assert!(fs::write(&plan_path, plan_yaml).is_ok());

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let gh_stub = bin_dir.join("gh");
    let gh_log = root.join("gh-calls.log");
    let gh_responses = root.join("gh-stub-responses.json");
    assert!(
        fs::write(
            &gh_responses,
            include_str!("../test/resources/forge/gh-stub-responses.json")
        )
        .is_ok()
    );

    // Stubbed `gh` answering `gh api` endpoints for octo/leaf and octo/consumer.
    write_executable(&gh_stub, include_str!("../test/resources/forge/gh-stub.sh"));

    let env = BTreeMap::from([
        (
            "PATH".to_owned(),
            format!(
                "{}:{}",
                bin_dir.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        ),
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

    // 1. `plan` without `--snapshot` and without credentials fails closed unless `[none]` is set
    let unauth_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(unauth_out.exit_code, 1, "stderr: {}", unauth_out.stderr);
    assert!(
        unauth_out.stderr.contains("no provider can serve"),
        "stderr: {}",
        unauth_out.stderr
    );

    // 2. `plan` without `--snapshot` with explicit `[none]`
    let plan_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "--set".to_owned(),
            "capabilities.child-credentials=[none]".to_owned(),
            "--set".to_owned(),
            "capabilities.nix-access-token=[none]".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    assert!(plan_out.stdout.contains("octo/consumer~1"));

    // 3. `run --dry-run` without `--snapshot` with explicit `[none]`
    let run_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "--set".to_owned(),
            "capabilities.child-credentials=[none]".to_owned(),
            "--set".to_owned(),
            "capabilities.nix-access-token=[none]".to_owned(),
            "run".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--dry-run".to_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(run_out.exit_code, 0, "stderr: {}", run_out.stderr);
    assert!(run_out.stdout.contains("octo/consumer~1"));

    // 4. `verify` without `--snapshot` exits 1 when behind
    let verify_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "--set".to_owned(),
            "capabilities.child-credentials=[none]".to_owned(),
            "--set".to_owned(),
            "capabilities.nix-access-token=[none]".to_owned(),
            "verify".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(verify_out.exit_code, 1, "stderr: {}", verify_out.stderr);
    assert!(verify_out.stdout.contains("octo/consumer~1"));

    // 5. Failing `gh` exits 1 with clear runtime error
    let failing_gh = bin_dir.join("gh-fail");
    write_executable(
        &failing_gh,
        include_str!("../test/resources/forge/gh-fail.sh"),
    );
    let fail_env = BTreeMap::from([(
        "GH_BIN".to_owned(),
        failing_gh.to_string_lossy().into_owned(),
    )]);
    let fail_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "--set".to_owned(),
            "capabilities.child-credentials=[none]".to_owned(),
            "--set".to_owned(),
            "capabilities.nix-access-token=[none]".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &fail_env,
    );
    assert_eq!(fail_out.exit_code, 1);
    assert!(fail_out.stderr.contains("auth required"));

    // Verify stubbed `gh` was actually invoked with `api`
    let calls = fs::read_to_string(&gh_log).unwrap_or_default();
    assert!(calls.contains("api repos/octo/leaf/commits/main"));
    assert!(calls.contains("Accept: application/vnd.github.raw+json"));
}
