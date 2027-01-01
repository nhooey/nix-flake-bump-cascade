//! Pure plan schema, strict YAML parsing, layer merging over shipped defaults,
//! validation, and step branch rendering.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::template;

/// A YAML value parsed from a plan or defaults document.
#[derive(Debug, Clone, PartialEq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<YamlValue>),
    Map(BTreeMap<String, YamlValue>),
}

impl YamlValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Float(_)
            | Self::Seq(_)
            | Self::Map(_) => None,
        }
    }

    pub fn as_map(&self) -> Option<&BTreeMap<String, YamlValue>> {
        match self {
            Self::Map(m) => Some(m),
            Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Float(_)
            | Self::Str(_)
            | Self::Seq(_) => None,
        }
    }

    pub fn as_seq(&self) -> Option<&[YamlValue]> {
        match self {
            Self::Seq(s) => Some(s.as_slice()),
            Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Float(_)
            | Self::Str(_)
            | Self::Map(_) => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn get_path(&self, path: &[&str]) -> Option<&YamlValue> {
        path.iter()
            .try_fold(self, |cur, segment| cur.as_map()?.get(*segment))
    }
}

/// A path segment inside a YAML document.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathSegment {
    Key(String),
    Index(usize),
}

/// Metadata for a key parsed from a YAML document (used to check comments in defaults).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeyNode {
    pub path: Vec<PathSegment>,
    pub line: usize,
}

/// Result of parsing one YAML document.
#[derive(Debug, Clone)]
pub struct ParsedYaml {
    pub data: YamlValue,
    pub key_nodes: Vec<ParsedKeyNode>,
}

/// A parsed configuration layer (defaults, plan file, or manifest file).
#[derive(Debug, Clone)]
pub struct Layer {
    pub source: String,
    pub path: Option<String>,
    pub data: YamlValue,
}

/// Provenance of a leaf value in the merged configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub source: String,
    pub rank: usize,
}

/// A validated effective plan merged over defaults.
#[derive(Debug, Clone)]
pub struct EffectivePlan {
    pub config: YamlValue,
    pub origins: BTreeMap<Vec<PathSegment>, Origin>,
}

/// Input to `effective_plan`.
#[derive(Debug, Clone)]
pub struct EffectivePlanInput {
    pub defaults: Result<Layer, String>,
    pub plan: Result<Layer, String>,
    pub manifest: Option<Result<Layer, String>>,
    pub extra_layers: Vec<Layer>,
    pub plan_path: String,
    pub home: String,
}

/// A repository entry from the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    pub checkout: String,
    pub default_branch: String,
    pub worktree_dir: Option<String>,
}

/// A `rewrite-inputs` entry for a renamed repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteEntry {
    pub renamed_from: String,
    pub repository: String,
    pub input_names: BTreeMap<String, String>,
}

/// A resolved edge target repository after applying `rewrite-inputs` and `inputs` filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeRepository {
    pub repository: String,
    pub renamed_from: Option<String>,
}

/// A repository's flake directory configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlakeDirsConfig {
    Discover,
    Explicit(Vec<String>),
}

/// A `cut` entry in the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutEntry {
    pub flake: String,
    pub dir: String,
    pub input: String,
}

/// Minimal step info needed to render and validate step branch names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepBranchInput {
    pub id: String,
    pub repository: String,
    pub number: usize,
    pub dirs: Vec<String>,
    pub inputs: Vec<String>,
}

/// A validation error tied to a path in the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub path: Vec<PathSegment>,
    pub message: String,
    pub blame_plan: bool,
}

// ---------------------------------------------------------------------------
// Path & value rendering
// ---------------------------------------------------------------------------

fn is_bare_key(k: &str) -> bool {
    !k.is_empty()
        && k.chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

fn is_yaml_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}')
}

fn needs_escape(c: char) -> bool {
    c.is_control() || is_yaml_line_break(c)
}

fn double_quoted(s: &str) -> String {
    let escaped: String = s
        .chars()
        .map(|c| match c {
            '\\' => "\\\\".to_owned(),
            '"' => "\\\"".to_owned(),
            '\n' => "\\n".to_owned(),
            '\t' => "\\t".to_owned(),
            '\r' => "\\r".to_owned(),
            '\0' => "\\0".to_owned(),
            other if needs_escape(other) => format!("\\u{:04x}", other as u32),
            other => other.to_string(),
        })
        .collect();
    format!("\"{escaped}\"")
}

/// Formats a path like `limits.updates`, `cut[0].flake`, or
/// `repositories."octo/widgets".checkout`.
pub fn path_string(path: &[PathSegment]) -> String {
    path.iter()
        .enumerate()
        .map(|(i, seg)| match seg {
            PathSegment::Index(idx) => format!("[{idx}]"),
            PathSegment::Key(k) => {
                let dot = if i > 0 { "." } else { "" };
                if is_bare_key(k) {
                    format!("{dot}{k}")
                } else {
                    format!("{dot}{}", double_quoted(k))
                }
            }
        })
        .collect()
}

fn needs_yaml_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.chars().any(needs_escape) {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null" | "~" | "true" | "false" | "yes" | "no" | "on" | "off" | ".nan" | ".inf" | "-.inf"
    ) {
        return true;
    }
    if s.parse::<i64>().is_ok() || s.parse::<f64>().is_ok() {
        return true;
    }
    if s.starts_with([
        ' ', '\t', '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"',
        '%', '@', '`',
    ]) || s.ends_with([' ', '\t'])
        || s.contains(": ")
        || s.contains(" #")
        || s.contains(['{', '}', '[', ']', ','])
    {
        return true;
    }
    false
}

fn render_str(s: &str) -> String {
    if needs_yaml_quoting(s) {
        double_quoted(s)
    } else {
        s.to_owned()
    }
}

/// Renders a YAML value on a single line.
pub fn render_value(v: &YamlValue) -> String {
    match v {
        YamlValue::Null => "null".to_owned(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Int(i) => i.to_string(),
        YamlValue::Float(f) => {
            if f.is_nan() {
                ".nan".to_owned()
            } else if f.is_infinite() {
                if f.is_sign_negative() {
                    "-.inf".to_owned()
                } else {
                    ".inf".to_owned()
                }
            } else {
                f.to_string()
            }
        }
        YamlValue::Str(s) => render_str(s),
        YamlValue::Seq(items) => {
            let inner: Vec<String> = items.iter().map(render_value).collect();
            format!("[{}]", inner.join(", "))
        }
        YamlValue::Map(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", render_str(k), render_value(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

// ---------------------------------------------------------------------------
// Strict YAML parser (serde_yaml_ng + hygiene checks; zero yaml-rust2)
// ---------------------------------------------------------------------------

fn check_yaml_hygiene(text: &str) -> Result<(), String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut block_scalar_indent: Option<usize> = None;

    for (line_idx, raw_line) in lines.iter().enumerate() {
        let line_no = line_idx + 1;
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line);
        let indent = line.chars().take_while(|&c| c == ' ').count();

        if let Some(min_indent) = block_scalar_indent {
            if line.trim().is_empty() || indent > min_indent {
                continue;
            }
            block_scalar_indent = None;
        }

        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        let mut in_single = false;
        let mut in_double = false;
        let mut prev_allows_indicator = true;

        while i < chars.len() {
            let c = chars[i];
            if in_single {
                if c == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                if c == '\\' {
                    i += 2;
                    continue;
                }
                if c == '"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }

            if c == '#' && prev_allows_indicator {
                break;
            }
            if c == '\'' && prev_allows_indicator {
                in_single = true;
                prev_allows_indicator = false;
                i += 1;
                continue;
            }
            if c == '"' && prev_allows_indicator {
                in_double = true;
                prev_allows_indicator = false;
                i += 1;
                continue;
            }

            if prev_allows_indicator && matches!(c, '|' | '>') {
                let rest: String = chars[i + 1..].iter().collect();
                let trimmed = rest.trim();
                if trimmed.is_empty()
                    || trimmed.starts_with('#')
                    || trimmed
                        .chars()
                        .all(|ch| matches!(ch, '+' | '-' | '0'..='9'))
                {
                    block_scalar_indent = Some(indent);
                    break;
                }
            }

            if prev_allows_indicator {
                match c {
                    '&' => {
                        return Err(format!(
                            "has an anchor at line {line_no}, column {}; a plan takes no anchors or aliases",
                            i + 1
                        ));
                    }
                    '*' => {
                        return Err(format!(
                            "has an alias at line {line_no}, column {}; a plan takes no anchors or aliases",
                            i + 1
                        ));
                    }
                    '!' => {
                        return Err(format!(
                            "has a tag at line {line_no}, column {}; a plan takes no tags",
                            i + 1
                        ));
                    }
                    '<' if chars.get(i + 1) == Some(&'<')
                        && chars
                            .get(i + 2)
                            .is_some_and(|&n| n == ':' || n == ' ' || n == '\t') =>
                    {
                        return Err(format!(
                            "has a merge key, <<, at line {line_no}, column {}; a plan takes no merge keys",
                            i + 1
                        ));
                    }
                    _ => {}
                }
            }

            prev_allows_indicator =
                matches!(c, ' ' | '\t' | '[' | ']' | '{' | '}' | ',' | ':' | '-');
            i += 1;
        }
    }
    Ok(())
}

fn scan_block_key_nodes(text: &str) -> Vec<ParsedKeyNode> {
    let mut nodes = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut block_scalar_indent: Option<usize> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line);
        let trimmed = line.trim();
        let indent = line.chars().take_while(|&c| c == ' ').count();

        if let Some(min_indent) = block_scalar_indent {
            if trimmed.is_empty() || indent > min_indent {
                continue;
            }
            block_scalar_indent = None;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }

        if let Some((lhs, rhs)) = trimmed.split_once(':') {
            let key = lhs.trim().trim_matches('"').trim_matches('\'');
            if key.is_empty() {
                continue;
            }
            while stack.last().is_some_and(|(ind, _)| *ind >= indent) {
                stack.pop();
            }
            stack.push((indent, key.to_owned()));
            let path = stack
                .iter()
                .map(|(_, k)| PathSegment::Key(k.clone()))
                .collect();
            nodes.push(ParsedKeyNode {
                path,
                line: line_no,
            });
            let rhs_trim = rhs.trim();
            if rhs_trim == "|"
                || rhs_trim == ">"
                || rhs_trim.starts_with("| ")
                || rhs_trim.starts_with("> ")
            {
                block_scalar_indent = Some(indent);
            }
        }
    }
    nodes
}

struct StrictYamlSeed {
    path: Vec<PathSegment>,
}

impl<'de> DeserializeSeed<'de> for StrictYamlSeed {
    type Value = YamlValue;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictYamlVisitor { path: self.path })
    }
}

