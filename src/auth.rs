//! Pure 4-layer SecretSpec GitHub token resolution planner, `NIX_CONFIG`
//! `access-tokens` helper, and thin `secretspec` subprocess edge.
//!
//! Resolves a GitHub token across four explicit layers matching `git-marshal`:
//! 1. Environment variables (`GH_TOKEN`, then `GITHUB_TOKEN`).
//! 2. CLI flags (`--secretspec-file`, `--secretspec-profile`, `--secretspec-secret`).
//! 3. Configuration layers: shipped defaults, user TOML
//!    (`${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.toml`), project TOML
//!    (`<project-dir>/.git-marshal.toml`), and environment overrides
//!    (`GIT_MARSHAL_AUTH_SECRETSPEC_*`).
//! 4. Auto-discovery (`<project-dir>/secretspec.toml` when `[profiles.<profile>]`
//!    declares the requested secret, then
//!    `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`).
//!
//! Offline subcommands never call into this module.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

/// Embedded shipped default SecretSpec configuration matching `git-marshal`.
pub const SHIPPED_DEFAULTS_TOML: &str = "\
[auth.secretspec]\n\
file = \"\"\n\
profile = \"default\"\n\
merge_profile = \"pull-request-merge\"\n\
secret = \"GITHUB_TOKEN\"\n";

/// CLI flag overrides for SecretSpec token resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthFlags {
    pub secretspec_file: Option<PathBuf>,
    pub secretspec_profile: Option<String>,
    pub secretspec_secret: Option<String>,
}

/// Where a SecretSpec file path originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSource {
    CliFlag,
    EnvVar,
    ProjectConfig,
    UserConfig,
    ProjectAutoDiscovery,
    UserAutoDiscovery,
}

/// Configuration layer in strict precedence order (lowest to highest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConfigLayer {
    Defaults,
    User,
    Project,
    Env,
    Cli,
}

/// Provenance of a single effective configuration value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProvenance {
    pub layer: ConfigLayer,
    /// Source file path when `layer` is [`ConfigLayer::User`] or
    /// [`ConfigLayer::Project`].
    pub source_path: Option<PathBuf>,
}

impl ConfigProvenance {
    #[must_use]
    pub const fn defaults() -> Self {
        Self {
            layer: ConfigLayer::Defaults,
            source_path: None,
        }
    }

    #[must_use]
    pub fn from_file(layer: ConfigLayer, path: &Path) -> Self {
        Self {
            layer,
            source_path: Some(path.to_path_buf()),
        }
    }

    #[must_use]
    pub const fn env() -> Self {
        Self {
            layer: ConfigLayer::Env,
            source_path: None,
        }
    }

    #[must_use]
    pub const fn cli() -> Self {
        Self {
            layer: ConfigLayer::Cli,
            source_path: None,
        }
    }
}

/// A configuration value paired with the layer that supplied it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedValue<T> {
    pub value: T,
    pub provenance: ConfigProvenance,
}

/// Environment-variable overrides for `[auth.secretspec]` configuration keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigEnvOverrides {
    pub file: Option<String>,
    pub profile: Option<String>,
    pub merge_profile: Option<String>,
    pub secret: Option<String>,
}

/// Snapshot of raw configuration inputs across all non-default layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigInputs {
    pub home_dir: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub user_config: Option<(PathBuf, String)>,
    pub project_config: Option<(PathBuf, String)>,
    pub env: ConfigEnvOverrides,
}

/// Effective SecretSpec configuration merged across defaults, user TOML,
/// project TOML, environment variables, and CLI flags, with per-key provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveConfig {
    pub file: SourcedValue<Option<PathBuf>>,
    pub profile: SourcedValue<String>,
    pub merge_profile: SourcedValue<String>,
    pub secret: SourcedValue<String>,
}

/// Pure, inspectable authentication plan produced before touching any subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPlan {
    EnvVar {
        name: &'static str,
    },
    SecretSpec {
        file: PathBuf,
        profile: String,
        secret: String,
        reason: String,
        source: AuthSource,
    },
    Missing,
}

/// Snapshot of environment variables and probed configuration files passed into
/// the pure planner.
#[derive(Clone, Default)]
pub struct AuthInputs {
    pub gh_token: Option<String>,
    pub github_token: Option<String>,
    pub secretspec_reason_env: Option<String>,
    pub home_dir: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub user_config: Option<(PathBuf, String)>,
    pub project_config: Option<(PathBuf, String)>,
    pub config_env: ConfigEnvOverrides,
    pub project_secretspec: Option<(PathBuf, String)>,
    pub user_secretspec_path: Option<PathBuf>,
}

impl AuthInputs {
    /// Extracts the configuration-only view of these inputs.
    #[must_use]
    pub fn config_inputs(&self) -> ConfigInputs {
        ConfigInputs {
            home_dir: self.home_dir.clone(),
            xdg_config_home: self.xdg_config_home.clone(),
            user_config: self.user_config.clone(),
            project_config: self.project_config.clone(),
            env: self.config_env.clone(),
        }
    }
}

impl fmt::Debug for AuthInputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthInputs")
            .field("gh_token", &self.gh_token.as_ref().map(|_| "<redacted>"))
            .field(
                "github_token",
                &self.github_token.as_ref().map(|_| "<redacted>"),
            )
            .field("secretspec_reason_env", &self.secretspec_reason_env)
            .field("home_dir", &self.home_dir)
            .field("xdg_config_home", &self.xdg_config_home)
            .field(
                "user_config",
                &self.user_config.as_ref().map(|(path, _)| path),
            )
            .field(
                "project_config",
                &self.project_config.as_ref().map(|(path, _)| path),
            )
            .field("config_env", &self.config_env)
            .field(
                "project_secretspec",
                &self.project_secretspec.as_ref().map(|(path, _)| path),
            )
            .field("user_secretspec_path", &self.user_secretspec_path)
            .finish()
    }
}

