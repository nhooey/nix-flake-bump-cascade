mod common;
#[path = "common/exec.rs"]
mod exec;
#[path = "common/git.rs"]
mod git_fixture;
#[path = "common/live_plan.rs"]
mod live_plan;
#[path = "common/template.rs"]
mod template;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nix_flake_bump_cascade::{journal, plan, plan_files, state_folder, steps};
use tempfile::TempDir;

const SECRETSPEC_GITHUB_TOKEN_TOML: &str =
    include_str!("fixtures/auth/secretspec-github-token.toml");
const SECRETSPEC_TRAP_SH: &str = include_str!("fixtures/auth/secretspec-trap.sh");
const SECRETSPEC_STUB_SH: &str = include_str!("fixtures/auth/secretspec-stub.sh");
const GH_ENV_STUB_SH: &str = include_str!("fixtures/auth/gh-env-stub.sh");
const NIX_STUB_SH: &str = include_str!("fixtures/auth/nix-stub.sh");
const GIT_MARSHAL_STUB_SH: &str = include_str!("fixtures/auth/git-marshal-stub.sh");
const LEAF_FLAKE_LOCK: &str = include_str!("fixtures/auth/leaf-flake.lock");
const EMPTY_USER_CONFIG_YAML: &str = include_str!("fixtures/auth/empty-user-config.yaml");
const USER_CONFIG_YAML: &str = include_str!("fixtures/auth/user-config.yaml");
const PLAN_SAFE_AUTH_OVERRIDE_YAML: &str =
    include_str!("fixtures/auth/plan-safe-auth-override.yaml");
const PLAN_TRUST_VIOLATION_SNIPPET: &str =
    include_str!("fixtures/auth/plan-trust-violation-snippet.yaml");
const USER_DISABLE_ENV_YAML: &str = include_str!("fixtures/auth/user-disable-env.yaml");

fn setup_plan_and_snapshot(root: &Path) -> (String, String) {
    let (plan_path, leaf_checkout, consumer_checkout) = live_plan::setup_live_cli_plan(root);
    common::write_text(&leaf_checkout.join("flake.lock"), LEAF_FLAKE_LOCK);
    common::write_text(
        &consumer_checkout.join("flake.lock"),
        git_fixture::CONSUMER_FLAKE_LOCK,
    );

    let snapshot_path = root.join("snapshot.json");
    common::write_text(&snapshot_path, git_fixture::AUTH_SNAPSHOT_JSON);

    (
        plan_path.to_string_lossy().into_owned(),
        snapshot_path.to_string_lossy().into_owned(),
    )
}