struct StrictYamlVisitor {
    path: Vec<PathSegment>,
}

impl<'de> Visitor<'de> for StrictYamlVisitor {
    type Value = YamlValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a strict YAML value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(YamlValue::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(YamlValue::Int(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        match i64::try_from(v) {
            Ok(i) => Ok(YamlValue::Int(i)),
            Err(_) => Ok(YamlValue::Float(v as f64)),
        }
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok(YamlValue::Float(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(YamlValue::Str(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(YamlValue::Str(v))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(YamlValue::Null)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(YamlValue::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        StrictYamlSeed { path: self.path }.deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        let mut idx = 0usize;
        while let Some(item) = {
            let mut next_path = self.path.clone();
            next_path.push(PathSegment::Index(idx));
            seq.next_element_seed(StrictYamlSeed { path: next_path })?
        } {
            items.push(item);
            idx += 1;
        }
        Ok(YamlValue::Seq(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries = BTreeMap::new();
        while let Some(raw_key) = map.next_key_seed(StrictYamlSeed {
            path: self.path.clone(),
        })? {
            let key = match raw_key {
                YamlValue::Str(s) => s,
                YamlValue::Null => "null".to_owned(),
                YamlValue::Bool(b) => b.to_string(),
                YamlValue::Int(i) => i.to_string(),
                YamlValue::Float(f) => f.to_string(),
                YamlValue::Seq(_) | YamlValue::Map(_) => {
                    return Err(serde::de::Error::custom(
                        "has a complex key, a mapping or a list; a plan's keys are strings",
                    ));
                }
            };
            if key == "<<" {
                return Err(serde::de::Error::custom(
                    "has a merge key, <<; a plan takes no merge keys",
                ));
            }
            let mut next_path = self.path.clone();
            next_path.push(PathSegment::Key(key.clone()));
            if entries.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "repeats key {}",
                    path_string(&next_path)
                )));
            }
            let value = map.next_value_seed(StrictYamlSeed { path: next_path })?;
            entries.insert(key, value);
        }
        Ok(YamlValue::Map(entries))
    }
}

/// Parses one YAML document strictly, rejecting anchors, aliases, tags, merge
/// keys, duplicate keys, complex keys, and multiple documents.
pub fn parse_yaml(text: &str) -> Result<ParsedYaml, String> {
    check_yaml_hygiene(text)?;
    let mut docs = serde_yaml_ng::Deserializer::from_str(text);
    let Some(first) = docs.next() else {
        return Ok(ParsedYaml {
            data: YamlValue::Null,
            key_nodes: Vec::new(),
        });
    };
    let data = StrictYamlSeed { path: Vec::new() }
        .deserialize(first)
        .map_err(|err| err.to_string().replace('\n', "; "))?;
    if docs.next().is_some() {
        return Err("has a second document; a plan holds one document".to_owned());
    }
    Ok(ParsedYaml {
        data,
        key_nodes: scan_block_key_nodes(text),
    })
}

/// Parses a file's YAML text into a `Layer` (which must be a mapping).
pub fn read_layer(source: &str, text: &str, path: Option<String>) -> Result<Layer, String> {
    let parsed = parse_yaml(text).map_err(|e| format!("{source}: {e}"))?;
    if !matches!(parsed.data, YamlValue::Map(_)) {
        return Err(format!(
            "{source}: must hold a mapping, not {}",
            render_value(&parsed.data)
        ));
    }
    Ok(Layer {
        source: source.to_owned(),
        path,
        data: parsed.data,
    })
}

// ---------------------------------------------------------------------------
// Path resolution
// ---------------------------------------------------------------------------

fn normalize_path(path: &Path) -> PathBuf {
    path.components().fold(PathBuf::new(), |mut acc, comp| {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !acc.pop() {
                    acc.push(comp.as_os_str());
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                acc.push(comp.as_os_str());
            }
        }
        acc
    })
}

/// Resolves `raw_path` against `base`, expanding `~` and `~/` to `home`,
/// returning `None` if it contains a NUL byte or is empty.
pub fn absolute_path(base: &str, home: &str, raw_path: &str) -> Option<String> {
    if raw_path.is_empty() || raw_path.contains('\0') {
        return None;
    }
    let expanded = if raw_path == "~" {
        home.to_owned()
    } else if let Some(rest) = raw_path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        raw_path.to_owned()
    };
    let candidate = PathBuf::from(&expanded);
    let combined = if candidate.is_absolute() {
        candidate
    } else {
        Path::new(base).join(candidate)
    };
    let normalized = normalize_path(&combined);
    Some(normalized.to_string_lossy().into_owned())
}

/// Parent directory of an absolute path string.
pub fn parent_dir(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_owned())
}

// ---------------------------------------------------------------------------
// Layer merging & origins
// ---------------------------------------------------------------------------

/// Merges `later` over `earlier`: mappings merge key by key; scalars and lists
/// replace whole.
pub fn merge_values(earlier: YamlValue, later: YamlValue) -> YamlValue {
    match (earlier, later) {
        (YamlValue::Map(base), YamlValue::Map(overlay)) => {
            let merged = overlay.into_iter().fold(base, |mut acc, (k, v)| {
                let next = match acc.remove(&k) {
                    Some(prev) => merge_values(prev, v),
                    None => v,
                };
                acc.insert(k, next);
                acc
            });
            YamlValue::Map(merged)
        }
        (_, replacement) => replacement,
    }
}

fn leaf_paths(value: &YamlValue, prefix: &[PathSegment]) -> Vec<Vec<PathSegment>> {
    match value {
        YamlValue::Map(map) if !map.is_empty() => map
            .iter()
            .flat_map(|(k, v)| {
                let next: Vec<PathSegment> = prefix
                    .iter()
                    .cloned()
                    .chain(std::iter::once(PathSegment::Key(k.clone())))
                    .collect();
                leaf_paths(v, &next)
            })
            .collect(),
        YamlValue::Null
        | YamlValue::Bool(_)
        | YamlValue::Int(_)
        | YamlValue::Float(_)
        | YamlValue::Str(_)
        | YamlValue::Seq(_)
        | YamlValue::Map(_) => vec![prefix.to_vec()],
    }
}

/// Merges `layers` in order and records the provenance of each leaf path.
pub fn merge_layers(layers: &[Layer]) -> (YamlValue, BTreeMap<Vec<PathSegment>, Origin>) {
    let config = layers
        .iter()
        .fold(YamlValue::Map(BTreeMap::new()), |acc, layer| {
            merge_values(acc, layer.data.clone())
        });
    let origins = layers
        .iter()
        .enumerate()
        .fold(BTreeMap::new(), |mut acc, (rank, layer)| {
            for path in leaf_paths(&layer.data, &[]) {
                acc.insert(
                    path,
                    Origin {
                        source: layer.source.clone(),
                        rank,
                    },
                );
            }
            acc
        });
    (config, origins)
}

/// Returns the source label of the layer that last set `path` (or its nearest
/// ancestor).
pub fn origin_of<'a>(
    origins: &'a BTreeMap<Vec<PathSegment>, Origin>,
    path: &[PathSegment],
) -> Option<&'a str> {
    if let Some(origin) = origins.get(path) {
        return Some(origin.source.as_str());
    }
    (0..=path.len()).rev().find_map(|len| {
        let ancestor = &path[..len];
        origins
            .iter()
            .filter(|(k, _)| k.len() >= ancestor.len() && &k[..ancestor.len()] == ancestor)
            .max_by_key(|(_, origin)| origin.rank)
            .map(|(_, origin)| origin.source.as_str())
    })
}

// ---------------------------------------------------------------------------
// Schema & validation predicates
// ---------------------------------------------------------------------------

fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let init: Vec<usize> = (0..=b_chars.len()).collect();
    let final_row = a.chars().enumerate().fold(init, |prev, (i, ca)| {
        let mut row = Vec::with_capacity(b_chars.len() + 1);
        row.push(i + 1);
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let best = (row[j] + 1).min(prev[j + 1] + 1).min(prev[j] + cost);
            row.push(best);
        }
        row
    });
    final_row.last().copied().unwrap_or(0)
}

/// Returns the candidate nearest `word` by Levenshtein edit distance.
pub fn nearest<'a>(word: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let mut sorted: Vec<&'a str> = candidates.to_vec();
    sorted.sort_unstable();
    sorted.into_iter().min_by_key(|c| edit_distance(word, c))
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn is_github_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && s.chars().all(is_name_char)
}

fn is_run_name(s: &str) -> bool {
    is_github_name(s) && !s.starts_with('.') && !s.starts_with('-')
}

/// Whether `s` is a valid GitHub `owner/name`.
pub fn is_repository_name(s: &str) -> bool {
    let parts: Vec<&str> = s.split('/').collect();
    parts.len() == 2 && parts.iter().all(|part| is_github_name(part))
}

fn is_input_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '\''))
}

