//! Integration tests for reference-lock pinning (`--pin-from`, `--pin`),
//! multi-flake root + `skills-devshell` bundling, and `audit`.

mod common;
#[path = "common/json.rs"]
mod json_fixture;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nix_flake_bump_cascade::cli::CliOutput;
use serde_json::{Value, json};

const CONVERGE_PLAN_YAML: &str = include_str!("fixtures/convergence/converge-plan.yaml");
const AUDIT_PLAN_YAML: &str = include_str!("fixtures/convergence/audit-plan.yaml");
const AGENTELEGRAPH_PLAN_YAML: &str =
    include_str!("fixtures/convergence/agentelegraph-cascade-plan.yaml");
const TWO_LANE_PLAN_YAML: &str = include_str!("fixtures/convergence/two-lane-plan.yaml");
const CRANE_PLAIN_PLAN_YAML: &str =
    include_str!("fixtures/convergence/crane-audit-plain-plan.yaml");
const CRANE_ALLOW_PLAN_YAML: &str =
    include_str!("fixtures/convergence/crane-audit-allow-plan.yaml");
const EXTRA_LOCKS_PLAN_YAML: &str = include_str!("fixtures/convergence/extra-locks-plan.yaml");

fn nixpkgs_node(ref_name: &str, rev: &str) -> Value {
    json!({
        "original": {
            "type": "github",
            "owner": "NixOS",
            "repo": "nixpkgs",
            "ref": ref_name
        },
        "locked": {
            "type": "github",
            "owner": "NixOS",
            "repo": "nixpkgs",
            "rev": rev
        }
    })
}

fn github_input_node(owner: &str, repo: &str, rev: &str, inputs: Option<Value>) -> Value {
    let mut node = json!({
        "original": { "type": "github", "owner": owner, "repo": repo },
        "locked": { "type": "github", "owner": owner, "repo": repo, "rev": rev }
    });
    if let (Some(inp), Some(obj)) = (inputs, node.as_object_mut()) {
        obj.insert("inputs".to_owned(), inp);
    }
    node
}

fn make_lock(nixpkgs_rev: &str, extra_duplicate_rev: Option<&str>) -> Value {
    let mut nodes = serde_json::Map::new();
    let mut root_inputs = serde_json::Map::new();
    root_inputs.insert("nixpkgs".to_owned(), json!("nixpkgs"));
    nodes.insert(
        "nixpkgs".to_owned(),
        nixpkgs_node("nixpkgs-unstable", nixpkgs_rev),
    );
    if let Some(dup_rev) = extra_duplicate_rev {
        root_inputs.insert("helper".to_owned(), json!("helper"));
        nodes.insert(
            "helper".to_owned(),
            github_input_node(
                "octo",
                "helper",
                "1111111111111111111111111111111111111111",
                Some(json!({ "nixpkgs": "nixpkgs_2" })),
            ),
        );
        nodes.insert(
            "nixpkgs_2".to_owned(),
            nixpkgs_node("nixpkgs-unstable", dup_rev),
        );
    }
    nodes.insert("root".to_owned(), json!({ "inputs": root_inputs }));
    json!({ "root": "root", "nodes": nodes })
}

fn make_unstable_lock(nixpkgs_rev: &str, agentelegraph_rev: Option<&str>) -> Value {
    let mut nodes = serde_json::Map::new();
    let mut root_inputs = serde_json::Map::new();
    root_inputs.insert("nixpkgs".to_owned(), json!("nixpkgs"));
    nodes.insert(
        "nixpkgs".to_owned(),
        nixpkgs_node("nixos-unstable", nixpkgs_rev),
    );
    if let Some(ag_rev) = agentelegraph_rev {
        root_inputs.insert("agentelegraph".to_owned(), json!("agentelegraph"));
        nodes.insert(
            "agentelegraph".to_owned(),
            github_input_node(
                "nhooey",
                "agentelegraph",
                ag_rev,
                Some(json!({ "nixpkgs": ["nixpkgs"] })),
            ),
        );
    }
    nodes.insert("root".to_owned(), json!({ "inputs": root_inputs }));
    json!({ "root": "root", "nodes": nodes, "version": 7 })
}