#[test]
fn offline_subcommands_never_invoke_secretspec_and_succeed_with_empty_env() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let (plan_path, snapshot_path) = setup_plan_and_snapshot(root);

    common::write_text(&root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML);
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let trap_log = root.join("secretspec-trap.log");
    exec::write_executable(&bin_dir.join("secretspec"), SECRETSPEC_TRAP_SH);

    let state_dir = root.join("state").to_string_lossy().into_owned();
    let empty_env = BTreeMap::from([("XDG_STATE_HOME".to_owned(), state_dir.clone())]);
    let trap_env = BTreeMap::from([
        ("PATH".to_owned(), bin_dir.to_string_lossy().into_owned()),
        ("XDG_STATE_HOME".to_owned(), state_dir),
        (
            "SECRETSPEC_TRAP_LOG".to_owned(),
            trap_log.to_string_lossy().into_owned(),
        ),
    ]);

    // Seed a snapshot event so `skip` and `retry` validate against recorded steps.
    let loaded_plan =
        plan_files::load_plan(&root.to_string_lossy(), &root.to_string_lossy(), &plan_path);
    assert!(loaded_plan.is_ok());
    let snap_val: serde_json::Value =
        serde_json::from_str(git_fixture::AUTH_SNAPSHOT_JSON).unwrap_or(serde_json::Value::Null);
    if let Ok(eff) = loaded_plan {
        let deriv = steps::derive_steps(&eff, &snap_val);
        let sroot = state_folder::state_root(&empty_env);
        let files = state_folder::run_files(&sroot, eff.name());
        assert!(
            journal::append(
                &files.journal,
                &nix_flake_bump_cascade::orchestrator::snapshot_event(&deriv)
            )
            .is_ok()
        );
    }

    let cases: &[(&[&str], i32, bool)] = &[
        (&["plan", "--show-defaults"], 0, false),
        (&["config", "print-default"], 0, false),
        (&["config", "check"], 0, false),
        (&["config", "show"], 0, false),
        (&["plan", "--plan", &plan_path, "--show-config"], 0, false),
        (
            &["plan", "--plan", &plan_path, "--snapshot", &snapshot_path],
            0,
            false,
        ),
        (
            &["status", "--plan", &plan_path, "--snapshot", &snapshot_path],
            0,
            false,
        ),
        (
            &[
                "skip",
                "octo/consumer~1",
                "--plan",
                &plan_path,
                "--reason",
                "offline test",
            ],
            0,
            false,
        ),
        (
            &["retry", "octo/consumer~1", "--plan", &plan_path],
            0,
            false,
        ),
        (
            &["verify", "--plan", &plan_path, "--snapshot", &snapshot_path],
            1,
            true,
        ),
        (
            &[
                "run",
                "--plan",
                &plan_path,
                "--snapshot",
                &snapshot_path,
                "--dry-run",
            ],
            0,
            true,
        ),
        (&["audit", "--plan", &plan_path], 0, false),
    ];

    for env in [&empty_env, &trap_env] {
        for &(args, expected_code, assert_empty_stderr) in cases {
            let out = common::run_cli(args, root, root, env);
            assert_eq!(
                out.exit_code, expected_code,
                "args: {args:?}, stderr: {}",
                out.stderr
            );
            if assert_empty_stderr {
                assert!(
                    out.stderr.is_empty(),
                    "args: {args:?}, stderr: {}",
                    out.stderr
                );
            }
        }
    }

    assert!(
        !trap_log.exists(),
        "offline subcommands must never invoke secretspec"
    );
}