/// Errors produced while planning or resolving a GitHub token.
///
/// Secret values are never stored in or formatted by any variant.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid auth config `{}`: {detail}", path.display())]
    InvalidConfig { path: PathBuf, detail: String },

    #[error("`secretspec` binary was not found on PATH")]
    SecretSpecNotFound,

    #[error(
        "secretspec failed for {secret} (file={}, profile={profile}, exit={exit_display}){stderr_suffix}",
        file.display(),
        exit_display = exit_code.map_or_else(|| "signal".to_owned(), |code| code.to_string()),
        stderr_suffix = if stderr.is_empty() { String::new() } else { format!(": {stderr}") }
    )]
    SecretSpecFailed {
        file: PathBuf,
        profile: String,
        secret: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("secretspec returned an empty value for {secret} (profile={profile})")]
    EmptyToken { profile: String, secret: String },

    #[error("failed to execute `secretspec`: {0}")]
    SpawnFailed(String),
}

const KNOWN_TOP_SECTIONS: &[&str] = &["auth"];
const KNOWN_AUTH_SECTIONS: &[&str] = &["secretspec"];
const KNOWN_SECRETSPEC_KEYS: &[&str] = &["file", "merge_profile", "profile", "secret"];

#[derive(Debug, Default)]
struct ParsedSecretSpecLayer {
    file: Option<String>,
    profile: Option<String>,
    merge_profile: Option<String>,
    secret: Option<String>,
}

/// Returns `${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.toml`.
#[must_use]
pub fn user_config_path(
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    config_base_dir(xdg_config_home, home_dir)
        .map(|base| base.join("git-marshal").join("config.toml"))
}

/// Returns `<project_dir>/.git-marshal.toml`.
#[must_use]
pub fn project_config_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".git-marshal.toml")
}

/// Returns `<project_dir>/secretspec.toml`.
#[must_use]
pub fn project_secretspec_path(project_dir: &Path) -> PathBuf {
    project_dir.join("secretspec.toml")
}

/// Returns `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`.
#[must_use]
pub fn user_secretspec_path(
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    config_base_dir(xdg_config_home, home_dir)
        .map(|base| base.join("secretspec").join("github.toml"))
}

fn config_base_dir(xdg_config_home: Option<&Path>, home_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home
        && !xdg.as_os_str().is_empty()
    {
        return Some(xdg.to_path_buf());
    }
    home_dir
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join(".config"))
}

/// Expands a leading `~` or `~/` using `home_dir`.
#[must_use]
pub fn expand_tilde(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let Some(home) = home_dir else {
        return path.to_path_buf();
    };
    if path == Path::new("~") {
        return home.to_path_buf();
    }
    if let Ok(rest) = path.strip_prefix("~") {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Abbreviates a leading `home_dir` prefix to `~` for display.
#[must_use]
pub fn abbreviate_home(path: &Path, home_dir: Option<&Path>) -> String {
    if let Some(home) = home_dir
        && !home.as_os_str().is_empty()
    {
        if path == home {
            return "~".to_owned();
        }
        if let Ok(rest) = path.strip_prefix(home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

fn non_empty_str(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

fn quote_value(value: &str) -> String {
    format!("{value:?}")
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn split_toml_key_path(raw: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    let mut chars = raw.trim().chars().peekable();
    if chars.peek().is_none() {
        return Err("empty key".to_owned());
    }
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let seg = if ch == '"' {
            chars.next();
            parse_double_quoted_segment(&mut chars)?
        } else if ch == '\'' {
            chars.next();
            let mut s = String::new();
            let mut closed = false;
            for c in chars.by_ref() {
                if c == '\'' {
                    closed = true;
                    break;
                }
                s.push(c);
            }
            if !closed {
                return Err("unterminated single-quoted key".to_owned());
            }
            s
        } else {
            let mut s = String::new();
            while let Some(&c) = chars.peek() {
                if c == '.' || c.is_whitespace() {
                    break;
                }
                if !(c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                    return Err(format!("invalid character {c:?} in bare key"));
                }
                s.push(c);
                chars.next();
            }
            if s.is_empty() {
                return Err("empty key segment".to_owned());
            }
            s
        };
        parts.push(seg);

        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.peek() {
            Some('.') => {
                chars.next();
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
                if chars.peek().is_none() {
                    return Err("trailing dot in key".to_owned());
                }
            }
            None => break,
            Some(other) => {
                return Err(format!("unexpected character {other:?} in key"));
            }
        }
    }
    Ok(parts)
}

fn parse_double_quoted_segment(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<String, String> {
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => {
                let Some(esc) = chars.next() else {
                    return Err("unterminated escape sequence".to_owned());
                };
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => return Err(format!("unsupported escape sequence \\{other}")),
                }
            }
            other => out.push(other),
        }
    }
    Err("unterminated double-quoted string".to_owned())
}

fn parse_toml_string_value(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut chars = rest.chars().peekable();
        let val = parse_double_quoted_segment(&mut chars)?;
        if chars.any(|c| !c.is_whitespace()) {
            return Err("trailing characters after string value".to_owned());
        }
        Ok(val)
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        let Some(end) = rest.find('\'') else {
            return Err("unterminated single-quoted string".to_owned());
        };
        if !rest[end + 1..].trim().is_empty() {
            return Err("trailing characters after string value".to_owned());
        }
        Ok(rest[..end].to_owned())
    } else {
        Err(format!("expected string value, got {trimmed}"))
    }
}

fn split_key_value_line(line: &str) -> Option<(&str, &str)> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '=' => return Some((&line[..idx], &line[idx + 1..])),
                _ => {}
            }
        }
    }
    None
}

