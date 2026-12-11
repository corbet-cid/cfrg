//! The reader: the bytes of one dependency file in, the sources it names out.
//!
//! Pure. It never decides which of the sources is one of ours (that is
//! [`super::classify`]) and never reads a file: the caller hands over text.
//! Six files are read, all at the root of a repository (the root lock of a
//! workspace already lists the members):
//!
//! | File | What is read | Direct |
//! |---|---|---|
//! | `flake.lock` | the locked git, GitHub and GitLab inputs | named by the root node (after `follows`) |
//! | `flake.nix` | every `url = "..."` outside comments | always |
//! | `Cargo.toml` | every `git = "..."` in any table; the root package name and repository | always |
//! | `Cargo.lock` | packages with a `git+` source; names of registry packages | named by a workspace package |
//! | `package.json` | dependency values that are git URLs, `github:` references or `owner/name` | always |
//! | `go.mod` | module paths below a host | not marked `// indirect` |
use serde_json::Value;
use std::collections::BTreeSet;

/// The files the reader understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileKind {
    FlakeLock,
    FlakeNix,
    CargoToml,
    CargoLock,
    PackageJson,
    GoMod,
}

impl FileKind {
    pub const ALL: [FileKind; 6] = [
        FileKind::FlakeLock,
        FileKind::FlakeNix,
        FileKind::CargoToml,
        FileKind::CargoLock,
        FileKind::PackageJson,
        FileKind::GoMod,
    ];

    /// The path below the repository root; also the word that names the file in an output.
    pub fn path(self) -> &'static str {
        match self {
            FileKind::FlakeLock => "flake.lock",
            FileKind::FlakeNix => "flake.nix",
            FileKind::CargoToml => "Cargo.toml",
            FileKind::CargoLock => "Cargo.lock",
            FileKind::PackageJson => "package.json",
            FileKind::GoMod => "go.mod",
        }
    }

    pub fn from_path(path: &str) -> Option<FileKind> {
        Self::ALL.into_iter().find(|kind| kind.path() == path)
    }
}

/// A source a file names, as the file spells it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reference {
    pub url: String,
    pub direct: bool,
}

/// A crate a lock file takes from a registry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Crate {
    pub name: String,
    pub direct: bool,
}

/// The package a root `Cargo.toml` declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub repository: Option<String>,
    /// `false` when the manifest says `publish = false` (or an empty registry list): the crate cannot be on a registry.
    pub publish: bool,
}

/// Everything one file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    pub references: Vec<Reference>,
    /// Registry crates (`Cargo.lock` only); the resolver maps first-party crate names to repositories.
    pub crates: Vec<Crate>,
    /// The root package (`Cargo.toml` only).
    pub package: Option<Package>,
}

/// A file that could not be read; the run goes on without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError(pub String);

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReadError {}

fn bad(file: FileKind, why: impl std::fmt::Display) -> ReadError {
    ReadError(format!("{}: {why}", file.path()))
}

/// Read one file.
pub fn read(kind: FileKind, text: &str) -> Result<Reading, ReadError> {
    match kind {
        FileKind::FlakeLock => flake_lock(text),
        FileKind::FlakeNix => Ok(flake_nix(text)),
        FileKind::CargoToml => cargo_toml(text),
        FileKind::CargoLock => cargo_lock(text),
        FileKind::PackageJson => package_json(text),
        FileKind::GoMod => Ok(go_mod(text)),
    }
}

fn references(urls: impl IntoIterator<Item = (String, bool)>) -> Reading {
    // One row per (url, direct): a source named twice is one reference; a direct mention wins.
    let mut seen: BTreeSet<Reference> = BTreeSet::new();
    for (url, direct) in urls {
        if direct {
            seen.remove(&Reference {
                url: url.clone(),
                direct: false,
            });
        }
        if !seen.contains(&Reference {
            url: url.clone(),
            direct: true,
        }) {
            seen.insert(Reference { url, direct });
        }
    }
    Reading {
        references: seen.into_iter().collect(),
        ..Reading::default()
    }
}

// ---------------------------------------------------------------- flake.lock

/// Follow a root input to the node it names: a string is a node, an array is a path of input
/// names from the root (`follows`), each of which may be a path again.
fn follow(nodes: &Value, root: &str, value: &Value, depth: usize) -> Option<String> {
    if depth > 16 {
        return None;
    }
    match value {
        Value::String(node) => Some(node.clone()),
        Value::Array(path) => {
            let mut current = root.to_owned();
            for step in path {
                let name = step.as_str()?;
                let next = nodes.get(&current)?.get("inputs")?.get(name)?;
                current = follow(nodes, root, next, depth + 1)?;
            }
            Some(current)
        }
        _ => None,
    }
}

