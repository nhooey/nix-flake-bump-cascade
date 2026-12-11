//! Effectful shell that loads the embedded shipped `defaults.yaml`, optional
//! XDG user `config.yaml`, an optional plan file (with `repositories-from`),
//! and environment / CLI auth overrides, handing their texts to the pure
//! `crate::plan` module.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::auth::{self, AuthFlags};
use crate::plan::{
    self, EffectiveConfigInput, EffectivePlan, EffectivePlanInput, Layer, YamlValue,
};

/// The shipped `defaults.yaml` embedded at compile time.
pub const DEFAULTS_TEXT: &str = include_str!("../resources/nix-flake-bump-cascade/defaults.yaml");

const DEFAULTS_SOURCE: &str = "defaults: resources/nix-flake-bump-cascade/defaults.yaml";

/// Parses the embedded shipped defaults into a `Layer`.
pub fn defaults_layer() -> Result<Layer, String> {
    plan::read_layer(DEFAULTS_SOURCE, DEFAULTS_TEXT, None)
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
    let home_dir = (!home.is_empty()).then(|| Path::new(home));
    let xdg = env
        .get("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(Path::new);
    auth::user_config_path(xdg, home_dir)
}

/// Reads the optional XDG user `config.yaml` into a sparse `Layer` if present.
pub fn load_user_config_layer(
    env: &BTreeMap<String, String>,
    home: &str,
) -> Option<Result<Layer, String>> {
    let path = user_config_path(env, home)?;
    if !path.exists() {
        return None;
    }
    let path_str = path.to_string_lossy().into_owned();
    let label = format!("user: {path_str}");
    if !path.is_file() {
        return Some(Err(format!("{label}: is not a regular file")));
    }
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return Some(Err(format!("{label}: {e}"))),
    };
    Some(plan::read_sparse_layer(&label, &text, Some(path_str)))
}

fn single_auth_secretspec_layer(source: String, key: &str, value: YamlValue) -> Layer {
    Layer {
        source,
        path: None,
        data: YamlValue::Map(BTreeMap::from([(
            "auth".to_owned(),
            YamlValue::Map(BTreeMap::from([(
                "secretspec".to_owned(),
                YamlValue::Map(BTreeMap::from([(key.to_owned(), value)])),
            )])),
        )])),
    }
}

/// Builds environment-variable and CLI-flag override layers for `auth.secretspec.*`.
#[must_use]
pub fn auth_override_layers(env: &BTreeMap<String, String>, flags: &AuthFlags) -> Vec<Layer> {
    let mut layers = Vec::new();

    for (key, primary_var, fallback_var) in [
        (
            "file",
            "NIX_FLAKE_BUMP_CASCADE_AUTH_SECRETSPEC_FILE",
            "GIT_MARSHAL_AUTH_SECRETSPEC_FILE",
        ),
        (
            "profile",
            "NIX_FLAKE_BUMP_CASCADE_AUTH_SECRETSPEC_PROFILE",
            "GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE",
        ),
        (
            "secret",
            "NIX_FLAKE_BUMP_CASCADE_AUTH_SECRETSPEC_SECRET",
            "GIT_MARSHAL_AUTH_SECRETSPEC_SECRET",
        ),
    ] {
        if let Some(val) = env.get(primary_var) {
            layers.push(single_auth_secretspec_layer(
                format!("env: {primary_var}"),
                key,
                YamlValue::Str(val.clone()),
            ));
        } else if let Some(val) = env.get(fallback_var) {
            layers.push(single_auth_secretspec_layer(
                format!("env: {fallback_var}"),
                key,
                YamlValue::Str(val.clone()),
            ));
        }
    }

    if let Some(file) = &flags.secretspec_file {
        layers.push(single_auth_secretspec_layer(
            "cli: --secretspec-file".to_owned(),
            "file",
            YamlValue::Str(file.to_string_lossy().into_owned()),
        ));
    }
    if let Some(profile) = &flags.secretspec_profile {
        layers.push(single_auth_secretspec_layer(
            "cli: --secretspec-profile".to_owned(),
            "profile",
            YamlValue::Str(profile.clone()),
        ));
    }
    if let Some(secret) = &flags.secretspec_secret {
        layers.push(single_auth_secretspec_layer(
            "cli: --secretspec-secret".to_owned(),
            "secret",
            YamlValue::Str(secret.clone()),
        ));
    }

    layers
}

/// Loads and validates the effective configuration without a plan file
/// (`Defaults -> User config.yaml -> Environment -> CLI flags`).
pub fn load_config(
    home: &str,
    env: &BTreeMap<String, String>,
    flags: &AuthFlags,
) -> Result<EffectivePlan, Vec<String>> {
    plan::effective_config(EffectiveConfigInput {
        defaults: defaults_layer(),
        user_config: load_user_config_layer(env, home),
        extra_layers: auth_override_layers(env, flags),
        home: home.to_owned(),
    })
}

/// Loads and validates `plan_file` (resolved relative to `cwd`, with `~`
/// expanded against `home`) over shipped defaults, optional XDG user
/// `config.yaml`, any `repositories-from` manifest file, and environment / CLI
/// auth overrides.
pub fn load_plan_with_context(
    cwd: &str,
    home: &str,
    env: &BTreeMap<String, String>,
    flags: &AuthFlags,
    plan_file: &str,
) -> Result<EffectivePlan, Vec<String>> {
    let Some(plan_path) = plan::absolute_path(cwd, home, plan_file) else {
        return Err(vec![format!(
            "plan: {} must be a path",
            plan::render_value(&YamlValue::Str(plan_file.to_owned()))
        )]);
    };
    let plan_layer = file_layer("plan", &plan_path);
    let manifest_layer = plan_layer.as_ref().ok().and_then(|layer| {
        let plan_dir = plan::parent_dir(&plan_path);
        plan::manifest_file(layer, &plan_dir, home)
            .map(|manifest_path| file_layer("repositories-from", &manifest_path))
    });

    plan::effective_plan(EffectivePlanInput {
        defaults: defaults_layer(),
        user_config: load_user_config_layer(env, home),
        plan: plan_layer,
        manifest: manifest_layer,
        extra_layers: auth_override_layers(env, flags),
        plan_path,
        home: home.to_owned(),
    })
}

/// Loads and validates `plan_file` with an empty environment and no CLI auth
/// overrides (convenience wrapper used by tests and offline helpers).
pub fn load_plan(cwd: &str, home: &str, plan_file: &str) -> Result<EffectivePlan, Vec<String>> {
    load_plan_with_context(
        cwd,
        home,
        &BTreeMap::new(),
        &AuthFlags::default(),
        plan_file,
    )
}
