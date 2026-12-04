//! Plan string templates with `{field}` placeholders and `{{` / `}}` literal
//! braces.

use std::collections::{BTreeMap, BTreeSet};

/// A parsed segment of a template string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Literal(String),
    Field(String),
}

fn is_field_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// Parses `text` into segments, returning an error message if braces are
/// unbalanced or a field name is invalid.
pub fn parse(text: &str) -> Result<Vec<Segment>, String> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut pos = 0;

    while pos < chars.len() {
        let (byte_offset, c) = chars[pos];
        let next = chars.get(pos + 1).map(|(_, ch)| *ch);
        match (c, next) {
            ('{', Some('{')) => {
                literal.push('{');
                pos += 2;
            }
            ('}', Some('}')) => {
                literal.push('}');
                pos += 2;
            }
            ('}', _) => {
                return Err(format!(
                    "its \"}}\" at offset {byte_offset} closes no field; \"}}}}\" is a literal \"}}\""
                ));
            }
            ('{', _) => {
                let rest = &text[byte_offset + 1..];
                let Some(rel_end) = rest.find('}') else {
                    return Err(format!(
                        "its field at offset {byte_offset} has no \"}}\"; \"{{{{\" is a literal \"{{\""
                    ));
                };
                let field = &rest[..rel_end];
                if field.is_empty() || !field.chars().all(is_field_name_char) {
                    return Err(format!(
                        "its field at offset {byte_offset}, \"{field}\", isn't a name"
                    ));
                }
                if !literal.is_empty() {
                    segments.push(Segment::Literal(std::mem::take(&mut literal)));
                }
                segments.push(Segment::Field(field.to_owned()));
                let end_byte = byte_offset + 1 + rel_end;
                while pos < chars.len() && chars[pos].0 <= end_byte {
                    pos += 1;
                }
            }
            _ => {
                literal.push(c);
                pos += 1;
            }
        }
    }

    if !literal.is_empty() {
        segments.push(Segment::Literal(literal));
    }
    Ok(segments)
}

/// Distinct field names referenced by `segments`, in order of first use.
pub fn fields(segments: &[Segment]) -> Vec<String> {
    let (_, ordered) =
        segments
            .iter()
            .fold((BTreeSet::new(), Vec::new()), |(mut seen, mut out), seg| {
                if let Segment::Field(name) = seg
                    && seen.insert(name.clone())
                {
                    out.push(name.clone());
                }
                (seen, out)
            });
    ordered
}

/// Renders `segments` using `values`.
pub fn render(segments: &[Segment], values: &BTreeMap<String, String>) -> String {
    segments
        .iter()
        .map(|seg| match seg {
            Segment::Literal(lit) => lit.as_str(),
            Segment::Field(name) => values.get(name).map(String::as_str).unwrap_or(""),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_splits_text_and_fields() {
        assert_eq!(
            parse("Bump {inputs}"),
            Ok(vec![
                Segment::Literal("Bump ".to_owned()),
                Segment::Field("inputs".to_owned()),
            ])
        );
        assert_eq!(parse(""), Ok(vec![]));
        assert_eq!(
            parse("{{x}} {inputs} }}"),
            Ok(vec![
                Segment::Literal("{x} ".to_owned()),
                Segment::Field("inputs".to_owned()),
                Segment::Literal(" }".to_owned()),
            ])
        );
    }

    #[test]
    fn malformed_templates_error() {
        assert!(parse("Bump {inputs").is_err());
        assert!(parse("Bump inputs}").is_err());
        assert!(parse("Bump {}").is_err());
        assert!(parse("Bump {in puts}").is_err());
    }

    #[test]
    fn fields_and_render() {
        let segs = parse("{new} {old} {new}").unwrap_or_default();
        assert_eq!(fields(&segs), vec!["new".to_owned(), "old".to_owned()]);
        let rendered = render(
            &segs,
            &BTreeMap::from([
                ("new".to_owned(), "bbb".to_owned()),
                ("old".to_owned(), "aaa".to_owned()),
            ]),
        );
        assert_eq!(rendered, "bbb aaa bbb");
    }
}
