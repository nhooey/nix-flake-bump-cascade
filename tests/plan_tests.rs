use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use nix_flake_bump_cascade::auth::{self, AuthConfig};
use nix_flake_bump_cascade::cli;
use nix_flake_bump_cascade::plan::{self, StepBranchInput, YamlValue};
use nix_flake_bump_cascade::plan_files;
use tempfile::TempDir;

fn fixture_plan_path(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/plans")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn load_fixture_errors(name: &str) -> String {
    let cwd = env!("CARGO_MANIFEST_DIR");
    let path = fixture_plan_path(name);
    match plan_files::load_plan(cwd, "/home/tester", &path) {
        Ok(_) => String::new(),
        Err(errs) => errs.join("\n"),
    }
}

fn load_yaml_errors(yaml_text: &str) -> String {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return "failed to create temp dir".to_owned();
    };
    let plan_path = dir.path().join("plan.yaml");
    if fs::write(&plan_path, yaml_text).is_err() {
        return "failed to write plan".to_owned();
    }
    let cwd = dir.path().to_string_lossy().into_owned();
    let home = dir.path().join("home").to_string_lossy().into_owned();
    match plan_files::load_plan(&cwd, &home, "plan.yaml") {
        Ok(_) => String::new(),
        Err(errs) => errs.join("\n"),
    }
}

#[test]
fn defaults_file_parses_validates_and_matches_schema() {
    let parsed = plan::parse_yaml(plan_files::DEFAULTS_TEXT);
    assert!(parsed.is_ok(), "defaults.yaml should parse: {parsed:?}");
    let Ok(parsed) = parsed else {
        return;
    };
    let schema_errs = plan::validate_schema(&parsed.data);
    assert!(
        schema_errs.is_empty(),
        "defaults.yaml should pass schema: {schema_errs:?}"
    );

    let schema_paths: BTreeSet<Vec<String>> = plan::record_paths().into_iter().collect();
    for path in &schema_paths {
        let refs: Vec<&str> = path.iter().map(String::as_str).collect();
        assert!(
            parsed.data.get_path(&refs).is_some(),
            "defaults.yaml missing schema key {}",
            refs.join(".")
        );
    }
}

#[test]
fn every_key_in_defaults_file_has_a_comment() {
    let bad_fixture =
        fs::read_to_string(fixture_plan_path("key-without-a-comment.yaml")).unwrap_or_default();
    let bad_missing = plan::uncommented_keys(&bad_fixture).unwrap_or_default();
    assert!(
        !bad_missing.is_empty(),
        "check should detect uncommented key"
    );

    assert_eq!(
        plan::uncommented_keys(plan_files::DEFAULTS_TEXT),
        Ok(Vec::new()),
        "every defaults.yaml key must have a comment above it"
    );

    assert_eq!(
        plan::uncommented_keys(auth::AUTH_CAPABILITIES_DEFAULTS_YAML),
        Ok(Vec::new()),
        "every config/auth.default.yaml key must have a comment above it"
    );
}

#[test]
fn defaults_yaml_auth_section_matches_composed_plugin_defaults_without_drift() {
    let raw_defaults = plan::read_layer("defaults", plan_files::DEFAULTS_TEXT, None);
    assert!(
        raw_defaults.is_ok(),
        "config/defaults.yaml must parse cleanly: {raw_defaults:?}"
    );
    let Ok(raw_defaults) = raw_defaults else {
        return;
    };

    let extracted = plan::extract_auth_yaml(&raw_defaults);
    assert!(
        extracted.is_some(),
        "config/defaults.yaml must include plugins and capabilities"
    );
    let Some(extracted) = extracted else {
        return;
    };

    let from_defaults_yaml: Result<AuthConfig, _> = serde_yaml_ng::from_str(&extracted);
    assert!(
        from_defaults_yaml.is_ok(),
        "auth section of config/defaults.yaml must deserialize to AuthConfig: {from_defaults_yaml:?}"
    );
    let Ok(from_defaults_yaml) = from_defaults_yaml else {
        return;
    };

    let composed = auth::load_auth_config_from(&BTreeMap::new(), None, None, &[]);
    assert!(
        composed.is_ok(),
        "composed plugin defaults must load cleanly: {composed:?}"
    );
    let Ok(composed) = composed else {
        return;
    };

    assert_eq!(
        from_defaults_yaml, composed.value,
        "config/defaults.yaml auth defaults drifted from cli-plugin-config composed plugin defaults"
    );
}

