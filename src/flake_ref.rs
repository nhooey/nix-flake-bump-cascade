//! Parses a `flake.lock` input reference (`original` or `locked`) into the
//! GitHub repository it names.

use serde::{Deserialize, Serialize};
use url::Url;

const GITHUB_HOST: &str = "github.com";

/// A normalized GitHub repository reference extracted from a `flake.lock` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlakeRef {
    #[serde(rename = "type")]
    pub ref_type: String,
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub dir: String,
}

/// Components parsed from a `git` flake input URL pointing at GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGitUrl {
    pub repository: String,
    pub git_ref: Option<String>,
    pub dir: Option<String>,
}

/// Drops a leading `refs/heads/` or `refs/tags/` prefix from a Git ref name.
pub fn short_ref(git_ref: &str) -> String {
    git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(git_ref)
        .to_owned()
}

/// Normalizes a flake directory to the plan's canonical form (`"."` for root,
/// with empty and `"."` segments removed).
pub fn normalize_dir(dir: Option<&str>) -> String {
    let joined = dir
        .unwrap_or("")
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

fn owner_and_name(path: &str) -> Option<String> {
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.len() != 3 || !segments[0].is_empty() {
        return None;
    }
    let owner = segments[1];
    let raw_name = segments[2];
    let name = raw_name.strip_suffix(".git").unwrap_or(raw_name);
    if owner.is_empty() || name.is_empty() {
        None
    } else {
        Some(format!("{owner}/{name}"))
    }
}

/// Parses a `git` input URL such as `ssh://git@github.com/octo/widgets` or
/// `https://github.com/octo/widgets.git?ref=main&dir=sub` into a GitHub
/// repository reference, returning `None` when it does not name one.
pub fn parse_git_url(raw_url: &str) -> Option<ParsedGitUrl> {
    let stripped = if raw_url
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"git+"))
    {
        &raw_url[4..]
    } else {
        raw_url
    };
    let uri = Url::parse(stripped).ok()?;
    let scheme = uri.scheme();
    if !matches!(scheme, "ssh" | "https" | "http" | "git") {
        return None;
    }
    let host = uri.host_str()?;
    if !host.eq_ignore_ascii_case(GITHUB_HOST) {
        return None;
    }
    let repository = owner_and_name(uri.path())?;
    let (git_ref, dir) = uri
        .query_pairs()
        .fold((None, None), |(acc_ref, acc_dir), (k, v)| {
            match k.as_ref() {
                "ref" => (Some(short_ref(v.as_ref())), acc_dir),
                "dir" => (acc_ref, Some(v.into_owned())),
                _ => (acc_ref, acc_dir),
            }
        });
    Some(ParsedGitUrl {
        repository,
        git_ref,
        dir,
    })
}

