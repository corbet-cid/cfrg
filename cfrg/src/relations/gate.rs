//! The public/closed gate: the ONE place that decides whether an output may leave.
//!
//! A closed repository (private on the forge) is never named in anything that is written to a
//! public place; it is counted. The renderers build a public output from public repositories
//! only, and this gate checks the result again, as text, against the names of every closed
//! repository of the run. A name in a public output fails the run, so a renderer that forgets
//! the rule is caught by the first run, not by a reader.
//!
//! Two spellings are looked for: the path `owner/name` anywhere, and the bare name where a name
//! stands: alone in a table cell, a link text, a code span, a JSON string or a path segment.
//! A closed repository may be called `identity` or `archive`; the word in a sentence is a word,
//! and only the name in a name's place is a leak. Text that the forge itself supplies (a
//! repository's description) is passed through as `forwarded` and is checked for the path
//! spelling only: it is public on the forge already, and a name in it is listed in the run
//! report instead ([`Gate::mentions`]).
use super::model::Graph;
use std::collections::BTreeSet;

/// Names that every forge uses for a community-health repository: a convention, not an identity.
const CONVENTION: [&str; 2] = [".github", ".profile"];

/// Something that is about to leave: a file or a page, as the text that would be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Where it goes (for the report).
    pub label: String,
    pub text: String,
    /// Verbatim forge text inside `text`, in the spelling it has there.
    pub forwarded: Vec<String>,
}

/// A closed name found in a public output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub label: String,
    /// The path or the bare name that was found.
    pub found: String,
    /// The text around it.
    pub context: String,
}

impl std::fmt::Display for Leak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: names a closed repository ({}) in: {}",
            self.label, self.found, self.context
        )
    }
}

impl std::error::Error for Leak {}

pub struct Gate {
    /// `(path, bare name)`, lowercase.
    closed: BTreeSet<(String, String)>,
}

fn token(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// A character that joins a name to its neighbour: a letter, a digit, `_` or `-`, or a dot
/// with such a character on its far side (a dot inside a longer dotted word, not a full stop).
fn joined(mut neighbours: impl Iterator<Item = char>) -> bool {
    match neighbours.next() {
        Some(c) if token(c) => true,
        Some('.') => neighbours.next().is_some_and(token),
        _ => false,
    }
}

/// Whether `needle` occurs in `text` as a whole word.
fn occurs(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(at, _)| {
        !joined(text[..at].chars().rev()) && !joined(text[at + needle.len()..].chars())
    })
}

/// Whether the whole-word match at `at` stands in a name's place: between delimiters such as a
/// table bar, a bracket, a quote, a backtick or a slash (spaces around it do not count).
fn named(text: &str, at: usize, len: usize) -> bool {
    const DELIMITERS: [char; 11] = ['`', '[', ']', '"', '|', '/', '(', ')', '<', '>', '\''];
    let before = text[..at].trim_end_matches(' ').chars().next_back();
    let after = text[at + len..].trim_start_matches(' ').chars().next();
    before.is_none_or(|c| DELIMITERS.contains(&c)) && after.is_none_or(|c| DELIMITERS.contains(&c))
}

/// Whether `needle` occurs as a name, in a name's place.
fn occurs_named(text: &str, needle: &str) -> bool {
    first_named(text, needle).is_some()
}

fn first_named(text: &str, needle: &str) -> Option<usize> {
    text.match_indices(needle)
        .find(|(at, _)| {
            !joined(text[..*at].chars().rev())
                && !joined(text[at + needle.len()..].chars())
                && named(text, *at, needle.len())
        })
        .map(|(at, _)| at)
}

