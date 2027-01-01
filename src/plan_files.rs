//! Effectful shell that loads the embedded shipped `defaults.yaml`, optional
//! XDG user `config.yaml` (via `cli-plugin-config`), an optional plan file
//! (with `repositories-from`), and environment / CLI `--set` overrides.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use cli_plugin_config::{Loaded, NamedYaml};

use crate::auth::{self, AuthConfig};
use crate::plan::{self, EffectivePlan, EffectivePlanInput, Layer, YamlValue};

/// The shipped `defaults.yaml` embedded at compile time.
pub const DEFAULTS_TEXT: &str = include_str!("../config/defaults.yaml");

const DEFAULTS_SOURCE: &str = "defaults: config/defaults.yaml";

/// Parses the embedded shipped defaults into a [`Layer`].
///
/// Composes `plugins:` and `capabilities:` through `cli-plugin-config` from plugin
/// `DEFAULTS_YAML` fragments and `config/auth.default.yaml` over `config/defaults.yaml`.
///
/// # Errors
///
/// Returns an error message if `config/defaults.yaml` or the composed plugin defaults fail
/// to parse or validate.
pub fn defaults_layer() -> Result<Layer, String> {
    let base = plan::read_layer(DEFAULTS_SOURCE, DEFAULTS_TEXT, None)?;
    let empty_env = BTreeMap::new();
    let auth_defaults =
        auth::load_auth_config_from(&empty_env, None, None, &[]).map_err(|errs| errs.join("; "))?;
    let auth_layer = auth_config_as_layer(&auth_defaults.value).map_err(|errs| errs.join("; "))?;
    Ok(Layer {
        source: DEFAULTS_SOURCE.to_owned(),
        path: None,
        data: plan::merge_values(base.data, auth_layer.data),
    })
}

fn file_layer(label: &str, path: &str) -> Result<Layer, String> {
    let p = Path::new(path);
    if !p.is_file() {
        return Err(format!("{label}: {path}: no such file"));
    }
    let text = fs::read_to_string(p).map_err(|e| format!("{label}: {path}: {e}"))?;
    plan::read_layer(&format!("{label}: {path}"), &text, Some(path.to_owned()))
}

/// Returns `${XDG_CONFIG_HOME:-~/.config}/nix-flake-bump-cascade/config.yaml`.
#[must_use]
pub fn user_config_path(env: &BTreeMap<String, String>, home: &str) -> Option<PathBuf> {
    auth::user_config_path(env, home)
}

/// Loads and validates [`AuthConfig`] with provenance without a plan file.
///
/// Merges `defaults` (plugin fragments + `config/auth.default.yaml`) -> `user config.yaml`
/// (or `--config`) -> `NIX_FLAKE_BUMP_CASCADE__*` env -> `--set` via `cli-plugin-config`.
///
/// # Errors
///
/// Returns diagnostic messages if reading or validating the configuration fails.
pub fn load_auth_config(
    home: &str,
    env: &BTreeMap<String, String>,
    explicit_config: Option<&Path>,
    cli_sets: &[String],
) -> Result<Loaded<AuthConfig>, Vec<String>> {
    auth::load_auth_config(home, env, explicit_config, None, cli_sets)
}

fn auth_config_as_layer(auth_config: &AuthConfig) -> Result<Layer, Vec<String>> {
    let yaml = serde_yaml_ng::to_string(auth_config).map_err(|e| vec![e.to_string()])?;
    plan::read_layer("auth", &yaml, None).map_err(|e| vec![e])
}

/// Loads and validates `plan_file` together with [`AuthConfig`].
///
/// Resolves `plan_file` relative to `cwd` (expanding `~` against `home`) and enforces the
/// plan-file trust boundary (rejecting `capabilities.*`, `plugins.*.file`,
/// `plugins.credentinel.*`, and `plugins.env.reject-values` inside plan files).
///
/// # Errors
///
/// Returns diagnostic messages if any config, plan, or manifest layer cannot be read or
/// fails schema, reference, or trust-boundary validation.
pub fn load_plan_with_auth(
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    explicit_config: Option<&Path>,
    cli_sets: &[String],
    plan_file: &str,
) -> Result<(EffectivePlan, AuthConfig), Vec<String>> {
    let Some(plan_path) = plan::absolute_path(cwd, home, plan_file) else {
        return Err(vec![format!(
            "plan: {} must be a path",
            plan::render_value(&YamlValue::Str(plan_file.to_owned()))
        )]);
    };
    let plan_layer = file_layer("plan", &plan_path);

    let plan_auth_owned = plan_layer
        .as_ref()
        .ok()
        .and_then(|layer| plan::extract_auth_yaml(layer).map(|yaml| (layer.source.clone(), yaml)));
    let plan_auth_named = plan_auth_owned
        .as_ref()
        .map(|(label, yaml)| NamedYaml { label, yaml });

    let loaded_auth =
        auth::load_auth_config(home, env, explicit_config, plan_auth_named, cli_sets)?;

    let manifest_layer = plan_layer.as_ref().ok().and_then(|layer| {
        let plan_dir = plan::parent_dir(&plan_path);
        plan::manifest_file(layer, &plan_dir, home)
            .map(|manifest_path| file_layer("repositories-from", &manifest_path))
    });

    let auth_layer = auth_config_as_layer(&loaded_auth.value)?;
    let auth_data = auth_layer.data.clone();
    let effective = plan::effective_plan(EffectivePlanInput {
        defaults: defaults_layer(),
        plan: plan_layer,
        manifest: manifest_layer,
        extra_layers: vec![auth_layer],
        plan_path,
        home: home.to_owned(),
    })?
    .with_provenance_from(&auth_data, |path| loaded_auth.provenance(path));

    Ok((effective, loaded_auth.value))
}

/// Loads and validates `plan_file` with an empty environment and no CLI
/// overrides (convenience wrapper used by tests and offline helpers).
pub fn load_plan(cwd: &str, home: &str, plan_file: &str) -> Result<EffectivePlan, Vec<String>> {
    load_plan_with_auth(cwd, home, &BTreeMap::new(), None, &[], plan_file)
        .map(|(effective, _)| effective)
}
