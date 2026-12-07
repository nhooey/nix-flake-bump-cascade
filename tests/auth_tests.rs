use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use nix_flake_bump_cascade::cli;
use tempfile::TempDir;

const SECRETSPEC_GITHUB_TOKEN_TOML: &str =
    include_str!("../test/resources/auth/secretspec-github-token.toml");
const SECRETSPEC_TRAP_SH: &str = include_str!("../test/resources/auth/secretspec-trap.sh");
const SECRETSPEC_STUB_SH: &str = include_str!("../test/resources/auth/secretspec-stub.sh");
const GH_ENV_STUB_SH: &str = include_str!("../test/resources/auth/gh-env-stub.sh");
const NIX_STUB_SH: &str = include_str!("../test/resources/auth/nix-stub.sh");
const GIT_MARSHAL_STUB_SH: &str = include_str!("../test/resources/auth/git-marshal-stub.sh");
const LEAF_FLAKE_LOCK: &str = include_str!("../test/resources/auth/leaf-flake.lock");
const CONSUMER_FLAKE_LOCK: &str = include_str!("../test/resources/auth/consumer-flake.lock");
const AUTH_SNAPSHOT_JSON: &str = include_str!("../test/resources/auth/snapshot.json");

fn write_executable(path: &Path, content: &str) {
    assert!(fs::write(path, content).is_ok());
    let perms = fs::Permissions::from_mode(0o755);
    assert!(fs::set_permissions(path, perms).is_ok());
}

fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "git {args:?} failed in {}",
        dir.display()
    );
}

fn setup_plan_and_snapshot(root: &Path) -> (String, String) {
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

    assert!(fs::write(leaf_checkout.join("flake.lock"), LEAF_FLAKE_LOCK).is_ok());
    assert!(fs::write(consumer_checkout.join("flake.lock"), CONSUMER_FLAKE_LOCK).is_ok());

    let snapshot_path = root.join("snapshot.json");
    assert!(fs::write(&snapshot_path, AUTH_SNAPSHOT_JSON).is_ok());

    (
        plan_path.to_string_lossy().into_owned(),
        snapshot_path.to_string_lossy().into_owned(),
    )
}

