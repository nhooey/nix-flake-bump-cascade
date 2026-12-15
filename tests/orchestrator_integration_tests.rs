use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use nix_flake_bump_cascade::{cli, journal, orchestrator, plan_files, state_folder, steps};
use serde_json::json;
use tempfile::TempDir;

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

fn write_executable(path: &Path, content: &str) {
    assert!(fs::write(path, content).is_ok());
    let perms = fs::Permissions::from_mode(0o755);
    assert!(fs::set_permissions(path, perms).is_ok());
}

#[test]
fn end_to_end_cascade_delegates_to_git_marshal_and_git_merge_train() {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let root = dir.path();

    // 1. Create a bare origin and local checkout for octo/consumer
    let bare = root.join("origin/consumer.git");
    let checkout = root.join("checkouts/consumer");
    assert!(fs::create_dir_all(&bare).is_ok());
    assert!(fs::create_dir_all(&checkout).is_ok());
    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&checkout, &["init", "-b", "main"]);
    run_git(
        &checkout,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );

    let initial_lock = json!({
        "nodes": {
            "root": { "inputs": { "leaf": "leaf" } },
            "leaf": {
                "original": { "type": "github", "owner": "octo", "repo": "leaf" },
                "locked": {
                    "type": "github",
                    "owner": "octo",
                    "repo": "leaf",
                    "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "lastModified": 1_700_000_000,
                    "narHash": "sha256-AAAA"
                }
            }
        },
        "root": "root",
        "version": 7
    });
    assert!(
        fs::write(
            checkout.join("flake.lock"),
            serde_json::to_string_pretty(&initial_lock).unwrap_or_default()
        )
        .is_ok()
    );
    run_git(&checkout, &["add", "flake.lock"]);
    run_git(&checkout, &["commit", "-m", "Initial flake.lock"]);
    run_git(&checkout, &["push", "-u", "origin", "main"]);

    // 2. Stub binaries: `git-marshal` and `git-merge-train` (and `nix` via PATH override or custom check)
    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let marshal_log = root.join("marshal-calls.log");
    let merge_log = root.join("merge-calls.log");

    let marshal_stub = bin_dir.join("git-marshal");
    write_executable(
        &marshal_stub,
        &format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\necho \"created: https://github.com/octo/consumer/pull/7\"\n",
            marshal_log.display()
        ),
    );

    let merge_stub = bin_dir.join("git-merge-train");
    write_executable(
        &merge_stub,
        &format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\necho \"merged wave\"\n",
            merge_log.display()
        ),
    );

    // 3. Plan pointing at stubbed git-merge-train and using a no-op check
    let leaf_checkout = root.join("checkouts/leaf");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            format!(
                r#"name: integration
repositories:
  octo/leaf:
    checkout: {}
    default-branch: main
  octo/consumer:
    checkout: {}
    default-branch: main
check:
  default: "true"
merge:
  command: ["{}", --from, "{{list}}", --report, "{{report}}"]
"#,
                leaf_checkout.display(),
                checkout.display(),
                merge_stub.display(),
            )
        )
        .is_ok()
    );

    let snapshot_path = root.join("snapshot.json");
    let snapshot = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "flakes": { ".": { "nodes": { "root": {} }, "root": "root", "version": 7 } }
            },
            "octo/consumer": {
                "tip": "cccccccccccccccccccccccccccccccccccccccc",
                "flakes": { ".": initial_lock }
            }
        },
        "compares": [
            {
                "repository": "octo/leaf",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "files": ["src/default.nix"]
            }
        ]
    });
    assert!(
        fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&snapshot).unwrap_or_default()
        )
        .is_ok()
    );

    // 4. Test `git-marshal sync` helper directly
    let sync_res = orchestrator::run_git_marshal_sync(
        &checkout,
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

    // 5. Test `merge-list.txt` + `git-merge-train` invocation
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

    // Dry-run works cleanly
    let dry_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "run".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
            "--dry-run".to_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(dry_out.exit_code, 0, "stderr: {}", dry_out.stderr);
    assert!(dry_out.stdout.contains("octo/consumer~1"));

    // Verify fails with exit 1 when an input is behind
    let verify_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "verify".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(verify_out.exit_code, 1);

    // Seed a snapshot event in the journal so skip/retry validate against known steps.
    let seeded_plan = plan_files::load_plan(
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &plan_path.to_string_lossy(),
    );
    assert!(seeded_plan.is_ok());
    if let Ok(eff) = seeded_plan {
        let deriv = steps::derive_steps(&eff, &snapshot);
        let sroot = state_folder::state_root(&env);
        let files = state_folder::run_files(&sroot, eff.name());
        assert!(journal::append(&files.journal, &orchestrator::snapshot_event(&deriv)).is_ok());
    }

    // Skip + status + retry round-trip through CLI
    let skip_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "skip".to_owned(),
            "octo/consumer~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--reason".to_owned(),
            "upstream broken".to_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(skip_out.exit_code, 0);

    let status_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "status".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(status_out.exit_code, 0);
    assert!(status_out.stdout.contains("skipped"));

    let retry_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "retry".to_owned(),
            "octo/consumer~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(retry_out.exit_code, 0);

    // Direct merge command delegation to git-merge-train
    let effective = nix_flake_bump_cascade::plan_files::load_plan(
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &plan_path.to_string_lossy(),
    );
    assert!(effective.is_ok());
    if let Ok(plan) = effective {
        let mlist = root.join("merge-list.txt");
        let report = root.join("report.md");
        assert!(orchestrator::write_merge_list(&mlist, &[("octo/consumer".to_owned(), 7)]).is_ok());
        let merge_res = orchestrator::run_merge_command(&plan, &mlist, &report);
        assert!(merge_res.is_ok(), "merge command failed: {merge_res:?}");
        let merge_calls = fs::read_to_string(&merge_log).unwrap_or_default();
        assert!(merge_calls.contains("--from"));
        assert!(merge_calls.contains("--report"));
    }
}

