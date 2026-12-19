//! Commit subjects (and so pull request titles) rendered from the plan's
//! `pull-request.subject` template, shortened to fit a character limit.

use std::collections::BTreeMap;

use crate::template::{self, Segment};

/// The phrase naming `count` inputs without listing them.
fn count_phrase(count: usize) -> String {
    match count {
        1 => "1 flake input".to_owned(),
        n => format!("{n} flake inputs"),
    }
}

/// The `{inputs}` values to try, longest first: every name, then the first
/// `k` names followed by `, and N more` for `k` from `n - 1` down to 1, then
/// the count alone.
fn inputs_phrases(inputs: &[String]) -> impl Iterator<Item = String> + '_ {
    let total = inputs.len();
    std::iter::once(inputs.join(", "))
        .chain((1..total).rev().map(move |shown| {
            format!("{}, and {} more", inputs[..shown].join(", "), total - shown)
        }))
        .chain(std::iter::once(count_phrase(total)))
}

/// Renders `segments` over `inputs`, keeping the full `, `-joined list when
/// the subject fits in `max_chars` characters, otherwise listing as many
/// leading names as fit followed by `, and N more`, and otherwise naming only
/// the count (`N flake inputs`), which is returned even when it doesn't fit.
pub fn render(segments: &[Segment], inputs: &[String], max_chars: usize) -> String {
    let render_phrase = |phrase: String| {
        template::render(segments, &BTreeMap::from([("inputs".to_owned(), phrase)]))
    };
    inputs_phrases(inputs)
        .map(render_phrase)
        .find(|subject| subject.chars().count() <= max_chars)
        .unwrap_or_else(|| render_phrase(count_phrase(inputs.len())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = 72;

    fn bump(inputs: &[&str], max_chars: usize) -> String {
        let segments = template::parse("Bump {inputs}").unwrap_or_default();
        let owned: Vec<String> = inputs.iter().map(|s| (*s).to_owned()).collect();
        render(&segments, &owned, max_chars)
    }

    /// A name of `len` characters, distinct per `tag`.
    fn name(tag: char, len: usize) -> String {
        std::iter::repeat_n(tag, len).collect()
    }

    #[test]
    fn short_lists_are_unchanged() {
        assert_eq!(bump(&["nixpkgs"], MAX), "Bump nixpkgs");
        assert_eq!(
            bump(&["crane", "flake-parts", "nixpkgs"], MAX),
            "Bump crane, flake-parts, nixpkgs"
        );
    }

    #[test]
    fn full_list_of_exactly_the_limit_is_kept() {
        // "Bump " (5) + 33 + ", " (2) + 32 = 72.
        let (a, b) = (name('a', 33), name('b', 32));
        let subject = bump(&[&a, &b], MAX);
        assert_eq!(subject.chars().count(), 72);
        assert_eq!(subject, format!("Bump {a}, {b}"));
    }

    #[test]
    fn full_list_one_over_the_limit_is_shortened() {
        // "Bump " (5) + 33 + ", " (2) + 33 = 73.
        let (a, b) = (name('a', 33), name('b', 33));
        let subject = bump(&[&a, &b], MAX);
        assert_eq!(subject, format!("Bump {a}, and 1 more"));
        assert!(subject.chars().count() <= MAX);
    }

    #[test]
    fn counts_characters_not_bytes() {
        // 5 + 33 + 2 + 32 = 72 characters, but more than 72 bytes.
        let (a, b) = (name('é', 33), name('ü', 32));
        assert_eq!(bump(&[&a, &b], MAX), format!("Bump {a}, {b}"));
    }

    #[test]
    fn real_five_input_step_fits() {
        let subject = bump(
            &[
                "agent-plugins-nix",
                "agent-skills-nix",
                "document-skills",
                "git-marshal",
                "git-worktree-manager",
            ],
            MAX,
        );
        assert_eq!(
            subject,
            "Bump agent-plugins-nix, agent-skills-nix, document-skills, and 2 more"
        );
        assert!(subject.chars().count() <= MAX);
    }

    #[test]
    fn real_four_input_step_fits() {
        let subject = bump(
            &[
                "git-marshal",
                "git-worktree-manager",
                "nix-dev-modules",
                "nix-flake-bump-cascade",
            ],
            MAX,
        );
        assert_eq!(
            subject,
            "Bump git-marshal, git-worktree-manager, nix-dev-modules, and 1 more"
        );
        assert!(subject.chars().count() <= MAX);
    }

    #[test]
    fn long_names_list_as_many_as_fit() {
        let names: Vec<String> = ['a', 'b', 'c', 'd', 'e']
            .into_iter()
            .map(|tag| name(tag, 20))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        // 5 + 20 + 2 + 20 + ", and 3 more" (12) = 59; a third name is 81.
        let five = bump(&refs, MAX);
        assert_eq!(five, format!("Bump {}, {}, and 3 more", names[0], names[1]));
        assert!(five.chars().count() <= MAX);
        let four = bump(&refs[..4], MAX);
        assert_eq!(four, format!("Bump {}, {}, and 2 more", names[0], names[1]));
        assert!(four.chars().count() <= MAX);
    }

    #[test]
    fn falls_back_to_the_count_when_no_name_fits() {
        let long = name('x', 80);
        assert_eq!(bump(&[&long], MAX), "Bump 1 flake input");
        assert_eq!(bump(&[&long, "nixpkgs"], MAX), "Bump 2 flake inputs");
        // 5 + 60 + ", and 1 more" (12) = 77.
        let sixty = name('y', 60);
        assert_eq!(bump(&[&sixty, "nixpkgs"], MAX), "Bump 2 flake inputs");
    }

    #[test]
    fn returns_the_count_even_when_it_does_not_fit() {
        assert_eq!(bump(&["crane", "nixpkgs"], 4), "Bump 2 flake inputs");
    }

    #[test]
    fn honours_the_template_around_inputs() {
        let segments = template::parse("Bump {inputs} in cascade").unwrap_or_default();
        let inputs: Vec<String> = ["git-marshal", "git-worktree-manager", "nix-dev-modules"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            render(&segments, &inputs, 50),
            "Bump git-marshal, and 2 more in cascade"
        );
    }
}