/// Whether `s` is a directory relative to a repository's top (`"."` for root).
pub fn is_relative_directory(s: &str) -> bool {
    if s.contains('\0') {
        return false;
    }
    if s == "." {
        return true;
    }
    !s.is_empty()
        && !s.starts_with('/')
        && s.split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Normalizes an `extra-locks` entry — either a relative flake directory
/// (e.g. `"."`, `"dev"`, `"templates/rust"`) or a relative `flake.lock` path
/// (e.g. `"flake.lock"`, `"./dev/flake.lock"`, `"templates/rust/flake.lock"`) —
/// into a canonical relative flake directory (`"."` for root).
pub fn normalize_lock_dir(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let mut s = raw;
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s = strip_trailing_slash(s);
    if s.is_empty() || s == "." || s == "flake.lock" {
        return Some(".".to_owned());
    }
    let dir = s.strip_suffix("/flake.lock").unwrap_or(s);
    let dir = strip_trailing_slash(dir);
    if dir.is_empty() || dir == "." {
        return Some(".".to_owned());
    }
    is_relative_directory(dir).then(|| dir.to_owned())
}

fn is_lock_path(s: &str) -> bool {
    normalize_lock_dir(s).is_some()
}

fn strip_trailing_slash(s: &str) -> &str {
    s.strip_suffix('/').unwrap_or(s)
}

fn is_ignore_path(s: &str) -> bool {
    let stripped = strip_trailing_slash(s);
    stripped != "." && is_relative_directory(stripped)
}

/// Whether `s` is a valid Git branch name (excluding `HEAD`, `FETCH_HEAD`,
/// `ORIG_HEAD` in any case).
pub fn is_branch_name(s: &str) -> bool {
    if s.is_empty() || s.starts_with('-') || s.starts_with('/') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(lower.as_str(), "@" | "head" | "fetch_head" | "orig_head") {
        return false;
    }
    if s.chars().any(|c| {
        c.is_control() || c.is_whitespace() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return false;
    }
    if s.contains("..") || s.contains("@{") || s.contains("//") {
        return false;
    }
    if s.ends_with('/') || s.ends_with('.') || s.ends_with(".lock") {
        return false;
    }
    !s.split('/')
        .any(|seg| seg.starts_with('.') || seg.ends_with(".lock"))
}

fn is_path_str(s: &str) -> bool {
    !s.is_empty() && !s.contains('\0')
}

fn is_optional_path_str(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    !s.trim().is_empty() && !s.contains('\0')
}

fn is_non_empty_str(s: &str) -> bool {
    !s.trim().is_empty() && !s.contains('\0')
}

fn is_command_str(s: &str) -> bool {
    !s.trim().is_empty() && !s.contains('\0')
}

// ---------------------------------------------------------------------------
// Schema definition & checking
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum SchemaKind {
    Record(Vec<(&'static str, Schema)>),
    MapOf {
        key: Box<Schema>,
        val: Box<Schema>,
    },
    List {
        item: Box<Schema>,
        distinct: bool,
        non_empty: bool,
    },
    Enum(&'static [&'static str]),
    PositiveInt,
    Template(&'static [&'static str]),
    RunName,
    Repository,
    Owner,
    InputName,
    Directory,
    LockPath,
    IgnorePath,
    Path,
    OptionalPath,
    NonEmptyString,
    Branch,
    Command,
    Flakes,
}

#[derive(Clone)]
struct Schema {
    kind: SchemaKind,
    nullable: bool,
    optional: bool,
}

impl Schema {
    fn req(kind: SchemaKind) -> Self {
        Self {
            kind,
            nullable: false,
            optional: false,
        }
    }

    fn opt(kind: SchemaKind) -> Self {
        Self {
            kind,
            nullable: true,
            optional: false,
        }
    }

    fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
}

fn per_repository(spec: Schema) -> Schema {
    Schema::req(SchemaKind::Record(vec![
        ("default", spec.clone()),
        (
            "repositories",
            Schema::req(SchemaKind::MapOf {
                key: Box::new(Schema::req(SchemaKind::Repository)),
                val: Box::new(spec),
            }),
        ),
    ]))
}

fn root_schema() -> Schema {
    let directories = Schema::req(SchemaKind::List {
        item: Box::new(Schema::req(SchemaKind::Directory)),
        distinct: true,
        non_empty: false,
    });
    let lock_paths = Schema::req(SchemaKind::List {
        item: Box::new(Schema::req(SchemaKind::LockPath)),
        distinct: true,
        non_empty: false,
    });
    Schema::req(SchemaKind::Record(vec![
        ("name", Schema::opt(SchemaKind::RunName)),
        (
            "repositories",
            Schema::req(SchemaKind::MapOf {
                key: Box::new(Schema::req(SchemaKind::Repository)),
                val: Box::new(Schema::req(SchemaKind::Record(vec![
                    ("checkout", Schema::req(SchemaKind::Path)),
                    ("default-branch", Schema::req(SchemaKind::Branch)),
                    ("extra-locks", lock_paths.clone().optional()),
                    ("worktree-dir", Schema::opt(SchemaKind::Path).optional()),
                ]))),
            }),
        ),
        ("repositories-from", Schema::opt(SchemaKind::Path)),
        ("flakes", per_repository(Schema::req(SchemaKind::Flakes))),
        ("skip-flakes", per_repository(directories)),
        ("extra-locks", per_repository(lock_paths)),
        (
            "inputs",
            Schema::req(SchemaKind::Record(vec![
                (
                    "owners",
                    Schema::opt(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Owner)),
                        distinct: true,
                        non_empty: false,
                    }),
                ),
                (
                    "types",
                    Schema::req(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Enum(&["github", "git"]))),
                        distinct: true,
                        non_empty: true,
                    }),
                ),
                (
                    "include",
                    Schema::opt(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Repository)),
                        distinct: true,
                        non_empty: false,
                    }),
                ),
                (
                    "exclude",
                    Schema::req(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Repository)),
                        distinct: true,
                        non_empty: false,
                    }),
                ),
            ])),
        ),
        (
            "ignore-paths",
            Schema::req(SchemaKind::List {
                item: Box::new(Schema::req(SchemaKind::IgnorePath)),
                distinct: true,
                non_empty: false,
            }),
        ),
        ("self-inputs", Schema::req(SchemaKind::Enum(&["ignore"]))),
        (
            "cut",
            Schema::req(SchemaKind::List {
                item: Box::new(Schema::req(SchemaKind::Record(vec![
                    ("flake", Schema::req(SchemaKind::Repository)),
                    ("dir", Schema::req(SchemaKind::Directory)),
                    ("input", Schema::req(SchemaKind::Repository)),
                ]))),
                distinct: true,
                non_empty: false,
            }),
        ),
        (
            "rewrite-inputs",
            Schema::req(SchemaKind::MapOf {
                key: Box::new(Schema::req(SchemaKind::Repository)),
                val: Box::new(Schema::req(SchemaKind::Record(vec![
                    ("repository", Schema::req(SchemaKind::Repository)),
                    (
                        "input-names",
                        Schema::req(SchemaKind::MapOf {
                            key: Box::new(Schema::req(SchemaKind::InputName)),
                            val: Box::new(Schema::req(SchemaKind::InputName)),
                        }),
                    ),
                ]))),
            }),
        ),
        ("check", per_repository(Schema::req(SchemaKind::Command))),
        (
            "pull-request",
            Schema::req(SchemaKind::Record(vec![
                (
                    "branch",
                    Schema::req(SchemaKind::Template(&["name", "step", "dirs", "inputs"])),
                ),
                ("subject", Schema::req(SchemaKind::Template(&["inputs"]))),
                ("subject-max-length", Schema::req(SchemaKind::PositiveInt)),
                (
                    "body",
                    Schema::req(SchemaKind::Template(&["input", "old", "new", "compare"])),
                ),
            ])),
        ),
        (
            "audit",
            Schema::req(SchemaKind::Record(vec![(
                "allow-inputs",
                Schema::req(SchemaKind::List {
                    item: Box::new(Schema::req(SchemaKind::Record(vec![
                        ("repository", Schema::opt(SchemaKind::Repository).optional()),
                        ("dir", Schema::opt(SchemaKind::Directory).optional()),
                        ("node", Schema::opt(SchemaKind::NonEmptyString).optional()),
                        ("input", Schema::opt(SchemaKind::Repository).optional()),
                        ("reason", Schema::opt(SchemaKind::NonEmptyString).optional()),
                    ]))),
                    distinct: true,
                    non_empty: false,
                }),
            )])),
        ),
        (
            "limits",
            Schema::req(SchemaKind::Record(vec![(
                "updates",
                Schema::req(SchemaKind::PositiveInt),
            )])),
        ),
        (
            "worktrees",
            Schema::req(SchemaKind::Record(vec![
                ("repos-root", Schema::opt(SchemaKind::Path)),
                ("workspaces-root", Schema::opt(SchemaKind::Path)),
            ])),
        ),
        (
            "merge",
            Schema::req(SchemaKind::Record(vec![
                (
                    "command",
                    Schema::opt(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Template(&["list", "report"]))),
                        distinct: false,
                        non_empty: true,
                    }),
                ),
                ("cwd", Schema::req(SchemaKind::Path)),
            ])),
        ),
        (
            "plugins",
            Schema::req(SchemaKind::Record(vec![
                (
                    "env",
                    Schema::opt(SchemaKind::Record(vec![
                        (
                            "variables",
                            Schema::req(SchemaKind::List {
                                item: Box::new(Schema::req(SchemaKind::NonEmptyString)),
                                distinct: false,
                                non_empty: true,
                            }),
                        ),
                        (
                            "scopes",
                            Schema::req(SchemaKind::List {
                                item: Box::new(Schema::req(SchemaKind::Enum(&[
                                    "standard", "merge",
                                ]))),
                                distinct: true,
                                non_empty: false,
                            }),
                        ),
                        (
                            "reject-values",
                            Schema::req(SchemaKind::List {
                                item: Box::new(Schema::req(SchemaKind::NonEmptyString)),
                                distinct: false,
                                non_empty: false,
                            }),
                        ),
                    ])),
                ),
                (
                    "secretspec",
                    Schema::opt(SchemaKind::Record(vec![
                        ("file", Schema::opt(SchemaKind::OptionalPath)),
                        ("secret", Schema::req(SchemaKind::NonEmptyString)),
                        (
                            "profiles",
                            Schema::req(SchemaKind::Record(vec![
                                ("standard", Schema::req(SchemaKind::NonEmptyString)),
                                ("merge", Schema::req(SchemaKind::NonEmptyString)),
                            ])),
                        ),
                        ("elevation", Schema::req(SchemaKind::Enum(&["get", "run"]))),
                    ])),
                ),
            ])),
        ),
        (
            "capabilities",
            Schema::req(SchemaKind::Record(vec![
                (
                    "child-credentials",
                    Schema::req(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Enum(&[
                            "env",
                            "secretspec",
                            "none",
                        ]))),
                        distinct: true,
                        non_empty: true,
                    }),
                ),
                (
                    "nix-access-token",
                    Schema::req(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Enum(&[
                            "env",
                            "secretspec",
                            "none",
                        ]))),
                        distinct: true,
                        non_empty: true,
                    }),
                ),
                (
                    "preflight",
                    Schema::req(SchemaKind::List {
                        item: Box::new(Schema::req(SchemaKind::Enum(&[
                            "env",
                            "secretspec",
                            "none",
                        ]))),
                        distinct: true,
                        non_empty: true,
                    }),
                ),
            ])),
        ),
    ]))
}

