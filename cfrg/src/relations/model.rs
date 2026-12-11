//! The graph: the repositories of a forge and the edges between them.
//!
//! Pure. A [`Graph`] is built from the forge listing, the readings of the dependency files and
//! the declared supplement; it holds every repository, closed ones included. What may be shown
//! to whom is decided in [`super::render`] and [`super::gate`], never here.
use super::{
    classify::{Classifier, Resolution},
    declared::Declared,
    reader::{FileKind, Reading},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// One repository of the forge listing and the facts the forge itself holds about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub org: String,
    pub name: String,
    /// Closed source: the forge marks it private.
    pub closed: bool,
    pub archived: bool,
    /// Created and still without a commit (a reserved name).
    pub empty: bool,
    pub fork: bool,
    pub mirror: bool,
    /// The forge's wiki unit is switched on (the wiki itself may not exist yet).
    pub wiki: bool,
    pub description: String,
    pub default_branch: String,
    /// Releases published (the forge's own counter).
    pub releases: u64,
    /// The forge's last modification time (`updated_at`), as written.
    pub updated: String,
}

impl Repository {
    /// `owner/name`.
    pub fn id(&self) -> String {
        format!("{}/{}", self.org, self.name)
    }

    /// One item of the forge's repository search (the shape of `GET /repos/search` and `GET /repos/{owner}/{repo}`).
    pub fn from_listing(item: &Value) -> Option<Repository> {
        let text = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let flag = |key: &str| item.get(key).and_then(Value::as_bool).unwrap_or(false);
        let (org, name) = item.get("full_name")?.as_str()?.split_once('/')?;
        Some(Repository {
            org: org.to_owned(),
            name: name.to_owned(),
            closed: flag("private"),
            archived: flag("archived"),
            empty: flag("empty"),
            fork: flag("fork"),
            mirror: flag("mirror"),
            wiki: flag("has_wiki"),
            description: text("description"),
            default_branch: text("default_branch"),
            releases: item
                .get("release_counter")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            updated: text("updated_at"),
        })
    }

    #[cfg(test)]
    pub(crate) fn example(org: &str, name: &str) -> Repository {
        Repository {
            org: org.to_owned(),
            name: name.to_owned(),
            closed: false,
            archived: false,
            empty: false,
            fork: false,
            mirror: false,
            wiki: true,
            description: format!("{name} of {org}"),
            default_branch: "main".to_owned(),
            releases: 0,
            updated: "2026-01-02T03:04:05Z".to_owned(),
        }
    }
}

/// How an edge was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Via {
    File(FileKind),
    /// A crate the lock takes from a registry whose name is the name of a crate of ours.
    CrateName,
    /// Declared by hand ([`Declared`]): a relation the files cannot show.
    Declared,
}

impl Via {
    pub fn word(self) -> &'static str {
        match self {
            Via::File(kind) => kind.path(),
            Via::CrateName => "crate name",
            Via::Declared => "declared",
        }
    }
}

/// `from` depends on `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    /// Named by the repository itself (a manifest, a flake input, a workspace member's dependency);
    /// `false` when only a lock file reaches it through another source.
    pub direct: bool,
    pub via: BTreeSet<Via>,
}

/// Something the run noticed and a person may want to act on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Finding {
    /// A file that could not be read.
    Unreadable { repository: String, why: String },
    /// A source spelled as one of ours that the forge does not list.
    Unresolved { repository: String, source: String },
    /// A live repository takes an archived one.
    Archived { from: String, to: String },
    /// A declared relation names a repository the forge does not list.
    DeclaredUnknown { from: String, to: String },
}

