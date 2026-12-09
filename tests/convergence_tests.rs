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

#[test]
fn agentelegraph_and_agent_plugins_nixpkgs_align_nixpkgs_with_pin_from() {
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let root = tmp.path();
    let target_nixpkgs = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let stale_nixpkgs = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Reference lock (e.g., MyNixOS) pinning NixOS/nixpkgs#nixos-unstable.
    let make_unstable_lock = |nixpkgs_rev: &str, agentelegraph_rev: Option<&str>| {
        let mut nodes = serde_json::Map::new();
        let mut root_inputs = serde_json::Map::new();
        root_inputs.insert("nixpkgs".to_owned(), json!("nixpkgs"));
        nodes.insert(
            "nixpkgs".to_owned(),
            json!({
                "original": {
                    "type": "github",
                    "owner": "NixOS",
                    "repo": "nixpkgs",
                    "ref": "nixos-unstable"
                },
                "locked": {
                    "type": "github",
                    "owner": "NixOS",
                    "repo": "nixpkgs",
                    "rev": nixpkgs_rev
                }
            }),
        );
        if let Some(ag_rev) = agentelegraph_rev {
            root_inputs.insert("agentelegraph".to_owned(), json!("agentelegraph"));
            nodes.insert(
                "agentelegraph".to_owned(),
                json!({
                    "inputs": { "nixpkgs": ["nixpkgs"] },
                    "original": {
                        "type": "github",
                        "owner": "nhooey",
                        "repo": "agentelegraph"
                    },
                    "locked": {
                        "type": "github",
                        "owner": "nhooey",
                        "repo": "agentelegraph",
                        "rev": ag_rev
                    }
                }),
            );
        }
        nodes.insert("root".to_owned(), json!({ "inputs": root_inputs }));
        json!({
            "root": "root",
            "nodes": nodes,
            "version": 7
        })
    };

    let ref_lock = root.join("mynixos-flake.lock");
    assert!(
        fs::write(
            &ref_lock,
            serde_json::to_string_pretty(&make_unstable_lock(target_nixpkgs, None))
                .unwrap_or_default()
        )
        .is_ok()
    );

    let ag_dir = root.join("agentelegraph");
    let apn_dir = root.join("agent-plugins-nixpkgs");
    assert!(fs::create_dir_all(&ag_dir).is_ok());
    assert!(fs::create_dir_all(&apn_dir).is_ok());

    let ag_lock = make_unstable_lock(stale_nixpkgs, None);
    let apn_lock = make_unstable_lock(stale_nixpkgs, Some("ag0"));
    assert!(
        fs::write(
            ag_dir.join("flake.lock"),
            serde_json::to_string_pretty(&ag_lock).unwrap_or_default()
        )
        .is_ok()
    );
    assert!(
        fs::write(
            apn_dir.join("flake.lock"),
            serde_json::to_string_pretty(&apn_lock).unwrap_or_default()
        )
        .is_ok()
    );

    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            concat!(
                "name: agentelegraph-cascade\n",
                "ignore-paths: [skills-devshell]\n",
                "repositories:\n",
                "  nhooey/agentelegraph:\n",
                "    checkout: ./agentelegraph\n",
                "    default-branch: master\n",
                "  nhooey/agent-plugins-nixpkgs:\n",
                "    checkout: ./agent-plugins-nixpkgs\n",
                "    default-branch: master\n",
            )
        )
        .is_ok()
    );

    let snapshot_path = root.join("snapshot.json");
    let snapshot = json!({
        "repositories": {
            "nhooey/agentelegraph": {
                "tip": "ag1",
                "flakes": { ".": ag_lock }
            },
            "nhooey/agent-plugins-nixpkgs": {
                "tip": "apn0",
                "flakes": { ".": apn_lock }
            }
        },
        "compares": [
            {
                "repository": "nhooey/agentelegraph",
                "base": "ag0",
                "head": "ag1",
                "files": ["src/main.rs"]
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

    let cwd = root.to_string_lossy().into_owned();
    let env = BTreeMap::new();

    // Plan with --pin-from orders agentelegraph (Round 1: nixpkgs) before agent-plugins-nixpkgs (Round 2: agentelegraph + nixpkgs).
    let plan_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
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
    assert_eq!(steps.len(), 2, "stdout: {}", plan_out.stdout);
    assert_eq!(
        steps[0].get("id").and_then(Value::as_str),
        Some("nhooey/agentelegraph~1")
    );
    assert_eq!(steps[0].get("round").and_then(Value::as_u64), Some(1));
    assert_eq!(steps[0].get("inputs"), Some(&json!(["nixpkgs"])));

    assert_eq!(
        steps[1].get("id").and_then(Value::as_str),
        Some("nhooey/agent-plugins-nixpkgs~1")
    );
    assert_eq!(steps[1].get("round").and_then(Value::as_u64), Some(2));
    assert_eq!(
        steps[1].get("needs"),
        Some(&json!(["nhooey/agentelegraph~1"]))
    );
    assert_eq!(
        steps[1].get("inputs"),
        Some(&json!(["agentelegraph", "nixpkgs"]))
    );

    // Audit detects nixpkgs drift in both repos, then passes once aligned to the reference lock.
    let drift_out = cli::run_with_context(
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
    assert_eq!(drift_out.exit_code, 1, "stderr: {}", drift_out.stderr);
    let report: Value = serde_json::from_str(&drift_out.stdout).unwrap_or(Value::Null);
    assert_eq!(
        report.get("drift").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );

    assert!(
        fs::write(
            ag_dir.join("flake.lock"),
            serde_json::to_string_pretty(&make_unstable_lock(target_nixpkgs, None))
                .unwrap_or_default()
        )
        .is_ok()
    );
    assert!(
        fs::write(
            apn_dir.join("flake.lock"),
            serde_json::to_string_pretty(&make_unstable_lock(target_nixpkgs, Some("ag1")))
                .unwrap_or_default()
        )
        .is_ok()
    );
    let clean_out = cli::run_with_context(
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
    assert_eq!(clean_out.exit_code, 0, "stderr: {}", clean_out.stderr);
    assert!(clean_out.stdout.contains("all green (2 flakes checked)"));
}
