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

#[test]
fn two_lane_cascades_isolate_first_party_and_external_bumps() {
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let root = tmp.path();
    let target_nixpkgs = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let stale_nixpkgs = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let ref_lock = root.join("ref-flake.lock");
    assert!(
        fs::write(
            &ref_lock,
            serde_json::to_string_pretty(&make_lock(target_nixpkgs, None)).unwrap_or_default()
        )
        .is_ok()
    );

    let lib_lock = make_lock(stale_nixpkgs, None);
    let app_lock = json!({
        "root": "root",
        "nodes": {
            "root": {
                "inputs": {
                    "nixpkgs": "nixpkgs",
                    "lib": "lib"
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
                    "rev": stale_nixpkgs
                }
            },
            "lib": {
                "original": {
                    "type": "github",
                    "owner": "octo",
                    "repo": "lib"
                },
                "locked": {
                    "type": "github",
                    "owner": "octo",
                    "repo": "lib",
                    "rev": "1111111111111111111111111111111111111111"
                }
            }
        },
        "version": 7
    });

    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            concat!(
                "name: two-lane\n",
                "repositories:\n",
                "  octo/lib:\n",
                "    checkout: ./lib\n",
                "    default-branch: main\n",
                "  octo/app:\n",
                "    checkout: ./app\n",
                "    default-branch: main\n",
            )
        )
        .is_ok()
    );

    let snapshot_path = root.join("snapshot.json");
    let snapshot = json!({
        "repositories": {
            "octo/lib": {
                "tip": "2222222222222222222222222222222222222222",
                "flakes": { ".": lib_lock }
            },
            "octo/app": {
                "tip": "3333333333333333333333333333333333333333",
                "flakes": { ".": app_lock }
            }
        },
        "compares": [
            {
                "repository": "octo/lib",
                "base": "1111111111111111111111111111111111111111",
                "head": "2222222222222222222222222222222222222222",
                "files": ["lib/default.nix"]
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

    // 1. `--lane first-party` freezes external nixpkgs even when `--pin-from` is passed.
    let fp_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
            "--lane".to_owned(),
            "first-party".to_owned(),
            "--json".to_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(fp_out.exit_code, 0, "stderr: {}", fp_out.stderr);
    let fp_parsed: Value = serde_json::from_str(&fp_out.stdout).unwrap_or(Value::Null);
    let fp_steps = fp_parsed
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(fp_steps.len(), 1);
    assert_eq!(
        fp_steps[0].get("id").and_then(Value::as_str),
        Some("octo/app~1")
    );
    assert_eq!(fp_steps[0].get("inputs"), Some(&json!(["lib"])));

    // 2. `--lane external --pin-from` fans out external pins while freezing first-party `lib`.
    let ext_pin_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
            "--lane".to_owned(),
            "external".to_owned(),
            "--json".to_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(ext_pin_out.exit_code, 0, "stderr: {}", ext_pin_out.stderr);
    let ext_parsed: Value = serde_json::from_str(&ext_pin_out.stdout).unwrap_or(Value::Null);
    let ext_steps = ext_parsed
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(ext_steps.len(), 2);
    for step in &ext_steps {
        assert_eq!(step.get("round").and_then(Value::as_u64), Some(1));
        assert_eq!(step.get("inputs"), Some(&json!(["nixpkgs"])));
        assert_eq!(step.get("needs"), Some(&json!([])));
    }

    // 3. `--lane external` without `--pin-from` targets direct external inputs to refresh.
    let ext_refresh_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snapshot_path.to_string_lossy().into_owned(),
            "--lane".to_owned(),
            "external".to_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(
        ext_refresh_out.exit_code, 0,
        "stderr: {}",
        ext_refresh_out.stderr
    );
    assert!(ext_refresh_out.stdout.contains("→ latest (external)"));
    assert!(!ext_refresh_out.stdout.contains("from octo/lib"));
}

#[test]
fn audit_allows_crane_pins_via_plan_config_and_cli_flag() {
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let root = tmp.path();
    let target_nixpkgs = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let crane_nixpkgs = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let ref_crane = "cccccccccccccccccccccccccccccccccccccccc";
    let pinned_crane = "dddddddddddddddddddddddddddddddddddddddd";

    let ref_lock = root.join("ref.lock");
    let ref_lock_json = json!({
        "root": "root",
        "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs", "crane": "crane" } },
            "nixpkgs": {
                "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": target_nixpkgs }
            },
            "crane": {
                "original": { "type": "github", "owner": "ipetkov", "repo": "crane" },
                "locked": { "type": "github", "owner": "ipetkov", "repo": "crane", "rev": ref_crane }
            }
        }
    });
    assert!(
        fs::write(
            &ref_lock,
            serde_json::to_string_pretty(&ref_lock_json).unwrap_or_default()
        )
        .is_ok()
    );

    let app_dir = root.join("rust-app");
    assert!(fs::create_dir_all(&app_dir).is_ok());
    let app_lock_json = json!({
        "root": "root",
        "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs", "crane": "crane" } },
            "nixpkgs": {
                "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": target_nixpkgs }
            },
            "crane": {
                "inputs": { "nixpkgs": "nixpkgs_2" },
                "original": { "type": "github", "owner": "ipetkov", "repo": "crane" },
                "locked": { "type": "github", "owner": "ipetkov", "repo": "crane", "rev": pinned_crane }
            },
            "nixpkgs_2": {
                "original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "ref": "nixpkgs-unstable" },
                "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": crane_nixpkgs }
            }
        }
    });
    assert!(
        fs::write(
            app_dir.join("flake.lock"),
            serde_json::to_string_pretty(&app_lock_json).unwrap_or_default()
        )
        .is_ok()
    );

    let plain_plan = root.join("plan-plain.yaml");
    assert!(
        fs::write(
            &plain_plan,
            concat!(
                "name: crane-audit\n",
                "repositories:\n",
                "  octo/rust-app:\n",
                "    checkout: ./rust-app\n",
                "    default-branch: main\n",
            )
        )
        .is_ok()
    );

    let allow_plan = root.join("plan-allow.yaml");
    assert!(
        fs::write(
            &allow_plan,
            concat!(
                "name: crane-audit\n",
                "repositories:\n",
                "  octo/rust-app:\n",
                "    checkout: ./rust-app\n",
                "    default-branch: main\n",
                "audit:\n",
                "  allow-inputs:\n",
                "    - repository: octo/rust-app\n",
                "      input: ipetkov/crane\n",
                "      reason: Crane buildDepsOnly cache alignment\n",
                "    - repository: octo/rust-app\n",
                "      node: nixpkgs_2\n",
                "      input: NixOS/nixpkgs\n",
                "      reason: Crane buildDepsOnly cache alignment\n",
            )
        )
        .is_ok()
    );

    let cwd = root.to_string_lossy().into_owned();
    let env = BTreeMap::new();

    // Without allowlist -> fails with duplicate + drift.
    let fail_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "audit".to_owned(),
            "--plan".to_owned(),
            plain_plan.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(fail_out.exit_code, 1);

    // With declarative plan `audit.allow-inputs` -> passes cleanly with zero false positives.
    let plan_ok = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "audit".to_owned(),
            "--plan".to_owned(),
            allow_plan.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(plan_ok.exit_code, 0, "stderr: {}", plan_ok.stderr);
    assert!(
        plan_ok
            .stdout
            .contains("all green (1 flakes checked, 2 allowlisted)")
    );

    // With CLI `--allow-input` flags -> passes cleanly with zero false positives.
    let cli_ok = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "audit".to_owned(),
            "--plan".to_owned(),
            plain_plan.to_string_lossy().into_owned(),
            "--pin-from".to_owned(),
            ref_lock.to_string_lossy().into_owned(),
            "--allow-input".to_owned(),
            "crane".to_owned(),
            "--allow-input".to_owned(),
            "octo/rust-app:node=nixpkgs_2".to_owned(),
        ],
        &cwd,
        &cwd,
        &env,
    );
    assert_eq!(cli_ok.exit_code, 0, "stderr: {}", cli_ok.stderr);
    assert!(
        cli_ok
            .stdout
            .contains("all green (1 flakes checked, 2 allowlisted)")
    );
}