impl Finding {
    pub fn text(&self) -> String {
        match self {
            Finding::Unreadable { repository, why } => {
                format!("{repository}: unreadable file, {why}")
            }
            Finding::Unresolved { repository, source } => {
                format!("{repository}: names {source}, which the forge does not list")
            }
            Finding::Archived { from, to } => format!("{from}: takes the archived {to}"),
            Finding::DeclaredUnknown { from, to } => {
                format!("{from}: a declared relation names {to}, which the forge does not list")
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Graph {
    pub repositories: BTreeMap<String, Repository>,
    /// By `(from, to)`.
    pub edges: BTreeMap<(String, String), Edge>,
    pub findings: BTreeSet<Finding>,
}

/// The readings of one repository: each file with what the reader made of it.
pub type Readings = Vec<(FileKind, Reading)>;

impl Graph {
    pub fn build(
        repositories: &[Repository],
        readings: &BTreeMap<String, Readings>,
        classifier: &Classifier,
        declared: &Declared,
    ) -> Graph {
        let mut graph = Graph {
            repositories: repositories.iter().map(|r| (r.id(), r.clone())).collect(),
            ..Graph::default()
        };
        let crates = provided_crates(&graph.repositories, readings, classifier);
        for (from, files) in readings {
            for (kind, reading) in files {
                for reference in &reading.references {
                    match classifier.resolve(&reference.url) {
                        Resolution::Ours(to) => {
                            graph.link(from, &to, reference.direct, Via::File(*kind))
                        }
                        Resolution::Unresolved(source) => {
                            graph.findings.insert(Finding::Unresolved {
                                repository: from.clone(),
                                source,
                            });
                        }
                        Resolution::Foreign => {}
                    }
                }
                for c in &reading.crates {
                    if let Some(to) = crates.get(&c.name) {
                        graph.link(from, to, c.direct, Via::CrateName);
                    }
                }
            }
        }
        for (from, to) in declared.pairs() {
            if graph.repositories.contains_key(&from) && graph.repositories.contains_key(&to) {
                graph.link(&from, &to, true, Via::Declared);
            } else {
                graph.findings.insert(Finding::DeclaredUnknown { from, to });
            }
        }
        let archived: Vec<Finding> = graph
            .edges
            .values()
            .filter(|e| e.direct && !e.via.iter().all(|v| matches!(v, Via::CrateName)))
            .filter(|e| {
                let (from, to) = (&graph.repositories[&e.from], &graph.repositories[&e.to]);
                to.archived && !from.archived
            })
            .map(|e| Finding::Archived {
                from: e.from.clone(),
                to: e.to.clone(),
            })
            .collect();
        graph.findings.extend(archived);
        graph
    }

    fn link(&mut self, from: &str, to: &str, direct: bool, via: Via) {
        if from == to
            || !self.repositories.contains_key(from)
            || !self.repositories.contains_key(to)
        {
            return;
        }
        let edge = self
            .edges
            .entry((from.to_owned(), to.to_owned()))
            .or_insert_with(|| Edge {
                from: from.to_owned(),
                to: to.to_owned(),
                direct: false,
                via: BTreeSet::new(),
            });
        edge.direct |= direct;
        edge.via.insert(via);
    }

    /// What `id` depends on, directly.
    pub fn depends_on<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Edge> + 'a {
        let id = id.to_owned();
        self.edges
            .values()
            .filter(move |e| e.direct && e.from == id)
    }

    /// What depends on `id`, directly.
    pub fn used_by<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Edge> + 'a {
        let id = id.to_owned();
        self.edges.values().filter(move |e| e.direct && e.to == id)
    }
}

/// The crates of ours a registry lock can name: crate name to the repository that holds it.
///
/// A crate counts only when its repository is not a fork or a mirror (those hold other people's
/// crates), the manifest does not say `publish = false` (such a crate cannot be on a registry, so
/// a registry crate of that name is someone else's) and its `repository` field, when it has one,
/// does not point elsewhere. A name held by two repositories belongs to the one that is not
/// archived; with no such one it belongs to nobody.
fn provided_crates(
    repositories: &BTreeMap<String, Repository>,
    readings: &BTreeMap<String, Readings>,
    classifier: &Classifier,
) -> BTreeMap<String, String> {
    let mut holders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, files) in readings {
        let Some(repo) = repositories.get(id) else {
            continue;
        };
        if repo.fork || repo.mirror {
            continue;
        }
        for (kind, reading) in files {
            let (FileKind::CargoToml, Some(package)) = (kind, &reading.package) else {
                continue;
            };
            if !package.publish {
                continue;
            }
            let elsewhere = package.repository.as_deref().is_some_and(
                |url| !matches!(classifier.resolve(url), Resolution::Ours(ours) if &ours == id),
            );
            if !elsewhere {
                holders
                    .entry(package.name.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
    }
    holders
        .into_iter()
        .filter_map(|(name, ids)| {
            let live: Vec<&String> = ids.iter().filter(|i| !repositories[*i].archived).collect();
            match (live.as_slice(), ids.as_slice()) {
                ([one], _) => Some((name, (*one).clone())),
                ([], [one]) => Some((name, one.clone())),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relations::{
        classify::Fleet,
        reader::{Crate, Package, Reference},
    };

    fn fleet() -> Fleet {
        Fleet::from_channel(r#"{"schema": 1, "forge_hosts": ["h.example"], "first_party": ["https://h.example/o/"]}"#).unwrap()
    }

    fn reading(urls: &[(&str, bool)]) -> Reading {
        Reading {
            references: urls
                .iter()
                .map(|(url, direct)| Reference {
                    url: (*url).to_owned(),
                    direct: *direct,
                })
                .collect(),
            ..Reading::default()
        }
    }

    fn repos() -> Vec<Repository> {
        let mut closed = Repository::example("o", "closed");
        closed.closed = true;
        let mut gone = Repository::example("o", "gone");
        gone.archived = true;
        vec![
            Repository::example("o", "a"),
            Repository::example("o", "b"),
            Repository::example("o", "c"),
            closed,
            gone,
        ]
    }

    fn build(readings: BTreeMap<String, Readings>, declared: &Declared) -> Graph {
        let repos = repos();
        let classifier = Classifier::new(&repos, &fleet(), &[]);
        Graph::build(&repos, &readings, &classifier, declared)
    }

    #[test]
    fn a_source_of_ours_becomes_an_edge_and_the_rest_is_ignored() {
        let mut readings = BTreeMap::new();
        readings.insert(
            "o/a".to_owned(),
            vec![
                (
                    FileKind::CargoToml,
                    reading(&[
                        ("https://h.example/o/b", true),
                        ("https://other.example/o/b", true),
                    ]),
                ),
                (
                    FileKind::CargoLock,
                    reading(&[
                        ("git+https://h.example/o/b?rev=1#1", true),
                        ("git+https://h.example/o/c?rev=1#1", false),
                    ]),
                ),
            ],
        );
        let graph = build(readings, &Declared::default());
        let ab = &graph.edges[&("o/a".to_owned(), "o/b".to_owned())];
        assert!(ab.direct);
        assert_eq!(
            ab.via.iter().map(|v| v.word()).collect::<Vec<_>>(),
            ["Cargo.toml", "Cargo.lock"]
        );
        // a source only the lock reaches is not direct, and no page lists it
        assert!(!graph.edges[&("o/a".to_owned(), "o/c".to_owned())].direct);
        assert_eq!(graph.depends_on("o/a").count(), 1);
        assert_eq!(graph.used_by("o/b").count(), 1);
        assert_eq!(graph.used_by("o/c").count(), 0);
    }

    #[test]
    fn a_repository_never_depends_on_itself() {
        let mut readings = BTreeMap::new();
        readings.insert(
            "o/a".to_owned(),
            vec![(
                FileKind::CargoToml,
                reading(&[("https://h.example/o/a", true)]),
            )],
        );
        assert!(build(readings, &Declared::default()).edges.is_empty());
    }

    #[test]
    fn findings_name_an_unlisted_source_and_an_archived_target() {
        let mut readings = BTreeMap::new();
        readings.insert(
            "o/a".to_owned(),
            vec![(
                FileKind::FlakeNix,
                reading(&[
                    ("git+https://h.example/o/nope", true),
                    ("git+https://h.example/o/gone", true),
                ]),
            )],
        );
        let graph = build(readings, &Declared::default());
        let words: Vec<String> = graph.findings.iter().map(Finding::text).collect();
        assert!(
            words.contains(&"o/a: names o/nope, which the forge does not list".to_owned()),
            "{words:?}"
        );
        assert!(
            words.contains(&"o/a: takes the archived o/gone".to_owned()),
            "{words:?}"
        );
    }

    fn package(name: &str, repository: Option<&str>, publish: bool) -> Reading {
        Reading {
            package: Some(Package {
                name: name.to_owned(),
                repository: repository.map(str::to_owned),
                publish,
            }),
            ..Reading::default()
        }
    }

    fn lock(names: &[(&str, bool)]) -> Reading {
        Reading {
            crates: names
                .iter()
                .map(|(name, direct)| Crate {
                    name: (*name).to_owned(),
                    direct: *direct,
                })
                .collect(),
            ..Reading::default()
        }
    }

    #[test]
    fn a_registry_crate_with_the_name_of_a_crate_of_ours_is_an_edge_by_name() {
        let mut readings = BTreeMap::new();
        readings.insert(
            "o/b".to_owned(),
            vec![(
                FileKind::CargoToml,
                package("bee", Some("https://h.example/o/b.git"), true),
            )],
        );
        readings.insert(
            "o/c".to_owned(),
            vec![(FileKind::CargoToml, package("see", None, false))],
        );
        readings.insert(
            "o/a".to_owned(),
            vec![(
                FileKind::CargoLock,
                lock(&[("bee", true), ("see", true), ("serde", true)]),
            )],
        );
        let graph = build(readings, &Declared::default());
        assert_eq!(graph.edges.len(), 1);
        let edge = &graph.edges[&("o/a".to_owned(), "o/b".to_owned())];
        assert!(edge.direct);
        assert_eq!(
            edge.via.iter().map(|v| v.word()).collect::<Vec<_>>(),
            ["crate name"]
        );
    }

    #[test]
    fn a_crate_name_that_cannot_be_ours_is_not_taken() {
        let mut readings = BTreeMap::new();
        // the manifest points at somebody else's repository: a copy of another project's crate
        readings.insert(
            "o/b".to_owned(),
            vec![(
                FileKind::CargoToml,
                package("bee", Some("https://elsewhere.example/x/bee"), true),
            )],
        );
        // two holders of one name, both live: nobody
        readings.insert(
            "o/c".to_owned(),
            vec![(FileKind::CargoToml, package("twin", None, true))],
        );
        readings.insert(
            "o/a".to_owned(),
            vec![
                (FileKind::CargoToml, package("twin", None, true)),
                (FileKind::CargoLock, lock(&[("bee", true), ("twin", true)])),
            ],
        );
        assert!(build(readings, &Declared::default()).edges.is_empty());
    }

    #[test]
    fn a_declared_relation_is_an_edge_and_an_unknown_one_is_a_finding() {
        let declared =
            Declared::parse(r#"{"o/a": {"softwareRequirements": ["o/b", "o/nope"]}}"#).unwrap();
        let graph = build(BTreeMap::new(), &declared);
        let edge = &graph.edges[&("o/a".to_owned(), "o/b".to_owned())];
        assert_eq!(
            edge.via.iter().map(|v| v.word()).collect::<Vec<_>>(),
            ["declared"]
        );
        assert_eq!(graph.findings.len(), 1);
    }

    #[test]
    fn a_listing_item_becomes_a_repository() {
        let item: Value = serde_json::from_str(r#"{"full_name": "o/n", "private": true, "archived": false, "empty": true, "fork": false, "mirror": false, "description": "d", "default_branch": "main", "release_counter": 2, "updated_at": "2026-12-11T10:10:15Z"}"#).unwrap();
        let repo = Repository::from_listing(&item).unwrap();
        assert_eq!(
            (repo.id().as_str(), repo.closed, repo.empty, repo.releases),
            ("o/n", true, true, 2)
        );
        assert!(Repository::from_listing(&serde_json::json!({"name": "x"})).is_none());
    }
}
