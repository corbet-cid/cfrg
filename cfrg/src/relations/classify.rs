//! Which of the sources a file names is one of ours.
//!
//! Pure. The classifier holds the forge listing (what exists), the fleet data of the release
//! channel (which host names spell the forge, which legacy owners moved where) and nothing else:
//! no host name, owner or repository of ours is written into this file.
use super::model::Repository;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The `fleet` member of the release channel (`channel.json` of the check runner repository).
///
/// Only the parts that name hosts and moved owners are used. The `first_party` list names the
/// owners a lock-pin check cares about, not every organisation of the forge, so the forge
/// listing (not that list) decides what exists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fleet {
    /// Every public spelling of the one forge host.
    pub forge_hosts: Vec<String>,
    /// Owners the fleet data names (`first_party`), on the forge or on a mirror host.
    pub owners: BTreeSet<String>,
    /// Legacy `host/owner` to the canonical owner it moved to.
    pub aliases: BTreeMap<String, String>,
}

impl Fleet {
    /// Read the `fleet` member out of a whole `channel.json`, or out of the member itself.
    pub fn from_channel(text: &str) -> Result<Fleet, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let fleet = value.get("fleet").unwrap_or(&value);
        if fleet.get("schema").and_then(Value::as_u64) != Some(1) {
            return Err("fleet data has no schema 1".into());
        }
        let prefix = |p: &str| -> Option<(String, String)> {
            let rest = p.strip_prefix("https://")?.trim_end_matches('/');
            let (host, owner) = rest.split_once('/')?;
            (!owner.contains('/')).then(|| (host.to_ascii_lowercase(), owner.to_owned()))
        };
        let mut out = Fleet::default();
        for host in fleet
            .get("forge_hosts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            out.forge_hosts.push(host.to_ascii_lowercase());
        }
        for first in fleet
            .get("first_party")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if let Some((_, owner)) = prefix(first) {
                out.owners.insert(owner);
            }
        }
        for (legacy, canonical) in fleet
            .get("aliases")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let (Some((host, owner)), Some((_, to))) =
                (prefix(legacy), canonical.as_str().and_then(prefix))
            {
                out.owners.insert(owner.clone());
                out.aliases.insert(format!("{host}/{owner}"), to);
            }
        }
        Ok(out)
    }
}

/// What a source is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A repository of the forge listing, as `owner/name`.
    Ours(String),
    /// Spelled as one of ours, but the listing has no such repository (and no unique one by name).
    Unresolved(String),
    /// Somebody else's.
    Foreign,
}

/// A source split into its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub host: String,
    pub owner: String,
    pub name: String,
}

const GITHUB: &str = "github.com";

