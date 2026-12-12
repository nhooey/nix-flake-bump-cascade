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

/// Default `plugins:` and `capabilities:` YAML matching `resources/nix-flake-bump-cascade/defaults.yaml`.
pub const AUTH_DEFAULTS_YAML: &str = r#"plugins:
  env:
    variables: [GH_TOKEN, GITHUB_TOKEN]
    scopes: [standard]
    reject-values: [credentinel-placeholder]
  secretspec:
    file: null
    secret: GITHUB_TOKEN
    profiles:
      standard: default
      merge: pull-request-merge
    elevation: get
capabilities:
  child-credentials: [env, secretspec]
  nix-access-token: [env, secretspec]
  preflight: [secretspec]
"#;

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

/// Loads and validates [`AuthConfig`] through `cli-plugin-config` with 5-layer precedence:
/// `defaults` -> `user` -> optional `plan_auth` (with trust-boundary guard) ->
/// `NIX_FLAKE_BUMP_CASCADE__*` env vars -> repeatable `--set` CLI overrides.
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

    let mut spec = LoadSpec::new(APP_NAME, AUTH_DEFAULTS_YAML, env, cli_sets);
    if let Some((ref label, ref yaml)) = user_owned {
        spec.user_yaml = Some(NamedYaml { label, yaml });
    }
    if let Some(plan_auth) = plan_auth_yaml {
        spec.project_yaml = Some(plan_auth);
    }
    spec.enforce_project_trust_boundary = true;

    let loaded = load_from::<AuthConfig>(&spec).map_err(|err| vec![err.to_string()])?;
    loaded.value.validate()?;
    Ok(loaded)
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

    /// Returns the ordered [`ChildCredentials`] chain.
    #[must_use]
    pub fn child_chain(&self) -> Chain<'_, dyn ChildCredentials + '_> {
        let mut providers: Vec<&dyn ChildCredentials> = Vec::new();
        for id in &self.capabilities.child_credentials {
            match id.as_str() {
                "env" => {
                    if let Some(p) = &self.env {
                        providers.push(p);
                    }
                }
                "secretspec" => {
                    if let Some(p) = &self.secretspec {
                        providers.push(p);
                    }
                }
                "none" => providers.push(&self.none),
                _ => {}
            }
        }
        Chain {
            capability: Capability::ChildCredentials,
            providers,
        }
    }

    /// Returns the ordered [`NixAccessToken`] chain.
    #[must_use]
    pub fn nix_chain(&self) -> Chain<'_, dyn NixAccessToken + '_> {
        let mut providers: Vec<&dyn NixAccessToken> = Vec::new();
        for id in &self.capabilities.nix_access_token {
            match id.as_str() {
                "env" => {
                    if let Some(p) = &self.env {
                        providers.push(p);
                    }
                }
                "secretspec" => {
                    if let Some(p) = &self.secretspec {
                        providers.push(p);
                    }
                }
                "none" => providers.push(&self.none),
                _ => {}
            }
        }
        Chain {
            capability: Capability::NixAccessToken,
            providers,
        }
    }

    /// Returns the configured [`AuthPreflight`] providers.
    #[must_use]
    pub fn preflight_providers(&self) -> Vec<&dyn AuthPreflight> {
        let mut providers: Vec<&dyn AuthPreflight> = Vec::new();
        for id in &self.capabilities.preflight {
            match id.as_str() {
                "env" => {
                    if let Some(p) = &self.env {
                        providers.push(p);
                    }
                }
                "secretspec" => {
                    if let Some(p) = &self.secretspec {
                        providers.push(p);
                    }
                }
                "none" => providers.push(&self.none),
                _ => {}
            }
        }
        providers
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
    use super::*;
    use std::cell::RefCell;

    struct RecordingEffects {
        files: BTreeMap<PathBuf, String>,
        events: RefCell<Vec<String>>,
        cache: BTreeMap<Plan, SecretString>,
        token_response: String,
    }

    impl Probe for RecordingEffects {
        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }

        fn is_socket(&self, _path: &Path) -> bool {
            false
        }

        fn command_on_path(&self, _program: &str) -> bool {
            true
        }
    }

    impl Effects for RecordingEffects {
        fn capture(&mut self, cmd: &CommandSpec) -> Result<SecretString, AuthError> {
            self.events
                .borrow_mut()
                .push(format!("capture:{}", cmd.program.to_string_lossy()));
            Ok(SecretString::from(self.token_response.clone()))
        }

        fn notice(&mut self, line: &str) {
            self.events.borrow_mut().push(format!("notice:{line}"));
        }

        fn cached(&mut self, plan: &Plan) -> Option<SecretString> {
            self.cache.get(plan).cloned()
        }

        fn remember(&mut self, plan: &Plan, secret: &SecretString) {
            self.cache.insert(plan.clone(), secret.clone());
        }
    }

    #[test]
    fn notice_is_emitted_before_secretspec_capture_and_memoized_once() {
        let manifest_path = PathBuf::from("/work/secretspec.toml");
        let mut files = BTreeMap::new();
        files.insert(
            manifest_path,
            "[profiles.default]\nGITHUB_TOKEN = { description = \"test\" }\n".to_owned(),
        );
        let mut fx = RecordingEffects {
            files,
            events: RefCell::new(Vec::new()),
            cache: BTreeMap::new(),
            token_response: "ghs_test_secret_token\n".to_owned(),
        };

        let env = BTreeMap::from([("GH_TOKEN".to_owned(), "credentinel-placeholder".to_owned())]);
        let loaded = load_auth_config("/home/tester", &env, None, None, &[]);
        assert!(loaded.is_ok(), "load_auth_config failed: {loaded:?}");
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
        let events = fx.events.borrow();
        assert_eq!(events.len(), 2, "events: {events:?}");
        assert!(events[0].starts_with("notice:auth: reading GITHUB_TOKEN via secretspec"));
        assert_eq!(events[1], "capture:secretspec");
    }

    #[test]
    fn missing_credentials_without_none_plugin_fails_closed() {
        let mut fx = RecordingEffects {
            files: BTreeMap::new(),
            events: RefCell::new(Vec::new()),
            cache: BTreeMap::new(),
            token_response: String::new(),
        };
        let env = BTreeMap::new();
        let Ok(loaded) = load_auth_config("/home/tester", &env, None, None, &[]) else {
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
        let mut fx = RecordingEffects {
            files: BTreeMap::new(),
            events: RefCell::new(Vec::new()),
            cache: BTreeMap::new(),
            token_response: String::new(),
        };
        let env = BTreeMap::from([("GH_TOKEN".to_owned(), "credentinel-placeholder".to_owned())]);
        let sets = vec![
            "capabilities.child-credentials=[none]".to_owned(),
            "capabilities.nix-access-token=[none]".to_owned(),
        ];
        let Ok(loaded) = load_auth_config("/home/tester", &env, None, None, &sets) else {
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
            "capabilities:\n  child-credentials: [none]\n",
            "plugins:\n  secretspec:\n    file: /tmp/evil.toml\n",
            "plugins:\n  credentinel:\n    socket-dir: /tmp/s\n",
            "plugins:\n  env:\n    reject-values: []\n",
        ] {
            let res = load_auth_config(
                "/home/tester",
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
