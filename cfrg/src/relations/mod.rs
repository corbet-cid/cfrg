//! Relations: which of our repositories a repository depends on, and which depend on it.
//!
//! The forge is read, never written, by everything in this module; it is pure (no network, clock
//! or filesystem): the caller reads the files and hands over their text, and writes what comes
//! out. The pieces:
//!
//! | Module | Does |
//! |---|---|
//! | [`reader`] | the sources one dependency file names |
//! | [`classify`] | which of those sources are repositories of ours |
//! | [`declared`] | relations the files cannot show, declared by hand |
//! | [`model`] | the graph and what the run noticed |
//! | [`registry`] | the family, letter and purpose the names registry gives a repository |
//! | [`render`] | `index.json` per organisation, the profile block, the `Relations` page |
//! | [`private`] | the private projection for a names registry: closed repositories named, never published |
//! | [`gate`] | the one place that keeps a closed repository's name out of a public output |
//!
//! The command is `cfrg relations` (`cfrg-cli/src/relations.rs`), the event hook is
//! `cfrg-serve/src/hooks/relations.rs`; `docs/relations.md` describes both.
pub mod classify;
pub mod declared;
pub mod gate;
pub mod model;
pub mod private;
pub mod reader;
pub mod registry;
pub mod render;

use model::{Finding, Readings};
use reader::FileKind;

/// Read the dependency files of one repository. A file that cannot be read is a finding, and the
/// repository goes on without it.
pub fn read_files(repository: &str, files: &[(FileKind, String)]) -> (Readings, Vec<Finding>) {
    let mut readings = Vec::new();
    let mut findings = Vec::new();
    for (kind, text) in files {
        match reader::read(*kind, text) {
            Ok(reading) => readings.push((*kind, reading)),
            Err(why) => findings.push(Finding::Unreadable {
                repository: repository.to_owned(),
                why: why.to_string(),
            }),
        }
    }
    (readings, findings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_file_is_a_finding_and_the_others_are_read() {
        let files = vec![
            (
                FileKind::FlakeNix,
                "{ inputs.a.url = \"github:o/a\"; }".to_owned(),
            ),
            (FileKind::CargoToml, "[".to_owned()),
        ];
        let (readings, findings) = read_files("o/n", &files);
        assert_eq!(readings.len(), 1);
        assert_eq!(findings.len(), 1);
        assert!(findings[0]
            .text()
            .starts_with("o/n: unreadable file, Cargo.toml"));
    }
}