#[test]
fn run_git_marshal_sync_passes_explicit_origin_range() {
    let Some(dir) = TempDir::new().ok() else {
        return;
    };
    let root = dir.path();
    let marshal_log = root.join("marshal-args.log");
    let marshal_stub = root.join("git-marshal");
    write_executable(
        &marshal_stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\necho \"created: https://github.com/octo/app/pull/42\"\n",
            marshal_log.display()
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

    let initial_lock = json!({
        "nodes": {
            "root": { "inputs": { "leaf": "leaf" } },
            "leaf": {
                "original": { "type": "github", "owner": "octo", "repo": "leaf" },
                "locked": {
                    "type": "github",
                    "owner": "octo",
                    "repo": "leaf",
                    "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "lastModified": 1_700_000_000,
                    "narHash": "sha256-AAAA"
                }
            }
        },
        "root": "root",
        "version": 7
    });
    assert!(
        fs::write(
            checkout.join("flake.lock"),
            serde_json::to_string_pretty(&initial_lock).unwrap_or_default()
        )
        .is_ok()
    );
    run_git(&checkout, &["add", "flake.lock"]);
    run_git(&checkout, &["commit", "-m", "Initial flake.lock"]);
    run_git(&checkout, &["push", "-u", "origin", "main"]);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    let nix_stub = bin_dir.join("nix");
    write_executable(
        &nix_stub,
        "#!/bin/sh\nsed -i.bak 's/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/g' flake.lock && rm -f flake.lock.bak\n",
    );
    let marshal_stub = bin_dir.join("git-marshal");
    write_executable(
        &marshal_stub,
        "#!/bin/sh\necho \"created: https://github.com/octo/consumer/pull/11\"\n",
    );

    let state_root = root.join("state");
    let files = state_folder::run_files(&state_root, "corrupt-journal");

    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            format!(
                r#"name: corrupt-journal
repositories:
  octo/leaf:
    checkout: {}
    default-branch: main
  octo/consumer:
    checkout: {}
    default-branch: main
check:
  default: "printf 'CORRUPT_NON_JSON_LINE\\n' >> '{}'"
"#,
                leaf_checkout.display(),
                checkout.display(),
                files.journal.display(),
            )
        )
        .is_ok()
    );

    let snapshot = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "flakes": { ".": { "nodes": { "root": {} }, "root": "root", "version": 7 } }
            },
            "octo/consumer": {
                "tip": "cccccccccccccccccccccccccccccccccccccccc",
                "flakes": { ".": initial_lock }
            }
        },
        "compares": [
            {
                "repository": "octo/leaf",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "files": ["src/default.nix"]
            }
        ]
    });

    let effective = plan_files::load_plan(
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &plan_path.to_string_lossy(),
    );
    assert!(effective.is_ok());
    let Ok(plan) = effective else {
        return;
    };

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child_env = BTreeMap::from([("PATH".to_owned(), path_env)]);

    let outcome = orchestrator::run_cascade_with_env(
        &plan,
        &plan_path.to_string_lossy(),
        &snapshot,
        &nix_flake_bump_cascade::convergence::PinMap::default(),
        &state_root,
        false,
        false,
        &marshal_stub.to_string_lossy(),
        &child_env,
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

    let bare = root.join("origin/consumer.git");
    let checkout = root.join("checkouts/consumer");
    let leaf_checkout = root.join("checkouts/leaf");
    assert!(fs::create_dir_all(&bare).is_ok());
    assert!(fs::create_dir_all(&checkout).is_ok());
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&checkout, &["init", "-b", "main"]);
    run_git(&checkout, &["config", "user.name", "Test"]);
    run_git(&checkout, &["config", "user.email", "test@example.com"]);
    run_git(
        &checkout,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );

    let initial_lock = json!({
        "nodes": {
            "root": { "inputs": { "leaf": "leaf" } },
            "leaf": {
                "original": { "type": "github", "owner": "octo", "repo": "leaf" },
                "locked": {
                    "type": "github",
                    "owner": "octo",
                    "repo": "leaf",
                    "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "lastModified": 1_700_000_000,
                    "narHash": "sha256-AAAA"
                }
            }
        },
        "root": "root",
        "version": 7
    });
    assert!(
        fs::write(
            checkout.join("flake.lock"),
            serde_json::to_string_pretty(&initial_lock).unwrap_or_default()
        )
        .is_ok()
    );
    run_git(&checkout, &["add", "flake.lock"]);
    run_git(&checkout, &["commit", "-m", "Initial flake.lock"]);
    run_git(&checkout, &["push", "-u", "origin", "main"]);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());

    // nix stub updates flake.lock and leaves a stray untracked file on the first run
    let nix_marker = root.join("nix-ran-once");
    let nix_stub = bin_dir.join("nix");
    write_executable(
        &nix_stub,
        &format!(
            "#!/bin/sh\nsed -i.bak 's/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/g' flake.lock && rm -f flake.lock.bak\nif [ ! -f \"{}\" ]; then\n  touch \"{}\"\n  echo dirty > stale-artifact.txt\nfi\n",
            nix_marker.display(),
            nix_marker.display(),
        ),
    );

    // git-marshal stub fails on attempt 1 (after commit + push already succeeded) and succeeds on attempt 2
    let pr_marker = root.join("pr-failed-once");
    let marshal_stub = bin_dir.join("git-marshal");
    write_executable(
        &marshal_stub,
        &format!(
            "#!/bin/sh\nif [ ! -f \"{}\" ]; then\n  touch \"{}\"\n  echo \"transient pr failure\" >&2\n  exit 1\nfi\necho \"created: https://github.com/octo/consumer/pull/19\"\n",
            pr_marker.display(),
            pr_marker.display(),
        ),
    );

    // check script fails on attempt 1, then passes on attempts 2 and 3
    let check_marker = root.join("check-failed-once");
    let check_script = root.join("check.sh");
    write_executable(
        &check_script,
        &format!(
            "#!/bin/sh\nif [ ! -f \"{}\" ]; then\n  touch \"{}\"\n  echo \"transient check failure\" >&2\n  exit 1\nfi\nexit 0\n",
            check_marker.display(),
            check_marker.display(),
        ),
    );

    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            format!(
                r#"name: retry-test
repositories:
  octo/leaf:
    checkout: {}
    default-branch: main
  octo/consumer:
    checkout: {}
    default-branch: main
check:
  default: "{}"
"#,
                leaf_checkout.display(),
                checkout.display(),
                check_script.display(),
            )
        )
        .is_ok()
    );

    let snapshot = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "flakes": { ".": { "nodes": { "root": {} }, "root": "root", "version": 7 } }
            },
            "octo/consumer": {
                "tip": "cccccccccccccccccccccccccccccccccccccccc",
                "flakes": { ".": initial_lock }
            }
        },
        "compares": [
            {
                "repository": "octo/leaf",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "files": ["src/default.nix"]
            }
        ]
    });

    let effective = plan_files::load_plan(
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &plan_path.to_string_lossy(),
    );
    assert!(effective.is_ok());
    let Ok(plan) = effective else {
        return;
    };

    let state_home = root.join("state");
    let env = BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]);
    let state_root = state_folder::state_root(&env);
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child_env = BTreeMap::from([("PATH".to_owned(), path_env)]);

    // Attempt 1: fails in `check` after modifying flake.lock and creating stale-artifact.txt
    let first = orchestrator::run_cascade_with_env(
        &plan,
        &plan_path.to_string_lossy(),
        &snapshot,
        &nix_flake_bump_cascade::convergence::PinMap::default(),
        &state_root,
        false,
        false,
        &marshal_stub.to_string_lossy(),
        &child_env,
    );
    assert_eq!(first.exit_code, 10, "stderr: {}", first.stderr);
    let wt_path = root.join("checkouts/consumer.worktrees/retry-test-step-1");
    assert!(wt_path.join("stale-artifact.txt").exists());

    // Retry after `check` failure
    let retry_1 = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "retry".to_owned(),
            "octo/consumer~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(retry_1.exit_code, 0, "stderr: {}", retry_1.stderr);

    // Attempt 2: worktree is cleanly reset, check passes, commit + push succeed, pr fails
    let second = orchestrator::run_cascade_with_env(
        &plan,
        &plan_path.to_string_lossy(),
        &snapshot,
        &nix_flake_bump_cascade::convergence::PinMap::default(),
        &state_root,
        false,
        false,
        &marshal_stub.to_string_lossy(),
        &child_env,
    );
    assert_eq!(second.exit_code, 10, "stderr: {}", second.stderr);
    assert!(
        !wt_path.join("stale-artifact.txt").exists(),
        "stale untracked file from prior attempt must be removed on retry"
    );

    // Retry after `pr` failure (branch already pushed to origin)
    let retry_2 = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "retry".to_owned(),
            "octo/consumer~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(retry_2.exit_code, 0, "stderr: {}", retry_2.stderr);

    // Attempt 3: resets worktree again, commits cleanly, force-with-lease pushes, opens PR #19
    let third = orchestrator::run_cascade_with_env(
        &plan,
        &plan_path.to_string_lossy(),
        &snapshot,
        &nix_flake_bump_cascade::convergence::PinMap::default(),
        &state_root,
        false,
        false,
        &marshal_stub.to_string_lossy(),
        &child_env,
    );
    assert_eq!(third.exit_code, 3, "stderr: {}", third.stderr);
    assert!(third.stdout.contains("opened octo/consumer~1"));

    // Verify exactly 1 commit ahead of origin/main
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
    assert!(
        fs::write(
            &plan_path,
            format!(
                r#"name: guard-test
repositories:
  octo/leaf:
    checkout: {}
    default-branch: main
  octo/consumer:
    checkout: {}
    default-branch: main
"#,
                leaf_checkout.display(),
                consumer_checkout.display(),
            )
        )
        .is_ok()
    );

    let state_home = root.join("state");
    let env = BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]);
    let state_root = state_folder::state_root(&env);
    let files = state_folder::run_files(&state_root, "guard-test");

    // 1. Before any snapshot exists, skip and retry reject with exit code 2 without creating journal.
    let no_snap_skip = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "skip".to_owned(),
            "octo/consumer~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--reason".to_owned(),
            "nope".to_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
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

    // 3. Unknown step IDs are rejected with exit code 2 and leave journal unchanged.
    let bad_skip = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "skip".to_owned(),
            "nonexistent-step".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--reason".to_owned(),
            "typo".to_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(bad_skip.exit_code, 2);
    assert!(bad_skip.stderr.contains("unknown step"));

    let bad_retry = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "retry".to_owned(),
            "nonexistent-step".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(bad_retry.exit_code, 2);
    assert!(bad_retry.stderr.contains("unknown step"));

    // 4. Already-merged steps are rejected with exit code 2 and leave journal unchanged.
    let merged_skip = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "skip".to_owned(),
            "octo/merged-repo~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--reason".to_owned(),
            "already done".to_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(merged_skip.exit_code, 2);
    assert!(merged_skip.stderr.contains("already merged"));

    let merged_retry = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "retry".to_owned(),
            "octo/merged-repo~1".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(merged_retry.exit_code, 2);
    assert!(merged_retry.stderr.contains("already merged"));

    assert_eq!(
        fs::read_to_string(&files.journal).unwrap_or_default(),
        before_journal,
        "rejected skip/retry calls must not modify journal.jsonl"
    );

    // 5. While run.lock is held by an active run, skip and retry fail with exit code 1.
    let lock_res = state_folder::with_run_lock(&files, &plan_path.to_string_lossy(), "run", || {
        let locked_skip = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "skip".to_owned(),
                "octo/consumer~1".to_owned(),
                "--plan".to_owned(),
                plan_path.to_string_lossy().into_owned(),
                "--reason".to_owned(),
                "mid-wave".to_owned(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
            &env,
        );
        let locked_retry = cli::run_with_context(
            &[
                "nix-flake-bump-cascade".to_owned(),
                "retry".to_owned(),
                "octo/consumer~1".to_owned(),
                "--plan".to_owned(),
                plan_path.to_string_lossy().into_owned(),
            ],
            &root.to_string_lossy(),
            &root.to_string_lossy(),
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

    let make_dep_lock = |dep_repo: &str, dep_rev: &str| {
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
    };

    let init_repo = |name: &str, lock_val: &serde_json::Value| {
        let bare = root.join("origin").join(format!("{name}.git"));
        let checkout = root.join("checkouts").join(name);
        assert!(fs::create_dir_all(&bare).is_ok());
        assert!(fs::create_dir_all(&checkout).is_ok());
        run_git(&bare, &["init", "--bare", "-b", "main"]);
        run_git(&checkout, &["init", "-b", "main"]);
        run_git(
            &checkout,
            &["remote", "add", "origin", &bare.to_string_lossy()],
        );
        assert!(
            fs::write(
                checkout.join("flake.lock"),
                serde_json::to_string_pretty(lock_val).unwrap_or_default()
            )
            .is_ok()
        );
        run_git(&checkout, &["add", "flake.lock"]);
        run_git(&checkout, &["commit", "-m", "Initial flake.lock"]);
        run_git(&checkout, &["push", "-u", "origin", "main"]);
        checkout
    };

    let base_lock = json!({ "nodes": { "root": {} }, "root": "root", "version": 7 });
    let lib_a_lock = make_dep_lock("base", "0000000000000000000000000000000000000000");
    let lib_b_lock = make_dep_lock("base", "0000000000000000000000000000000000000000");
    let app_a_lock = make_dep_lock("lib-a", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let app_b_lock = make_dep_lock("lib-b", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

    let base_co = init_repo("base", &base_lock);
    let lib_a_co = init_repo("lib-a", &lib_a_lock);
    let lib_b_co = init_repo("lib-b", &lib_b_lock);
    let app_a_co = init_repo("app-a", &app_a_lock);
    let app_b_co = init_repo("app-b", &app_b_lock);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());

    // Stub `nix` that modifies flake.lock so `git commit` has a real diff.
    let nix_stub = bin_dir.join("nix");
    write_executable(&nix_stub, "#!/bin/sh\nprintf '\\n' >> flake.lock\nexit 0\n");

    // Stub `git-marshal` that returns a unique PR number per repo.
    let marshal_stub = bin_dir.join("git-marshal");
    write_executable(
        &marshal_stub,
        "#!/bin/sh\nrepo=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--repo\" ]; then repo=\"$2\"; shift 2; else shift; fi\ndone\ncase \"$repo\" in\n  *lib-b*) echo \"created: https://github.com/octo/lib-b/pull/11\" ;;\n  *app-b*) echo \"created: https://github.com/octo/app-b/pull/12\" ;;\n  *) echo \"created: https://github.com/$repo/pull/99\" ;;\nesac\n",
    );

    // `octo/lib-a` fails its check; all other repos pass.
    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            format!(
                r#"name: dag-isolation
repositories:
  octo/base:
    checkout: {}
    default-branch: main
  octo/lib-a:
    checkout: {}
    default-branch: main
  octo/lib-b:
    checkout: {}
    default-branch: main
  octo/app-a:
    checkout: {}
    default-branch: main
  octo/app-b:
    checkout: {}
    default-branch: main
check:
  default: "true"
  repositories:
    octo/lib-a: "echo check failed >&2; exit 1"
"#,
                base_co.display(),
                lib_a_co.display(),
                lib_b_co.display(),
                app_a_co.display(),
                app_b_co.display(),
            )
        )
        .is_ok()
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
    assert!(
        fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&snapshot).unwrap_or_default()
        )
        .is_ok()
    );

    let state_home = root.join("state");
    let base_path = std::env::var("PATH").unwrap_or_default();
    let env = BTreeMap::from([
        (
            "XDG_STATE_HOME".to_owned(),
            state_home.to_string_lossy().into_owned(),
        ),
        (
            "GIT_MARSHAL_BIN".to_owned(),
            marshal_stub.to_string_lossy().into_owned(),
        ),
        (
            "PATH".to_owned(),
            format!("{}:{base_path}", bin_dir.display()),
        ),
        ("GITHUB_TOKEN".to_owned(), "test-token".to_owned()),
        ("GIT_AUTHOR_NAME".to_owned(), "Test".to_owned()),
        ("GIT_AUTHOR_EMAIL".to_owned(), "test@example.com".to_owned()),
        ("GIT_COMMITTER_NAME".to_owned(), "Test".to_owned()),
        (
            "GIT_COMMITTER_EMAIL".to_owned(),
            "test@example.com".to_owned(),
        ),
    ]);

    // Wave 1: octo/lib-a~1 fails check, octo/app-a~1 is pruned (blocked), while independent octo/lib-b~1 advances and opens PR #11.
    let wave1 = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "run".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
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

    let wave2 = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "run".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &env,
    );
    assert_eq!(wave2.exit_code, 10, "stderr: {}", wave2.stderr);
    assert!(
        wave2.stdout.contains("opened octo/app-b~1"),
        "expected independent round-2 step octo/app-b~1 to advance; stdout: {}",
        wave2.stdout
    );

    let status_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "status".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
        ],
        &root.to_string_lossy(),
        &root.to_string_lossy(),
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
    let links_dir = root.join("links/octo");
    assert!(fs::create_dir_all(&bare).is_ok());
    assert!(fs::create_dir_all(&real_checkout).is_ok());
    assert!(fs::create_dir_all(&links_dir).is_ok());

    let symlink_checkout = links_dir.join("consumer");
    assert!(std::os::unix::fs::symlink(&real_checkout, &symlink_checkout).is_ok());

    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&real_checkout, &["init", "-b", "main"]);
    run_git(
        &real_checkout,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );

    let initial_lock = json!({
        "nodes": {
            "root": { "inputs": { "leaf": "leaf" } },
            "leaf": {
                "original": { "type": "github", "owner": "octo", "repo": "leaf" },
                "locked": {
                    "type": "github",
                    "owner": "octo",
                    "repo": "leaf",
                    "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "lastModified": 1_700_000_000,
                    "narHash": "sha256-AAAA"
                }
            }
        },
        "root": "root",
        "version": 7
    });
    assert!(
        fs::write(
            real_checkout.join("flake.lock"),
            serde_json::to_string_pretty(&initial_lock).unwrap_or_default()
        )
        .is_ok()
    );
    run_git(&real_checkout, &["add", "flake.lock"]);
    run_git(&real_checkout, &["commit", "-m", "Initial flake.lock"]);
    run_git(&real_checkout, &["push", "-u", "origin", "main"]);

    let bin_dir = root.join("bin");
    assert!(fs::create_dir_all(&bin_dir).is_ok());
    write_executable(
        &bin_dir.join("nix"),
        "#!/bin/sh\n\
         cat > flake.lock <<'EOF'\n\
         {\"nodes\":{\"root\":{\"inputs\":{\"leaf\":\"leaf\"}},\"leaf\":{\"original\":{\"type\":\"github\",\"owner\":\"octo\",\"repo\":\"leaf\"},\"locked\":{\"type\":\"github\",\"owner\":\"octo\",\"repo\":\"leaf\",\"rev\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}}},\"root\":\"root\",\"version\":7}\n\
         EOF\n\
         exit 0\n",
    );
    let marshal_stub = bin_dir.join("git-marshal");
    write_executable(
        &marshal_stub,
        "#!/bin/sh\necho \"https://github.com/octo/consumer/pull/42\"\n",
    );

    let leaf_checkout = repos_root.join("host.example/octo/leaf");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    let plan_yaml = format!(
        "name: placement-test\n\
         worktrees:\n\
         \x20\x20repos-root: {}\n\
         \x20\x20workspaces-root: {}\n\
         repositories:\n\
         \x20\x20octo/leaf:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n\
         \x20\x20octo/consumer:\n\
         \x20\x20\x20\x20checkout: {}\n\
         \x20\x20\x20\x20default-branch: main\n\
         pull-request:\n\
         \x20\x20branch: cascade/{{name}}/{{dirs}}\n\
         check:\n\
         \x20\x20default: \"true\"\n",
        repos_root.display(),
        workspaces_root.display(),
        leaf_checkout.display(),
        symlink_checkout.display(),
    );
    let plan_path = root.join("plan.yaml");
    assert!(fs::write(&plan_path, plan_yaml).is_ok());

    let snapshot = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "flakes": { ".": { "nodes": { "root": {} }, "root": "root", "version": 7 } }
            },
            "octo/consumer": {
                "tip": "cccccccccccccccccccccccccccccccccccccccc",
                "flakes": { ".": initial_lock }
            }
        },
        "compares": [
            {
                "repository": "octo/leaf",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "files": ["src/default.nix"]
            }
        ]
    });

    let effective = plan_files::load_plan(
        &root.to_string_lossy(),
        &root.to_string_lossy(),
        &plan_path.to_string_lossy(),
    );
    assert!(effective.is_ok(), "plan load failed: {effective:?}");
    let Ok(plan) = effective else {
        return;
    };

    let state_home = root.join("state");
    let env = BTreeMap::from([(
        "XDG_STATE_HOME".to_owned(),
        state_home.to_string_lossy().into_owned(),
    )]);
    let state_root = state_folder::state_root(&env);
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let child_env = BTreeMap::from([("PATH".to_owned(), path_env)]);

    let outcome = orchestrator::run_cascade_with_env(
        &plan,
        &plan_path.to_string_lossy(),
        &snapshot,
        &nix_flake_bump_cascade::convergence::PinMap::default(),
        &state_root,
        false,
        false,
        &marshal_stub.to_string_lossy(),
        &child_env,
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