#[test]
fn strict_yaml_fixtures_are_rejected() {
    let cases = [
        ("anchor-and-alias-in-a-flow-list.yaml", "anchor"),
        ("anchor-and-alias-of-a-mapping.yaml", "anchor"),
        ("anchor-on-a-flow-mapping-key.yaml", "anchor"),
        ("anchor-on-a-flow-mapping-key-in-a-plan.yaml", "anchor"),
        ("anchor-on-a-scalar.yaml", "anchor"),
        ("anchored-list-and-its-alias.yaml", "anchor"),
        ("complex-key-at-the-top.yaml", "complex key"),
        ("complex-key-nested.yaml", "complex key"),
        ("input-type-unknown.yaml", "must be one of"),
        ("list-at-the-top.yaml", "must hold a mapping"),
        ("merge-key-in-a-block-mapping.yaml", "merge key"),
        ("merge-key-in-a-flow-mapping.yaml", "merge key"),
        ("merge-key-of-a-tagged-mapping.yaml", "merge key"),
        ("merge-key-of-an-anchored-mapping.yaml", "merge key"),
        ("merge-key-on-the-first-line.yaml", "merge key"),
        ("name-read-as-a-boolean.yaml", "must be"),
        ("nan-in-limits.yaml", "positive integer"),
        ("no-document.yaml", "must hold a mapping"),
        (
            "null-on-a-key-that-takes-none.yaml",
            "must be set, not null",
        ),
        ("repeated-key-at-the-top.yaml", "repeats key"),
        ("repeated-key-nested.yaml", "repeats key"),
        ("second-document.yaml", "second document"),
        ("self-inputs-unknown.yaml", "must be one of"),
        ("self-inputs-unknown-quoted.yaml", "must be one of"),
        ("stray-closing-brace.yaml", ""),
        ("tag-on-a-block-mapping.yaml", "tag"),
        ("tag-on-a-mapping.yaml", "tag"),
        ("tag-on-a-scalar.yaml", "tag"),
        ("undefined-alias-in-a-flow-list.yaml", "alias"),
        ("unknown-tag.yaml", "tag"),
        ("updates-with-a-fraction.yaml", "positive integer"),
        ("updates-zero.yaml", "positive integer"),
    ];

    for (file, expected) in cases {
        let errs = load_fixture_errors(file);
        assert!(
            !errs.is_empty(),
            "expected fixture {file} to fail validation"
        );
        if !expected.is_empty() {
            assert!(
                errs.contains(expected),
                "fixture {file}: expected error containing {expected:?}, got:\n{errs}"
            );
        }
    }
}

#[test]
fn valid_fixtures_pass() {
    for file in [
        "comments-before-and-after-a-plan.yaml",
        "indicators-in-a-first-line-comment.yaml",
        "indicators-inside-scalars-and-comments.yaml",
        "null-on-a-nullable-key.yaml",
    ] {
        let errs = load_fixture_errors(file);
        assert!(
            errs.is_empty(),
            "expected valid fixture {file} to load cleanly, got:\n{errs}"
        );
    }
}

#[test]
fn unknown_key_suggests_nearest() {
    let errs = load_yaml_errors(
        r#"
name: spring
repositories:
  octo/widgets:
    checkout: /src/widgets
    default-branch: main
limit:
  updates: 2
"#,
    );
    assert!(
        errs.contains("is no plan key; the nearest is limits"),
        "got: {errs}"
    );
}

#[test]
fn shared_and_nested_checkouts_rejected() {
    let shared = load_yaml_errors(
        r#"
name: spring
repositories:
  octo/a:
    checkout: /src/same
    default-branch: main
  octo/b:
    checkout: /SRC/SAME
    default-branch: main
"#,
    );
    assert!(shared.contains("is also the checkout of"), "got: {shared}");

    let nested = load_yaml_errors(
        r#"
name: spring
repositories:
  octo/a:
    checkout: /src/root
    default-branch: main
  octo/b:
    checkout: /src/root/sub
    default-branch: main
"#,
    );
    assert!(
        nested.contains("is inside the checkout of"),
        "got: {nested}"
    );
}

#[test]
fn step_branch_clashes_detected() {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let yaml = r#"
name: spring
repositories:
  octo/widgets:
    checkout: /src/widgets
    default-branch: main
pull-request:
  branch: main
"#;
    let plan_path = dir.path().join("plan.yaml");
    assert!(fs::write(&plan_path, yaml).is_ok());
    let loaded = plan_files::load_plan(&dir.path().to_string_lossy(), "/home/tester", "plan.yaml");
    assert!(loaded.is_ok(), "plan itself should load: {loaded:?}");
    let Ok(effective) = loaded else {
        return;
    };
    let errs = effective.check_step_branches(&[StepBranchInput {
        id: "octo/widgets~1".to_owned(),
        repository: "octo/widgets".to_owned(),
        number: 1,
        dirs: vec![".".to_owned()],
        inputs: vec!["gears".to_owned()],
    }]);
    assert!(
        errs.iter()
            .any(|e| e.message.contains("its repository's default branch")),
        "expected default branch clash, got: {errs:?}"
    );
}