#[test]
fn live_plan_and_verify_resolve_token_via_secretspec_and_inject_into_gh() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let (plan_path, _) = setup_plan_and_snapshot(root);

    let secret_token = "ghp_secret_plan_token_98765";
    common::write_text(&root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let ss_log = root.join("secretspec.log");
    let gh_env_log = root.join("gh-env.log");
    let gh_log = root.join("gh-calls.log");
    let gh_responses = root.join("gh-stub-responses.json");
    common::write_text(
        &gh_responses,
        include_str!("fixtures/forge/gh-stub-responses.json"),
    );

    exec::write_executable(&bin_dir.join("secretspec"), SECRETSPEC_STUB_SH);
    let gh_delegate = bin_dir.join("gh-delegate");
    exec::write_executable(&gh_delegate, include_str!("fixtures/forge/gh-stub.sh"));
    exec::write_executable(&bin_dir.join("gh"), GH_ENV_STUB_SH);

    let env = BTreeMap::from([
        ("PATH".to_owned(), exec::prepend_path(&bin_dir)),
        (
            "SECRETSPEC_STUB_LOG".to_owned(),
            ss_log.to_string_lossy().into_owned(),
        ),
        ("SECRETSPEC_STUB_TOKEN".to_owned(), secret_token.to_owned()),
        (
            "GH_ENV_LOG".to_owned(),
            gh_env_log.to_string_lossy().into_owned(),
        ),
        (
            "GH_DELEGATE_BIN".to_owned(),
            gh_delegate.to_string_lossy().into_owned(),
        ),
        (
            "GH_STUB_LOG".to_owned(),
            gh_log.to_string_lossy().into_owned(),
        ),
        (
            "GH_STUB_RESPONSES".to_owned(),
            gh_responses.to_string_lossy().into_owned(),
        ),
    ]);

    let plan_out = common::run_cli(&["plan", "--plan", &plan_path], root, root, &env);
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    assert!(plan_out.stdout.contains("octo/consumer~1"));
    assert!(
        plan_out.stderr.contains(
            "auth: reading GITHUB_TOKEN via secretspec (~/secretspec.toml, profile=default, reason=\"nix-flake-bump-cascade plan live-cli\")"
        ),
        "stderr: {}",
        plan_out.stderr
    );
    assert!(!plan_out.stdout.contains(secret_token));
    assert!(!plan_out.stderr.contains(secret_token));

    let ss_calls = fs::read_to_string(&ss_log).unwrap_or_default();
    assert_eq!(ss_calls.lines().count(), 1, "ss_calls: {ss_calls}");
    assert!(ss_calls.contains("--profile default"));
    assert!(ss_calls.contains("--reason nix-flake-bump-cascade plan live-cli"));

    let gh_env = fs::read_to_string(&gh_env_log).unwrap_or_default();
    assert!(gh_env.contains(&format!("GITHUB_TOKEN={secret_token}")));

    let mut quiet_env = env;
    quiet_env.insert(
        "SECRETSPEC_REASON".to_owned(),
        "custom verify audit".to_owned(),
    );
    let verify_out = common::run_cli(
        &["--quiet", "verify", "--plan", &plan_path],
        root,
        root,
        &quiet_env,
    );
    assert_eq!(verify_out.exit_code, 1);
    assert!(
        verify_out.stderr.is_empty(),
        "stderr: {}",
        verify_out.stderr
    );
    let ss_calls = fs::read_to_string(&ss_log).unwrap_or_default();
    assert_eq!(ss_calls.lines().count(), 2, "ss_calls: {ss_calls}");
    assert!(ss_calls.contains("--reason custom verify audit"));
}

