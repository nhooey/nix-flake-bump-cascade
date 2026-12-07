use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use nix_flake_bump_cascade::cli;
use nix_flake_bump_cascade::orchestrator;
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
