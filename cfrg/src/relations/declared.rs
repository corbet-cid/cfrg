//! The declared supplement: relations the dependency files cannot show.
//!
//! A relation that lives in option values (a module that couples to another by what it reads,
//! never by a flake input) or at run time leaves no trace in any file. Whoever knows one may
//! declare it here; it is merged as an edge whose `via` is `declared`, so nobody mistakes it
//! for a derived one.
//!
//! The file is one JSON object, keyed by `owner/name`; the one key below a repository is the
//! CodeMeta word `softwareRequirements`:
//!
//! ```json
//! {"owner/consumer": {"softwareRequirements": ["owner/provider"]}}
//! ```
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared(BTreeMap<String, BTreeSet<String>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(rename = "softwareRequirements", default)]
    software_requirements: Vec<String>,
}

fn id(value: &str) -> bool {
    let word = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    matches!(value.split_once('/'), Some((o, n)) if word(o) && word(n))
}

impl Declared {
    pub fn parse(text: &str) -> Result<Declared, String> {
        let map: BTreeMap<String, Entry> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let mut out = BTreeMap::new();
        for (from, entry) in map {
            if !id(&from) {
                return Err(format!("{from:?} is not owner/name"));
            }
            for to in &entry.software_requirements {
                if !id(to) {
                    return Err(format!("{to:?} is not owner/name"));
                }
            }
            out.insert(from, entry.software_requirements.into_iter().collect());
        }
        Ok(Declared(out))
    }

    /// Every declared `(from, to)`.
    pub fn pairs(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .flat_map(|(from, tos)| tos.iter().map(move |to| (from.clone(), to.clone())))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declaration_lists_what_a_repository_requires() {
        let declared =
            Declared::parse(r#"{"o/a": {"softwareRequirements": ["o/c", "o/b"]}, "o/z": {}}"#)
                .unwrap();
        assert_eq!(
            declared.pairs(),
            [
                ("o/a".to_owned(), "o/b".to_owned()),
                ("o/a".to_owned(), "o/c".to_owned())
            ]
        );
    }

    #[test]
    fn anything_else_is_refused() {
        for bad in [
            r#"{"o/a": {"requires": ["o/b"]}}"#,
            r#"{"a": {"softwareRequirements": []}}"#,
            r#"{"o/a": {"softwareRequirements": ["b"]}}"#,
            r#"{"o/a": {"softwareRequirements": ["../b"]}}"#,
            r#"["o/a"]"#,
            "",
        ] {
            assert!(Declared::parse(bad).is_err(), "{bad}");
        }
    }
}