#[test]
fn run_resolves_token_once_and_injects_github_token_and_nix_config() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();

    let bare = root.join("origin/consumer.git");
    let checkout = root.join("checkouts/consumer");
    let leaf_checkout = root.join("checkouts/leaf");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    git_fixture::init_origin_and_checkout(&bare, &checkout, git_fixture::CONSUMER_FLAKE_LOCK);

    let secret_token = "ghp_run_cascade_token_42";
    common::write_text(&root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let ss_log = root.join("secretspec.log");
    let nix_env_log = root.join("nix-env.log");
    let check_env_log = root.join("check-env.log");
    let marshal_env_log = root.join("marshal-env.log");
    let gh_log = root.join("gh-calls.log");
    let gh_responses = root.join("gh-stub-responses.json");
    common::write_text(
        &gh_responses,
        include_str!("fixtures/forge/gh-stub-responses.json"),
    );

    exec::write_executable(&bin_dir.join("secretspec"), SECRETSPEC_STUB_SH);
    exec::write_executable(
        &bin_dir.join("gh"),
        include_str!("fixtures/forge/gh-stub.sh"),
    );
    exec::write_executable(&bin_dir.join("nix"), NIX_STUB_SH);
    let marshal_stub = bin_dir.join("git-marshal");
    exec::write_executable(&marshal_stub, GIT_MARSHAL_STUB_SH);

    let plan_path = root.join("plan.yaml");
    common::write_text(
        &plan_path,
        &template::render_template(
            include_str!("fixtures/auth/live-run-plan.yaml"),
            &[
                ("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy()),
                ("__CONSUMER_CHECKOUT__", &checkout.to_string_lossy()),
            ],
        ),
    );

    let mut env = BTreeMap::from([
        ("PATH".to_owned(), exec::prepend_path(&bin_dir)),
        (
            "SECRETSPEC_STUB_LOG".to_owned(),
            ss_log.to_string_lossy().into_owned(),
        ),
        ("SECRETSPEC_STUB_TOKEN".to_owned(), secret_token.to_owned()),
        (
            "NIX_ENV_LOG".to_owned(),
            nix_env_log.to_string_lossy().into_owned(),
        ),
        (
            "MARSHAL_ENV_LOG".to_owned(),
            marshal_env_log.to_string_lossy().into_owned(),
        ),
        (
            "CHECK_ENV_LOG".to_owned(),
            check_env_log.to_string_lossy().into_owned(),
        ),
        (
            "NIX_CONFIG".to_owned(),
            "experimental-features = nix-command flakes".to_owned(),
        ),
        (
            "XDG_STATE_HOME".to_owned(),
            root.join("state").to_string_lossy().into_owned(),
        ),
        (
            "GIT_MARSHAL_BIN".to_owned(),
            marshal_stub.to_string_lossy().into_owned(),
        ),
        (
            "GH_STUB_LOG".to_owned(),
            gh_log.to_string_lossy().into_owned(),
        ),
        (
            "GH_STUB_RESPONSES".to_owned(),
            gh_responses.to_string_lossy().into_owned(),
        ),
    ]);
    git_fixture::insert_git_identity(&mut env);
    let plan_str = plan_path.to_string_lossy().into_owned();

    let run_out = common::run_cli(&["run", "--plan", &plan_str], root, root, &env);
    assert_eq!(
        run_out.exit_code, 3,
        "stdout: {}\nstderr: {}",
        run_out.stdout, run_out.stderr
    );
    assert!(run_out.stdout.contains("opened octo/consumer~1"));
    assert!(!run_out.stdout.contains(secret_token));
    assert!(!run_out.stderr.contains(secret_token));

    let ss_calls = fs::read_to_string(&ss_log).unwrap_or_default();
    assert_eq!(ss_calls.lines().count(), 1, "ss_calls: {ss_calls}");

    let nix_env = fs::read_to_string(&nix_env_log).unwrap_or_default();
    assert!(
        nix_env.contains("experimental-features = nix-command flakes"),
        "nix_env: {nix_env}"
    );
    assert!(
        nix_env.contains(&format!("access-tokens = github.com={secret_token}")),
        "nix_env: {nix_env}"
    );
    assert!(
        nix_env.contains(&format!("GITHUB_TOKEN={secret_token}")),
        "nix_env: {nix_env}"
    );

    let check_env = fs::read_to_string(&check_env_log).unwrap_or_default();
    assert!(
        check_env.contains(&format!("access-tokens = github.com={secret_token}")),
        "check_env: {check_env}"
    );

    let marshal_env = fs::read_to_string(&marshal_env_log).unwrap_or_default();
    assert!(
        marshal_env.contains(&format!("GITHUB_TOKEN={secret_token}")),
        "marshal_env: {marshal_env}"
    );
}

#[test]
fn missing_secretspec_binary_fails_cleanly_when_manifest_exists() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let (plan_path, _) = setup_plan_and_snapshot(root);
    common::write_text(&root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML);

    let env = BTreeMap::from([("PATH".to_owned(), String::new())]);
    let out = common::run_cli(&["plan", "--plan", &plan_path], root, root, &env);
    assert_eq!(out.exit_code, 1);
    assert!(
        out.stderr.contains("`secretspec` was not found on PATH"),
        "stderr: {}",
        out.stderr
    );
}