#[test]
fn extra_locks_discovered_alongside_root_and_dev_in_plan_verify_and_audit() {
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let root = tmp.path();
    let target_rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let stale_rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let ref_lock = root.join("ref.lock");
    assert!(
        fs::write(
            &ref_lock,
            serde_json::to_string_pretty(&make_lock(target_rev, None)).unwrap_or_default()
        )
        .is_ok()
    );

    let app_dir = root.join("app");
    let dev_dir = app_dir.join("dev");
    let extra_dir = app_dir.join("templates/rust");
    assert!(fs::create_dir_all(&dev_dir).is_ok());
    assert!(fs::create_dir_all(&extra_dir).is_ok());

    for (dir, rev) in [
        (&app_dir, target_rev),
        (&dev_dir, target_rev),
        (&extra_dir, stale_rev),
    ] {
        assert!(
            fs::write(
                dir.join("flake.lock"),
                serde_json::to_string_pretty(&make_lock(rev, None)).unwrap_or_default()
            )
            .is_ok()
        );
    }

    // Explicit `flakes.default: [".", "dev"]` plus repo-level `extra-locks: [templates/rust/flake.lock]`.
    let plan_path = root.join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            concat!(
                "name: extra-locks-test\n",
                "flakes:\n",
                "  default: [\".\", dev]\n",
                "repositories:\n",
                "  octo/app:\n",
                "    checkout: ./app\n",
                "    default-branch: main\n",
                "    extra-locks:\n",
                "      - templates/rust/flake.lock\n",
            )
        )
        .is_ok()
    );

    let snapshot_path = root.join("snapshot.json");
    assert!(
        fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&json!({
                "repositories": {
                    "octo/app": {
                        "tip": "9999999999999999999999999999999999999999",
                        "flakes": {
                            ".": make_lock(target_rev, None),
                            "dev": make_lock(target_rev, None),
                            "templates/rust": make_lock(stale_rev, None)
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

    // `plan --pin-from` picks up `templates/rust` via `extra-locks`.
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
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].get("dirs"), Some(&json!(["templates/rust"])));

    // `audit` checks all 3 locks (".", "dev", "templates/rust") and flags drift in "templates/rust".
    let audit_out = cli::run_with_context(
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
    assert_eq!(audit_out.exit_code, 1, "stderr: {}", audit_out.stderr);
    let audit_report: Value = serde_json::from_str(&audit_out.stdout).unwrap_or(Value::Null);
    assert_eq!(audit_report.get("flakes_checked"), Some(&json!(3)));
    assert_eq!(
        audit_report
            .get("drift")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|d| d.get("dir"))
            .and_then(Value::as_str),
        Some("templates/rust")
    );
}