/// `git+https://host/owner/name.git?rev=..#sha`, `https://host/owner/name`, `ssh://git@host/owner/name`,
/// `git@host:owner/name.git`, `github:owner/name/ref`: the host, the owner and the repository name.
pub(crate) fn parse(url: &str) -> Option<Source> {
    let url = url.trim();
    let url = url.strip_prefix("git+").unwrap_or(url);
    let (host, path) = if let Some(rest) = url.strip_prefix("github:") {
        (GITHUB.to_owned(), rest.to_owned())
    } else if let Some(rest) = url.strip_prefix("gitlab:") {
        ("gitlab.com".to_owned(), rest.to_owned())
    } else if let Some((_, rest)) = url.split_once("://") {
        let rest = rest.rsplit_once('@').map_or(rest, |(_, after)| after);
        let (host, path) = rest.split_once('/')?;
        (host.to_ascii_lowercase(), path.to_owned())
    } else if let Some((host, path)) = url.strip_prefix("git@").and_then(|r| r.split_once(':')) {
        (host.to_ascii_lowercase(), path.to_owned())
    } else {
        return None;
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let name = name.strip_suffix(".git").unwrap_or(name);
    let word = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    (word(owner) && word(name)).then(|| Source {
        host,
        owner: owner.to_owned(),
        name: name.to_owned(),
    })
}

/// The suffix a repository of the forge may carry on top of its short name (`-corbet-ch`).
const SUFFIX: &str = "-corbet-ch";

pub struct Classifier {
    hosts: BTreeSet<String>,
    owners: BTreeSet<String>,
    aliases: BTreeMap<String, String>,
    listed: BTreeSet<String>,
    by_name: BTreeMap<String, Vec<String>>,
}

impl Classifier {
    /// `extra_hosts` are spellings of the forge that must not be written into public data.
    pub fn new(repositories: &[Repository], fleet: &Fleet, extra_hosts: &[String]) -> Classifier {
        let mut hosts: BTreeSet<String> = fleet.forge_hosts.iter().cloned().collect();
        hosts.extend(extra_hosts.iter().map(|h| h.to_ascii_lowercase()));
        let mut owners = fleet.owners.clone();
        let mut listed = BTreeSet::new();
        let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for repo in repositories {
            owners.insert(repo.org.clone());
            let id = repo.id();
            let short = repo.name.strip_suffix(SUFFIX).unwrap_or(&repo.name);
            by_name
                .entry(repo.name.clone())
                .or_default()
                .push(id.clone());
            if short != repo.name {
                by_name
                    .entry(short.to_owned())
                    .or_default()
                    .push(id.clone());
            }
            listed.insert(id);
        }
        Classifier {
            hosts,
            owners,
            aliases: fleet.aliases.clone(),
            listed,
            by_name,
        }
    }

    /// Whether the forge listing has this repository (`owner/name`).
    pub fn exists(&self, id: &str) -> bool {
        self.listed.contains(id)
    }

    pub fn resolve(&self, url: &str) -> Resolution {
        let Some(source) = parse(url) else {
            return Resolution::Foreign;
        };
        let on_forge = self.hosts.contains(&source.host);
        let github = source.host == GITHUB;
        if !on_forge && !(github && self.owners.contains(&source.owner)) {
            let aliased = self
                .aliases
                .contains_key(&format!("{}/{}", source.host, source.owner));
            if !aliased {
                return Resolution::Foreign;
            }
        }
        let owner = self
            .aliases
            .get(&format!("{}/{}", source.host, source.owner))
            .unwrap_or(&source.owner);
        let direct = format!("{owner}/{}", source.name);
        if self.listed.contains(&direct) {
            return Resolution::Ours(direct);
        }
        // A legacy owner or a repository that moved: the short name decides when it is unique.
        match self.by_name.get(&source.name).map(Vec::as_slice) {
            Some([only]) => Resolution::Ours(only.clone()),
            _ => Resolution::Unresolved(direct),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(org: &str, name: &str) -> Repository {
        Repository::example(org, name)
    }

    fn fleet() -> Fleet {
        Fleet::from_channel(
            r#"{"fleet": {"schema": 1, "forge_hosts": ["forge.example", "git.example"],
                "first_party": ["https://git.example/alpha/", "https://git.example/old/"],
                "aliases": {"https://github.com/legacy/": "https://git.example/alpha/"}}}"#,
        )
        .unwrap()
    }

    fn classifier() -> Classifier {
        Classifier::new(
            &[
                repo("alpha", "lib"),
                repo("beta", "tool-corbet-ch"),
                repo("beta", "dup"),
                repo("gamma", "dup"),
            ],
            &fleet(),
            &["forge.internal".to_owned()],
        )
    }

    #[test]
    fn a_source_is_split_into_host_owner_and_name() {
        let parts = |u| parse(u).map(|s| (s.host, s.owner, s.name));
        let want = Some(("h.example".to_owned(), "o".to_owned(), "n".to_owned()));
        assert_eq!(parts("git+https://h.example/o/n.git?rev=1#abc"), want);
        assert_eq!(parts("https://h.example/o/n"), want);
        assert_eq!(parts("ssh://git@h.example/o/n.git"), want);
        assert_eq!(parts("git@h.example:o/n.git"), want);
        assert_eq!(parts("https://h.example/o/n/tree/main"), want);
        assert_eq!(
            parts("github:o/n/ref"),
            Some(("github.com".into(), "o".into(), "n".into()))
        );
        assert_eq!(parts("not a url"), None);
        assert_eq!(parts("https://h.example/o"), None);
        assert_eq!(parts("https://h.example/../n"), None);
    }

    #[test]
    fn a_repository_of_the_listing_is_ours_on_any_spelling_of_the_forge() {
        let c = classifier();
        for url in [
            "git+https://forge.example/alpha/lib.git",
            "https://git.example/alpha/lib",
            "git+ssh://git@forge.internal/alpha/lib.git",
            "github:alpha/lib",
        ] {
            assert_eq!(
                c.resolve(url),
                Resolution::Ours("alpha/lib".into()),
                "{url}"
            );
        }
    }

    #[test]
    fn a_legacy_owner_follows_the_alias_and_the_unique_name() {
        let c = classifier();
        assert_eq!(
            c.resolve("https://github.com/legacy/lib"),
            Resolution::Ours("alpha/lib".into())
        );
        // the owner `old` is named by the fleet data but has no repository: the name is unique
        assert_eq!(
            c.resolve("https://git.example/old/lib"),
            Resolution::Ours("alpha/lib".into())
        );
        // a repository carries the suffix of the forge on top of its short name
        assert_eq!(
            c.resolve("https://git.example/old/tool"),
            Resolution::Ours("beta/tool-corbet-ch".into())
        );
    }

    #[test]
    fn an_ambiguous_or_missing_repository_is_unresolved_and_a_stranger_is_foreign() {
        let c = classifier();
        assert_eq!(
            c.resolve("https://git.example/old/dup"),
            Resolution::Unresolved("old/dup".into())
        );
        assert_eq!(
            c.resolve("https://git.example/alpha/missing"),
            Resolution::Unresolved("alpha/missing".into())
        );
        for url in [
            "github:NixOS/nixpkgs",
            "https://github.com/someone/lib",
            "https://elsewhere.example/alpha/lib",
            "https://crates.io/x",
        ] {
            assert_eq!(c.resolve(url), Resolution::Foreign, "{url}");
        }
    }

    #[test]
    fn fleet_data_is_read_from_a_whole_channel_file_or_the_member() {
        let whole = r#"{"default": "x", "fleet": {"schema": 1, "forge_hosts": ["h.example"], "first_party": ["https://h.example/o/"]}}"#;
        let member = r#"{"schema": 1, "forge_hosts": ["h.example"], "first_party": ["https://h.example/o/"]}"#;
        assert_eq!(Fleet::from_channel(whole), Fleet::from_channel(member));
        assert!(Fleet::from_channel("{}").is_err());
        assert!(Fleet::from_channel("[").is_err());
    }
}