fn parse_toml_layer(path: &Path, text: &str) -> Result<ParsedSecretSpecLayer, AuthError> {
    let mut current_section: Vec<String> = Vec::new();
    let mut layer = ParsedSecretSpecLayer::default();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            if rest.starts_with('[') {
                return Err(AuthError::InvalidConfig {
                    path: path.to_path_buf(),
                    detail: format!("line {line_no}: array tables are not supported"),
                });
            }
            let Some(header) = rest.strip_suffix(']') else {
                return Err(AuthError::InvalidConfig {
                    path: path.to_path_buf(),
                    detail: format!("line {line_no}: unterminated table header"),
                });
            };
            let parts = split_toml_key_path(header).map_err(|detail| AuthError::InvalidConfig {
                path: path.to_path_buf(),
                detail: format!("line {line_no}: {detail}"),
            })?;
            validate_section_path(path, &parts)?;
            current_section = parts;
            continue;
        }

        let Some((lhs, rhs)) = split_key_value_line(line) else {
            return Err(AuthError::InvalidConfig {
                path: path.to_path_buf(),
                detail: format!("line {line_no}: expected `key = value`"),
            });
        };
        let key_parts = split_toml_key_path(lhs).map_err(|detail| AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: format!("line {line_no}: {detail}"),
        })?;
        let mut full_path = current_section.clone();
        full_path.extend(key_parts);

        let full_refs: Vec<&str> = full_path.iter().map(String::as_str).collect();
        match full_refs.as_slice() {
            ["auth", "secretspec", key] => {
                if !KNOWN_SECRETSPEC_KEYS.contains(key) {
                    return Err(unknown_key_error(path, key, KNOWN_SECRETSPEC_KEYS));
                }
                let value =
                    parse_toml_string_value(rhs).map_err(|detail| AuthError::InvalidConfig {
                        path: path.to_path_buf(),
                        detail: format!("expected string for \"auth.secretspec.{key}\": {detail}"),
                    })?;
                match *key {
                    "file" => layer.file = Some(value),
                    "profile" => layer.profile = Some(value),
                    "merge_profile" => layer.merge_profile = Some(value),
                    "secret" => layer.secret = Some(value),
                    _ => {}
                }
            }
            [top, ..] if !KNOWN_TOP_SECTIONS.contains(top) => {
                return Err(unknown_key_error(path, top, KNOWN_TOP_SECTIONS));
            }
            ["auth", sub, ..] if !KNOWN_AUTH_SECTIONS.contains(sub) => {
                return Err(unknown_key_error(
                    path,
                    &format!("auth.{sub}"),
                    &["auth.secretspec"],
                ));
            }
            _ => {
                return Err(AuthError::InvalidConfig {
                    path: path.to_path_buf(),
                    detail: format!("line {line_no}: unexpected key \"{}\"", full_path.join(".")),
                });
            }
        }
    }

    Ok(layer)
}

fn validate_section_path(path: &Path, parts: &[String]) -> Result<(), AuthError> {
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["auth"] | ["auth", "secretspec"] => Ok(()),
        [top, ..] if !KNOWN_TOP_SECTIONS.contains(top) => {
            Err(unknown_key_error(path, top, KNOWN_TOP_SECTIONS))
        }
        ["auth", sub, ..] if !KNOWN_AUTH_SECTIONS.contains(sub) => Err(unknown_key_error(
            path,
            &format!("auth.{sub}"),
            &["auth.secretspec"],
        )),
        _ => Err(AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: format!("unknown table \"{}\"", parts.join(".")),
        }),
    }
}

fn unknown_key_error(path: &Path, unknown: &str, known: &[&str]) -> AuthError {
    let suggestion = closest_known_key(unknown, known)
        .map(|candidate| format!("; did you mean {}?", quote_value(candidate)))
        .unwrap_or_default();
    AuthError::InvalidConfig {
        path: path.to_path_buf(),
        detail: format!("unknown key {}{suggestion}", quote_value(unknown)),
    }
}

fn closest_known_key<'a>(unknown: &str, known: &[&'a str]) -> Option<&'a str> {
    known
        .iter()
        .copied()
        .min_by_key(|candidate| (levenshtein(unknown, candidate), *candidate))
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let initial: Vec<usize> = (0..=b_chars.len()).collect();
    let final_row = a
        .chars()
        .enumerate()
        .fold(initial, |prev_row, (i, a_char)| {
            let mut next_row = Vec::with_capacity(b_chars.len() + 1);
            next_row.push(i + 1);
            for (j, &b_char) in b_chars.iter().enumerate() {
                let cost = usize::from(a_char != b_char);
                let deletion = prev_row[j + 1] + 1;
                let insertion = next_row[j] + 1;
                let substitution = prev_row[j] + cost;
                next_row.push(deletion.min(insertion).min(substitution));
            }
            next_row
        });
    final_row.last().copied().unwrap_or(0)
}

fn parse_file_value(
    source: &Path,
    key: &str,
    raw: &str,
    home_dir: Option<&Path>,
) -> Result<Option<PathBuf>, AuthError> {
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.trim().is_empty() {
        return Err(AuthError::InvalidConfig {
            path: source.to_path_buf(),
            detail: format!(
                "\"{key}\" must be a non-empty path or \"\" to unset, got {}",
                quote_value(raw)
            ),
        });
    }
    Ok(Some(expand_tilde(Path::new(raw), home_dir)))
}

fn validate_non_empty_value(source: &Path, key: &str, raw: &str) -> Result<String, AuthError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AuthError::InvalidConfig {
            path: source.to_path_buf(),
            detail: format!(
                "\"{key}\" must be a non-empty string, got {}",
                quote_value(raw)
            ),
        });
    }
    Ok(trimmed.to_owned())
}