/// A few words of `text` around the first whole-word `needle`.
fn around(text: &str, needle: &str) -> String {
    let Some(at) = first_named(text, needle).or_else(|| text.find(needle)) else {
        return String::new();
    };
    let start = text[..at]
        .char_indices()
        .rev()
        .nth(30)
        .map_or(0, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .nth(needle.chars().count() + 30)
        .map_or(text.len(), |(i, _)| at + i);
    text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl Gate {
    pub fn new(graph: &Graph) -> Gate {
        Gate {
            closed: graph
                .repositories
                .values()
                .filter(|r| r.closed)
                .map(|r| (r.id().to_lowercase(), r.name.to_lowercase()))
                .collect(),
        }
    }

    /// Check one public output.
    pub fn check(&self, output: &Output) -> Result<(), Leak> {
        let lower = output.text.to_lowercase();
        // Forwarded text answers to the path rule only: take it out before the bare-name rule.
        let mut bare_text = lower.clone();
        for piece in &output.forwarded {
            let piece = piece.to_lowercase();
            if !piece.is_empty() {
                bare_text = bare_text.replace(&piece, " ");
            }
        }
        for (path, name) in &self.closed {
            let leak = |found: &str, text: &str| Leak {
                label: output.label.clone(),
                found: found.to_owned(),
                context: around(text, found),
            };
            if occurs(&lower, path) {
                return Err(leak(path, &lower));
            }
            if !CONVENTION.contains(&name.as_str()) && occurs_named(&bare_text, name) {
                return Err(leak(name, &bare_text));
            }
        }
        Ok(())
    }

    /// Check every public output; the first leak fails.
    pub fn check_all<'a>(&self, outputs: impl IntoIterator<Item = &'a Output>) -> Result<(), Leak> {
        outputs.into_iter().try_for_each(|o| self.check(o))
    }

    /// Public repositories whose own description uses the name of a closed repository: not an
    /// error of the tool (the forge shows that text already), but someone may want to look.
    /// `named` is true when the name stands where a name stands (quoted, in a code span, in a
    /// link) and false when it is only a word of the sentence that happens to be a name too.
    pub fn mentions(&self, graph: &Graph) -> Vec<Mention> {
        let mut found = Vec::new();
        for repo in graph.repositories.values().filter(|r| !r.closed) {
            let text = repo.description.to_lowercase();
            for (path, name) in &self.closed {
                if CONVENTION.contains(&name.as_str())
                    || !occurs(&text, name)
                    || occurs(&text, path)
                {
                    continue;
                }
                found.push(Mention {
                    repository: repo.id(),
                    name: name.clone(),
                    named: occurs_named(&text, name),
                });
            }
        }
        found
    }
}

/// A public description that uses the name of a closed repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub repository: String,
    pub name: String,
    pub named: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relations::model::Repository;

    fn gate() -> Gate {
        let mut closed = Repository::example("o", "Secret-One");
        closed.closed = true;
        let mut github = Repository::example("o", ".github");
        github.closed = true;
        let mut graph = Graph::default();
        for repo in [closed, github, Repository::example("o", "open")] {
            graph.repositories.insert(repo.id(), repo);
        }
        Gate::new(&graph)
    }

    fn out(text: &str, forwarded: &[&str]) -> Output {
        Output {
            label: "profile".into(),
            text: text.into(),
            forwarded: forwarded.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn a_closed_path_or_name_in_a_public_output_fails() {
        let gate = gate();
        for text in [
            "see o/secret-one",
            "see https://h.example/o/Secret-One/wiki",
            "uses `secret-one`",
            "| secret-one | x |",
            "(secret-one)",
            r#"{"name": "Secret-One"}"#,
            "[secret-one](https://h.example/x)",
        ] {
            let err = gate.check(&out(text, &[])).unwrap_err();
            assert_eq!(err.label, "profile", "{text}");
        }
    }

    #[test]
    fn a_name_inside_a_longer_word_is_not_the_name() {
        let gate = gate();
        for text in [
            "secret-ones",
            "mysecret-one",
            "secret-one-more",
            "secret_one",
            "open and shut",
            "host.secret-one.example",
            "secret-one.example",
            "a sentence about secret-one, in prose",
            "the community, secret-one and trust stack",
        ] {
            assert!(gate.check(&out(text, &[])).is_ok(), "{text}");
        }
    }

    #[test]
    fn the_community_health_repository_is_a_convention_but_its_path_is_not() {
        let gate = gate();
        assert!(gate
            .check(&out("the .github repository holds the profile", &[]))
            .is_ok());
        assert!(gate.check(&out("see o/.github", &[])).is_err());
    }

    #[test]
    fn forwarded_forge_text_answers_to_the_path_rule_only() {
        let gate = gate();
        let description = "built on secret-one";
        let text = format!("| open | {description} |");
        assert!(gate.check(&out(&text, &[description])).is_ok());
        // outside the forwarded text the name is still a leak
        let text = format!("| secret-one | {description} |");
        assert!(gate.check(&out(&text, &[description])).is_err());
        // the path is a leak wherever it is
        let description = "see o/secret-one";
        let text = format!("| open | {description} |");
        assert!(gate.check(&out(&text, &[description])).is_err());
    }

    #[test]
    fn a_description_that_names_a_closed_repository_is_listed() {
        let mut graph = Graph::default();
        let mut closed = Repository::example("o", "hidden");
        closed.closed = true;
        let mut word = Repository::example("o", "word");
        word.description = "works with hidden things".into();
        let mut named = Repository::example("o", "named");
        named.description = "wraps `hidden` for others".into();
        for repo in [closed, word, named] {
            graph.repositories.insert(repo.id(), repo);
        }
        let mention = |repository: &str, named| Mention {
            repository: repository.to_owned(),
            name: "hidden".to_owned(),
            named,
        };
        assert_eq!(
            Gate::new(&graph).mentions(&graph),
            [mention("o/named", true), mention("o/word", false)]
        );
    }
}