#[test]
fn offline_subcommands_never_invoke_secretspec_and_succeed_with_empty_env() {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let root = dir.path();
    let (plan_path, snapshot_path) = setup_plan_and_snapshot(root);

    // Place a valid secretspec.toml AND a trap secretspec binary on PATH.
    assert!(fs::write(root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML).is_ok());
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let trap_log = root.join("secretspec-trap.log");
    write_executable(&bin_dir.join("secretspec"), SECRETSPEC_TRAP_SH);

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

    for env in [&empty_env, &trap_env] {
        // plan --show-defaults
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "plan".to_owned(),
                "--show-defaults".to_owned(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // plan --show-config
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "plan".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
                "--show-config".to_owned(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // plan --snapshot
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "plan".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
                "--snapshot".to_owned(),
                snapshot_path.clone(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // status
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "status".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
                "--snapshot".to_owned(),
                snapshot_path.clone(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // skip
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "skip".to_owned(),
                "octo/consumer~1".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
                "--reason".to_owned(),
                "offline test".to_owned(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // retry
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "retry".to_owned(),
                "octo/consumer~1".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // verify --snapshot (exits 1 because consumer is behind, never calls secretspec)
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "verify".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
                "--snapshot".to_owned(),
                snapshot_path.clone(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 1, "stderr: {}", out.stderr);
        assert!(out.stderr.is_empty());

        // run --snapshot --dry-run
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "run".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
                "--snapshot".to_owned(),
                snapshot_path.clone(),
                "--dry-run".to_owned(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert!(out.stderr.is_empty());

        // audit
        let out = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "audit".to_owned(),
                "--plan".to_owned(),
                plan_path.clone(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            env,
        );
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    }

    assert!(
        !trap_log.exists(),
        "offline subcommands must never invoke secretspec"
    );
}

#[test]
fn live_plan_and_verify_resolve_token_via_secretspec_and_inject_into_gh() {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let root = dir.path();
    let (plan_path, _) = setup_plan_and_snapshot(root);

    let secret_token = "ghp_secret_plan_token_98765";
    assert!(fs::write(root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML).is_ok());

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let ss_log = root.join("secretspec.log");
    let gh_env_log = root.join("gh-env.log");
    let gh_log = root.join("gh-calls.log");
    let gh_responses = root.join("gh-stub-responses.json");
    assert!(
        fs::write(
            &gh_responses,
            include_str!("../test/resources/forge/gh-stub-responses.json")
        )
        .is_ok()
    );

    write_executable(&bin_dir.join("secretspec"), SECRETSPEC_STUB_SH);

    let gh_delegate = bin_dir.join("gh-delegate");
    write_executable(
        &gh_delegate,
        include_str!("../test/resources/forge/gh-stub.sh"),
    );
    write_executable(&bin_dir.join("gh"), GH_ENV_STUB_SH);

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

    let plan_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.clone(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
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

    // verify with --quiet and SECRETSPEC_REASON override
    let mut quiet_env = env;
    quiet_env.insert(
        "SECRETSPEC_REASON".to_owned(),
        "custom verify audit".to_owned(),
    );
    let verify_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "--quiet".to_owned(),
            "verify".to_owned(),
            "--plan".to_owned(),
            plan_path,
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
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
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let root = dir.path();

    let bare = root.join("origin/consumer.git");
    let checkout = root.join("checkouts/consumer");
    let leaf_checkout = root.join("checkouts/leaf");
    assert!(fs::create_dir_all(&bare).is_ok());
    assert!(fs::create_dir_all(&checkout).is_ok());
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());

    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&checkout, &["init", "-b", "main"]);
    run_git(
        &checkout,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );

    assert!(fs::write(checkout.join("flake.lock"), CONSUMER_FLAKE_LOCK).is_ok());
    run_git(&checkout, &["add", "flake.lock"]);
    run_git(&checkout, &["commit", "-m", "Initial flake.lock"]);
    run_git(&checkout, &["push", "-u", "origin", "main"]);

    let secret_token = "ghp_run_cascade_token_42";
    assert!(fs::write(root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML).is_ok());

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let ss_log = root.join("secretspec.log");
    let nix_env_log = root.join("nix-env.log");
    let check_env_log = root.join("check-env.log");
    let marshal_env_log = root.join("marshal-env.log");
    let gh_log = root.join("gh-calls.log");
    let gh_responses = root.join("gh-stub-responses.json");
    assert!(
        fs::write(
            &gh_responses,
            include_str!("../test/resources/forge/gh-stub-responses.json")
        )
        .is_ok()
    );

    write_executable(&bin_dir.join("secretspec"), SECRETSPEC_STUB_SH);
    write_executable(
        &bin_dir.join("gh"),
        include_str!("../test/resources/forge/gh-stub.sh"),
    );
    // Stub `nix` that records NIX_CONFIG and GITHUB_TOKEN and mutates flake.lock so git commit succeeds.
    write_executable(&bin_dir.join("nix"), NIX_STUB_SH);
    let marshal_stub = bin_dir.join("git-marshal");
    write_executable(&marshal_stub, GIT_MARSHAL_STUB_SH);

    let plan_path = root.join("plan.yaml");
    let plan_yaml = include_str!("../test/resources/auth/live-run-plan.yaml")
        .replace("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy())
        .replace("__CONSUMER_CHECKOUT__", &checkout.to_string_lossy());
    assert!(fs::write(&plan_path, plan_yaml).is_ok());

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
        ("GIT_AUTHOR_NAME".to_owned(), "Test".to_owned()),
        ("GIT_AUTHOR_EMAIL".to_owned(), "test@example.com".to_owned()),
        ("GIT_COMMITTER_NAME".to_owned(), "Test".to_owned()),
        (
            "GIT_COMMITTER_EMAIL".to_owned(),
            "test@example.com".to_owned(),
        ),
    ]);

    let run_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "run".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    // Exit 3 = PR opened, waiting on merge.
    assert_eq!(
        run_out.exit_code, 3,
        "stdout: {}\nstderr: {}",
        run_out.stdout, run_out.stderr
    );
    assert!(run_out.stdout.contains("opened octo/consumer~1"));
    assert!(!run_out.stdout.contains(secret_token));
    assert!(!run_out.stderr.contains(secret_token));

    // SecretSpec invoked exactly once for the entire run.
    let ss_calls = fs::read_to_string(&ss_log).unwrap_or_default();
    assert_eq!(ss_calls.lines().count(), 1, "ss_calls: {ss_calls}");

    // `nix flake update` received merged NIX_CONFIG + GITHUB_TOKEN.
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

    // Check command received merged NIX_CONFIG.
    let check_env = fs::read_to_string(&check_env_log).unwrap_or_default();
    assert!(
        check_env.contains(&format!("access-tokens = github.com={secret_token}")),
        "check_env: {check_env}"
    );

    // `git-marshal sync` received GITHUB_TOKEN.
    let marshal_env = fs::read_to_string(&marshal_env_log).unwrap_or_default();
    assert!(
        marshal_env.contains(&format!("GITHUB_TOKEN={secret_token}")),
        "marshal_env: {marshal_env}"
    );
}

#[test]
fn missing_secretspec_binary_fails_cleanly_when_manifest_exists() {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let root = dir.path();
    let (plan_path, _) = setup_plan_and_snapshot(root);

    assert!(fs::write(root.join("secretspec.toml"), SECRETSPEC_GITHUB_TOKEN_TOML).is_ok());

    let env = BTreeMap::from([("PATH".to_owned(), String::new())]);
    let out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path,
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(out.exit_code, 1);
    assert!(
        out.stderr
            .contains("`secretspec` binary was not found on PATH"),
        "stderr: {}",
        out.stderr
    );
}
