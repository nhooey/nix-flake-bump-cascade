//! Authentication plugin wiring built on `cli-plugin-config`, `cli-auth-traits`,
//! `cli-plugin-env`, and `cli-plugin-secretspec`.
//!
//! Loads pure YAML configuration (`$XDG_CONFIG_HOME/nix-flake-bump-cascade/config.yaml`)
//! with top-level `plugins:` and `capabilities:`, enforces the plan-file trust boundary,
//! requires explicit `[none]` for anonymous runs, flushes transparency notices to stderr
//! immediately before invoking `secretspec`, strips `GH_TOKEN` when injecting `GITHUB_TOKEN`,
//! and routes `NIX_CONFIG` `access-tokens` merging through `cli-auth-traits`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use cli_auth_traits::{
    AuthEnv, AuthError, AuthPreflight, AuthRequest, Capability, Chain, ChildCredentials,
    CommandSpec, Effects, EnvDelta, NixAccessToken, NonePlugin, Plan, Probe, ProviderId, Reason,
    Scope, nix_env,
};
use cli_plugin_config::{ConfigError, LoadSpec, Loaded, NamedYaml, load_from};
use cli_plugin_env::{EnvPlugin, EnvPluginConfig};
use cli_plugin_secretspec::{SecretSpecPlugin, SecretSpecPluginConfig};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

/// Application identifier for XDG paths and `NIX_FLAKE_BUMP_CASCADE__*` env overrides.
pub const APP_NAME: &str = "nix-flake-bump-cascade";

/// Shipped capability defaults embedded at compile time from `config/auth.default.yaml`.
///
/// Composed over [`cli_plugin_env::DEFAULTS_YAML`] and
/// [`cli_plugin_secretspec::DEFAULTS_YAML`] via
/// [`cli_plugin_config::LoadSpec::with_defaults_fragments`].
pub const AUTH_CAPABILITIES_DEFAULTS_YAML: &str = include_str!("../config/auth.default.yaml");

/// Authentication plugin defaults fragments composed beneath
/// [`AUTH_CAPABILITIES_DEFAULTS_YAML`] under `"defaults"` provenance.
pub const AUTH_PLUGIN_DEFAULTS_FRAGMENTS: &[&str] = &[
    cli_plugin_env::DEFAULTS_YAML,
    cli_plugin_secretspec::DEFAULTS_YAML,
];

/// Configured authentication plugins under top-level `plugins:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct CascadePluginsConfig {
    /// Scope-limited environment token plugin (`plugins.env`).
    #[serde(default)]
    pub env: Option<EnvPluginConfig>,
    /// SecretSpec CLI plugin (`plugins.secretspec`).
    #[serde(default)]
    pub secretspec: Option<SecretSpecPluginConfig>,
}

/// Ordered plugin chains under top-level `capabilities:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct CascadeCapabilitiesConfig {
    /// Providers tried for child process credentials (`gh`, `git`, `git-marshal`, check commands).
    pub child_credentials: Vec<String>,
    /// Providers tried for Nix flake fetcher access tokens (`NIX_CONFIG`).
    pub nix_access_token: Vec<String>,
    /// Providers run for read-only auth preflight checks.
    pub preflight: Vec<String>,
}

/// Validated top-level authentication configuration (`plugins:` and `capabilities:`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct AuthConfig {
    pub plugins: CascadePluginsConfig,
    pub capabilities: CascadeCapabilitiesConfig,
}