fn flake_lock(text: &str) -> Result<Reading, ReadError> {
    let kind = FileKind::FlakeLock;
    let lock: Value = serde_json::from_str(text).map_err(|e| bad(kind, e))?;
    let nodes = lock.get("nodes").ok_or_else(|| bad(kind, "no nodes"))?;
    let root = lock.get("root").and_then(Value::as_str).unwrap_or("root");
    let mut direct = BTreeSet::new();
    if let Some(inputs) = nodes
        .get(root)
        .and_then(|n| n.get("inputs"))
        .and_then(Value::as_object)
    {
        for value in inputs.values() {
            if let Some(node) = follow(nodes, root, value, 0) {
                direct.insert(node);
            }
        }
    }
    let mut found = Vec::new();
    for (name, node) in nodes.as_object().into_iter().flatten() {
        if name == root {
            continue;
        }
        let Some(locked) = node.get("locked") else {
            continue;
        };
        let text = |key: &str| locked.get(key).and_then(Value::as_str);
        let url = match text("type") {
            Some("git") => text("url").map(str::to_owned),
            Some(forge @ ("github" | "gitlab")) => match (text("owner"), text("repo")) {
                (Some(owner), Some(repo)) => Some(format!("{forge}:{owner}/{repo}")),
                _ => None,
            },
            _ => None,
        };
        if let Some(url) = url {
            found.push((url, direct.contains(name)));
        }
    }
    Ok(references(found))
}

// ------------------------------------------------------------------ flake.nix

/// The text of a Nix file without its comments (`# ...` and `/* ... */`); strings, including
/// indented strings (`'' ... ''`), are kept as written.
fn without_nix_comments(text: &str) -> String {
    #[derive(PartialEq)]
    enum State {
        Code,
        Quoted,
        Indented,
        Line,
        Block,
    }
    let bytes: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut state = State::Code;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        match state {
            State::Code => match (c, next) {
                ('#', _) => state = State::Line,
                ('/', Some('*')) => {
                    state = State::Block;
                    i += 1;
                }
                ('"', _) => {
                    state = State::Quoted;
                    out.push(c);
                }
                ('\'', Some('\'')) => {
                    state = State::Indented;
                    out.push_str("''");
                    i += 1;
                }
                _ => out.push(c),
            },
            State::Quoted => {
                out.push(c);
                if c == '\\' {
                    if let Some(n) = next {
                        out.push(n);
                        i += 1;
                    }
                } else if c == '"' {
                    state = State::Code;
                }
            }
            State::Indented => {
                // The text of an indented string is not a source (it is a script or a snippet):
                // only its delimiters stay. `''` closes; `'''`, `''$` and `''\` escape inside.
                if c == '\'' && next == Some('\'') {
                    if matches!(bytes.get(i + 2), Some('\'' | '$' | '\\')) {
                        i += 2;
                    } else {
                        out.push_str("''");
                        i += 1;
                        state = State::Code;
                    }
                }
            }
            State::Line => {
                if c == '\n' {
                    out.push('\n');
                    state = State::Code;
                }
            }
            State::Block => {
                if c == '*' && next == Some('/') {
                    state = State::Code;
                    i += 1;
                } else if c == '\n' {
                    out.push('\n');
                }
            }
        }
        i += 1;
    }
    out
}

fn flake_nix(text: &str) -> Reading {
    let code = without_nix_comments(text);
    let chars: Vec<char> = code.chars().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i + 3 <= chars.len() {
        let boundary =
            i == 0 || !(chars[i - 1].is_alphanumeric() || matches!(chars[i - 1], '_' | '-' | '\''));
        if boundary && chars[i..i + 3] == ['u', 'r', 'l'] {
            let mut j = i + 3;
            while chars.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
            }
            if chars.get(j) == Some(&'=') {
                j += 1;
                while chars.get(j).is_some_and(|c| c.is_whitespace()) {
                    j += 1;
                }
                if chars.get(j) == Some(&'"') {
                    let start = j + 1;
                    let mut end = start;
                    while end < chars.len() && chars[end] != '"' && chars[end] != '\n' {
                        end += 1;
                    }
                    if chars.get(end) == Some(&'"') {
                        found.push((chars[start..end].iter().collect::<String>(), true));
                        i = end;
                    }
                }
            }
        }
        i += 1;
    }
    references(found)
}

// ----------------------------------------------------------------- Cargo.toml