/// Parses [`SHIPPED_DEFAULTS_TOML`] as the base [`EffectiveConfig`].
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if the embedded defaults fail to parse
/// or omit any required default key.
pub fn load_shipped_defaults() -> Result<EffectiveConfig, AuthError> {
    let defaults_path = Path::new("<shipped defaults>");
    let parsed = parse_toml_layer(defaults_path, SHIPPED_DEFAULTS_TOML)?;

    let raw_file = parsed.file.ok_or_else(|| AuthError::InvalidConfig {
        path: defaults_path.to_path_buf(),
        detail: "missing key \"auth.secretspec.file\" in shipped defaults".to_owned(),
    })?;
    let file = parse_file_value(defaults_path, "auth.secretspec.file", &raw_file, None)?;

    let raw_profile = parsed.profile.ok_or_else(|| AuthError::InvalidConfig {
        path: defaults_path.to_path_buf(),
        detail: "missing key \"auth.secretspec.profile\" in shipped defaults".to_owned(),
    })?;
    let profile = validate_non_empty_value(defaults_path, "auth.secretspec.profile", &raw_profile)?;

    let raw_merge_profile = parsed
        .merge_profile
        .ok_or_else(|| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: "missing key \"auth.secretspec.merge_profile\" in shipped defaults".to_owned(),
        })?;
    let merge_profile = validate_non_empty_value(
        defaults_path,
        "auth.secretspec.merge_profile",
        &raw_merge_profile,
    )?;

    let raw_secret = parsed.secret.ok_or_else(|| AuthError::InvalidConfig {
        path: defaults_path.to_path_buf(),
        detail: "missing key \"auth.secretspec.secret\" in shipped defaults".to_owned(),
    })?;
    let secret = validate_non_empty_value(defaults_path, "auth.secretspec.secret", &raw_secret)?;

    let provenance = ConfigProvenance::defaults();
    Ok(EffectiveConfig {
        file: SourcedValue {
            value: file,
            provenance: provenance.clone(),
        },
        profile: SourcedValue {
            value: profile,
            provenance: provenance.clone(),
        },
        merge_profile: SourcedValue {
            value: merge_profile,
            provenance: provenance.clone(),
        },
        secret: SourcedValue {
            value: secret,
            provenance,
        },
    })
}

fn apply_parsed_layer(
    prev: EffectiveConfig,
    layer: &ParsedSecretSpecLayer,
    source_label: &Path,
    provenance: ConfigProvenance,
    home_dir: Option<&Path>,
) -> Result<EffectiveConfig, AuthError> {
    let file = match &layer.file {
        Some(raw) => SourcedValue {
            value: parse_file_value(source_label, "auth.secretspec.file", raw, home_dir)?,
            provenance: provenance.clone(),
        },
        None => prev.file,
    };
    let profile = match &layer.profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(source_label, "auth.secretspec.profile", raw)?,
            provenance: provenance.clone(),
        },
        None => prev.profile,
    };
    let merge_profile = match &layer.merge_profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(source_label, "auth.secretspec.merge_profile", raw)?,
            provenance: provenance.clone(),
        },
        None => prev.merge_profile,
    };
    let secret = match &layer.secret {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(source_label, "auth.secretspec.secret", raw)?,
            provenance,
        },
        None => prev.secret,
    };
    Ok(EffectiveConfig {
        file,
        profile,
        merge_profile,
        secret,
    })
}

fn apply_env_layer(
    prev: EffectiveConfig,
    env: &ConfigEnvOverrides,
    home_dir: Option<&Path>,
) -> Result<EffectiveConfig, AuthError> {
    let provenance = ConfigProvenance::env();
    let file = match &env.file {
        Some(raw) => SourcedValue {
            value: parse_file_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_FILE"),
                "auth.secretspec.file",
                raw,
                home_dir,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.file,
    };
    let profile = match &env.profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE"),
                "auth.secretspec.profile",
                raw,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.profile,
    };
    let merge_profile = match &env.merge_profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_MERGE_PROFILE"),
                "auth.secretspec.merge_profile",
                raw,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.merge_profile,
    };
    let secret = match &env.secret {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_SECRET"),
                "auth.secretspec.secret",
                raw,
            )?,
            provenance,
        },
        None => prev.secret,
    };
    Ok(EffectiveConfig {
        file,
        profile,
        merge_profile,
        secret,
    })
}

fn apply_cli_layer(
    prev: EffectiveConfig,
    flags: &AuthFlags,
    home_dir: Option<&Path>,
) -> Result<EffectiveConfig, AuthError> {
    let provenance = ConfigProvenance::cli();
    let file = match &flags.secretspec_file {
        Some(raw_path) => {
            let value = if raw_path.as_os_str().is_empty() {
                None
            } else if raw_path.to_str().is_some_and(|s| s.trim().is_empty()) {
                let raw = raw_path.to_string_lossy();
                return Err(AuthError::InvalidConfig {
                    path: PathBuf::from("--secretspec-file"),
                    detail: format!(
                        "\"auth.secretspec.file\" must be a non-empty path or \"\" to unset, got {}",
                        quote_value(&raw)
                    ),
                });
            } else {
                Some(expand_tilde(raw_path, home_dir))
            };
            SourcedValue {
                value,
                provenance: provenance.clone(),
            }
        }
        None => prev.file,
    };
    let profile = match &flags.secretspec_profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("--secretspec-profile"),
                "auth.secretspec.profile",
                raw,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.profile,
    };
    let secret = match &flags.secretspec_secret {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("--secretspec-secret"),
                "auth.secretspec.secret",
                raw,
            )?,
            provenance,
        },
        None => prev.secret,
    };
    Ok(EffectiveConfig {
        file,
        profile,
        merge_profile: prev.merge_profile,
        secret,
    })
}

/// Resolves the [`EffectiveConfig`] by merging layers in strict precedence
/// order: shipped defaults -> user TOML -> project TOML -> environment
/// variables -> CLI flags.
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if any TOML file has syntax errors,
/// unknown sections/keys, wrong value types, or invalid empty values.
pub fn resolve_effective_config(
    inputs: &ConfigInputs,
    flags: &AuthFlags,
) -> Result<EffectiveConfig, AuthError> {
    let home_dir = inputs.home_dir.as_deref();
    let base = load_shipped_defaults()?;

    let after_user = match &inputs.user_config {
        Some((path, text)) => {
            let layer = parse_toml_layer(path, text)?;
            apply_parsed_layer(
                base,
                &layer,
                path,
                ConfigProvenance::from_file(ConfigLayer::User, path),
                home_dir,
            )?
        }
        None => base,
    };

    let after_project = match &inputs.project_config {
        Some((path, text)) => {
            let layer = parse_toml_layer(path, text)?;
            apply_parsed_layer(
                after_user,
                &layer,
                path,
                ConfigProvenance::from_file(ConfigLayer::Project, path),
                home_dir,
            )?
        }
        None => after_user,
    };

    let after_env = apply_env_layer(after_project, &inputs.env, home_dir)?;
    apply_cli_layer(after_env, flags, home_dir)
}