/// Returns every fixed record key path defined by the schema (used to verify
/// `defaults.yaml` completeness).
pub fn record_paths() -> Vec<Vec<String>> {
    fn collect_paths(schema: &Schema, prefix: &[String]) -> Vec<Vec<String>> {
        match &schema.kind {
            SchemaKind::Record(fields) => fields
                .iter()
                .flat_map(|(k, sub)| {
                    let next: Vec<String> = prefix
                        .iter()
                        .cloned()
                        .chain(std::iter::once((*k).to_owned()))
                        .collect();
                    let sub_paths = collect_paths(sub, &next);
                    std::iter::once(next).chain(sub_paths)
                })
                .collect(),
            SchemaKind::MapOf { .. }
            | SchemaKind::List { .. }
            | SchemaKind::Enum(_)
            | SchemaKind::PositiveInt
            | SchemaKind::Template(_)
            | SchemaKind::RunName
            | SchemaKind::Repository
            | SchemaKind::Owner
            | SchemaKind::InputName
            | SchemaKind::Directory
            | SchemaKind::LockPath
            | SchemaKind::IgnorePath
            | SchemaKind::Path
            | SchemaKind::OptionalPath
            | SchemaKind::NonEmptyString
            | SchemaKind::Branch
            | SchemaKind::Command
            | SchemaKind::Flakes => Vec::new(),
        }
    }
    collect_paths(&root_schema(), &[])
}

fn identity_key(schema: &Schema, v: &YamlValue) -> String {
    match (&schema.kind, v) {
        (SchemaKind::Repository | SchemaKind::Owner, YamlValue::Str(s)) => s.to_ascii_lowercase(),
        (SchemaKind::LockPath, YamlValue::Str(s)) => {
            normalize_lock_dir(s).unwrap_or_else(|| s.clone())
        }
        (SchemaKind::IgnorePath, YamlValue::Str(s)) => strip_trailing_slash(s).to_owned(),
        (SchemaKind::Record(fields), YamlValue::Map(m)) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(k, sub)| {
                    let inner = m
                        .get(*k)
                        .map(|val| identity_key(sub, val))
                        .unwrap_or_default();
                    format!("{k}={inner}")
                })
                .collect();
            parts.join("|")
        }
        _ => render_value(v),
    }
}

fn check_string_kind(
    kind: &SchemaKind,
    v: &YamlValue,
    path: &[PathSegment],
) -> Vec<ValidationError> {
    let check = |pred: fn(&str) -> bool, expected: &str| {
        if v.as_str().is_some_and(pred) {
            Vec::new()
        } else {
            vec![ValidationError {
                path: path.to_vec(),
                message: format!("must be {expected}, not {}", render_value(v)),
                blame_plan: false,
            }]
        }
    };
    match kind {
        SchemaKind::RunName => check(
            is_run_name,
            "a name of letters, digits, \".\", \"_\" and \"-\" that doesn't start with \".\" or \"-\"",
        ),
        SchemaKind::Repository => check(is_repository_name, "an \"owner/name\""),
        SchemaKind::Owner => check(is_github_name, "an owner's name"),
        SchemaKind::InputName => check(is_input_name, "a flake input's name"),
        SchemaKind::Directory => check(
            is_relative_directory,
            "a directory relative to the repository's top, \".\" for the top",
        ),
        SchemaKind::LockPath => check(
            is_lock_path,
            "a relative flake directory or flake.lock path, \".\" for the top",
        ),
        SchemaKind::IgnorePath => check(is_ignore_path, "a path relative to the repository's top"),
        SchemaKind::Path => check(is_path_str, "a path"),
        SchemaKind::OptionalPath => check(is_optional_path_str, "a path or \"\" to unset"),
        SchemaKind::NonEmptyString => check(is_non_empty_str, "a non-empty string"),
        SchemaKind::Branch => check(is_branch_name, "a branch name"),
        SchemaKind::Command => check(is_command_str, "a command"),
        SchemaKind::Flakes => {
            let valid = match v {
                YamlValue::Str(s) => s == "discover",
                YamlValue::Seq(items) => {
                    let strs: Vec<&str> = items.iter().filter_map(YamlValue::as_str).collect();
                    strs.len() == items.len()
                        && strs.iter().all(|s| is_relative_directory(s))
                        && strs.iter().collect::<BTreeSet<_>>().len() == strs.len()
                }
                YamlValue::Null
                | YamlValue::Bool(_)
                | YamlValue::Int(_)
                | YamlValue::Float(_)
                | YamlValue::Map(_) => false,
            };
            if valid {
                Vec::new()
            } else {
                vec![ValidationError {
                    path: path.to_vec(),
                    message: format!(
                        "must be \"discover\" or a list of distinct directories relative to the repository's top, not {}",
                        render_value(v)
                    ),
                    blame_plan: false,
                }]
            }
        }
        SchemaKind::Record(_)
        | SchemaKind::MapOf { .. }
        | SchemaKind::List { .. }
        | SchemaKind::Enum(_)
        | SchemaKind::PositiveInt
        | SchemaKind::Template(_) => Vec::new(),
    }
}

fn check_value(schema: &Schema, v: &YamlValue, path: &[PathSegment]) -> Vec<ValidationError> {
    if v.is_null() {
        return if schema.nullable {
            Vec::new()
        } else {
            vec![ValidationError {
                path: path.to_vec(),
                message: "must be set, not null".to_owned(),
                blame_plan: false,
            }]
        };
    }

    match &schema.kind {
        SchemaKind::Record(fields) => {
            let Some(map) = v.as_map() else {
                return vec![ValidationError {
                    path: path.to_vec(),
                    message: format!("must be a mapping, not {}", render_value(v)),
                    blame_plan: false,
                }];
            };
            let known_names: Vec<&str> = fields.iter().map(|(k, _)| *k).collect();
            let unknown_errors = map
                .keys()
                .filter(|k| !known_names.contains(&k.as_str()))
                .map(|k| {
                    let mut err_path = path.to_vec();
                    err_path.push(PathSegment::Key(k.clone()));
                    let near = nearest(k, &known_names).unwrap_or("");
                    let mut near_path = path.to_vec();
                    near_path.push(PathSegment::Key(near.to_owned()));
                    ValidationError {
                        path: err_path,
                        message: format!(
                            "is no plan key; the nearest is {}",
                            path_string(&near_path)
                        ),
                        blame_plan: false,
                    }
                });
            let missing_errors = fields
                .iter()
                .filter(|(k, sub)| !sub.optional && !map.contains_key(*k))
                .map(|(k, _)| {
                    let mut err_path = path.to_vec();
                    err_path.push(PathSegment::Key((*k).to_owned()));
                    ValidationError {
                        path: err_path,
                        message: "is missing".to_owned(),
                        blame_plan: false,
                    }
                });
            let child_errors = fields.iter().flat_map(|(k, sub)| {
                map.get(*k).map_or_else(Vec::new, |sub_v| {
                    let mut child_path = path.to_vec();
                    child_path.push(PathSegment::Key((*k).to_owned()));
                    check_value(sub, sub_v, &child_path)
                })
            });
            unknown_errors
                .chain(missing_errors)
                .chain(child_errors)
                .collect()
        }
        SchemaKind::MapOf { key, val } => {
            let Some(map) = v.as_map() else {
                return vec![ValidationError {
                    path: path.to_vec(),
                    message: format!("must be a mapping, not {}", render_value(v)),
                    blame_plan: false,
                }];
            };
            let grouped = map
                .keys()
                .fold(BTreeMap::<String, Vec<&String>>::new(), |mut acc, k| {
                    let id = identity_key(key, &YamlValue::Str(k.clone()));
                    acc.entry(id).or_default().push(k);
                    acc
                });
            let dup_errors = grouped.into_values().filter(|g| g.len() > 1).map(|mut g| {
                g.sort();
                let rendered: Vec<String> = g
                    .into_iter()
                    .map(|k| render_value(&YamlValue::Str(k.clone())))
                    .collect();
                ValidationError {
                    path: path.to_vec(),
                    message: format!(
                        "names {}, one key: names compare without case",
                        rendered.join(" and ")
                    ),
                    blame_plan: false,
                }
            });
            let entry_errors = map.iter().flat_map(|(k, sub_v)| {
                let mut child_path = path.to_vec();
                child_path.push(PathSegment::Key(k.clone()));
                let key_errs =
                    check_string_kind(&key.kind, &YamlValue::Str(k.clone()), &child_path);
                let val_errs = check_value(val, sub_v, &child_path);
                key_errs.into_iter().chain(val_errs)
            });
            dup_errors.chain(entry_errors).collect()
        }
        SchemaKind::List {
            item,
            distinct,
            non_empty,
        } => {
            let Some(seq) = v.as_seq() else {
                return vec![ValidationError {
                    path: path.to_vec(),
                    message: format!("must be a list, not {}", render_value(v)),
                    blame_plan: false,
                }];
            };
            if *non_empty && seq.is_empty() {
                return vec![ValidationError {
                    path: path.to_vec(),
                    message: if schema.nullable {
                        "must be null or a list of one or more".to_owned()
                    } else {
                        "must list one or more".to_owned()
                    },
                    blame_plan: false,
                }];
            }
            let item_errors = seq.iter().enumerate().flat_map(|(i, elem)| {
                let mut child_path = path.to_vec();
                child_path.push(PathSegment::Index(i));
                check_value(item, elem, &child_path)
            });
            let dup_errors = if *distinct {
                let grouped = seq.iter().fold(
                    BTreeMap::<String, Vec<&YamlValue>>::new(),
                    |mut acc, elem| {
                        let id = identity_key(item, elem);
                        acc.entry(id).or_default().push(elem);
                        acc
                    },
                );
                let case_note = if matches!(item.kind, SchemaKind::Repository | SchemaKind::Owner) {
                    ", names compared without case"
                } else {
                    ""
                };
                grouped
                    .into_values()
                    .filter(|g| g.len() > 1)
                    .map(|g| ValidationError {
                        path: path.to_vec(),
                        message: format!(
                            "names {} {} times{case_note}",
                            render_value(g[0]),
                            g.len()
                        ),
                        blame_plan: false,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            item_errors.chain(dup_errors).collect()
        }
        SchemaKind::Enum(values) => {
            if v.as_str().is_some_and(|s| values.contains(&s)) {
                Vec::new()
            } else {
                let expected: Vec<String> = values
                    .iter()
                    .map(|val| render_value(&YamlValue::Str((*val).to_owned())))
                    .collect();
                vec![ValidationError {
                    path: path.to_vec(),
                    message: format!(
                        "must be one of {}, not {}",
                        expected.join(", "),
                        render_value(v)
                    ),
                    blame_plan: false,
                }]
            }
        }
        SchemaKind::PositiveInt => match v {
            YamlValue::Int(i) if *i > 0 => Vec::new(),
            YamlValue::Null
            | YamlValue::Bool(_)
            | YamlValue::Int(_)
            | YamlValue::Float(_)
            | YamlValue::Str(_)
            | YamlValue::Seq(_)
            | YamlValue::Map(_) => vec![ValidationError {
                path: path.to_vec(),
                message: format!("must be a positive integer, not {}", render_value(v)),
                blame_plan: false,
            }],
        },
        SchemaKind::Template(allowed_fields) => {
            let Some(s) = v.as_str().filter(|s| !s.contains('\0')) else {
                return vec![ValidationError {
                    path: path.to_vec(),
                    message: format!("must be a template, not {}", render_value(v)),
                    blame_plan: false,
                }];
            };
            match template::parse(s) {
                Err(err) => vec![ValidationError {
                    path: path.to_vec(),
                    message: format!("isn't a template: {err}"),
                    blame_plan: false,
                }],
                Ok(segs) => {
                    let unknown: Vec<String> = template::fields(&segs)
                        .into_iter()
                        .filter(|f| !allowed_fields.contains(&f.as_str()))
                        .collect();
                    if unknown.is_empty() {
                        Vec::new()
                    } else {
                        let mut sorted_allowed: Vec<&str> = allowed_fields.to_vec();
                        sorted_allowed.sort_unstable();
                        let unknown_fmt: Vec<String> =
                            unknown.iter().map(|f| format!("{{{f}}}")).collect();
                        let allowed_fmt: Vec<String> =
                            sorted_allowed.iter().map(|f| format!("{{{f}}}")).collect();
                        vec![ValidationError {
                            path: path.to_vec(),
                            message: format!(
                                "names {}; its fields are {}",
                                unknown_fmt.join(", "),
                                allowed_fmt.join(", ")
                            ),
                            blame_plan: false,
                        }]
                    }
                }
            }
        }
        SchemaKind::RunName
        | SchemaKind::Repository
        | SchemaKind::Owner
        | SchemaKind::InputName
        | SchemaKind::Directory
        | SchemaKind::LockPath
        | SchemaKind::IgnorePath
        | SchemaKind::Path
        | SchemaKind::OptionalPath
        | SchemaKind::NonEmptyString
        | SchemaKind::Branch
        | SchemaKind::Command
        | SchemaKind::Flakes => check_string_kind(&schema.kind, v, path),
    }
}

/// Validates `data` against the root schema.
pub fn validate_schema(data: &YamlValue) -> Vec<ValidationError> {
    check_value(&root_schema(), data, &[])
}

// ---------------------------------------------------------------------------
// Cross-key reference validation & accessors
// ---------------------------------------------------------------------------

fn by_repository<'a>(map: &'a BTreeMap<String, YamlValue>, repo: &str) -> Option<&'a YamlValue> {
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(repo))
        .map(|(_, v)| v)
}