impl AuthConfig {
    /// Validates semantic constraints across `plugins` and `capabilities`.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if let Some(env_cfg) = &self.plugins.env {
            if env_cfg.variables.is_empty() {
                errors.push("plugins.env.variables must not be empty".to_owned());
            }
            for (idx, var) in env_cfg.variables.iter().enumerate() {
                if var.trim().is_empty() {
                    errors.push(format!("plugins.env.variables[{idx}] must not be empty"));
                }
            }
        }

        if let Some(ss_cfg) = &self.plugins.secretspec {
            if let Some(file) = &ss_cfg.file {
                let trimmed = file.trim();
                if trimmed.contains('\0') {
                    errors.push("plugins.secretspec.file must not contain NUL bytes".to_owned());
                } else if !trimmed.is_empty()
                    && !trimmed.starts_with('/')
                    && !trimmed.starts_with("~/")
                {
                    errors.push(format!(
                        "plugins.secretspec.file must be an absolute path or start with \"~/\", got {file:?}"
                    ));
                }
            }
            if ss_cfg.secret.trim().is_empty() {
                errors.push("plugins.secretspec.secret must not be empty".to_owned());
            }
            if ss_cfg.profiles.standard.trim().is_empty() {
                errors.push("plugins.secretspec.profiles.standard must not be empty".to_owned());
            }
            if ss_cfg.profiles.merge.trim().is_empty() {
                errors.push("plugins.secretspec.profiles.merge must not be empty".to_owned());
            }
        }

        self.validate_capability_list(
            "child-credentials",
            &self.capabilities.child_credentials,
            &mut errors,
        );
        self.validate_capability_list(
            "nix-access-token",
            &self.capabilities.nix_access_token,
            &mut errors,
        );
        self.validate_capability_list("preflight", &self.capabilities.preflight, &mut errors);

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn validate_capability_list(&self, name: &str, list: &[String], errors: &mut Vec<String>) {
        if list.is_empty() {
            errors.push(format!(
                "capabilities.{name}: must not be empty; use [none] for anonymous access"
            ));
            return;
        }
        let mut seen = BTreeSet::new();
        for plugin_id in list {
            if !seen.insert(plugin_id.as_str()) {
                errors.push(format!(
                    "capabilities.{name}: duplicate plugin {plugin_id:?}"
                ));
                continue;
            }
            match plugin_id.as_str() {
                "env" => {
                    if self.plugins.env.is_none() {
                        errors.push(format!(
                            "capabilities.{name}: plugin \"env\" is not configured (removed via null)"
                        ));
                    }
                }
                "secretspec" => {
                    if self.plugins.secretspec.is_none() {
                        errors.push(format!(
                            "capabilities.{name}: plugin \"secretspec\" is not configured (removed via null)"
                        ));
                    }
                }
                "none" => {}
                "credentinel" => {
                    errors.push(format!(
                        "capabilities.{name}: plugin \"credentinel\" is not enabled in this build"
                    ));
                }
                other => {
                    errors.push(format!(
                        "capabilities.{name}: unknown plugin {other:?} (valid plugins: env, secretspec, none)"
                    ));
                }
            }
        }
    }
}

/// Resolves `${XDG_CONFIG_HOME:-~/.config}/nix-flake-bump-cascade/config.yaml`
/// from an explicit environment snapshot and home directory.
#[must_use]
pub fn user_config_path(env: &BTreeMap<String, String>, home: &str) -> Option<PathBuf> {
    if let Some(xdg) = env.get("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg).join(APP_NAME).join("config.yaml"));
    }
    if !home.is_empty() {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join(APP_NAME)
                .join("config.yaml"),
        );
    }
    cli_plugin_config::xdg_config_path(APP_NAME).ok()
}

/// Builds a [`LoadSpec`] for authentication configuration.
///
/// Composes [`AUTH_PLUGIN_DEFAULTS_FRAGMENTS`] beneath [`AUTH_CAPABILITIES_DEFAULTS_YAML`]
/// under `"defaults"` provenance with project trust-boundary enforcement enabled.
#[must_use]
pub fn auth_load_spec<'a>(
    env: &'a BTreeMap<String, String>,
    user_yaml: Option<NamedYaml<'a>>,
    plan_auth_yaml: Option<NamedYaml<'a>>,
    cli_sets: &'a [String],
) -> LoadSpec<'a> {
    let spec = LoadSpec::new(APP_NAME, AUTH_CAPABILITIES_DEFAULTS_YAML, env, cli_sets)
        .with_defaults_fragments(AUTH_PLUGIN_DEFAULTS_FRAGMENTS.iter().copied());
    let spec = match user_yaml {
        Some(user) => spec.with_user_yaml(user),
        None => spec,
    };
    let spec = match plan_auth_yaml {
        Some(plan_auth) => spec.with_project_yaml(plan_auth),
        None => spec,
    };
    LoadSpec {
        enforce_project_trust_boundary: true,
        ..spec
    }
}