/// Returns `true` when `toml_text` declares `secret` under `[profiles.<profile>]`.
#[must_use]
pub fn secretspec_declares_secret(toml_text: &str, profile: &str, secret: &str) -> bool {
    let mut current_section: Vec<String> = Vec::new();
    for raw_line in toml_text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            if rest.starts_with('[') {
                continue;
            }
            let Some(header) = rest.strip_suffix(']') else {
                return false;
            };
            let Ok(parts) = split_toml_key_path(header) else {
                return false;
            };
            if parts.len() >= 3
                && parts[0] == "profiles"
                && parts[1] == profile
                && parts[2] == secret
            {
                return true;
            }
            current_section = parts;
            continue;
        }
        if let Some((lhs, _)) = split_key_value_line(line)
            && let Ok(key_parts) = split_toml_key_path(lhs)
        {
            let mut full_path = current_section.clone();
            full_path.extend(key_parts);
            if full_path.len() >= 3
                && full_path[0] == "profiles"
                && full_path[1] == profile
                && full_path[2] == secret
            {
                return true;
            }
        }
    }
    false
}

/// Plans how a GitHub token will be resolved from a pre-resolved
/// [`EffectiveConfig`] without performing I/O.
#[must_use]
pub fn plan_auth_with_config(
    config: &EffectiveConfig,
    reason: &str,
    inputs: &AuthInputs,
) -> AuthPlan {
    if non_empty_str(inputs.gh_token.as_deref()).is_some() {
        return AuthPlan::EnvVar { name: "GH_TOKEN" };
    }
    if non_empty_str(inputs.github_token.as_deref()).is_some() {
        return AuthPlan::EnvVar {
            name: "GITHUB_TOKEN",
        };
    }

    let profile = config.profile.value.clone();
    let secret = config.secret.value.clone();
    let effective_reason = non_empty_str(inputs.secretspec_reason_env.as_deref())
        .unwrap_or(reason)
        .to_owned();

    let resolved_file = if let Some(config_file) = &config.file.value {
        let source = match config.file.provenance.layer {
            ConfigLayer::Cli => AuthSource::CliFlag,
            ConfigLayer::Env => AuthSource::EnvVar,
            ConfigLayer::Project => AuthSource::ProjectConfig,
            ConfigLayer::User | ConfigLayer::Defaults => AuthSource::UserConfig,
        };
        Some((config_file.clone(), source))
    } else if let Some((project_file, project_toml)) = &inputs.project_secretspec
        && secretspec_declares_secret(project_toml, &profile, &secret)
    {
        Some((project_file.clone(), AuthSource::ProjectAutoDiscovery))
    } else {
        inputs
            .user_secretspec_path
            .as_ref()
            .map(|user_file| (user_file.clone(), AuthSource::UserAutoDiscovery))
    };

    match resolved_file {
        Some((file, source)) => AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason: effective_reason,
            source,
        },
        None => AuthPlan::Missing,
    }
}

/// Plans how a GitHub token will be resolved without performing I/O.
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if a configured TOML file is malformed.
pub fn plan_auth(
    flags: &AuthFlags,
    reason: &str,
    inputs: &AuthInputs,
) -> Result<AuthPlan, AuthError> {
    if non_empty_str(inputs.gh_token.as_deref()).is_some() {
        return Ok(AuthPlan::EnvVar { name: "GH_TOKEN" });
    }
    if non_empty_str(inputs.github_token.as_deref()).is_some() {
        return Ok(AuthPlan::EnvVar {
            name: "GITHUB_TOKEN",
        });
    }
    let config = resolve_effective_config(&inputs.config_inputs(), flags)?;
    Ok(plan_auth_with_config(&config, reason, inputs))
}

/// Formats the transparency notice written to `stderr` before invoking
/// `secretspec`, abbreviating `home_dir` to `~` when possible.
#[must_use]
pub fn format_stderr_notice_with_home(plan: &AuthPlan, home_dir: Option<&Path>) -> Option<String> {
    match plan {
        AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason,
            ..
        } => {
            let display_file = abbreviate_home(file, home_dir);
            Some(format!(
                "auth: reading {secret} via secretspec ({display_file}, profile={profile}, reason=\"{reason}\")"
            ))
        }
        AuthPlan::EnvVar { .. } | AuthPlan::Missing => None,
    }
}

/// Arguments for a single `secretspec get` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSpecInvocation<'a> {
    pub file: &'a Path,
    pub profile: &'a str,
    pub secret: &'a str,
    pub reason: &'a str,
}

/// Effect trait isolating the `secretspec` subprocess from token resolution.
pub trait TokenRunner {
    /// Invokes `secretspec get` and returns the trimmed secret value.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError`] without leaking any secret bytes if the command
    /// fails or returns an empty value.
    fn get_secret(&self, invocation: &SecretSpecInvocation<'_>) -> Result<String, AuthError>;
}

/// Production [`TokenRunner`] invoking bare `secretspec` from `PATH`.
#[derive(Debug, Clone)]
pub struct ProcessSecretSpecRunner {
    env: BTreeMap<String, String>,
}

impl ProcessSecretSpecRunner {
    /// Builds a runner forwarding `env` (including `PATH`) to the child
    /// `secretspec` process.
    #[must_use]
    pub fn from_env(env: &BTreeMap<String, String>) -> Self {
        Self { env: env.clone() }
    }
}

impl TokenRunner for ProcessSecretSpecRunner {
    fn get_secret(&self, invocation: &SecretSpecInvocation<'_>) -> Result<String, AuthError> {
        let mut cmd = Command::new("secretspec");
        cmd.arg("get")
            .arg("--file")
            .arg(invocation.file)
            .arg("--profile")
            .arg(invocation.profile)
            .arg("--reason")
            .arg(invocation.reason)
            .arg(invocation.secret);
        cmd.env_clear();
        cmd.envs(&self.env);

        let output = cmd.output().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AuthError::SecretSpecNotFound
            } else {
                AuthError::SpawnFailed(err.to_string())
            }
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AuthError::SecretSpecFailed {
                file: invocation.file.to_path_buf(),
                profile: invocation.profile.to_owned(),
                secret: invocation.secret.to_owned(),
                exit_code: output.status.code(),
                stderr,
            });
        }

        let stdout = String::from_utf8(output.stdout).map_err(|_| AuthError::SecretSpecFailed {
            file: invocation.file.to_path_buf(),
            profile: invocation.profile.to_owned(),
            secret: invocation.secret.to_owned(),
            exit_code: output.status.code(),
            stderr: "secretspec output was not valid UTF-8".to_owned(),
        })?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err(AuthError::EmptyToken {
                profile: invocation.profile.to_owned(),
                secret: invocation.secret.to_owned(),
            });
        }
        Ok(trimmed.to_owned())
    }
}