fn manifest_repository_in(config: &YamlValue, repo: &str) -> Option<String> {
    config
        .get_path(&["repositories"])
        .and_then(YamlValue::as_map)?
        .keys()
        .find(|k| k.eq_ignore_ascii_case(repo))
        .cloned()
}

fn check_references(config: &YamlValue) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    if config.get_path(&["name"]).is_none_or(YamlValue::is_null) {
        errors.push(ValidationError {
            path: vec![PathSegment::Key("name".to_owned())],
            message: "must be set: it names the run's state folder".to_owned(),
            blame_plan: true,
        });
    }

    let repos_map = config
        .get_path(&["repositories"])
        .and_then(YamlValue::as_map);
    if repos_map.is_none_or(BTreeMap::is_empty) {
        errors.push(ValidationError {
            path: vec![PathSegment::Key("repositories".to_owned())],
            message: "must list a repository, inline or through repositories-from".to_owned(),
            blame_plan: true,
        });
    }

    if let Some(repos) = repos_map {
        let checkouts: Vec<(&str, String)> = repos
            .iter()
            .filter_map(|(repo, entry)| {
                let checkout = entry.get_path(&["checkout"])?.as_str()?;
                Some((repo.as_str(), checkout.to_ascii_lowercase()))
            })
            .collect();
        for (repo, checkout) in &checkouts {
            for (other, other_checkout) in &checkouts {
                if repo == other {
                    continue;
                }
                let same = checkout == other_checkout;
                let inside =
                    checkout.starts_with(&format!("{}/", strip_trailing_slash(other_checkout)));
                if (same && repo > other) || inside {
                    errors.push(ValidationError {
                        path: vec![
                            PathSegment::Key("repositories".to_owned()),
                            PathSegment::Key((*repo).to_owned()),
                            PathSegment::Key("checkout".to_owned()),
                        ],
                        message: format!(
                            "{}{other}; checkouts compare without case",
                            if same {
                                "is also the checkout of "
                            } else {
                                "is inside the checkout of "
                            }
                        ),
                        blame_plan: false,
                    });
                }
            }
        }
    }

    let unlisted = |path: Vec<PathSegment>, repo: &str| -> Option<ValidationError> {
        if manifest_repository_in(config, repo).is_some() {
            None
        } else {
            Some(ValidationError {
                path,
                message: format!(
                    "names {}, which the manifest doesn't list",
                    render_value(&YamlValue::Str(repo.to_owned()))
                ),
                blame_plan: false,
            })
        }
    };

    for section in ["flakes", "skip-flakes", "extra-locks", "check"] {
        if let Some(overrides) = config
            .get_path(&[section, "repositories"])
            .and_then(YamlValue::as_map)
        {
            for repo in overrides.keys() {
                if let Some(err) = unlisted(
                    vec![
                        PathSegment::Key(section.to_owned()),
                        PathSegment::Key("repositories".to_owned()),
                        PathSegment::Key(repo.clone()),
                    ],
                    repo,
                ) {
                    errors.push(err);
                }
            }
        }
    }

    if let Some(cuts) = config.get_path(&["cut"]).and_then(YamlValue::as_seq) {
        for (i, entry) in cuts.iter().enumerate() {
            for field in ["flake", "input"] {
                if let Some(repo) = entry.get_path(&[field]).and_then(YamlValue::as_str)
                    && let Some(err) = unlisted(
                        vec![
                            PathSegment::Key("cut".to_owned()),
                            PathSegment::Index(i),
                            PathSegment::Key(field.to_owned()),
                        ],
                        repo,
                    )
                {
                    errors.push(err);
                }
            }
        }
    }

    for key in ["include", "exclude"] {
        if let Some(list) = config
            .get_path(&["inputs", key])
            .and_then(YamlValue::as_seq)
        {
            for (i, item) in list.iter().enumerate() {
                if let Some(repo) = item.as_str()
                    && let Some(err) = unlisted(
                        vec![
                            PathSegment::Key("inputs".to_owned()),
                            PathSegment::Key(key.to_owned()),
                            PathSegment::Index(i),
                        ],
                        repo,
                    )
                {
                    errors.push(err);
                }
            }
        }
    }

    if let Some(rewrites) = config
        .get_path(&["rewrite-inputs"])
        .and_then(YamlValue::as_map)
    {
        for (old, entry) in rewrites {
            let base_path = vec![
                PathSegment::Key("rewrite-inputs".to_owned()),
                PathSegment::Key(old.clone()),
            ];
            if manifest_repository_in(config, old).is_some() {
                errors.push(ValidationError {
                    path: base_path.clone(),
                    message: "is in the manifest; a renamed repository's old name isn't".to_owned(),
                    blame_plan: false,
                });
            }
            if let Some(new_repo) = entry.get_path(&["repository"]).and_then(YamlValue::as_str) {
                let mut repo_path = base_path.clone();
                repo_path.push(PathSegment::Key("repository".to_owned()));
                if let Some(err) = unlisted(repo_path.clone(), new_repo) {
                    errors.push(err);
                }
                if old.eq_ignore_ascii_case(new_repo) {
                    errors.push(ValidationError {
                        path: repo_path.clone(),
                        message: "names its own repository; names compare without case".to_owned(),
                        blame_plan: false,
                    });
                } else if rewrites.keys().any(|k| k.eq_ignore_ascii_case(new_repo)) {
                    errors.push(ValidationError {
                        path: repo_path,
                        message: format!(
                            "names {}, which is renamed again; name the last name",
                            render_value(&YamlValue::Str(new_repo.to_owned()))
                        ),
                        blame_plan: false,
                    });
                }
            }
            if let Some(names) = entry.get_path(&["input-names"]).and_then(YamlValue::as_map) {
                for (from, to_val) in names {
                    if let Some(to) = to_val.as_str()
                        && from == to
                    {
                        let mut p = base_path.clone();
                        p.push(PathSegment::Key("input-names".to_owned()));
                        p.push(PathSegment::Key(from.clone()));
                        errors.push(ValidationError {
                            path: p,
                            message: "names its own input".to_owned(),
                            blame_plan: false,
                        });
                    }
                }
                let by_target = names.values().filter_map(YamlValue::as_str).fold(
                    BTreeMap::<&str, usize>::new(),
                    |mut acc, target| {
                        *acc.entry(target).or_insert(0) += 1;
                        acc
                    },
                );
                for (target, count) in by_target {
                    if count > 1 {
                        let mut p = base_path.clone();
                        p.push(PathSegment::Key("input-names".to_owned()));
                        errors.push(ValidationError {
                            path: p,
                            message: format!(
                                "renames {count} inputs to {}",
                                render_value(&YamlValue::Str(target.to_owned()))
                            ),
                            blame_plan: false,
                        });
                    }
                }
            }
        }
    }

    if let Some(allow_inputs) = config
        .get_path(&["audit", "allow-inputs"])
        .and_then(YamlValue::as_seq)
    {
        for (i, entry) in allow_inputs.iter().enumerate() {
            let has_node = entry
                .get_path(&["node"])
                .and_then(YamlValue::as_str)
                .is_some();
            let has_input = entry
                .get_path(&["input"])
                .and_then(YamlValue::as_str)
                .is_some();
            if !has_node && !has_input {
                errors.push(ValidationError {
                    path: vec![
                        PathSegment::Key("audit".to_owned()),
                        PathSegment::Key("allow-inputs".to_owned()),
                        PathSegment::Index(i),
                    ],
                    message: "must set at least one of \"node\" or \"input\"".to_owned(),
                    blame_plan: false,
                });
            }
        }
    }

    if let Some(wt_map) = config.get_path(&["worktrees"]).and_then(YamlValue::as_map) {
        let has_repos_root = wt_map.get("repos-root").is_some_and(|v| !v.is_null());
        let has_workspaces_root = wt_map.get("workspaces-root").is_some_and(|v| !v.is_null());
        if has_repos_root != has_workspaces_root {
            let missing_key = if has_repos_root {
                "workspaces-root"
            } else {
                "repos-root"
            };
            errors.push(ValidationError {
                path: vec![
                    PathSegment::Key("worktrees".to_owned()),
                    PathSegment::Key(missing_key.to_owned()),
                ],
                message: "must be set when the other worktrees root is set".to_owned(),
                blame_plan: false,
            });
        }
    }

    errors
}