/// Loads and validates [`AuthConfig`] purely from explicit YAML inputs, env, and `--set`.
///
/// # Errors
///
/// Returns diagnostic messages if YAML parsing, trust-boundary enforcement, secret scanning,
/// schema deserialization, or [`AuthConfig::validate`] fails.
pub fn load_auth_config_from(
    env: &BTreeMap<String, String>,
    user_yaml: Option<NamedYaml<'_>>,
    plan_auth_yaml: Option<NamedYaml<'_>>,
    cli_sets: &[String],
) -> Result<Loaded<AuthConfig>, Vec<String>> {
    let spec = auth_load_spec(env, user_yaml, plan_auth_yaml, cli_sets);
    let loaded = load_from::<AuthConfig>(&spec).map_err(|err| vec![err.to_string()])?;
    loaded.value.validate()?;
    Ok(loaded)
}

/// Loads and validates [`AuthConfig`] across all five configuration layers.
///
/// Merges `defaults` (plugin fragments + `config/auth.default.yaml`) -> `user` -> optional
/// `plan_auth` (with trust-boundary guard) -> `NIX_FLAKE_BUMP_CASCADE__*` env vars ->
/// repeatable `--set` CLI overrides through `cli-plugin-config`.
///
/// # Errors
///
/// Returns diagnostic messages if the user config file cannot be read or is not a regular
/// file, or if [`load_auth_config_from`] rejects the merged configuration.
pub fn load_auth_config(
    home: &str,
    env: &BTreeMap<String, String>,
    explicit_config: Option<&Path>,
    plan_auth_yaml: Option<NamedYaml<'_>>,
    cli_sets: &[String],
) -> Result<Loaded<AuthConfig>, Vec<String>> {
    let user_owned = match explicit_config {
        Some(path) => {
            let contents = std::fs::read_to_string(path).map_err(|err| {
                vec![
                    ConfigError::Io {
                        path: path.to_path_buf(),
                        source: err,
                    }
                    .to_string(),
                ]
            })?;
            Some((format!("user: {}", path.display()), contents))
        }
        None => match user_config_path(env, home) {
            Some(path) if path.exists() => {
                if !path.is_file() {
                    return Err(vec![format!(
                        "user: {}: is not a regular file",
                        path.display()
                    )]);
                }
                let contents = std::fs::read_to_string(&path).map_err(|err| {
                    vec![
                        ConfigError::Io {
                            path: path.clone(),
                            source: err,
                        }
                        .to_string(),
                    ]
                })?;
                Some((format!("user: {}", path.display()), contents))
            }
            _ => None,
        },
    };

    let user_named = user_owned
        .as_ref()
        .map(|(label, yaml)| NamedYaml { label, yaml });
    load_auth_config_from(env, user_named, plan_auth_yaml, cli_sets)
}

/// Compiled-in plugin instances constructed from a validated [`AuthConfig`].
pub struct CascadePlugins {
    pub env: Option<EnvPlugin>,
    pub secretspec: Option<SecretSpecPlugin>,
    pub none: NonePlugin,
    pub capabilities: CascadeCapabilitiesConfig,
}

impl CascadePlugins {
    /// Instantiates plugins from a validated [`AuthConfig`].
    #[must_use]
    pub fn from_config(config: &AuthConfig) -> Self {
        Self {
            env: config.plugins.env.clone().map(EnvPlugin::new),
            secretspec: config.plugins.secretspec.clone().map(SecretSpecPlugin::new),
            none: NonePlugin,
            capabilities: config.capabilities.clone(),
        }
    }