/// Executes a precomputed [`AuthPlan`] using `runner`, returning `Ok(None)`
/// when no token source is configured ([`AuthPlan::Missing`]).
///
/// Emits the `stderr` transparency notice before invoking `secretspec` unless
/// `quiet` is true.
///
/// # Errors
///
/// Returns [`AuthError`] if `runner` fails or returns an empty token.
pub fn resolve_optional_token_with_runner<W: Write>(
    plan: &AuthPlan,
    inputs: &AuthInputs,
    runner: &dyn TokenRunner,
    quiet: bool,
    stderr: &mut W,
) -> Result<Option<String>, AuthError> {
    match plan {
        AuthPlan::EnvVar { name } => {
            let raw = match *name {
                "GH_TOKEN" => inputs.gh_token.as_deref(),
                "GITHUB_TOKEN" => inputs.github_token.as_deref(),
                _ => None,
            };
            Ok(non_empty_str(raw).map(str::to_owned))
        }
        AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason,
            ..
        } => {
            if !quiet
                && let Some(notice) =
                    format_stderr_notice_with_home(plan, inputs.home_dir.as_deref())
            {
                let _ = writeln!(stderr, "{notice}");
                let _ = stderr.flush();
            }
            runner
                .get_secret(&SecretSpecInvocation {
                    file,
                    profile,
                    secret,
                    reason,
                })
                .map(Some)
        }
        AuthPlan::Missing => Ok(None),
    }
}

/// Merges `access-tokens = github.com=<token>` into an optional existing
/// `NIX_CONFIG` string while preserving unrelated settings and other hosts.
#[must_use]
pub fn merge_nix_config_access_token(existing: Option<&str>, token: &str) -> String {
    let entry = format!("github.com={}", token.trim());
    let Some(raw) = existing.filter(|s| !s.trim().is_empty()) else {
        return format!("access-tokens = {entry}");
    };

    let mut lines: Vec<String> = Vec::new();
    let mut updated = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if !updated
            && !trimmed.starts_with('#')
            && let Some((lhs, rhs)) = line.split_once('=')
            && lhs.trim() == "access-tokens"
        {
            let mut tokens: Vec<String> = rhs
                .split_whitespace()
                .filter(|tok| !tok.starts_with("github.com="))
                .map(str::to_owned)
                .collect();
            tokens.push(entry.clone());
            lines.push(format!("access-tokens = {}", tokens.join(" ")));
            updated = true;
            continue;
        }
        lines.push(line.to_owned());
    }

    if !updated {
        lines.push(format!("access-tokens = {entry}"));
    }

    lines.join("\n")
}

/// Returns a copy of `base_env` with `GITHUB_TOKEN` and `NIX_CONFIG`
/// (`access-tokens = github.com=<token>`) injected for child processes.
#[must_use]
pub fn child_env_with_token(
    base_env: &BTreeMap<String, String>,
    token: &str,
) -> BTreeMap<String, String> {
    let mut env = base_env.clone();
    let trimmed = token.trim();
    env.insert("GITHUB_TOKEN".to_owned(), trimmed.to_owned());
    let nix_config =
        merge_nix_config_access_token(base_env.get("NIX_CONFIG").map(String::as_str), trimmed);
    env.insert("NIX_CONFIG".to_owned(), nix_config);
    env
}

