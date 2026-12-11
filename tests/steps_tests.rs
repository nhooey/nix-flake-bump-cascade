use serde_json::{Value, json};

use nix_flake_bump_cascade::plan::{self, EffectivePlan, EffectivePlanInput};
use nix_flake_bump_cascade::plan_files;
use nix_flake_bump_cascade::steps::{self, MergedStep, TargetRef};

fn build_plan(repos: &[&str], extra_yaml: &str) -> EffectivePlan {
    let mut yaml = String::from("name: spring\nrepositories:\n");
    for r in repos {
        yaml.push_str(&format!(
            "  {r}:\n    checkout: /src/{r}\n    default-branch: main\n"
        ));
    }
    yaml.push_str(extra_yaml);
    let plan_layer = plan::read_layer("plan: /p/plan.yaml", &yaml, Some("/p/plan.yaml".to_owned()));
    let res = plan::effective_plan(EffectivePlanInput {
        defaults: plan_files::defaults_layer(),
        user_config: None,
        plan: plan_layer,
        manifest: None,
        extra_layers: Vec::new(),
        plan_path: "/p/plan.yaml".to_owned(),
        home: "/h".to_owned(),
    });
    assert!(res.is_ok(), "plan should validate: {res:?}");
    res.unwrap_or_else(|_| unreachable!())
}

fn github_node(repo: &str, rev: &str, dir: Option<&str>) -> Value {
    let parts: Vec<&str> = repo.split('/').collect();
    let mut orig = json!({
        "type": "github",
        "owner": parts[0],
        "repo": parts[1],
    });
    if let Some(d) = dir
        && let Some(obj) = orig.as_object_mut()
    {
        obj.insert("dir".to_owned(), json!(d));
    }
    let mut locked = orig.clone();
    if let Some(obj) = locked.as_object_mut() {
        obj.insert("rev".to_owned(), json!(rev));
        obj.insert("lastModified".to_owned(), json!(1_700_000_000));
        obj.insert("narHash".to_owned(), json!("sha256-AAAA"));
    }
    json!({
        "original": orig,
        "locked": locked,
    })
}

fn lock_with(inputs: &[(&str, Value)]) -> Value {
    let mut nodes = serde_json::Map::new();
    let mut root_inputs = serde_json::Map::new();
    for (name, node) in inputs {
        root_inputs.insert((*name).to_owned(), json!(*name));
        nodes.insert((*name).to_owned(), node.clone());
    }
    nodes.insert("root".to_owned(), json!({ "inputs": root_inputs }));
    json!({
        "nodes": nodes,
        "root": "root",
        "version": 7,
    })
}