    fn collect_providers<'a, T: ?Sized + 'a>(
        &'a self,
        ids: &[String],
        env_as: impl Fn(&'a EnvPlugin) -> &'a T,
        secretspec_as: impl Fn(&'a SecretSpecPlugin) -> &'a T,
        none_as: impl Fn(&'a NonePlugin) -> &'a T,
    ) -> Vec<&'a T> {
        let mut providers = Vec::new();
        for id in ids {
            match id.as_str() {
                "env" => {
                    if let Some(p) = &self.env {
                        providers.push(env_as(p));
                    }
                }
                "secretspec" => {
                    if let Some(p) = &self.secretspec {
                        providers.push(secretspec_as(p));
                    }
                }
                "none" => providers.push(none_as(&self.none)),
                _ => {}
            }
        }
        providers
    }

    /// Returns the ordered [`ChildCredentials`] chain.
    #[must_use]
    pub fn child_chain(&self) -> Chain<'_, dyn ChildCredentials + '_> {
        Chain {
            capability: Capability::ChildCredentials,
            providers: self.collect_providers(
                &self.capabilities.child_credentials,
                |p| p as &dyn ChildCredentials,
                |p| p as &dyn ChildCredentials,
                |p| p as &dyn ChildCredentials,
            ),
        }
    }

    /// Returns the ordered [`NixAccessToken`] chain.
    #[must_use]
    pub fn nix_chain(&self) -> Chain<'_, dyn NixAccessToken + '_> {
        Chain {
            capability: Capability::NixAccessToken,
            providers: self.collect_providers(
                &self.capabilities.nix_access_token,
                |p| p as &dyn NixAccessToken,
                |p| p as &dyn NixAccessToken,
                |p| p as &dyn NixAccessToken,
            ),
        }
    }

    /// Returns the configured [`AuthPreflight`] providers.
    #[must_use]
    pub fn preflight_providers(&self) -> Vec<&dyn AuthPreflight> {
        self.collect_providers(
            &self.capabilities.preflight,
            |p| p as &dyn AuthPreflight,
            |p| p as &dyn AuthPreflight,
            |p| p as &dyn AuthPreflight,
        )
    }
}

/// Production [`Effects`] implementation that flushes transparency notices to `notice_writer`
/// immediately before invoking `secretspec`, and memoizes resolved secrets per run.
pub struct ProcessEffects<W: Write> {
    env_vars: BTreeMap<String, String>,
    quiet: bool,
    notice_writer: W,
    cache: BTreeMap<Plan, SecretString>,
}

impl<W: Write> ProcessEffects<W> {
    /// Creates a new [`ProcessEffects`] using `env_vars` for child processes and `notice_writer`
    /// for immediate transparency notices.
    #[must_use]
    pub fn new(env_vars: BTreeMap<String, String>, quiet: bool, notice_writer: W) -> Self {
        Self {
            env_vars,
            quiet,
            notice_writer,
            cache: BTreeMap::new(),
        }
    }

    /// Consumes `self` and returns the inner notice writer.
    #[must_use]
    pub fn into_writer(self) -> W {
        self.notice_writer
    }
}

impl<W: Write> Probe for ProcessEffects<W> {
    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_socket(&self, path: &Path) -> bool {
        std::fs::metadata(path)
            .map(|m| m.file_type().is_socket())
            .unwrap_or(false)
    }

    fn command_on_path(&self, program: &str) -> bool {
        let Some(path_var) = self.env_vars.get("PATH") else {
            return false;
        };
        std::env::split_paths(path_var).any(|dir| dir.join(program).is_file())
    }
}

impl<W: Write> Effects for ProcessEffects<W> {
    fn capture(&mut self, cmd: &CommandSpec) -> Result<SecretString, AuthError> {
        let program_str = cmd.program.to_string_lossy().into_owned();
        let mut child_env = self.env_vars.clone();
        apply_env_delta(&mut child_env, &cmd.env);

        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .env_clear()
            .envs(&child_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &cmd.cwd {
            command.current_dir(cwd);
        }

        let output = command.output().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AuthError::NotFound {
                    program: program_str.clone(),
                }
            } else {
                AuthError::Failed {
                    program: program_str.clone(),
                    exit: "spawn".to_owned(),
                    stderr: err.to_string(),
                }
            }
        })?;

        if !output.status.success() {
            let exit = output
                .status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AuthError::Failed {
                program: program_str,
                exit,
                stderr,
            });
        }

        let stdout = String::from_utf8(output.stdout).map_err(|err| AuthError::Failed {
            program: program_str,
            exit: "utf8".to_owned(),
            stderr: err.to_string(),
        })?;
        Ok(SecretString::from(stdout))
    }

    fn notice(&mut self, line: &str) {
        if !self.quiet {
            let _ = writeln!(self.notice_writer, "{line}");
            let _ = self.notice_writer.flush();
        }
    }

    fn cached(&mut self, plan: &Plan) -> Option<SecretString> {
        self.cache.get(plan).cloned()
    }

    fn remember(&mut self, plan: &Plan, secret: &SecretString) {
        self.cache.insert(plan.clone(), secret.clone());
    }
}

/// Applies an [`EnvDelta`] to a child process environment map at the spawning edge.
pub fn apply_env_delta(target: &mut BTreeMap<String, String>, delta: &EnvDelta) {
    for key in &delta.remove {
        target.remove(key);
    }
    for (key, val) in &delta.set {
        target.insert(key.clone(), val.expose().to_owned());
    }
}