#[test]
fn xdg_user_yaml_config_precedence_trust_boundary_and_cli_override() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let home = root.join("home");
    let xdg_config = root.join("xdg-config");
    let app_config_dir = xdg_config.join("nix-flake-bump-cascade");
    assert!(fs::create_dir_all(&home).is_ok());
    assert!(fs::create_dir_all(&app_config_dir).is_ok());

    let user_cfg_path = app_config_dir.join("config.yaml");
    let user_cfg_str = user_cfg_path.to_string_lossy().into_owned();
    let base_env = BTreeMap::from([(
        "XDG_CONFIG_HOME".to_owned(),
        xdg_config.to_string_lossy().into_owned(),
    )]);

    // 1. config print-default prints shipped defaults verbatim.
    let defaults_out = common::run_cli(&["config", "print-default"], root, &home, &base_env);
    assert_eq!(defaults_out.exit_code, 0, "stderr: {}", defaults_out.stderr);
    assert_eq!(
        defaults_out.stdout,
        nix_flake_bump_cascade::plan_files::DEFAULTS_TEXT
    );

    // 2. Empty / comment-only user config.yaml yields valid defaults with `# defaults` provenance.
    common::write_text(&user_cfg_path, EMPTY_USER_CONFIG_YAML);
    let empty_user_out = common::run_cli(&["config", "show"], root, &home, &base_env);
    assert_eq!(
        empty_user_out.exit_code, 0,
        "stderr: {}",
        empty_user_out.stderr
    );
    assert!(empty_user_out.stdout.contains("file: null  # defaults"));
    assert!(
        empty_user_out
            .stdout
            .contains("standard: default  # defaults")
    );
    assert!(
        empty_user_out
            .stdout
            .contains("variables: [GH_TOKEN, GITHUB_TOKEN]  # defaults")
    );
    assert!(
        empty_user_out
            .stdout
            .contains("preflight: [secretspec]  # defaults")
    );

    // 3. Sparse user YAML overrides file and standard profile; secret stays default.
    common::write_text(&user_cfg_path, USER_CONFIG_YAML);
    let check_out = common::run_cli(
        &["config", "check", "--config", &user_cfg_str],
        root,
        &home,
        &base_env,
    );
    assert_eq!(check_out.exit_code, 0, "stderr: {}", check_out.stderr);

    let user_out = common::run_cli(
        &["config", "show", "--config", &user_cfg_str],
        root,
        &home,
        &base_env,
    );
    assert_eq!(user_out.exit_code, 0, "stderr: {}", user_out.stderr);
    assert!(
        user_out
            .stdout
            .contains(&format!("file: ~/user.toml  # user: {user_cfg_str}")),
        "stdout:\n{}",
        user_out.stdout
    );
    assert!(
        user_out
            .stdout
            .contains(&format!("standard: user-prof  # user: {user_cfg_str}")),
        "stdout:\n{}",
        user_out.stdout
    );
    assert!(
        user_out.stdout.contains("secret: GITHUB_TOKEN  # defaults"),
        "stdout:\n{}",
        user_out.stdout
    );

    // 4. Plan trust-boundary rejects `plugins.secretspec.file` and `capabilities.*` in plan YAML.
    let (plan_path, _) = setup_plan_and_snapshot(root);
    let bad_plan_path = root.join("plan-trust-violation.yaml");
    let bad_plan_yaml = format!(
        "{}\n{PLAN_TRUST_VIOLATION_SNIPPET}",
        fs::read_to_string(&plan_path).unwrap_or_default()
    );
    common::write_text(&bad_plan_path, &bad_plan_yaml);
    let bad_plan_str = bad_plan_path.to_string_lossy().into_owned();
    let trust_out = common::run_cli(
        &["config", "check", "--plan", &bad_plan_str],
        root,
        &home,
        &base_env,
    );
    assert_eq!(trust_out.exit_code, 2, "stdout: {}", trust_out.stdout);
    assert!(
        trust_out.stderr.contains("trust-granting key"),
        "stderr: {}",
        trust_out.stderr
    );

    // 5. Env overrides user YAML; CLI `--set` overrides Env; `GIT_MARSHAL_*` env vars are ignored.
    let mut env_with_override = base_env.clone();
    env_with_override.insert(
        "NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD".to_owned(),
        "env-prof".to_owned(),
    );
    env_with_override.insert(
        "GIT_MARSHAL_AUTH_SECRETSPEC_SECRET".to_owned(),
        "IGNORED_CROSS_TOOL_SECRET".to_owned(),
    );
    let layered_out = common::run_cli(
        &[
            "--set",
            "plugins.secretspec.secret=CLI_TOKEN",
            "config",
            "show",
        ],
        root,
        &home,
        &env_with_override,
    );
    assert_eq!(layered_out.exit_code, 0, "stderr: {}", layered_out.stderr);
    assert!(
        layered_out.stdout.contains(
            "standard: env-prof  # env: NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD"
        ),
        "stdout:\n{}",
        layered_out.stdout
    );
    assert!(
        layered_out
            .stdout
            .contains("secret: CLI_TOKEN  # cli: --set"),
        "stdout:\n{}",
        layered_out.stdout
    );
    assert!(!layered_out.stdout.contains("IGNORED_CROSS_TOOL_SECRET"));

    // 6. Live `plan` uses SecretSpec file & profile from XDG user config.yaml.
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let ss_log = root.join("secretspec-xdg.log");
    let gh_log = root.join("gh-xdg.log");
    let gh_responses = root.join("gh-stub-responses.json");
    common::write_text(
        &gh_responses,
        include_str!("fixtures/forge/gh-stub-responses.json"),
    );
    exec::write_executable(&bin_dir.join("secretspec"), SECRETSPEC_STUB_SH);
    exec::write_executable(
        &bin_dir.join("gh"),
        include_str!("fixtures/forge/gh-stub.sh"),
    );

    let (plain_plan_path, _) = setup_plan_and_snapshot(root);
    let expected_user_file = format!("{}/user.toml", home.display());
    let mut live_env = base_env.clone();
    live_env.insert("PATH".to_owned(), exec::prepend_path(&bin_dir));
    live_env.insert("GH_TOKEN".to_owned(), "credentinel-placeholder".to_owned());
    live_env.insert(
        "SECRETSPEC_STUB_LOG".to_owned(),
        ss_log.to_string_lossy().into_owned(),
    );
    live_env.insert(
        "SECRETSPEC_STUB_TOKEN".to_owned(),
        "ghp_from_xdg_config".to_owned(),
    );
    live_env.insert(
        "GH_STUB_LOG".to_owned(),
        gh_log.to_string_lossy().into_owned(),
    );
    live_env.insert(
        "GH_STUB_RESPONSES".to_owned(),
        gh_responses.to_string_lossy().into_owned(),
    );

    let live_out = common::run_cli(
        &["plan", "--plan", &plain_plan_path],
        root,
        &home,
        &live_env,
    );
    assert_eq!(live_out.exit_code, 0, "stderr: {}", live_out.stderr);
    let ss_calls = fs::read_to_string(&ss_log).unwrap_or_default();
    assert!(
        ss_calls.contains(&format!("--file {expected_user_file}")),
        "ss_calls: {ss_calls}"
    );
    assert!(
        ss_calls.contains("--profile user-prof"),
        "ss_calls: {ss_calls}"
    );

    // 7. Unknown key in XDG user config.yaml fails `config check` with exit 2.
    common::write_text(
        &user_cfg_path,
        include_str!("fixtures/auth/unknown-key-config.yaml"),
    );
    let bad_out = common::run_cli(&["config", "check"], root, &home, &base_env);
    assert_eq!(bad_out.exit_code, 2, "stdout: {}", bad_out.stdout);
    assert!(
        bad_out.stderr.contains("profil"),
        "stderr: {}",
        bad_out.stderr
    );
}