#[test]
fn three_level_chain_orders_leaves_first() {
    let eff = build_plan(&["octo/a", "octo/b", "octo/c", "octo/d"], "");
    let snapshot = json!({
        "repositories": {
            "octo/d": { "tip": "d1", "flakes": { ".": lock_with(&[]) } },
            "octo/c": { "tip": "c0", "flakes": { ".": lock_with(&[("d", github_node("octo/d", "d0", None))]) } },
            "octo/b": { "tip": "b0", "flakes": { ".": lock_with(&[("c", github_node("octo/c", "c0", None))]) } },
            "octo/a": { "tip": "a0", "flakes": { ".": lock_with(&[("b", github_node("octo/b", "b0", None))]) } },
        },
        "compares": [
            { "repository": "octo/d", "base": "d0", "head": "d1", "files": ["src/default.nix"] }
        ]
    });

    assert!(steps::snapshot_problems(&snapshot).is_empty());
    let deriv = steps::derive_steps(&eff, &snapshot);
    assert!(deriv.errors.is_empty());
    assert!(deriv.cycles.is_empty());

    let summary: Vec<(&str, usize, Vec<&str>)> = deriv
        .steps
        .iter()
        .map(|s| {
            (
                s.id.as_str(),
                s.round,
                s.needs.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("octo/c~1", 1, vec![]),
            ("octo/b~1", 2, vec!["octo/c~1"]),
            ("octo/a~1", 3, vec!["octo/b~1"]),
        ]
    );
    assert_eq!(deriv.rounds.len(), 3);

    // Check target resolution after merges
    let merges = vec![MergedStep {
        step: "octo/c~1".to_owned(),
        merge_commit: "m-c1".to_owned(),
    }];
    assert_eq!(
        steps::target(&deriv, &merges, "octo/c", "."),
        Some("m-c1".to_owned())
    );
    let b_input = &deriv.steps[1].flakes[0].inputs[0];
    assert_eq!(
        steps::input_target(&merges, b_input),
        Some("m-c1".to_owned())
    );
    assert_eq!(
        deriv.steps[1].targets[0].target,
        TargetRef::StepBranch {
            repository: "octo/c".to_owned(),
            branch: "bump-flake-inputs-spring-root".to_owned(),
        }
    );
}

#[test]
fn cycle_detected_and_broken_by_cut() {
    let snapshot = json!({
        "repositories": {
            "octo/a": { "tip": "a1", "flakes": { ".": lock_with(&[("b", github_node("octo/b", "b0", None))]) } },
            "octo/b": { "tip": "b1", "flakes": { ".": lock_with(&[("a", github_node("octo/a", "a0", None))]) } },
        },
        "compares": [
            { "repository": "octo/a", "base": "a0", "head": "a1", "files": ["flake.nix"] },
            { "repository": "octo/b", "base": "b0", "head": "b1", "files": ["flake.nix"] }
        ]
    });

    let uncut_plan = build_plan(&["octo/a", "octo/b"], "");
    let uncut = steps::derive_steps(&uncut_plan, &snapshot);
    assert!(!uncut.cycles.is_empty(), "expected cycle to be detected");
    let msg = steps::show_cycles(&uncut.cycles);
    assert!(msg.contains("cut:"));

    let cut_plan = build_plan(
        &["octo/a", "octo/b"],
        "cut:\n  - flake: octo/a\n    dir: \".\"\n    input: octo/b\n",
    );
    let cut = steps::derive_steps(&cut_plan, &snapshot);
    assert!(cut.cycles.is_empty(), "cut should break cycle");
    assert_eq!(cut.cut.len(), 1);
    assert_eq!(cut.steps.len(), 2);
    // octo/a's edge to octo/b is cut, so octo/a runs in round 1 and octo/b in round 2
    assert_eq!(cut.steps[0].id, "octo/a~1");
    assert_eq!(cut.steps[0].round, 1);
    assert_eq!(cut.steps[1].id, "octo/b~1");
    assert_eq!(cut.steps[1].round, 2);
}

#[test]
fn direct_vs_transitive_and_unreachable_classification() {
    let eff = build_plan(&["octo/app", "octo/leaf"], "");
    // octo/app has direct input `ext` (out of scope) which transitively depends on `octo/leaf` (in scope)
    let mut ext_node = github_node("other/ext", "e0", None);
    if let Some(obj) = ext_node.as_object_mut() {
        obj.insert("inputs".to_owned(), json!({ "leaf": "leaf" }));
    }
    let lock = json!({
        "nodes": {
            "root": { "inputs": { "ext": "ext" } },
            "ext": ext_node,
            "leaf": github_node("octo/leaf", "l0", None),
        },
        "root": "root",
        "version": 7,
    });
    let snapshot = json!({
        "repositories": {
            "octo/leaf": { "tip": "l1", "flakes": { ".": lock_with(&[]) } },
            "octo/app": { "tip": "a0", "flakes": { ".": lock } },
        },
        "compares": []
    });

    let deriv = steps::derive_steps(&eff, &snapshot);
    assert!(deriv.errors.is_empty());
    assert!(deriv.steps.is_empty());
    assert_eq!(deriv.unreachable.len(), 1);
    assert_eq!(deriv.unreachable[0].flake, "octo/app");
    assert_eq!(deriv.unreachable[0].path, vec!["ext", "leaf"]);
    assert_eq!(deriv.unreachable[0].repository, "octo/leaf");
    let rendered = steps::show(&deriv);
    assert!(rendered.contains("Unreachable nodes"));
    assert!(rendered.contains("ext -> leaf names octo/leaf"));
}

#[test]
fn ignore_paths_suppresses_behind_and_breaks_devshell_cycle() {
    let eff = build_plan(
        &["octo/agg", "octo/leaf"],
        "ignore-paths: [skills-devshell]\n",
    );
    let snapshot = json!({
        "repositories": {
            "octo/leaf": {
                "tip": "l1",
                "flakes": {
                    ".": lock_with(&[]),
                    "skills-devshell": lock_with(&[("agg", github_node("octo/agg", "a0", None))]),
                }
            },
            "octo/agg": {
                "tip": "a0",
                "flakes": {
                    ".": lock_with(&[("leaf", github_node("octo/leaf", "l0", None))]),
                }
            }
        },
        "compares": [
            { "repository": "octo/leaf", "base": "l0", "head": "l1", "files": ["skills-devshell/flake.lock"] }
        ]
    });

    let deriv = steps::derive_steps(&eff, &snapshot);
    assert!(deriv.errors.is_empty());
    assert!(deriv.cycles.is_empty());
    assert!(
        deriv.steps.is_empty(),
        "commit touching only ignore-paths should not trigger a step"
    );
}

#[test]
fn rewrite_inputs_triggers_step_even_when_not_behind() {
    let eff = build_plan(
        &["octo/app", "octo/gears"],
        r#"rewrite-inputs:
  octo/old-gears:
    repository: octo/gears
    input-names:
      old-gears: gears
"#,
    );
    let snapshot = json!({
        "repositories": {
            "octo/gears": { "tip": "g1", "flakes": { ".": lock_with(&[]) } },
            "octo/app": {
                "tip": "a0",
                "flakes": {
                    ".": lock_with(&[("old-gears", github_node("octo/old-gears", "g1", None))])
                }
            }
        },
        "compares": []
    });

    let deriv = steps::derive_steps(&eff, &snapshot);
    assert!(deriv.errors.is_empty());
    assert_eq!(deriv.steps.len(), 1);
    let inp = &deriv.steps[0].flakes[0].inputs[0];
    assert_eq!(inp.name, "gears");
    assert_eq!(inp.old_name.as_deref(), Some("old-gears"));
    assert_eq!(inp.renamed_from.as_deref(), Some("octo/old-gears"));
    assert_eq!(inp.reasons, vec!["rename".to_owned()]);
}

#[test]
fn agentelegraph_to_agent_plugins_nixpkgs_edge_and_ignore_paths() {
    let eff = build_plan(
        &["nhooey/agentelegraph", "nhooey/agent-plugins-nixpkgs"],
        "ignore-paths: [skills-devshell]\n",
    );

    let make_snapshot = |changed_file: &str| {
        json!({
            "repositories": {
                "nhooey/agentelegraph": {
                    "tip": "ag1",
                    "flakes": {
                        ".": lock_with(&[]),
                        "skills-devshell": lock_with(&[]),
                    }
                },
                "nhooey/agent-plugins-nixpkgs": {
                    "tip": "apn0",
                    "flakes": {
                        ".": lock_with(&[(
                            "agentelegraph",
                            github_node("nhooey/agentelegraph", "ag0", None)
                        )]),
                        "skills-devshell": lock_with(&[]),
                    }
                }
            },
            "compares": [
                {
                    "repository": "nhooey/agentelegraph",
                    "base": "ag0",
                    "head": "ag1",
                    "files": [changed_file]
                }
            ]
        })
    };

    // Code change in agentelegraph schedules a Round 1 lock-update step in agent-plugins-nixpkgs.
    let code_deriv = steps::derive_steps(&eff, &make_snapshot("src/main.rs"));
    assert!(code_deriv.errors.is_empty());
    assert!(code_deriv.cycles.is_empty());
    assert_eq!(code_deriv.rounds.len(), 1);
    assert_eq!(code_deriv.steps.len(), 1);
    let step = &code_deriv.steps[0];
    assert_eq!(step.id, "nhooey/agent-plugins-nixpkgs~1");
    assert_eq!(step.round, 1);
    assert_eq!(step.dirs, vec![".".to_owned()]);
    assert_eq!(step.inputs, vec!["agentelegraph".to_owned()]);
    assert_eq!(step.targets.len(), 1);
    assert_eq!(step.targets[0].input, "agentelegraph");
    assert_eq!(step.targets[0].target, TargetRef::Rev("ag1".to_owned()));

    // skills-devshell-only commit in agentelegraph is ignored and produces no step.
    let devshell_deriv = steps::derive_steps(&eff, &make_snapshot("skills-devshell/flake.lock"));
    assert!(devshell_deriv.errors.is_empty());
    assert!(devshell_deriv.cycles.is_empty());
    assert!(
        devshell_deriv.steps.is_empty(),
        "skills-devshell-only commit in agentelegraph must not trigger agent-plugins-nixpkgs bump"
    );
}