/// Builds an [`AuthEnv`] snapshot from explicit `cwd`, `home`, and `env` map.
#[must_use]
pub fn build_auth_env(cwd: &Path, home: &str, env: &BTreeMap<String, String>) -> AuthEnv {
    AuthEnv {
        vars: env.clone(),
        home: (!home.is_empty()).then(|| PathBuf::from(home)),
        xdg_config_home: env
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        project_root: Some(cwd.to_path_buf()),
    }
}

/// Resolves the child environment delta for online operations (`plan`, `run`, `verify`)
/// through the configured `child-credentials` and `nix-access-token` plugin chains.
///
/// Requires explicit `[none]` for anonymous runs (returns [`AuthError::NoProvider`] when no
/// configured plugin can satisfy a capability). Transparency notices are flushed via `fx.notice`
/// before any `secretspec` subprocess executes.
pub fn resolve_online_env(
    auth_config: &AuthConfig,
    cwd: &Path,
    home: &str,
    env: &BTreeMap<String, String>,
    reason: &str,
    fx: &mut dyn Effects,
) -> Result<BTreeMap<String, String>, AuthError> {
    let auth_env = build_auth_env(cwd, home, env);
    let req = AuthRequest {
        scope: Scope::Standard,
        reason: Reason::new(reason)?,
    };

    let plugins = CascadePlugins::from_config(auth_config);
    let child_chain = plugins.child_chain();
    let nix_chain = plugins.nix_chain();

    let (child_plan, child_provider) =
        child_chain.select(Scope::Standard, |p| p.plan_child(&req, &auth_env, fx))?;
    let (nix_plan, nix_provider) =
        nix_chain.select(Scope::Standard, |p| p.plan_nix(&req, &auth_env, fx))?;

    let child_delta = child_provider.child_env(&child_plan, &auth_env, fx)?;
    let nix_access = nix_provider.nix_access(&nix_plan, &auth_env, fx)?;
    let nix_delta = nix_env(env.get("NIX_CONFIG").map(String::as_str), &nix_access);

    let combined = child_delta.then(nix_delta);
    let mut resolved = env.clone();
    apply_env_delta(&mut resolved, &combined);
    Ok(resolved)
}

/// Convenience helper returning the plugin identifier names valid for `capabilities.*`.
#[must_use]
pub const fn valid_capability_providers() -> &'static [ProviderId] {
    &[EnvPlugin::ID, SecretSpecPlugin::ID, NonePlugin::ID]
}

#[cfg(test)]
mod tests {
    use cli_auth_traits::testing::{EffectEvent, FakeEffects};

    use super::*;

    const USER_CONFIG_YAML: &str = include_str!("../tests/fixtures/auth/user-config.yaml");
    const PLAN_SAFE_AUTH_OVERRIDE_YAML: &str =
        include_str!("../tests/fixtures/auth/plan-safe-auth-override.yaml");
    const PLAN_TRUST_CAPABILITIES_YAML: &str =
        include_str!("../tests/fixtures/auth/plan-trust-capabilities.yaml");
    const PLAN_TRUST_SECRETSPEC_FILE_YAML: &str =
        include_str!("../tests/fixtures/auth/plan-trust-secretspec-file.yaml");
    const PLAN_TRUST_CREDENTINEL_YAML: &str =
        include_str!("../tests/fixtures/auth/plan-trust-credentinel.yaml");
    const PLAN_TRUST_ENV_REJECT_VALUES_YAML: &str =
        include_str!("../tests/fixtures/auth/plan-trust-env-reject-values.yaml");

    #[test]
    fn plugin_defaults_fragments_compose_under_defaults_provenance() {
        let env = BTreeMap::new();
        let loaded = load_auth_config_from(&env, None, None, &[]);
        assert!(loaded.is_ok(), "load_auth_config_from failed: {loaded:?}");
        let Ok(loaded) = loaded else { return };

        assert_eq!(loaded.value.plugins.env, Some(EnvPluginConfig::default()));
        assert_eq!(
            loaded.value.plugins.secretspec,
            Some(SecretSpecPluginConfig::default())
        );
        assert_eq!(
            loaded.value.capabilities,
            CascadeCapabilitiesConfig {
                child_credentials: vec!["env".to_owned(), "secretspec".to_owned()],
                nix_access_token: vec!["env".to_owned(), "secretspec".to_owned()],
                preflight: vec!["secretspec".to_owned()],
            }
        );

        for path in [
            "plugins.env.variables",
            "plugins.env.scopes",
            "plugins.env.reject-values",
            "plugins.secretspec.file",
            "plugins.secretspec.secret",
            "plugins.secretspec.profiles.standard",
            "plugins.secretspec.profiles.merge",
            "plugins.secretspec.elevation",
            "capabilities.child-credentials",
            "capabilities.nix-access-token",
            "capabilities.preflight",
        ] {
            assert_eq!(
                loaded.provenance(path).as_deref(),
                Some("defaults"),
                "expected defaults provenance for {path}"
            );
        }
    }