fn resolve_checkouts(repositories: YamlValue, dir: &str, home: &str) -> YamlValue {
    match repositories {
        YamlValue::Map(map) => {
            let resolved = map
                .into_iter()
                .map(|(repo, entry)| {
                    let next_entry = match entry {
                        YamlValue::Map(mut fields) => {
                            if let Some(YamlValue::Str(raw)) = fields.get("checkout")
                                && let Some(abs) = absolute_path(dir, home, raw)
                            {
                                fields.insert("checkout".to_owned(), YamlValue::Str(abs));
                            }
                            if let Some(YamlValue::Str(raw)) = fields.get("worktree-dir")
                                && let Some(abs) = absolute_path(dir, home, raw)
                            {
                                fields.insert("worktree-dir".to_owned(), YamlValue::Str(abs));
                            }
                            YamlValue::Map(fields)
                        }
                        other @ (YamlValue::Null
                        | YamlValue::Bool(_)
                        | YamlValue::Int(_)
                        | YamlValue::Float(_)
                        | YamlValue::Str(_)
                        | YamlValue::Seq(_)) => other,
                    };
                    (repo, next_entry)
                })
                .collect();
            YamlValue::Map(resolved)
        }
        other @ (YamlValue::Null
        | YamlValue::Bool(_)
        | YamlValue::Int(_)
        | YamlValue::Float(_)
        | YamlValue::Str(_)
        | YamlValue::Seq(_)) => other,
    }
}

/// Extracts the resolved `repositories-from` path from a parsed plan layer.
pub fn manifest_file(plan_layer: &Layer, plan_dir: &str, home: &str) -> Option<String> {
    let raw = plan_layer
        .data
        .get_path(&["repositories-from"])
        .and_then(YamlValue::as_str)?;
    if raw.is_empty() {
        return None;
    }
    absolute_path(plan_dir, home, raw)
}

/// Extracts the `plugins` and `capabilities` subset of a plan layer as YAML text,
/// if either top-level key is present.
#[must_use]
pub fn extract_auth_yaml(layer: &Layer) -> Option<String> {
    let map = layer.data.as_map()?;
    let mut auth_map = BTreeMap::new();
    for key in ["plugins", "capabilities"] {
        if let Some(val) = map.get(key) {
            auth_map.insert(key.to_owned(), val.clone());
        }
    }
    if auth_map.is_empty() {
        return None;
    }
    Some(render_yaml_map(&auth_map, ""))
}

fn render_yaml_map(map: &BTreeMap<String, YamlValue>, indent: &str) -> String {
    render_yaml_map_inner(map, indent, &[], None)
}

fn render_yaml_map_annotated(
    map: &BTreeMap<String, YamlValue>,
    indent: &str,
    prefix: &[PathSegment],
    origins: &BTreeMap<Vec<PathSegment>, Origin>,
) -> String {
    render_yaml_map_inner(map, indent, prefix, Some(origins))
}