#[test]
fn cli_plan_show_defaults_and_show_config_and_snapshot_example() {
    let env = BTreeMap::new();
    let cwd = env!("CARGO_MANIFEST_DIR");

    let defaults_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--show-defaults".to_owned(),
        ],
        cwd,
        "/home/tester",
        &env,
    );
    assert_eq!(defaults_out.exit_code, 0);
    assert_eq!(defaults_out.stdout, plan_files::DEFAULTS_TEXT);

    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let plan_path = dir.path().join("plan.yaml");
    assert!(
        fs::write(
            &plan_path,
            r#"
name: spring
repositories:
  octo/gears:
    checkout: /src/gears
    default-branch: main
"#,
        )
        .is_ok()
    );

    let cfg_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--show-config".to_owned(),
        ],
        cwd,
        "/home/tester",
        &env,
    );
    assert_eq!(cfg_out.exit_code, 0, "stderr: {}", cfg_out.stderr);
    assert!(cfg_out.stdout.contains("name: spring  # plan:"));
    assert!(
        cfg_out
            .stdout
            .contains("command: null  # defaults: config/defaults.yaml")
    );
    assert!(
        cfg_out
            .stdout
            .contains("variables: [GH_TOKEN, GITHUB_TOKEN]  # defaults")
    );
    assert!(!cfg_out.stdout.contains("git-merge-train"));
    assert!(
        plan::parse_yaml(&cfg_out.stdout).is_ok(),
        "annotated --show-config output must remain valid YAML:\n{}",
        cfg_out.stdout
    );

    let snap_path = Path::new(cwd)
        .join("tests/fixtures/snapshot-example.json")
        .to_string_lossy()
        .into_owned();
    let snap_out = cli::run_with_context(
        &[
            "nix-flake-bump-cascade".to_owned(),
            "plan".to_owned(),
            "--plan".to_owned(),
            plan_path.to_string_lossy().into_owned(),
            "--snapshot".to_owned(),
            snap_path,
        ],
        cwd,
        "/home/tester",
        &env,
    );
    assert_eq!(snap_out.exit_code, 0, "stderr: {}", snap_out.stderr);
    assert!(snap_out.stdout.contains("No step: no input is behind."));

    // Silence unused import warning for YamlValue if not directly matched
    let _ = YamlValue::Null;
}

#[test]
fn worktrees_roots_must_be_paired_and_resolve_relative_paths() {
    let half_configured = "\
name: partial-roots
worktrees:
  repos-root: ./repos
repositories:
  octo/widgets:
    checkout: ./repos/widgets
    default-branch: main
";
    let errs = load_yaml_errors(half_configured);
    assert!(
        errs.contains("worktrees.workspaces-root") && errs.contains("must be set"),
        "expected unpaired worktrees root error, got: {errs}"
    );

    let Ok(dir) = TempDir::new() else {
        return;
    };
    let plan_path = dir.path().join("plan.yaml");
    let valid_yaml = "\
name: paired-roots
worktrees:
  repos-root: ./repos
  workspaces-root: ./workspaces
repositories:
  octo/widgets:
    checkout: ./repos/widgets
    default-branch: main
    worktree-dir: ./custom-wt/widgets
";
    assert!(fs::write(&plan_path, valid_yaml).is_ok());
    let cwd = dir.path().to_string_lossy().into_owned();
    let home = dir.path().join("home").to_string_lossy().into_owned();
    let loaded = plan_files::load_plan(&cwd, &home, "plan.yaml");
    assert!(loaded.is_ok(), "expected valid plan, got: {loaded:?}");
    if let Ok(plan) = loaded {
        assert_eq!(
            plan.worktrees_roots(),
            Some((
                dir.path().join("repos").to_string_lossy().into_owned(),
                dir.path().join("workspaces").to_string_lossy().into_owned(),
            ))
        );
        let manifest = plan.manifest();
        assert_eq!(
            manifest
                .get("octo/widgets")
                .and_then(|e| e.worktree_dir.as_deref()),
            Some(
                dir.path()
                    .join("custom-wt/widgets")
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }
}