fn make_crane_lock(nixpkgs_rev: &str, crane_rev: &str, crane_nixpkgs: Option<&str>) -> Value {
    let mut nodes = serde_json::Map::new();
    nodes.insert(
        "root".to_owned(),
        json!({ "inputs": { "nixpkgs": "nixpkgs", "crane": "crane" } }),
    );
    nodes.insert(
        "nixpkgs".to_owned(),
        nixpkgs_node("nixpkgs-unstable", nixpkgs_rev),
    );
    let crane_inputs = crane_nixpkgs.map(|_| json!({ "nixpkgs": "nixpkgs_2" }));
    nodes.insert(
        "crane".to_owned(),
        github_input_node("ipetkov", "crane", crane_rev, crane_inputs),
    );
    if let Some(dup_rev) = crane_nixpkgs {
        nodes.insert(
            "nixpkgs_2".to_owned(),
            nixpkgs_node("nixpkgs-unstable", dup_rev),
        );
    }
    json!({ "root": "root", "nodes": nodes })
}

fn run_plan_cli(
    root: &Path,
    subcommand: &str,
    plan_path: &Path,
    snapshot_path: Option<&Path>,
    pin_from: Option<&Path>,
    extra: &[&str],
) -> CliOutput {
    let plan_str = plan_path.to_string_lossy().into_owned();
    let snap_str = snapshot_path.map(|p| p.to_string_lossy().into_owned());
    let pin_str = pin_from.map(|p| p.to_string_lossy().into_owned());
    let mut args: Vec<&str> = vec![subcommand, "--plan", &plan_str];
    if let Some(ref s) = snap_str {
        args.extend(["--snapshot", s.as_str()]);
    }
    if let Some(ref p) = pin_str {
        args.extend(["--pin-from", p.as_str()]);
    }
    args.extend_from_slice(extra);
    common::run_cli(&args, root, root, &BTreeMap::new())
}