fn render_yaml_map_inner(
    map: &BTreeMap<String, YamlValue>,
    indent: &str,
    prefix: &[PathSegment],
    origins: Option<&BTreeMap<Vec<PathSegment>, Origin>>,
) -> String {
    map.iter()
        .map(|(k, v)| {
            let head = format!("{indent}{}:", render_str(k));
            let path: Vec<PathSegment> = prefix
                .iter()
                .cloned()
                .chain(std::iter::once(PathSegment::Key(k.clone())))
                .collect();
            match v {
                YamlValue::Map(child) if !child.is_empty() => {
                    let child_indent = format!("{indent}  ");
                    let body = render_yaml_map_inner(child, &child_indent, &path, origins);
                    format!("{head}\n{body}")
                }
                YamlValue::Null
                | YamlValue::Bool(_)
                | YamlValue::Int(_)
                | YamlValue::Float(_)
                | YamlValue::Str(_)
                | YamlValue::Seq(_)
                | YamlValue::Map(_) => {
                    let rendered = format!("{head} {}", render_value(v));
                    match origins.and_then(|o| origin_of(o, &path)) {
                        Some(origin) => {
                            let clean = origin.replace(is_yaml_line_break, " ");
                            format!("{rendered}  # {clean}")
                        }
                        None => rendered,
                    }
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Merges defaults, plan, optional manifest layer, and extra override layers
/// (such as `cli-plugin-config` auth layers), resolves relative paths, and
/// validates schema and cross-key references.
pub fn effective_plan(input: EffectivePlanInput) -> Result<EffectivePlan, Vec<String>> {
    let defaults = input.defaults.map_err(|e| vec![e])?;
    let plan = input.plan.map_err(|e| vec![e])?;

    let has_from = plan
        .data
        .get_path(&["repositories-from"])
        .is_some_and(|v| !v.is_null());
    let has_inline = plan
        .data
        .get_path(&["repositories"])
        .is_some_and(|v| !matches!(v, YamlValue::Map(m) if m.is_empty()));
    if has_from && has_inline {
        return Err(vec![format!(
            "{}: repositories and repositories-from are both set; give one",
            plan.source
        )]);
    }

    let manifest = match input.manifest {
        Some(res) => Some(res.map_err(|e| vec![e])?),
        None => None,
    };

    let plan_dir = parent_dir(&input.plan_path);
    let plan_source = plan.source.clone();

    let resolved_plan_data = match plan.data {
        YamlValue::Map(mut map) => {
            if let Some(repos) = map.remove("repositories") {
                map.insert(
                    "repositories".to_owned(),
                    resolve_checkouts(repos, &plan_dir, &input.home),
                );
            }
            YamlValue::Map(map)
        }
        other @ (YamlValue::Null
        | YamlValue::Bool(_)
        | YamlValue::Int(_)
        | YamlValue::Float(_)
        | YamlValue::Str(_)
        | YamlValue::Seq(_)) => other,
    };

    let mut layers = vec![defaults];
    layers.push(Layer {
        source: plan.source,
        path: plan.path,
        data: resolved_plan_data,
    });

    if let Some(m) = manifest {
        let m_dir = m
            .path
            .as_deref()
            .map(parent_dir)
            .unwrap_or_else(|| plan_dir.clone());
        let wrapped = YamlValue::Map(BTreeMap::from([(
            "repositories".to_owned(),
            resolve_checkouts(m.data, &m_dir, &input.home),
        )]));
        layers.push(Layer {
            source: m.source,
            path: m.path,
            data: wrapped,
        });
    }

    layers.extend(input.extra_layers);

    let (mut config, origins) = merge_layers(&layers);
    if let YamlValue::Map(ref mut root) = config {
        if let Some(YamlValue::Map(merge_map)) = root.get_mut("merge")
            && let Some(YamlValue::Str(cwd)) = merge_map.get("cwd")
            && let Some(abs) = absolute_path(&plan_dir, &input.home, cwd)
        {
            merge_map.insert("cwd".to_owned(), YamlValue::Str(abs));
        }
        if let Some(YamlValue::Map(wt_map)) = root.get_mut("worktrees") {
            for key in ["repos-root", "workspaces-root"] {
                if let Some(YamlValue::Str(raw)) = wt_map.get(key)
                    && let Some(abs) = absolute_path(&plan_dir, &input.home, raw)
                {
                    wt_map.insert(key.to_owned(), YamlValue::Str(abs));
                }
            }
        }
    }

    let schema_errors = validate_schema(&config);
    let errors = if schema_errors.is_empty() {
        check_references(&config)
    } else {
        schema_errors
    };

    if !errors.is_empty() {
        let formatted = errors
            .into_iter()
            .map(|err| {
                let src = if err.blame_plan {
                    plan_source.as_str()
                } else {
                    origin_of(&origins, &err.path).unwrap_or(plan_source.as_str())
                };
                format!("{src}: {} {}", path_string(&err.path), err.message)
            })
            .collect();
        return Err(formatted);
    }

    Ok(EffectivePlan { config, origins })
}

// ---------------------------------------------------------------------------
// Typed accessors on EffectivePlan
// ---------------------------------------------------------------------------

impl EffectivePlan {
    pub fn name(&self) -> &str {
        self.config
            .get_path(&["name"])
            .and_then(YamlValue::as_str)
            .unwrap_or("")
    }

    /// Returns the provenance source string for a dotted key path.
    #[must_use]
    pub fn origin_for(&self, keys: &[&str]) -> Option<&str> {
        let path: Vec<PathSegment> = keys
            .iter()
            .map(|k| PathSegment::Key((*k).to_owned()))
            .collect();
        origin_of(&self.origins, &path)
    }

    /// Returns a copy of this plan with provenance for every leaf in `subtree` updated.
    ///
    /// Queries `resolve_provenance` with each leaf's dotted key path and prunes stale
    /// descendant entries when a subtree collapses to `null` or a scalar. Non-mapping or
    /// empty `subtree` values leave provenance unchanged.
    #[must_use]
    pub fn with_provenance_from(
        self,
        subtree: &YamlValue,
        mut resolve_provenance: impl FnMut(&str) -> Option<String>,
    ) -> Self {
        let paths: Vec<Vec<PathSegment>> = leaf_paths(subtree, &[])
            .into_iter()
            .filter(|path| !path.is_empty())
            .collect();
        if paths.is_empty() {
            return self;
        }
        let next_rank = self
            .origins
            .values()
            .map(|origin| origin.rank)
            .max()
            .unwrap_or(0)
            + 1;
        let retained = self
            .origins
            .into_iter()
            .filter(|(existing, _)| !paths.iter().any(|path| existing.starts_with(path)));
        let updated = paths.iter().filter_map(|path| {
            let dotted = path
                .iter()
                .filter_map(|seg| match seg {
                    PathSegment::Key(k) => Some(k.as_str()),
                    PathSegment::Index(_) => None,
                })
                .collect::<Vec<_>>()
                .join(".");
            resolve_provenance(&dotted).map(|source| {
                (
                    path.clone(),
                    Origin {
                        source,
                        rank: next_rank,
                    },
                )
            })
        });
        let origins = retained.chain(updated).collect();
        Self { origins, ..self }
    }

    pub fn manifest(&self) -> BTreeMap<String, RepoEntry> {
        self.config
            .get_path(&["repositories"])
            .and_then(YamlValue::as_map)
            .map(|m| {
                m.iter()
                    .filter_map(|(repo, entry)| {
                        let checkout = entry.get_path(&["checkout"])?.as_str()?.to_owned();
                        let default_branch =
                            entry.get_path(&["default-branch"])?.as_str()?.to_owned();
                        let worktree_dir = entry
                            .get_path(&["worktree-dir"])
                            .and_then(YamlValue::as_str)
                            .map(str::to_owned);
                        Some((
                            repo.clone(),
                            RepoEntry {
                                checkout,
                                default_branch,
                                worktree_dir,
                            },
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn manifest_repository(&self, repo: &str) -> Option<String> {
        manifest_repository_in(&self.config, repo)
    }

    pub fn default_branch(&self, repo: &str) -> Option<String> {
        let map = self
            .config
            .get_path(&["repositories"])
            .and_then(YamlValue::as_map)?;
        by_repository(map, repo)?
            .get_path(&["default-branch"])?
            .as_str()
            .map(str::to_owned)
    }

    pub fn rewrite(&self, repo: &str) -> Option<RewriteEntry> {
        let rewrites = self
            .config
            .get_path(&["rewrite-inputs"])
            .and_then(YamlValue::as_map)?;
        rewrites.iter().find_map(|(old, entry)| {
            if !old.eq_ignore_ascii_case(repo) {
                return None;
            }
            let target = entry.get_path(&["repository"])?.as_str()?;
            let canonical = self
                .manifest_repository(target)
                .unwrap_or_else(|| target.to_owned());
            let input_names = entry
                .get_path(&["input-names"])
                .and_then(YamlValue::as_map)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            Some(RewriteEntry {
                renamed_from: old.clone(),
                repository: canonical,
                input_names,
            })
        })
    }

    pub fn allows_input_type(&self, ref_type: &str) -> bool {
        self.config
            .get_path(&["inputs", "types"])
            .and_then(YamlValue::as_seq)
            .is_some_and(|allowed| allowed.iter().any(|t| t.as_str() == Some(ref_type)))
    }

    pub fn edge_repository(&self, ref_type: &str, repository: &str) -> Option<EdgeRepository> {
        let renamed = self.rewrite(repository);
        let lookup_name = renamed
            .as_ref()
            .map(|r| r.repository.as_str())
            .unwrap_or(repository);
        let listed = self.manifest_repository(lookup_name)?;

        let allowed_types = self
            .config
            .get_path(&["inputs", "types"])
            .and_then(YamlValue::as_seq)?;
        if !allowed_types.iter().any(|t| t.as_str() == Some(ref_type)) {
            return None;
        }

        if let Some(owners) = self
            .config
            .get_path(&["inputs", "owners"])
            .and_then(YamlValue::as_seq)
        {
            let owner = listed.split('/').next().unwrap_or("");
            if !owners
                .iter()
                .filter_map(YamlValue::as_str)
                .any(|o| o.eq_ignore_ascii_case(owner))
            {
                return None;
            }
        }

        if let Some(include) = self
            .config
            .get_path(&["inputs", "include"])
            .and_then(YamlValue::as_seq)
            && !include
                .iter()
                .filter_map(YamlValue::as_str)
                .any(|r| r.eq_ignore_ascii_case(&listed))
        {
            return None;
        }

        if let Some(exclude) = self
            .config
            .get_path(&["inputs", "exclude"])
            .and_then(YamlValue::as_seq)
            && exclude
                .iter()
                .filter_map(YamlValue::as_str)
                .any(|r| r.eq_ignore_ascii_case(&listed))
        {
            return None;
        }

        Some(EdgeRepository {
            repository: listed,
            renamed_from: renamed.map(|r| r.renamed_from),
        })
    }

    pub fn ignored_path(&self, path: &str) -> bool {
        self.config
            .get_path(&["ignore-paths"])
            .and_then(YamlValue::as_seq)
            .is_some_and(|items| {
                items.iter().filter_map(YamlValue::as_str).any(|raw| {
                    let p = strip_trailing_slash(raw);
                    path == p || path.starts_with(&format!("{p}/"))
                })
            })
    }

    pub fn self_inputs_ignore(&self) -> bool {
        self.config
            .get_path(&["self-inputs"])
            .and_then(YamlValue::as_str)
            == Some("ignore")
    }

    pub fn flake_directories(&self, repo: &str) -> FlakeDirsConfig {
        let val = self
            .config
            .get_path(&["flakes", "repositories"])
            .and_then(YamlValue::as_map)
            .and_then(|m| by_repository(m, repo))
            .or_else(|| self.config.get_path(&["flakes", "default"]));
        match val {
            Some(YamlValue::Seq(items)) => FlakeDirsConfig::Explicit(
                items
                    .iter()
                    .filter_map(YamlValue::as_str)
                    .map(str::to_owned)
                    .collect(),
            ),
            _ => FlakeDirsConfig::Discover,
        }
    }

    pub fn skipped_flakes(&self, repo: &str) -> Vec<String> {
        let val = self
            .config
            .get_path(&["skip-flakes", "repositories"])
            .and_then(YamlValue::as_map)
            .and_then(|m| by_repository(m, repo))
            .or_else(|| self.config.get_path(&["skip-flakes", "default"]));
        val.and_then(YamlValue::as_seq)
            .map(|items| {
                items
                    .iter()
                    .filter_map(YamlValue::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns deduplicated, normalized extra flake lock directories configured
    /// for `repo` via top-level `extra-locks` and/or `repositories.<repo>.extra-locks`.
    pub fn extra_locks(&self, repo: &str) -> Vec<String> {
        let mut dirs = BTreeSet::new();
        let top_val = self
            .config
            .get_path(&["extra-locks", "repositories"])
            .and_then(YamlValue::as_map)
            .and_then(|m| by_repository(m, repo))
            .or_else(|| self.config.get_path(&["extra-locks", "default"]));
        if let Some(items) = top_val.and_then(YamlValue::as_seq) {
            for item in items.iter().filter_map(YamlValue::as_str) {
                if let Some(norm) = normalize_lock_dir(item) {
                    dirs.insert(norm);
                }
            }
        }
        let repo_val = self
            .config
            .get_path(&["repositories"])
            .and_then(YamlValue::as_map)
            .and_then(|m| by_repository(m, repo))
            .and_then(|entry| entry.get_path(&["extra-locks"]));
        if let Some(items) = repo_val.and_then(YamlValue::as_seq) {
            for item in items.iter().filter_map(YamlValue::as_str) {
                if let Some(norm) = normalize_lock_dir(item) {
                    dirs.insert(norm);
                }
            }
        }
        dirs.into_iter().collect()
    }

    /// Returns the declarative `audit.allow-inputs` rules from the effective plan.
    pub fn audit_allow_inputs(&self) -> Vec<crate::convergence::AuditAllowEntry> {
        self.config
            .get_path(&["audit", "allow-inputs"])
            .and_then(YamlValue::as_seq)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let repository = item
                            .get_path(&["repository"])
                            .and_then(YamlValue::as_str)
                            .map(str::to_owned);
                        let dir = item
                            .get_path(&["dir"])
                            .and_then(YamlValue::as_str)
                            .map(str::to_owned);
                        let node = item
                            .get_path(&["node"])
                            .and_then(YamlValue::as_str)
                            .map(str::to_owned);
                        let input = item
                            .get_path(&["input"])
                            .and_then(YamlValue::as_str)
                            .map(str::to_owned);
                        let reason = item
                            .get_path(&["reason"])
                            .and_then(YamlValue::as_str)
                            .map(str::to_owned);
                        if node.is_none() && input.is_none() {
                            return None;
                        }
                        Some(crate::convergence::AuditAllowEntry {
                            repository,
                            dir,
                            node,
                            input,
                            reason,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn cut_entries(&self) -> Vec<CutEntry> {
        self.config
            .get_path(&["cut"])
            .and_then(YamlValue::as_seq)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(CutEntry {
                            flake: item.get_path(&["flake"])?.as_str()?.to_owned(),
                            dir: item.get_path(&["dir"])?.as_str()?.to_owned(),
                            input: item.get_path(&["input"])?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn check_command(&self, repo: &str) -> String {
        self.config
            .get_path(&["check", "repositories"])
            .and_then(YamlValue::as_map)
            .and_then(|m| by_repository(m, repo))
            .or_else(|| self.config.get_path(&["check", "default"]))
            .and_then(YamlValue::as_str)
            .unwrap_or("nix flake check")
            .to_owned()
    }

    pub fn branch_template(&self) -> &str {
        self.config
            .get_path(&["pull-request", "branch"])
            .and_then(YamlValue::as_str)
            .unwrap_or("bump-flake-inputs-{name}-{dirs}")
    }

    pub fn subject_template(&self) -> &str {
        self.config
            .get_path(&["pull-request", "subject"])
            .and_then(YamlValue::as_str)
            .unwrap_or("Bump {inputs}")
    }

    pub fn subject_max_length(&self) -> usize {
        match self
            .config
            .get_path(&["pull-request", "subject-max-length"])
        {
            Some(YamlValue::Int(n)) if *n > 0 => usize::try_from(*n).unwrap_or(72),
            _ => 72,
        }
    }

    pub fn body_template(&self) -> &str {
        self.config
            .get_path(&["pull-request", "body"])
            .and_then(YamlValue::as_str)
            .unwrap_or("- {input}: {old} → {new}, {compare}")
    }

    pub fn merge_command(&self) -> Option<Vec<String>> {
        self.config
            .get_path(&["merge", "command"])
            .and_then(YamlValue::as_seq)
            .map(|items| {
                items
                    .iter()
                    .filter_map(YamlValue::as_str)
                    .map(str::to_owned)
                    .collect()
            })
    }

    /// Returns the paired `(repos-root, workspaces-root)` directories from
    /// `worktrees:` when both are configured.
    pub fn worktrees_roots(&self) -> Option<(String, String)> {
        let repos_root = self
            .config
            .get_path(&["worktrees", "repos-root"])
            .and_then(YamlValue::as_str)?;
        let workspaces_root = self
            .config
            .get_path(&["worktrees", "workspaces-root"])
            .and_then(YamlValue::as_str)?;
        Some((repos_root.to_owned(), workspaces_root.to_owned()))
    }

    pub fn merge_cwd(&self) -> String {
        self.config
            .get_path(&["merge", "cwd"])
            .and_then(YamlValue::as_str)
            .unwrap_or(".")
            .to_owned()
    }

    pub fn updates_limit(&self) -> usize {
        match self.config.get_path(&["limits", "updates"]) {
            Some(YamlValue::Int(n)) if *n > 0 => usize::try_from(*n).unwrap_or(4),
            _ => 4,
        }
    }

    /// Renders the branch name for `step` using `pull-request.branch`.
    pub fn step_branch(&self, step: &StepBranchInput) -> String {
        let dir_labels: Vec<String> = step
            .dirs
            .iter()
            .map(|d| {
                if d == "." {
                    "root".to_owned()
                } else {
                    branch_safe(d)
                }
            })
            .collect();
        let input_labels: Vec<String> = step.inputs.iter().map(|i| branch_safe(i)).collect();
        let values = BTreeMap::from([
            ("name".to_owned(), self.name().to_owned()),
            ("step".to_owned(), step.number.to_string()),
            ("dirs".to_owned(), dir_labels.join("-")),
            ("inputs".to_owned(), input_labels.join("-")),
        ]);
        let segs = template::parse(self.branch_template()).unwrap_or_default();
        template::render(&segs, &values)
    }

    /// Validates all rendered step branches against Git rules, default branches,
    /// reserved ref prefixes, and per-repository uniqueness.
    pub fn check_step_branches(&self, steps: &[StepBranchInput]) -> Vec<ValidationError> {
        let branch_path = vec![
            PathSegment::Key("pull-request".to_owned()),
            PathSegment::Key("branch".to_owned()),
        ];
        let rendered: Vec<(&StepBranchInput, String)> =
            steps.iter().map(|s| (s, self.step_branch(s))).collect();

        let format_errors = rendered
            .iter()
            .filter(|(_, b)| !is_branch_name(b))
            .map(|(s, b)| ValidationError {
                path: branch_path.clone(),
                message: format!(
                    "gives step {} the branch {}, which isn't a valid branch name",
                    s.id,
                    render_value(&YamlValue::Str(b.clone()))
                ),
                blame_plan: false,
            });

        let clash_errors = rendered.iter().filter_map(|(s, b)| {
            let default = self.default_branch(&s.repository);
            let clash = default
                .as_deref()
                .and_then(|d| default_branch_clash(b, d))
                .or_else(|| ref_name_clash(b))?;
            Some(ValidationError {
                path: branch_path.clone(),
                message: format!(
                    "gives step {} the branch {}, {clash}",
                    s.id,
                    render_value(&YamlValue::Str(b.clone()))
                ),
                blame_plan: false,
            })
        });

        let by_repo_branch = rendered.iter().fold(
            BTreeMap::<(String, String), Vec<(&StepBranchInput, &str)>>::new(),
            |mut acc, (s, b)| {
                acc.entry((s.repository.to_ascii_lowercase(), b.to_ascii_lowercase()))
                    .or_default()
                    .push((*s, b.as_str()));
                acc
            },
        );
        let dup_errors = by_repo_branch
            .into_values()
            .filter(|g| g.len() > 1)
            .map(|g| {
                let ids: Vec<&str> = g.iter().map(|(s, _)| s.id.as_str()).collect();
                ValidationError {
                    path: branch_path.clone(),
                    message: format!(
                        "gives steps {} one branch, {}",
                        ids.join(" and "),
                        render_value(&YamlValue::Str(g[0].1.to_owned()))
                    ),
                    blame_plan: false,
                }
            });

        format_errors
            .chain(clash_errors)
            .chain(dup_errors)
            .collect()
    }

    /// Renders the effective plan as valid YAML annotated with per-key provenance comments.
    #[must_use]
    pub fn show_config(&self) -> String {
        let body = self
            .config
            .as_map()
            .map(|m| render_yaml_map_annotated(m, "", &[], &self.origins))
            .unwrap_or_default();
        format!("{body}\n")
    }
}

fn branch_safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn default_branch_clash(branch: &str, default: &str) -> Option<String> {
    let b = branch.to_ascii_lowercase();
    let d = default.to_ascii_lowercase();
    if b == d {
        Some("its repository's default branch".to_owned())
    } else if b.starts_with(&format!("{d}/")) || d.starts_with(&format!("{b}/")) {
        Some(format!(
            "which git can't hold beside its repository's default branch, {}",
            render_value(&YamlValue::Str(default.to_owned()))
        ))
    } else if b == format!("heads/{d}") {
        Some(format!(
            "which git reads as its repository's default branch, {}",
            render_value(&YamlValue::Str(default.to_owned()))
        ))
    } else {
        None
    }
}

fn ref_name_clash(branch: &str) -> Option<String> {
    let b = branch.to_ascii_lowercase();
    if b.starts_with("refs/") {
        Some("which git reads as a full ref name".to_owned())
    } else if b.starts_with("heads/") || b.starts_with("tags/") || b.starts_with("remotes/") {
        Some("which git can read as a ref under refs/".to_owned())
    } else {
        None
    }
}

/// Returns the paths of any keys in `text` that lack a comment line directly
/// above them (used to verify `defaults.yaml` hygiene).
pub fn uncommented_keys(text: &str) -> Result<Vec<Vec<PathSegment>>, String> {
    let parsed = parse_yaml(text)?;
    let lines: Vec<&str> = text.lines().collect();
    let missing = parsed
        .key_nodes
        .into_iter()
        .filter(|node| {
            if node.line <= 1 {
                return true;
            }
            let above = lines.get(node.line - 2).map(|l| l.trim_start());
            !above.is_some_and(|l| l.starts_with('#'))
        })
        .map(|node| node.path)
        .collect();
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_path(keys: &[&str]) -> Vec<PathSegment> {
        keys.iter()
            .map(|k| PathSegment::Key((*k).to_owned()))
            .collect()
    }

    #[test]
    fn with_provenance_from_prunes_collapsed_descendants_and_ignores_empty_subtrees() {
        let config = YamlValue::Map(BTreeMap::from([
            ("name".to_owned(), YamlValue::Str("spring".to_owned())),
            (
                "plugins".to_owned(),
                YamlValue::Map(BTreeMap::from([("env".to_owned(), YamlValue::Null)])),
            ),
        ]));
        let origins = BTreeMap::from([
            (
                key_path(&["name"]),
                Origin {
                    source: "plan: test.yaml".to_owned(),
                    rank: 1,
                },
            ),
            (
                key_path(&["plugins", "env", "variables"]),
                Origin {
                    source: "defaults: config/defaults.yaml".to_owned(),
                    rank: 0,
                },
            ),
            (
                key_path(&["plugins", "env"]),
                Origin {
                    source: "auth".to_owned(),
                    rank: 2,
                },
            ),
        ]);
        let plan = EffectivePlan { config, origins };

        // Empty or non-mapping subtrees must not wipe unrelated provenance.
        let untouched = plan
            .clone()
            .with_provenance_from(&YamlValue::Null, |_| Some("should-not-apply".to_owned()))
            .with_provenance_from(&YamlValue::Map(BTreeMap::new()), |_| {
                Some("should-not-apply".to_owned())
            });
        assert_eq!(untouched.origin_for(&["name"]), Some("plan: test.yaml"));
        assert_eq!(untouched.origin_for(&["plugins", "env"]), Some("auth"));

        // Collapsing `plugins.env` to `null` replaces its label and prunes stale children.
        let subtree = YamlValue::Map(BTreeMap::from([(
            "plugins".to_owned(),
            YamlValue::Map(BTreeMap::from([("env".to_owned(), YamlValue::Null)])),
        )]));
        let updated = untouched.with_provenance_from(&subtree, |dotted| match dotted {
            "plugins.env" => Some("user: config.yaml".to_owned()),
            _ => None,
        });
        assert_eq!(updated.origin_for(&["name"]), Some("plan: test.yaml"));
        assert_eq!(
            updated.origin_for(&["plugins", "env"]),
            Some("user: config.yaml")
        );
        assert!(
            !updated
                .origins
                .contains_key(&key_path(&["plugins", "env", "variables"])),
            "stale child origin should be pruned: {:?}",
            updated.origins
        );
    }

    #[test]
    fn show_config_sanitizes_yaml_line_breaks_in_provenance_comments() {
        let config = YamlValue::Map(BTreeMap::from([(
            "name".to_owned(),
            YamlValue::Str("spring".to_owned()),
        )]));
        let origins = BTreeMap::from([(
            key_path(&["name"]),
            Origin {
                source: "plan: line1\nline2\rline3\u{2028}line4".to_owned(),
                rank: 1,
            },
        )]);
        let plan = EffectivePlan { config, origins };

        let rendered = plan.show_config();
        assert_eq!(rendered, "name: spring  # plan: line1 line2 line3 line4\n");
        assert!(
            parse_yaml(&rendered).is_ok(),
            "rendered YAML must remain valid: {rendered:?}"
        );
    }
}