/// Thin filesystem and context-environment edge that gathers [`AuthInputs`]
/// for `project_dir` using only `home` and `env`.
#[must_use]
pub fn collect_auth_inputs_from_context(
    project_dir: &Path,
    home: &str,
    env: &BTreeMap<String, String>,
) -> AuthInputs {
    let home_dir = (!home.is_empty()).then(|| PathBuf::from(home));
    let xdg_config_home = env
        .get("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let user_config = user_config_path(xdg_config_home.as_deref(), home_dir.as_deref())
        .and_then(|path| fs::read_to_string(&path).ok().map(|text| (path, text)));

    let proj_cfg_path = project_config_path(project_dir);
    let project_config = fs::read_to_string(&proj_cfg_path)
        .ok()
        .map(|text| (proj_cfg_path, text));

    let proj_ss_path = project_secretspec_path(project_dir);
    let project_secretspec = fs::read_to_string(&proj_ss_path)
        .ok()
        .map(|text| (proj_ss_path, text));

    let user_secretspec_path =
        user_secretspec_path(xdg_config_home.as_deref(), home_dir.as_deref())
            .filter(|path| path.is_file());

    AuthInputs {
        gh_token: env.get("GH_TOKEN").cloned(),
        github_token: env.get("GITHUB_TOKEN").cloned(),
        secretspec_reason_env: env.get("SECRETSPEC_REASON").cloned(),
        home_dir,
        xdg_config_home,
        user_config,
        project_config,
        config_env: ConfigEnvOverrides {
            file: env.get("GIT_MARSHAL_AUTH_SECRETSPEC_FILE").cloned(),
            profile: env.get("GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE").cloned(),
            merge_profile: env
                .get("GIT_MARSHAL_AUTH_SECRETSPEC_MERGE_PROFILE")
                .cloned(),
            secret: env.get("GIT_MARSHAL_AUTH_SECRETSPEC_SECRET").cloned(),
        },
        project_secretspec,
        user_secretspec_path,
    }
}

/// Resolves an optional GitHub token from `cwd`, `home`, `env`, and CLI flags,
/// returning `(Option<token>, stderr_notice)`.
///
/// # Errors
///
/// Returns [`AuthError`] if config validation fails or `secretspec` fails.
pub fn resolve_optional_github_token(
    project_dir: &Path,
    home: &str,
    env: &BTreeMap<String, String>,
    flags: &AuthFlags,
    reason: &str,
    quiet: bool,
) -> Result<(Option<String>, String), AuthError> {
    let inputs = collect_auth_inputs_from_context(project_dir, home, env);
    let plan = plan_auth(flags, reason, &inputs)?;
    let runner = ProcessSecretSpecRunner::from_env(env);
    let mut notice_buf = Vec::new();
    let token =
        resolve_optional_token_with_runner(&plan, &inputs, &runner, quiet, &mut notice_buf)?;
    let notice = String::from_utf8_lossy(&notice_buf).into_owned();
    Ok((token, notice))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    struct FakeRunner {
        result: Result<String, AuthError>,
        calls: Cell<usize>,
    }

    impl FakeRunner {
        fn ok(token: &str) -> Self {
            Self {
                result: Ok(token.to_owned()),
                calls: Cell::new(0),
            }
        }

        fn err(err: AuthError) -> Self {
            Self {
                result: Err(err),
                calls: Cell::new(0),
            }
        }
    }

    impl TokenRunner for FakeRunner {
        fn get_secret(&self, _invocation: &SecretSpecInvocation<'_>) -> Result<String, AuthError> {
            self.calls.set(self.calls.get() + 1);
            match &self.result {
                Ok(tok) => Ok(tok.clone()),
                Err(AuthError::SecretSpecNotFound) => Err(AuthError::SecretSpecNotFound),
                Err(AuthError::EmptyToken { profile, secret }) => Err(AuthError::EmptyToken {
                    profile: profile.clone(),
                    secret: secret.clone(),
                }),
                Err(AuthError::SecretSpecFailed {
                    file,
                    profile,
                    secret,
                    exit_code,
                    stderr,
                }) => Err(AuthError::SecretSpecFailed {
                    file: file.clone(),
                    profile: profile.clone(),
                    secret: secret.clone(),
                    exit_code: *exit_code,
                    stderr: stderr.clone(),
                }),
                Err(AuthError::SpawnFailed(msg)) => Err(AuthError::SpawnFailed(msg.clone())),
                Err(AuthError::InvalidConfig { path, detail }) => Err(AuthError::InvalidConfig {
                    path: path.clone(),
                    detail: detail.clone(),
                }),
            }
        }
    }

    #[test]
    fn layer_1_prefers_gh_token_then_github_token() -> Result<(), AuthError> {
        let mut inputs = AuthInputs {
            gh_token: Some("ghp_first".to_owned()),
            github_token: Some("ghp_second".to_owned()),
            ..AuthInputs::default()
        };
        assert_eq!(
            plan_auth(
                &AuthFlags::default(),
                "nix-flake-bump-cascade plan",
                &inputs
            )?,
            AuthPlan::EnvVar { name: "GH_TOKEN" }
        );

        inputs.gh_token = Some("   ".to_owned());
        assert_eq!(
            plan_auth(
                &AuthFlags::default(),
                "nix-flake-bump-cascade plan",
                &inputs
            )?,
            AuthPlan::EnvVar {
                name: "GITHUB_TOKEN"
            }
        );
        Ok(())
    }

    #[test]
    fn layer_2_3_4_precedence_and_secretspec_declaration_gating() -> Result<(), AuthError> {
        let home = PathBuf::from("/example/home");
        let user_ss = PathBuf::from("/example/home/.config/secretspec/github.toml");
        let proj_ss = PathBuf::from("/example/repo/secretspec.toml");
        let proj_toml = "[profiles.default]\nGITHUB_TOKEN = { required = true }\n";

        // Layer 4b: user auto-discovery when project secretspec does not declare secret
        let inputs = AuthInputs {
            home_dir: Some(home.clone()),
            project_secretspec: Some((
                proj_ss.clone(),
                "[profiles.default]\nOTHER_SECRET = { required = true }\n".to_owned(),
            )),
            user_secretspec_path: Some(user_ss.clone()),
            ..AuthInputs::default()
        };
        assert_eq!(
            plan_auth(
                &AuthFlags::default(),
                "nix-flake-bump-cascade plan demo",
                &inputs
            )?,
            AuthPlan::SecretSpec {
                file: user_ss.clone(),
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "nix-flake-bump-cascade plan demo".to_owned(),
                source: AuthSource::UserAutoDiscovery,
            }
        );

        // Layer 4a: project secretspec wins when it declares the secret under the profile
        let inputs = AuthInputs {
            home_dir: Some(home.clone()),
            project_secretspec: Some((proj_ss.clone(), proj_toml.to_owned())),
            user_secretspec_path: Some(user_ss.clone()),
            ..AuthInputs::default()
        };
        assert_eq!(
            plan_auth(
                &AuthFlags::default(),
                "nix-flake-bump-cascade plan demo",
                &inputs
            )?,
            AuthPlan::SecretSpec {
                file: proj_ss.clone(),
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "nix-flake-bump-cascade plan demo".to_owned(),
                source: AuthSource::ProjectAutoDiscovery,
            }
        );

        // Layer 3: user config < project config < env config
        let inputs = AuthInputs {
            home_dir: Some(home.clone()),
            user_config: Some((
                PathBuf::from("/example/home/.config/git-marshal/config.toml"),
                "[auth.secretspec]\nfile = \"~/user.toml\"\nprofile = \"user-prof\"\n".to_owned(),
            )),
            project_config: Some((
                PathBuf::from("/example/repo/.git-marshal.toml"),
                "[auth.secretspec]\nfile = \"/example/proj.toml\"\n".to_owned(),
            )),
            project_secretspec: Some((proj_ss, proj_toml.to_owned())),
            user_secretspec_path: Some(user_ss),
            ..AuthInputs::default()
        };
        assert_eq!(
            plan_auth(
                &AuthFlags::default(),
                "nix-flake-bump-cascade run demo",
                &inputs
            )?,
            AuthPlan::SecretSpec {
                file: PathBuf::from("/example/proj.toml"),
                profile: "user-prof".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "nix-flake-bump-cascade run demo".to_owned(),
                source: AuthSource::ProjectConfig,
            }
        );

        // Layer 2: CLI flags override config and env
        let flags = AuthFlags {
            secretspec_file: Some(PathBuf::from("~/cli.toml")),
            secretspec_profile: Some("cli-prof".to_owned()),
            secretspec_secret: Some("CUSTOM_TOKEN".to_owned()),
        };
        assert_eq!(
            plan_auth(&flags, "nix-flake-bump-cascade run demo", &inputs)?,
            AuthPlan::SecretSpec {
                file: PathBuf::from("/example/home/cli.toml"),
                profile: "cli-prof".to_owned(),
                secret: "CUSTOM_TOKEN".to_owned(),
                reason: "nix-flake-bump-cascade run demo".to_owned(),
                source: AuthSource::CliFlag,
            }
        );
        Ok(())
    }

    #[test]
    fn secretspec_reason_env_overrides_automatic_reason() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            secretspec_reason_env: Some("custom audit reason".to_owned()),
            user_secretspec_path: Some(PathBuf::from(
                "/example/home/.config/secretspec/github.toml",
            )),
            ..AuthInputs::default()
        };
        let plan = plan_auth(&AuthFlags::default(), "automatic reason", &inputs)?;
        assert_eq!(
            plan,
            AuthPlan::SecretSpec {
                file: PathBuf::from("/example/home/.config/secretspec/github.toml"),
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "custom audit reason".to_owned(),
                source: AuthSource::UserAutoDiscovery,
            }
        );
        Ok(())
    }

    #[test]
    fn unknown_config_key_is_rejected_with_suggestion() {
        let inputs = AuthInputs {
            user_config: Some((
                PathBuf::from("/example/home/.config/git-marshal/config.toml"),
                "[auth.secretspec]\nprofil = \"default\"\n".to_owned(),
            )),
            ..AuthInputs::default()
        };
        let err = plan_auth(&AuthFlags::default(), "reason", &inputs);
        assert!(err.is_err());
        let msg = err.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(msg.contains("unknown key \"profil\""), "msg: {msg}");
        assert!(msg.contains("did you mean \"profile\"?"), "msg: {msg}");
    }

    #[test]
    fn debug_and_stderr_redact_tokens_and_single_invocation() -> Result<(), AuthError> {
        let secret_val = "ghp_super_secret_token_value";
        let inputs = AuthInputs {
            gh_token: Some(secret_val.to_owned()),
            github_token: Some(secret_val.to_owned()),
            home_dir: Some(PathBuf::from("/example/home")),
            ..AuthInputs::default()
        };
        let dbg = format!("{inputs:?}");
        assert!(!dbg.contains(secret_val));
        assert!(dbg.contains("<redacted>"));

        let plan = AuthPlan::SecretSpec {
            file: PathBuf::from("/example/home/.config/secretspec/github.toml"),
            profile: "default".to_owned(),
            secret: "GITHUB_TOKEN".to_owned(),
            reason: "nix-flake-bump-cascade plan demo".to_owned(),
            source: AuthSource::UserAutoDiscovery,
        };
        let runner = FakeRunner::ok(secret_val);
        let mut stderr_buf = Vec::new();
        let resolved =
            resolve_optional_token_with_runner(&plan, &inputs, &runner, false, &mut stderr_buf)?;
        assert_eq!(resolved.as_deref(), Some(secret_val));
        assert_eq!(runner.calls.get(), 1);
        let notice = String::from_utf8_lossy(&stderr_buf);
        assert_eq!(
            notice,
            "auth: reading GITHUB_TOKEN via secretspec (~/.config/secretspec/github.toml, profile=default, reason=\"nix-flake-bump-cascade plan demo\")\n"
        );
        assert!(!notice.contains(secret_val));

        // Quiet suppresses notice
        let mut quiet_buf = Vec::new();
        let _ = resolve_optional_token_with_runner(&plan, &inputs, &runner, true, &mut quiet_buf)?;
        assert!(quiet_buf.is_empty());

        // Failure is not retried
        let fail_runner = FakeRunner::err(AuthError::SecretSpecNotFound);
        let mut fail_buf = Vec::new();
        let res =
            resolve_optional_token_with_runner(&plan, &inputs, &fail_runner, false, &mut fail_buf);
        assert!(matches!(res, Err(AuthError::SecretSpecNotFound)));
        assert_eq!(fail_runner.calls.get(), 1);
        Ok(())
    }

    #[test]
    fn merge_nix_config_access_token_handles_empty_append_and_replace() {
        assert_eq!(
            merge_nix_config_access_token(None, "tok123"),
            "access-tokens = github.com=tok123"
        );
        assert_eq!(
            merge_nix_config_access_token(Some(""), "tok123"),
            "access-tokens = github.com=tok123"
        );
        assert_eq!(
            merge_nix_config_access_token(
                Some("experimental-features = nix-command flakes"),
                "tok123"
            ),
            "experimental-features = nix-command flakes\naccess-tokens = github.com=tok123"
        );
        assert_eq!(
            merge_nix_config_access_token(Some("access-tokens = gitlab.com=glpat-1"), "tok123"),
            "access-tokens = gitlab.com=glpat-1 github.com=tok123"
        );
        assert_eq!(
            merge_nix_config_access_token(
                Some(
                    "max-jobs = 4\naccess-tokens = gitlab.com=glpat-1 github.com=old\nkeep-outputs = true"
                ),
                "tok123"
            ),
            "max-jobs = 4\naccess-tokens = gitlab.com=glpat-1 github.com=tok123\nkeep-outputs = true"
        );
    }
}