#[test]
fn config_show_with_plan_preserves_layered_provenance_for_plan_and_auth() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let home = root.join("home");
    let xdg_config = root.join("xdg-config");
    let app_config_dir = xdg_config.join("nix-flake-bump-cascade");
    assert!(fs::create_dir_all(&home).is_ok());
    assert!(fs::create_dir_all(&app_config_dir).is_ok());

    let user_cfg_path = app_config_dir.join("config.yaml");
    let user_cfg_str = user_cfg_path.to_string_lossy().into_owned();
    common::write_text(&user_cfg_path, USER_CONFIG_YAML);

    let (base_plan_path, _) = setup_plan_and_snapshot(root);
    let plan_with_auth_path = root.join("plan-with-safe-auth.yaml");
    let plan_with_auth_yaml = format!(
        "{}\n{PLAN_SAFE_AUTH_OVERRIDE_YAML}",
        fs::read_to_string(&base_plan_path).unwrap_or_default()
    );
    common::write_text(&plan_with_auth_path, &plan_with_auth_yaml);
    let plan_str = plan_with_auth_path.to_string_lossy().into_owned();

    let env = BTreeMap::from([
        (
            "XDG_CONFIG_HOME".to_owned(),
            xdg_config.to_string_lossy().into_owned(),
        ),
        (
            "NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD".to_owned(),
            "env-prof".to_owned(),
        ),
    ]);

    let show_out = common::run_cli(
        &[
            "--set",
            "plugins.secretspec.secret=CLI_TOKEN",
            "config",
            "show",
            "--config",
            &user_cfg_str,
            "--plan",
            &plan_str,
        ],
        root,
        &home,
        &env,
    );
    assert_eq!(show_out.exit_code, 0, "stderr: {}", show_out.stderr);
    assert!(
        plan::parse_yaml(&show_out.stdout).is_ok(),
        "annotated config show --plan output must parse as YAML:\n{}",
        show_out.stdout
    );
    for expected in [
        format!("name: live-cli  # plan: {plan_str}"),
        "updates: 4  # defaults: config/defaults.yaml".to_owned(),
        "variables: [GH_TOKEN, GITHUB_TOKEN]  # defaults".to_owned(),
        "preflight: [secretspec]  # defaults".to_owned(),
        format!("file: ~/user.toml  # user: {user_cfg_str}"),
        format!("merge: plan-merge-prof  # plan: {plan_str}"),
        "standard: env-prof  # env: NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD"
            .to_owned(),
        "secret: CLI_TOKEN  # cli: --set".to_owned(),
    ] {
        assert!(
            show_out.stdout.contains(&expected),
            "missing {expected:?} in stdout:\n{}",
            show_out.stdout
        );
    }

    // Null-unsetting a default plugin in sparse user YAML works with user provenance.
    let disable_env_path = root.join("disable-env.yaml");
    let disable_env_str = disable_env_path.to_string_lossy().into_owned();
    common::write_text(&disable_env_path, USER_DISABLE_ENV_YAML);
    let plain_env = BTreeMap::from([(
        "XDG_CONFIG_HOME".to_owned(),
        xdg_config.to_string_lossy().into_owned(),
    )]);

    let show_no_env = common::run_cli(
        &["config", "show", "--config", &disable_env_str],
        root,
        &home,
        &plain_env,
    );
    assert_eq!(show_no_env.exit_code, 0, "stderr: {}", show_no_env.stderr);
    assert!(
        show_no_env
            .stdout
            .contains(&format!("env: null  # user: {disable_env_str}")),
        "stdout:\n{}",
        show_no_env.stdout
    );

    let show_plan_no_env = common::run_cli(
        &[
            "config",
            "show",
            "--config",
            &disable_env_str,
            "--plan",
            &base_plan_path,
        ],
        root,
        &home,
        &plain_env,
    );
    assert_eq!(
        show_plan_no_env.exit_code, 0,
        "stderr: {}",
        show_plan_no_env.stderr
    );
    assert!(
        show_plan_no_env
            .stdout
            .contains(&format!("env: null  # user: {disable_env_str}")),
        "stdout:\n{}",
        show_plan_no_env.stdout
    );
    assert!(
        !show_plan_no_env.stdout.contains("variables:"),
        "pruned plugins.env subtree must not render stale child keys:\n{}",
        show_plan_no_env.stdout
    );
    assert!(
        plan::parse_yaml(&show_plan_no_env.stdout).is_ok(),
        "annotated config show --plan output with plugins.env=null must remain valid YAML:\n{}",
        show_plan_no_env.stdout
    );
}