    #[test]
    fn layered_overrides_preserve_per_key_provenance_and_annotated_yaml() {
        let env = BTreeMap::from([(
            "NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD".to_owned(),
            "env-prof".to_owned(),
        )]);
        let cli_sets = vec!["plugins.secretspec.secret=CLI_TOKEN".to_owned()];
        let loaded = load_auth_config_from(
            &env,
            Some(NamedYaml {
                label: "user: ~/.config/nix-flake-bump-cascade/config.yaml",
                yaml: USER_CONFIG_YAML,
            }),
            Some(NamedYaml {
                label: "plan: test.yaml",
                yaml: PLAN_SAFE_AUTH_OVERRIDE_YAML,
            }),
            &cli_sets,
        );
        assert!(loaded.is_ok(), "layered load failed: {loaded:?}");
        let Ok(loaded) = loaded else { return };

        let Some(ref ss) = loaded.value.plugins.secretspec else {
            assert!(loaded.value.plugins.secretspec.is_some());
            return;
        };
        assert_eq!(ss.file.as_deref(), Some("~/user.toml"));
        assert_eq!(ss.profiles.standard, "env-prof");
        assert_eq!(ss.profiles.merge, "plan-merge-prof");
        assert_eq!(ss.secret, "CLI_TOKEN");

        for (path, expected_origin) in [
            ("plugins.env.variables", "defaults"),
            ("capabilities.preflight", "defaults"),
            (
                "plugins.secretspec.file",
                "user: ~/.config/nix-flake-bump-cascade/config.yaml",
            ),
            ("plugins.secretspec.profiles.merge", "plan: test.yaml"),
            (
                "plugins.secretspec.profiles.standard",
                "env: NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD",
            ),
            ("plugins.secretspec.secret", "cli: --set"),
        ] {
            assert_eq!(
                loaded.provenance(path).as_deref(),
                Some(expected_origin),
                "unexpected provenance for {path}"
            );
        }

        let rendered = loaded.render_annotated_yaml();
        assert!(
            rendered.is_ok(),
            "render_annotated_yaml failed: {rendered:?}"
        );
        let Ok(rendered) = rendered else { return };
        for expected_line in [
            "variables: [GH_TOKEN, GITHUB_TOKEN]  # defaults",
            "preflight: [secretspec]  # defaults",
            "file: ~/user.toml  # user: ~/.config/nix-flake-bump-cascade/config.yaml",
            "merge: plan-merge-prof  # plan: test.yaml",
            "standard: env-prof  # env: NIX_FLAKE_BUMP_CASCADE__PLUGINS__SECRETSPEC__PROFILES__STANDARD",
            "secret: CLI_TOKEN  # cli: --set",
        ] {
            assert!(
                rendered.contains(expected_line),
                "missing {expected_line:?} in rendered YAML:\n{rendered}"
            );
        }
    }

    #[test]
    fn credentinel_plugin_remains_disabled_in_this_build() {
        let env = BTreeMap::new();
        let cap_sets = vec!["capabilities.child-credentials=[credentinel]".to_owned()];
        let cap_err = load_auth_config_from(&env, None, None, &cap_sets);
        assert!(
            cap_err.is_err(),
            "expected credentinel capability rejection"
        );
        let Err(cap_errs) = cap_err else { return };
        assert!(
            cap_errs
                .iter()
                .any(|e| e.contains("plugin \"credentinel\" is not enabled in this build")),
            "unexpected capability errors: {cap_errs:?}"
        );

        let plugin_sets = vec!["plugins.credentinel.socket-dir=/tmp/s".to_owned()];
        let plugin_err = load_auth_config_from(&env, None, None, &plugin_sets);
        assert!(
            plugin_err.is_err(),
            "expected plugins.credentinel unknown-field rejection"
        );
    }

