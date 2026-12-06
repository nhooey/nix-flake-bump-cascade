//! Integration tests for reference-lock pinning (`--pin-from`, `--pin`),
//! multi-flake root + `skills-devshell` bundling, and `audit`.

use std::collections::BTreeMap;
use std::fs;

use nix_flake_bump_cascade::cli;
use serde_json::{Value, json};

fn make_lock(nixpkgs_rev: &str, extra_duplicate_rev: Option<&str>) -> Value {
    if let Some(dup_rev) = extra_duplicate_rev {
        json!({
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs",
                        "helper": "helper"
                    }
                },
                "nixpkgs": {
                    "original": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "ref": "nixpkgs-unstable"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "rev": nixpkgs_rev
                    }
                },
                "helper": {
                    "inputs": { "nixpkgs": "nixpkgs_2" },
                    "original": {
                        "type": "github",
                        "owner": "octo",
                        "repo": "helper"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "octo",
                        "repo": "helper",
                        "rev": "1111111111111111111111111111111111111111"
                    }
                },
                "nixpkgs_2": {
                    "original": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "ref": "nixpkgs-unstable"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "rev": dup_rev
                    }
                }
            }
        })
    } else {
        json!({
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs"
                    }
                },
                "nixpkgs": {
                    "original": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "ref": "nixpkgs-unstable"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "rev": nixpkgs_rev
                    }
                }
            }
        })
    }
}

#[test]
fn plan_and_verify_with_pin_from_bundle_root_and_skills_devshell() {
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let root = tmp.path();
    let target_rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let stale_rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let ref_lock = root.join("reference-flake.lock");
    assert!(
        fs::write(
            &ref_lock,
            serde_json::to_string_pretty(&make_lock(target_rev, None)).unwrap_or_default()
        )
        .is_ok()
    );

    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            concat!(
                "name: converge-test\n",
                "repositories:\n",
                "  octo/app:\n",
                "    checkout: ./app\n",
                "    default-branch: main\n",
                "ignore-paths: [skills-devshell]\n",
            )
        )
        .is_ok()
    );

    let snapshot_stale = root.join("snapshot-stale.json");
    assert!(
        fs::write(
            &snapshot_stale,
            serde_json::to_string_pretty(&json!({
                "repositories": {
                    "octo/app": {
                        "tip": "9999999999999999999999999999999999999999",
                        "flakes": {
                            ".": make_lock(stale_rev, None),
                            "skills-devshell": make_lock(stale_rev, None)
                        }
                    }
                }
            }))
            .unwrap_or_default()
        )
        .is_ok()
    );

    let cwd = root.to_string_lossy().into_owned();
    let env = BTreeMap::new();

    // `plan --pin-from` should produce one bundled step covering both "." and "skills-devshell"
    let plan_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_stale.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    let parsed: Value = serde_json::from_str(&plan_out.stdout).unwrap_or(Value::Null);
    let steps = parsed
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].get("dirs"), Some(&json!([".", "skills-devshell"])));
    assert_eq!(steps[0].get("inputs"), Some(&json!(["nixpkgs"])));

    // `verify --pin-from` on stale snapshot exits 1
    let verify_stale = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "verify".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_stale.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(verify_stale.exit_code, 1);

    // `verify --pin-from` on converged snapshot exits 0 ("all green")
    let snapshot_clean = root.join("snapshot-clean.json");
    assert!(
        fs::write(
            &snapshot_clean,
            serde_json::to_string_pretty(&json!({
                "repositories": {
                    "octo/app": {
                        "tip": "9999999999999999999999999999999999999999",
                        "flakes": {
                            ".": make_lock(target_rev, None),
                            "skills-devshell": make_lock(target_rev, None)
                        }
                    }
                }
            }))
            .unwrap_or_default()
        )
        .is_ok()
    );
    let verify_clean = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "verify".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_clean.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(verify_clean.exit_code, 0, "stderr: {}", verify_clean.stderr);
    assert_eq!(verify_clean.stdout.trim(), "all green");
}

#[test]
fn audit_scans_plan_checkouts_for_duplicates_and_drift() {
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let root = tmp.path();
    let target_rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let stale_rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let ref_lock = root.join("mynixos-flake.lock");
    assert!(
        fs::write(
            &ref_lock,
            serde_json::to_string_pretty(&make_lock(target_rev, None)).unwrap_or_default()
        )
        .is_ok()
    );

    let app_dir = root.join("app");
    let devshell_dir = app_dir.join("skills-devshell");
    assert!(fs::create_dir_all(&devshell_dir).is_ok());

    // Root lock has a duplicate nixpkgs_2 node (missing follows) and drift;
    // skills-devshell lock is clean and converged.
    assert!(
        fs::write(
            app_dir.join("flake.lock"),
            serde_json::to_string_pretty(&make_lock(target_rev, Some(stale_rev)))
                .unwrap_or_default()
        )
        .is_ok()
    );
    assert!(
        fs::write(
            devshell_dir.join("flake.lock"),
            serde_json::to_string_pretty(&make_lock(target_rev, None)).unwrap_or_default()
        )
        .is_ok()
    );

    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            concat!(
                "name: audit-test\n",
                "repositories:\n",
                "  octo/app:\n",
                "    checkout: ./app\n",
                "    default-branch: main\n",
            )
        )
        .is_ok()
    );

    let cwd = root.to_string_lossy().into_owned();
    let env = BTreeMap::new();

    let out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "audit".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(out.exit_code, 1, "stderr: {}", out.stderr);
    let report: Value = serde_json::from_str(&out.stdout).unwrap_or(Value::Null);
    assert_eq!(report.get("flakes_checked"), Some(&json!(2)));
    assert_eq!(
        report
            .get("duplicates")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(
        report.get("drift").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );

    // Fix root lock and re-audit -> exits 0 ("all green")
    assert!(
        fs::write(
            app_dir.join("flake.lock"),
            serde_json::to_string_pretty(&make_lock(target_rev, None)).unwrap_or_default()
        )
        .is_ok()
    );
    let clean = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "audit".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(clean.exit_code, 0, "stderr: {}", clean.stderr);
    assert!(clean.stdout.contains("all green (2 flakes checked)"));
}