/// Extracts the GitHub repository reference from a `flake.lock` node's `original`
/// or `locked` JSON object, returning `None` for non-GitHub or unsupported
/// input types.
pub fn repository(value: &serde_json::Value) -> Option<FlakeRef> {
    let map = value.as_object()?;
    let ref_type = map.get("type")?.as_str()?;
    let attr_ref = map.get("ref").and_then(serde_json::Value::as_str);
    let attr_dir = map.get("dir").and_then(serde_json::Value::as_str);

    match ref_type {
        "github" => {
            let owner = map.get("owner")?.as_str()?;
            let repo = map.get("repo")?.as_str()?;
            if owner.is_empty() || repo.is_empty() {
                return None;
            }
            if let Some(host) = map.get("host").and_then(serde_json::Value::as_str)
                && !host.eq_ignore_ascii_case(GITHUB_HOST)
            {
                return None;
            }
            Some(FlakeRef {
                ref_type: "github".to_owned(),
                repository: format!("{owner}/{repo}"),
                git_ref: attr_ref.map(short_ref),
                dir: normalize_dir(attr_dir),
            })
        }
        "git" => {
            let raw_url = map.get("url")?.as_str()?;
            let parsed = parse_git_url(raw_url)?;
            Some(FlakeRef {
                ref_type: "git".to_owned(),
                repository: parsed.repository,
                git_ref: attr_ref.map(short_ref).or(parsed.git_ref),
                dir: normalize_dir(attr_dir.or(parsed.dir.as_deref())),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn github_input_names_its_repository() {
        assert_eq!(
            repository(&json!({
                "type": "github",
                "owner": "octo",
                "repo": "widgets",
                "ref": "main",
                "dir": "sub"
            })),
            Some(FlakeRef {
                ref_type: "github".to_owned(),
                repository: "octo/widgets".to_owned(),
                git_ref: Some("main".to_owned()),
                dir: "sub".to_owned(),
            })
        );
        assert_eq!(
            repository(&json!({
                "type": "github",
                "owner": "octo",
                "repo": "widgets"
            })),
            Some(FlakeRef {
                ref_type: "github".to_owned(),
                repository: "octo/widgets".to_owned(),
                git_ref: None,
                dir: ".".to_owned(),
            })
        );
    }

    #[test]
    fn directory_is_normalized() {
        for (dir, expected) in [
            ("./sub", "sub"),
            ("sub/", "sub"),
            ("./", "."),
            ("./nix//dev/", "nix/dev"),
            ("", "."),
        ] {
            let parsed = repository(&json!({
                "type": "github",
                "owner": "octo",
                "repo": "widgets",
                "dir": dir
            }));
            assert_eq!(parsed.map(|r| r.dir), Some(expected.to_owned()), "{dir}");
        }
    }

    #[test]
    fn git_inputs_read_as_github_inputs() {
        assert_eq!(
            repository(&json!({
                "type": "git",
                "url": "ssh://git@github.com/octo/sample-skills",
                "ref": "refs/heads/master"
            })),
            Some(FlakeRef {
                ref_type: "git".to_owned(),
                repository: "octo/sample-skills".to_owned(),
                git_ref: Some("master".to_owned()),
                dir: ".".to_owned(),
            })
        );
        assert_eq!(
            repository(&json!({
                "type": "git",
                "url": "https://github.com/octo/widgets.git?ref=main&dir=nix%2Fsub"
            })),
            Some(FlakeRef {
                ref_type: "git".to_owned(),
                repository: "octo/widgets".to_owned(),
                git_ref: Some("main".to_owned()),
                dir: "nix/sub".to_owned(),
            })
        );
        assert_eq!(
            repository(&json!({
                "type": "git",
                "url": "git+ssh://git@github.com/octo/widgets?ref=main&dir=b",
                "ref": "dev",
                "dir": "a"
            })),
            Some(FlakeRef {
                ref_type: "git".to_owned(),
                repository: "octo/widgets".to_owned(),
                git_ref: Some("dev".to_owned()),
                dir: "a".to_owned(),
            })
        );
        assert_eq!(
            repository(&json!({
                "type": "git",
                "url": "GIT+SSH://git@GitHub.com/octo/widgets.git/"
            }))
            .map(|r| r.repository),
            Some("octo/widgets".to_owned())
        );
        assert_eq!(
            repository(&json!({
                "type": "git",
                "url": "https://github.com/octo/widgets?ref=refs/tags/v1"
            }))
            .and_then(|r| r.git_ref),
            Some("v1".to_owned())
        );
    }

    #[test]
    fn non_github_references_return_none() {
        let cases = [
            json!({"type": "git", "url": "ssh://git@gitlab.com/octo/widgets"}),
            json!({"type": "git", "url": "ssh://git@github.com/octo"}),
            json!({"type": "git", "url": "ssh://git@github.com/octo/widgets/extra"}),
            json!({"type": "git", "url": "ssh://git@github.com/octo/widgets//"}),
            json!({"type": "git", "url": "file:///srv/octo/widgets"}),
            json!({"type": "git", "url": "not a url"}),
            json!({"type": "github", "owner": "octo", "repo": "widgets", "host": "git.example.com"}),
            json!({"type": "path", "path": "/srv/widgets"}),
            json!({"type": "indirect", "id": "nixpkgs"}),
        ];
        for case in cases {
            assert_eq!(repository(&case), None, "{case}");
        }
    }

    #[test]
    fn parse_git_url_handles_non_ascii_without_panicking() {
        assert_eq!(parse_git_url("a\u{1F600}bc"), None);
        assert_eq!(parse_git_url("日本語/test"), None);
        assert_eq!(parse_git_url("ééé"), None);
    }
}