    #[test]
    fn notice_is_emitted_before_secretspec_capture_and_memoized_once() {
        let mut fx = FakeEffects::new()
            .with_file(
                "/work/secretspec.toml",
                "[profiles.default]\nGITHUB_TOKEN = { description = \"test\" }\n",
            )
            .with_command("secretspec")
            .with_capture_ok("ghs_test_secret_token\n");

        let env = BTreeMap::from([("GH_TOKEN".to_owned(), "credentinel-placeholder".to_owned())]);
        let loaded = load_auth_config_from(&env, None, None, &[]);
        assert!(loaded.is_ok(), "load_auth_config_from failed: {loaded:?}");
        let Ok(loaded) = loaded else { return };

        let resolved = resolve_online_env(
            &loaded.value,
            Path::new("/work"),
            "/home/tester",
            &env,
            "nix-flake-bump-cascade plan spring",
            &mut fx,
        );
        assert!(resolved.is_ok(), "resolve_online_env failed: {resolved:?}");
        let Ok(resolved) = resolved else { return };

        // Inherited placeholder GH_TOKEN is stripped; GITHUB_TOKEN and NIX_CONFIG are set.
        assert!(!resolved.contains_key("GH_TOKEN"));
        assert_eq!(
            resolved.get("GITHUB_TOKEN").map(String::as_str),
            Some("ghs_test_secret_token")
        );
        assert_eq!(
            resolved.get("NIX_CONFIG").map(String::as_str),
            Some("access-tokens = github.com=ghs_test_secret_token")
        );

        // Notice fires BEFORE capture, and memoization prevents a second capture.
        assert_eq!(fx.events.len(), 2, "events: {:?}", fx.events);
        assert!(matches!(
            &fx.events[0],
            EffectEvent::Notice(line) if line.starts_with("auth: reading GITHUB_TOKEN via secretspec")
        ));
        assert!(matches!(
            &fx.events[1],
            EffectEvent::Capture(argv) if argv.first().map(String::as_str) == Some("secretspec")
        ));
        assert_eq!(fx.capture_count(), 1);
    }

    #[test]
    fn missing_credentials_without_none_plugin_fails_closed() {
        let mut fx = FakeEffects::new().with_command("secretspec");
        let env = BTreeMap::new();
        let Ok(loaded) = load_auth_config_from(&env, None, None, &[]) else {
            return;
        };
        let err = resolve_online_env(
            &loaded.value,
            Path::new("/work"),
            "/home/tester",
            &env,
            "nix-flake-bump-cascade plan spring",
            &mut fx,
        );
        assert!(
            matches!(err, Err(AuthError::NoProvider { .. })),
            "got: {err:?}"
        );
    }

    #[test]
    fn explicit_none_plugin_allows_anonymous_run_and_strips_tokens() {
        let mut fx = FakeEffects::new().with_command("secretspec");
        let env = BTreeMap::from([("GH_TOKEN".to_owned(), "credentinel-placeholder".to_owned())]);
        let sets = vec![
            "capabilities.child-credentials=[none]".to_owned(),
            "capabilities.nix-access-token=[none]".to_owned(),
        ];
        let Ok(loaded) = load_auth_config_from(&env, None, None, &sets) else {
            return;
        };
        let resolved = resolve_online_env(
            &loaded.value,
            Path::new("/work"),
            "/home/tester",
            &env,
            "nix-flake-bump-cascade plan spring",
            &mut fx,
        );
        assert!(resolved.is_ok(), "got: {resolved:?}");
        let Ok(resolved) = resolved else { return };
        assert!(!resolved.contains_key("GH_TOKEN"));
        assert!(!resolved.contains_key("GITHUB_TOKEN"));
        assert!(!resolved.contains_key("NIX_CONFIG"));
    }

    #[test]
    fn plan_trust_boundary_rejects_capabilities_and_plugin_file() {
        let env = BTreeMap::new();
        for bad_plan in [
            PLAN_TRUST_CAPABILITIES_YAML,
            PLAN_TRUST_SECRETSPEC_FILE_YAML,
            PLAN_TRUST_CREDENTINEL_YAML,
            PLAN_TRUST_ENV_REJECT_VALUES_YAML,
        ] {
            let res = load_auth_config_from(
                &env,
                None,
                Some(NamedYaml {
                    label: "plan: test.yaml",
                    yaml: bad_plan,
                }),
                &[],
            );
            assert!(
                res.is_err(),
                "expected trust-boundary error for:\n{bad_plan}"
            );
        }
    }
}