fn collect_git(value: &toml::Value, out: &mut Vec<(String, bool)>) {
    match value {
        toml::Value::Table(table) => {
            for (key, inner) in table {
                match (key.as_str(), inner) {
                    ("git", toml::Value::String(url)) => out.push((url.clone(), true)),
                    _ => collect_git(inner, out),
                }
            }
        }
        toml::Value::Array(items) => items.iter().for_each(|item| collect_git(item, out)),
        _ => {}
    }
}

fn cargo_toml(text: &str) -> Result<Reading, ReadError> {
    let kind = FileKind::CargoToml;
    let value: toml::Value = toml::from_str(text).map_err(|e| bad(kind, e.message()))?;
    let mut found = Vec::new();
    collect_git(&value, &mut found);
    let mut reading = references(found);
    let package = value.get("package");
    reading.package = package
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(|name| Package {
            name: name.to_owned(),
            repository: package
                .and_then(|p| p.get("repository"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            // `publish = false` or `publish = []` forbids every registry; a non-empty list names some.
            publish: !package.and_then(|p| p.get("publish")).is_some_and(|v| {
                v.as_bool() == Some(false) || v.as_array().is_some_and(Vec::is_empty)
            }),
        });
    Ok(reading)
}

// ----------------------------------------------------------------- Cargo.lock

fn cargo_lock(text: &str) -> Result<Reading, ReadError> {
    let kind = FileKind::CargoLock;
    let value: toml::Value = toml::from_str(text).map_err(|e| bad(kind, e.message()))?;
    let packages = value
        .get("package")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let source = |p: &toml::Value| {
        p.get("source")
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let name = |p: &toml::Value| {
        p.get("name")
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    // A package without a source is a member of the workspace: what it lists is direct.
    let mut direct = BTreeSet::new();
    for package in packages.iter().filter(|p| source(p).is_none()) {
        for dep in package
            .get("dependencies")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
        {
            if let Some(first) = dep.split(' ').next() {
                direct.insert(first.to_owned());
            }
        }
    }
    let mut found = Vec::new();
    let mut crates = BTreeSet::new();
    for package in packages {
        let (Some(source), Some(name)) = (source(package), name(package)) else {
            continue;
        };
        let is_direct = direct.contains(&name);
        if source.starts_with("git+") {
            found.push((source, is_direct));
        } else if source.starts_with("registry+") {
            crates.insert(Crate {
                name,
                direct: is_direct,
            });
        }
    }
    let mut reading = references(found);
    reading.crates = crates.into_iter().collect();
    Ok(reading)
}

// ----------------------------------------------------------------- package.json

/// A dependency value that points at a repository rather than a registry version.
fn repository_value(value: &str) -> bool {
    if value.contains("://") || value.starts_with("github:") || value.starts_with("gitlab:") {
        return true;
    }
    // npm's shorthand for a GitHub repository: `owner/name`, optionally `#ref`.
    let (path, _) = value.split_once('#').unwrap_or((value, ""));
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with('.')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    matches!(path.split_once('/'), Some((a, b)) if part(a) && part(b))
}

fn package_json(text: &str) -> Result<Reading, ReadError> {
    let kind = FileKind::PackageJson;
    let value: Value = serde_json::from_str(text).map_err(|e| bad(kind, e))?;
    let mut found = Vec::new();
    for section in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        for spec in value
            .get(section)
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.values())
            .filter_map(Value::as_str)
        {
            if repository_value(spec) {
                let url = match spec.split_once('#').map_or(spec, |(head, _)| head) {
                    shorthand if !shorthand.contains(':') => format!("github:{shorthand}"),
                    other => other.to_owned(),
                };
                found.push((url, true));
            }
        }
    }
    Ok(references(found))
}

// ----------------------------------------------------------------------- go.mod

fn go_mod(text: &str) -> Reading {
    let mut found = Vec::new();
    let mut block: Option<&str> = None;
    for raw in text.lines() {
        let indirect = raw.contains("// indirect");
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let rest = match block {
            Some(_) if line == ")" => {
                block = None;
                continue;
            }
            Some(_) => line,
            None => {
                let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                let rest = rest.trim();
                match word {
                    "require" | "replace" if rest == "(" => {
                        block = Some(word);
                        continue;
                    }
                    "require" | "replace" => rest,
                    _ => continue,
                }
            }
        };
        // `path version` or `old [version] => new [version]`: every side that names a module.
        for side in rest.split("=>") {
            let module = side.split_whitespace().next().unwrap_or("");
            if module.contains('.') && module.contains('/') && !module.starts_with('.') {
                found.push((format!("https://{module}"), !indirect));
            }
        }
    }
    references(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NIXARCH_NIX: &str = include_str!("../../tests/fixtures/relations/nixarch/flake.nix");
    const NIXARCH_LOCK: &str = include_str!("../../tests/fixtures/relations/nixarch/flake.lock");
    const CFRG_TOML: &str = include_str!("../../tests/fixtures/relations/cfrg/Cargo.toml");
    const CFRG_LOCK: &str = include_str!("../../tests/fixtures/relations/cfrg/Cargo.lock");
    const CWLT_JSON: &str = include_str!("../../tests/fixtures/relations/cwlt/package.json");
    const DOTKEEPER_MOD: &str = include_str!("../../tests/fixtures/relations/dotkeeper/go.mod");

    fn urls(reading: &Reading) -> Vec<(&str, bool)> {
        reading
            .references
            .iter()
            .map(|r| (r.url.as_str(), r.direct))
            .collect()
    }

    #[test]
    fn a_flake_lock_names_the_direct_and_the_transitive_sources() {
        let reading = read(FileKind::FlakeLock, NIXARCH_LOCK).unwrap();
        let ours: Vec<_> = reading
            .references
            .iter()
            .filter(|r| r.url.contains("git.corbet.ch"))
            .collect();
        assert_eq!(ours.len(), 1, "{ours:?}");
        assert_eq!(
            ours[0].url,
            "https://git.corbet.ch/corbet-nix/nixhost-corbet-ch.git"
        );
        assert!(ours[0].direct);
        // nixpkgs is a direct GitHub input; a library the host pulls in itself is not direct.
        assert!(reading
            .references
            .iter()
            .any(|r| r.url == "github:NixOS/nixpkgs" && r.direct));
        assert!(reading
            .references
            .iter()
            .any(|r| r.url == "github:numtide/system-manager" && !r.direct));
    }

    #[test]
    fn a_follows_path_leads_to_the_node_it_names() {
        let lock = r#"{"nodes": {
            "root": {"inputs": {"a": "a", "b": ["a", "dep"]}},
            "a": {"inputs": {"dep": "dep"}, "locked": {"type": "git", "url": "https://h.example/o/a.git"}},
            "dep": {"locked": {"type": "git", "url": "https://h.example/o/dep.git"}}
        }, "root": "root", "version": 7}"#;
        let reading = read(FileKind::FlakeLock, lock).unwrap();
        assert_eq!(
            urls(&reading),
            [
                ("https://h.example/o/a.git", true),
                ("https://h.example/o/dep.git", true)
            ]
        );
    }

    #[test]
    fn a_follows_cycle_ends() {
        let lock = r#"{"nodes": {
            "root": {"inputs": {"a": ["x"], "x": ["a"]}}
        }, "root": "root", "version": 7}"#;
        assert!(read(FileKind::FlakeLock, lock)
            .unwrap()
            .references
            .is_empty());
    }

    #[test]
    fn a_flake_nix_names_each_url_and_skips_comments() {
        let reading = read(FileKind::FlakeNix, NIXARCH_NIX).unwrap();
        assert_eq!(
            urls(&reading),
            [
                (
                    "git+https://git.corbet.ch/corbet-nix/nixhost-corbet-ch.git",
                    true
                ),
                ("github:NixOS/nixpkgs/nixos-unstable", true)
            ]
        );
        let commented = "{ inputs = {\n # url = \"git+https://h.example/o/old.git\";\n /* url = \"github:o/older\"; */\n a.url = \"github:o/a\";\n b = { url = \"git+https://h.example/o/b\"; };\n note = ''\n  url = \"not a source # nor a comment\";\n ''; }; }";
        let reading = read(FileKind::FlakeNix, commented).unwrap();
        assert_eq!(
            urls(&reading),
            [("git+https://h.example/o/b", true), ("github:o/a", true)]
        );
    }

    #[test]
    fn an_identifier_that_ends_in_url_is_not_a_source() {
        let reading = read(
            FileKind::FlakeNix,
            "{ baseurl = \"https://h.example/o/x\"; mirror-url = \"https://h.example/o/y\"; }",
        )
        .unwrap();
        assert!(reading.references.is_empty());
    }

    #[test]
    fn a_cargo_toml_names_every_git_dependency_and_its_package() {
        let reading = read(FileKind::CargoToml, CFRG_TOML).unwrap();
        let names: Vec<&str> = reading.references.iter().map(|r| r.url.as_str()).collect();
        for expected in [
            "https://git.corbet.ch/corbet-cid/cqlt",
            "https://git.corbet.ch/corbet-libre/cbkt",
            "https://git.corbet.ch/corbet-libre/cfgj",
            "https://git.corbet.ch/corbet-libre/cghb",
            "https://git.corbet.ch/corbet-libre/cglb",
        ] {
            assert!(names.contains(&expected), "{expected} in {names:?}");
        }
        assert!(reading.references.iter().all(|r| r.direct));
        // the workspace root has no package of its own
        assert!(reading.package.is_none());
        let member = "[package]\nname = \"x\"\nrepository = \"https://git.corbet.ch/o/x.git\"\n[dependencies.y]\ngit = \"https://git.corbet.ch/o/y\"\n[target.'cfg(unix)'.dependencies]\nz = { git = \"https://git.corbet.ch/o/z\", rev = \"abc\" }\n";
        let reading = read(FileKind::CargoToml, member).unwrap();
        assert_eq!(
            reading.package,
            Some(Package {
                name: "x".into(),
                repository: Some("https://git.corbet.ch/o/x.git".into()),
                publish: true
            })
        );
        assert_eq!(reading.references.len(), 2);
    }

    #[test]
    fn a_cargo_lock_separates_workspace_dependencies_from_the_rest() {
        let reading = read(FileKind::CargoLock, CFRG_LOCK).unwrap();
        let direct: Vec<&str> = reading
            .references
            .iter()
            .filter(|r| r.direct)
            .map(|r| r.url.as_str())
            .collect();
        assert_eq!(direct.len(), 5, "{direct:?}");
        assert!(direct
            .iter()
            .all(|u| u.starts_with("git+https://git.corbet.ch/")));
        assert!(reading.crates.iter().any(|c| c.name == "serde" && c.direct));
        // a package that no member names is transitive
        let lock = "[[package]]\nname = \"m\"\nversion = \"1\"\ndependencies = [\"a\"]\n[[package]]\nname = \"a\"\nversion = \"1\"\nsource = \"git+https://h.example/o/a?rev=1#1\"\ndependencies = [\"b\"]\n[[package]]\nname = \"b\"\nversion = \"1\"\nsource = \"git+https://h.example/o/b?rev=1#1\"\n";
        let reading = read(FileKind::CargoLock, lock).unwrap();
        assert_eq!(
            urls(&reading),
            [
                ("git+https://h.example/o/a?rev=1#1", true),
                ("git+https://h.example/o/b?rev=1#1", false)
            ]
        );
    }

    #[test]
    fn a_package_json_names_a_git_dependency_in_any_spelling() {
        let reading = read(FileKind::PackageJson, CWLT_JSON).unwrap();
        assert_eq!(
            urls(&reading),
            [("git+https://git.corbet.ch/corbet-libre/czkp.git", true)]
        );
        let json = r#"{"dependencies": {"a": "owner/a#main", "b": "github:owner/b", "c": "^1.2.3", "d": "file:../d", "e": "npm:other@1"}}"#;
        let reading = read(FileKind::PackageJson, json).unwrap();
        assert_eq!(
            urls(&reading),
            [("github:owner/a", true), ("github:owner/b", true)]
        );
    }

    #[test]
    fn a_go_mod_names_the_modules_below_a_host() {
        // the real file of a Go module of ours requires nothing of ours
        let reading = read(FileKind::GoMod, DOTKEEPER_MOD).unwrap();
        assert!(reading
            .references
            .iter()
            .all(|r| !r.url.contains("git.corbet.ch")));
        let text = "module git.corbet.ch/o/me\n\nrequire git.corbet.ch/o/a v1.0.0\nrequire (\n\tgit.corbet.ch/o/b v1.0.0\n\tgit.corbet.ch/o/c v1.0.0 // indirect\n)\nreplace git.corbet.ch/o/b => git.corbet.ch/o/b2 v2.0.0\n";
        let reading = read(FileKind::GoMod, text).unwrap();
        assert_eq!(
            urls(&reading),
            [
                ("https://git.corbet.ch/o/a", true),
                ("https://git.corbet.ch/o/b", true),
                ("https://git.corbet.ch/o/b2", true),
                ("https://git.corbet.ch/o/c", false)
            ]
        );
    }

    #[test]
    fn a_broken_file_is_an_error_not_a_panic() {
        assert!(read(FileKind::FlakeLock, "{").is_err());
        assert!(read(FileKind::FlakeLock, "{}").is_err());
        assert!(read(FileKind::CargoToml, "[").is_err());
        assert!(read(FileKind::CargoLock, "= =").is_err());
        assert!(read(FileKind::PackageJson, "[1").is_err());
    }
}