fn parse_steps(stdout: &str) -> Vec<Value> {
    let parsed: Value = serde_json::from_str(stdout).unwrap_or(Value::Null);
    parsed
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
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
    json_fixture::write_json(&ref_lock, &make_lock(target_rev, None));

    let plan_path = root.join("plan.yaml");
    common::write_text(&plan_path, CONVERGE_PLAN_YAML);

    let snapshot_stale = root.join("snapshot-stale.json");
    json_fixture::write_json(
        &snapshot_stale,
        &json!({
            "repositories": {
                "octo/app": {
                    "tip": "9999999999999999999999999999999999999999",
                    "flakes": {
                        ".": make_lock(stale_rev, None),
                        "skills-devshell": make_lock(stale_rev, None)
                    }
                }
            }
        }),
    );

    // `plan --pin-from` produces one bundled step covering both "." and "skills-devshell".
    let plan_out = run_plan_cli(
        root,
        "plan",
        &plan_path,
        Some(&snapshot_stale),
        Some(&ref_lock),
        &["--json"],
    );
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    let steps = parse_steps(&plan_out.stdout);
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].get("dirs"), Some(&json!([".", "skills-devshell"])));
    assert_eq!(steps[0].get("inputs"), Some(&json!(["nixpkgs"])));

    // `verify --pin-from` on stale snapshot exits 1.
    let verify_stale = run_plan_cli(
        root,
        "verify",
        &plan_path,
        Some(&snapshot_stale),
        Some(&ref_lock),
        &[],
    );
    assert_eq!(verify_stale.exit_code, 1);

    // `verify --pin-from` on converged snapshot exits 0 ("all green").
    let snapshot_clean = root.join("snapshot-clean.json");
    json_fixture::write_json(
        &snapshot_clean,
        &json!({
            "repositories": {
                "octo/app": {
                    "tip": "9999999999999999999999999999999999999999",
                    "flakes": {
                        ".": make_lock(target_rev, None),
                        "skills-devshell": make_lock(target_rev, None)
                    }
                }
            }
        }),
    );
    let verify_clean = run_plan_cli(
        root,
        "verify",
        &plan_path,
        Some(&snapshot_clean),
        Some(&ref_lock),
        &[],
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
    json_fixture::write_json(&ref_lock, &make_lock(target_rev, None));

    let app_dir = root.join("app");
    let devshell_dir = app_dir.join("skills-devshell");
    assert!(fs::create_dir_all(&devshell_dir).is_ok());

    json_fixture::write_json(
        &app_dir.join("flake.lock"),
        &make_lock(target_rev, Some(stale_rev)),
    );
    json_fixture::write_json(
        &devshell_dir.join("flake.lock"),
        &make_lock(target_rev, None),
    );

    let plan_path = root.join("plan.yaml");
    common::write_text(&plan_path, AUDIT_PLAN_YAML);

    let out = run_plan_cli(
        root,
        "audit",
        &plan_path,
        None,
        Some(&ref_lock),
        &["--json"],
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

    // Fix root lock and re-audit -> exits 0 ("all green").
    json_fixture::write_json(&app_dir.join("flake.lock"), &make_lock(target_rev, None));
    let clean = run_plan_cli(root, "audit", &plan_path, None, Some(&ref_lock), &[]);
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

    let ref_lock = root.join("mynixos-flake.lock");
    json_fixture::write_json(&ref_lock, &make_unstable_lock(target_nixpkgs, None));

    let ag_dir = root.join("agentelegraph");
    let apn_dir = root.join("agent-plugins-nixpkgs");
    assert!(fs::create_dir_all(&ag_dir).is_ok());
    assert!(fs::create_dir_all(&apn_dir).is_ok());

    let ag_lock = make_unstable_lock(stale_nixpkgs, None);
    let apn_lock = make_unstable_lock(stale_nixpkgs, Some("ag0"));
    json_fixture::write_json(&ag_dir.join("flake.lock"), &ag_lock);
    json_fixture::write_json(&apn_dir.join("flake.lock"), &apn_lock);

    let plan_path = root.join("plan.yaml");
    common::write_text(&plan_path, AGENTELEGRAPH_PLAN_YAML);

    let snapshot_path = root.join("snapshot.json");
    json_fixture::write_json(
        &snapshot_path,
        &json!({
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
        }),
    );

    let plan_out = run_plan_cli(
        root,
        "plan",
        &plan_path,
        Some(&snapshot_path),
        Some(&ref_lock),
        &["--json"],
    );
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    let steps = parse_steps(&plan_out.stdout);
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

    let drift_out = run_plan_cli(
        root,
        "audit",
        &plan_path,
        None,
        Some(&ref_lock),
        &["--json"],
    );
    assert_eq!(drift_out.exit_code, 1, "stderr: {}", drift_out.stderr);
    let report: Value = serde_json::from_str(&drift_out.stdout).unwrap_or(Value::Null);
    assert_eq!(
        report.get("drift").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );

    json_fixture::write_json(
        &ag_dir.join("flake.lock"),
        &make_unstable_lock(target_nixpkgs, None),
    );
    json_fixture::write_json(
        &apn_dir.join("flake.lock"),
        &make_unstable_lock(target_nixpkgs, Some("ag1")),
    );
    let clean_out = run_plan_cli(root, "audit", &plan_path, None, Some(&ref_lock), &[]);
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
    json_fixture::write_json(&ref_lock, &make_lock(target_nixpkgs, None));

    let lib_lock = make_lock(stale_nixpkgs, None);
    let app_lock = json!({
        "root": "root",
        "nodes": {
            "root": { "inputs": { "nixpkgs": "nixpkgs", "lib": "lib" } },
            "nixpkgs": nixpkgs_node("nixpkgs-unstable", stale_nixpkgs),
            "lib": github_input_node("octo", "lib", "1111111111111111111111111111111111111111", None)
        },
        "version": 7
    });

    let plan_path = root.join("plan.yaml");
    common::write_text(&plan_path, TWO_LANE_PLAN_YAML);

    let snapshot_path = root.join("snapshot.json");
    json_fixture::write_json(
        &snapshot_path,
        &json!({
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
        }),
    );

    // 1. `--lane first-party` freezes external nixpkgs even when `--pin-from` is passed.
    let fp_out = run_plan_cli(
        root,
        "plan",
        &plan_path,
        Some(&snapshot_path),
        Some(&ref_lock),
        &["--lane", "first-party", "--json"],
    );
    assert_eq!(fp_out.exit_code, 0, "stderr: {}", fp_out.stderr);
    let fp_steps = parse_steps(&fp_out.stdout);
    assert_eq!(fp_steps.len(), 1);
    assert_eq!(
        fp_steps[0].get("id").and_then(Value::as_str),
        Some("octo/app~1")
    );
    assert_eq!(fp_steps[0].get("inputs"), Some(&json!(["lib"])));

    // 2. `--lane external --pin-from` fans out external pins while freezing first-party `lib`.
    let ext_pin_out = run_plan_cli(
        root,
        "plan",
        &plan_path,
        Some(&snapshot_path),
        Some(&ref_lock),
        &["--lane", "external", "--json"],
    );
    assert_eq!(ext_pin_out.exit_code, 0, "stderr: {}", ext_pin_out.stderr);
    let ext_steps = parse_steps(&ext_pin_out.stdout);
    assert_eq!(ext_steps.len(), 2);
    for step in &ext_steps {
        assert_eq!(step.get("round").and_then(Value::as_u64), Some(1));
        assert_eq!(step.get("inputs"), Some(&json!(["nixpkgs"])));
        assert_eq!(step.get("needs"), Some(&json!([])));
    }

    // 3. `--lane external` without `--pin-from` targets direct external inputs to refresh.
    let ext_refresh_out = run_plan_cli(
        root,
        "plan",
        &plan_path,
        Some(&snapshot_path),
        None,
        &["--lane", "external"],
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
    json_fixture::write_json(&ref_lock, &make_crane_lock(target_nixpkgs, ref_crane, None));

    let app_dir = root.join("rust-app");
    assert!(fs::create_dir_all(&app_dir).is_ok());
    json_fixture::write_json(
        &app_dir.join("flake.lock"),
        &make_crane_lock(target_nixpkgs, pinned_crane, Some(crane_nixpkgs)),
    );

    let plain_plan = root.join("plan-plain.yaml");
    common::write_text(&plain_plan, CRANE_PLAIN_PLAN_YAML);

    let allow_plan = root.join("plan-allow.yaml");
    common::write_text(&allow_plan, CRANE_ALLOW_PLAN_YAML);

    let fail_out = run_plan_cli(root, "audit", &plain_plan, None, Some(&ref_lock), &[]);
    assert_eq!(fail_out.exit_code, 1);

    let plan_ok = run_plan_cli(root, "audit", &allow_plan, None, Some(&ref_lock), &[]);
    assert_eq!(plan_ok.exit_code, 0, "stderr: {}", plan_ok.stderr);
    assert!(
        plan_ok
            .stdout
            .contains("all green (1 flakes checked, 2 allowlisted)")
    );

    let cli_ok = run_plan_cli(
        root,
        "audit",
        &plain_plan,
        None,
        Some(&ref_lock),
        &[
            "--allow-input",
            "crane",
            "--allow-input",
            "octo/rust-app:node=nixpkgs_2",
        ],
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
    json_fixture::write_json(&ref_lock, &make_lock(target_rev, None));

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
        json_fixture::write_json(&dir.join("flake.lock"), &make_lock(rev, None));
    }

    let plan_path = root.join("plan.yaml");
    common::write_text(&plan_path, EXTRA_LOCKS_PLAN_YAML);

    let snapshot_path = root.join("snapshot.json");
    json_fixture::write_json(
        &snapshot_path,
        &json!({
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
        }),
    );

    let plan_out = run_plan_cli(
        root,
        "plan",
        &plan_path,
        Some(&snapshot_path),
        Some(&ref_lock),
        &["--json"],
    );
    assert_eq!(plan_out.exit_code, 0, "stderr: {}", plan_out.stderr);
    let steps = parse_steps(&plan_out.stdout);
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].get("dirs"), Some(&json!(["templates/rust"])));

    let audit_out = run_plan_cli(
        root,
        "audit",
        &plan_path,
        None,
        Some(&ref_lock),
        &["--json"],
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
