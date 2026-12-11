//! `cfrg relations`: derive which of our repositories depend on which, from the dependency files
//! the forge holds, and print the result as `index.json` per organisation, the profile block and
//! the `Relations` page of each repository.
//!
//! The forge is read through the contents API (one tree request per repository, file bytes by
//! blob id), never by clone; the bytes are kept in the state directory under their blob id, so a
//! second run asks the forge for trees and for blobs that changed, nothing else. Outputs go to
//! `--output`; they reach the forge only with `--apply` (`apply.rs`), and then only the outputs
//! whose text changed. `--repository` re-reads one repository and derives the rest from the state
//! the last full run left. See `docs/relations.md`.
mod apply;
mod pace;

use cfrg::{
    contents::{self, Query, Target},
    model::Forge,
    native::{
        http::{expect, Auth, Request, Response, Transport},
        Endpoint,
    },
    relations::{
        classify::{Classifier, Fleet},
        declared::Declared,
        gate::{Gate, Mention},
        model::{Finding, Graph, Readings, Repository},
        private, read_files,
        reader::FileKind,
        registry::{Files as RegistryFiles, Registry},
        render::{self, Audience, Context, LastPush, Rendered},
    },
    Result,
};
use clap::{Args, ValueEnum};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

/// How exactly the forge's last modification is shown.
#[derive(Clone, Copy, ValueEnum)]
pub enum LastPushArg {
    Month,
    Day,
    Hidden,
}

#[derive(Args)]
pub struct Options {
    #[arg(long, value_enum, default_value = "forgejo")]
    forge: Forge,
    /// HTTPS origin of the forge: host and optional port only. Without it the run is offline
    /// (`--listing` and `--files-dir`).
    #[arg(long, requires = "token_env", conflicts_with_all = ["listing", "files_dir"])]
    origin: Option<String>,
    /// Environment variable that holds the API token.
    #[arg(long)]
    token_env: Option<String>,
    /// Offline: the forge listing as one JSON array of repository items.
    #[arg(long, requires = "files_dir")]
    listing: Option<PathBuf>,
    /// Offline: the dependency files as `<dir>/<owner>/<name>/<file>`.
    #[arg(long, requires = "listing")]
    files_dir: Option<PathBuf>,
    /// Offline: the organisations as one JSON array (`name`, `description`); every other owner is
    /// a person. Without it every owner is an organisation.
    #[arg(long, requires = "listing")]
    organisations: Option<PathBuf>,
    /// Blobs, trees, the listing and rate windows are kept here; a fresh temporary directory when omitted.
    #[arg(long, env = "CFRG_RELATIONS_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// Milliseconds between two requests.
    #[arg(long, default_value_t = 100)]
    gap_ms: u64,
    /// The release channel's fleet data: the repository (`OWNER/NAME`, file `channel.json`) or a file.
    #[arg(long, conflicts_with = "fleet_file")]
    fleet_repo: Option<String>,
    #[arg(long)]
    fleet_file: Option<PathBuf>,
    /// The names registry: the repository (`OWNER/NAME`) or a checkout of it.
    #[arg(long, conflicts_with = "registry_dir")]
    registry_repo: Option<String>,
    #[arg(long)]
    registry_dir: Option<PathBuf>,
    /// A further spelling of the forge host (a name that must not be written into public data).
    #[arg(long = "forge-host")]
    forge_hosts: Vec<String>,
    /// Relations the files cannot show (`docs/relations.md`).
    #[arg(long)]
    declared: Option<PathBuf>,
    /// An organisation whose repositories are not read (they stay known as targets).
    #[arg(long = "skip-org")]
    skip_orgs: Vec<String>,
    /// Write the outputs of these organisations only (the graph is always the whole forge's).
    #[arg(long = "org")]
    orgs: Vec<String>,
    #[arg(long, value_enum, default_value = "month")]
    last_push: LastPushArg,
    /// Directory for the outputs: `public/` and `closed/`, each with `<owner>/index.json`,
    /// `<owner>/profile-block.md` and `pages/<owner>/<name>.md`, plus `report.md`.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Also write the private projection (`docs/relations.md`: the registry's readers, closed
    /// repositories named) to this directory. Never publish it.
    #[arg(long)]
    registry_output: Option<PathBuf>,
    /// The repository (`OWNER/NAME`) that holds the private configuration: the listing of its
    /// `--values-path` tells the deployers' table which values file exists.
    #[arg(long, requires = "registry_output")]
    values_repo: Option<String>,
    /// Directory of `--values-repo` that holds the values files.
    #[arg(long, default_value = "configs", requires = "values_repo")]
    values_path: String,
    /// Run the registry's own drift check against this listing (needs `python3`).
    #[arg(long)]
    drift: bool,
    /// An event run: read only this repository (`OWNER/NAME`) from the forge and derive everything
    /// else from the state of the last full run in `--state-dir`.
    #[arg(long, requires_all = ["origin", "state_dir"])]
    repository: Option<String>,
    /// Write the public outputs to the forge: the profile block and `index.json` into the
    /// organisation's `.github` repository (and, with `--pages`, the `Relations` wiki page into
    /// each repository). Only outputs that changed are written, and only as many as the write
    /// budget allows (`--gate-config`); the rest is written by a later run. Without it nothing is
    /// written to the forge.
    #[arg(long, requires_all = ["origin", "state_dir", "author_name", "author_email"])]
    apply: bool,
    /// Also write the `Relations` wiki page of each built repository (one write, and one more
    /// wiki, per repository).
    #[arg(long)]
    pages: bool,
    /// The GitHub write gate's configuration: its `budgets` are the bounds of the write budget of
    /// `--apply` (per organisation and hour, overall per hour and day, gap per repository). Without
    /// it the gate's built-in defaults apply.
    #[arg(long)]
    gate_config: Option<PathBuf>,
    /// Name of the author and committer of the commits `--apply` makes.
    #[arg(long)]
    author_name: Option<String>,
    #[arg(long)]
    author_email: Option<String>,
}

// ------------------------------------------------------------------------ state

struct State {
    dir: PathBuf,
    _scratch: Option<tempfile::TempDir>,
    /// Held for the life of the run: one run at a time per state directory.
    _lock: Option<fs::File>,
}

impl State {
    /// Open (and create) the state. A kept directory is locked: a full run (`wait`) waits for the
    /// run that holds it, an event run does not wait and stops, because the full run it would
    /// wait for reads every repository again anyway.
    fn open(dir: Option<PathBuf>, wait: bool) -> Result<State> {
        let (dir, scratch) = match dir {
            Some(dir) => (dir, None),
            None => {
                let scratch = tempfile::tempdir()?;
                (scratch.path().to_path_buf(), Some(scratch))
            }
        };
        fs::create_dir_all(dir.join("blobs"))?;
        let lock = if scratch.is_some() {
            None
        } else {
            let lock = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("lock"))?;
            if wait {
                lock.lock()?;
            } else {
                match lock.try_lock() {
                    Ok(()) => {}
                    Err(fs::TryLockError::WouldBlock) => {
                        return Err("Another run holds the state directory; this event is left to the next full run".into())
                    }
                    Err(fs::TryLockError::Error(error)) => return Err(error.into()),
                }
            }
            Some(lock)
        };
        Ok(State {
            dir,
            _scratch: scratch,
            _lock: lock,
        })
    }

    fn blob(&self, id: &str) -> Option<Vec<u8>> {
        fs::read(self.dir.join("blobs").join(id)).ok()
    }

    fn keep_blob(&self, id: &str, bytes: &[u8]) -> Result<()> {
        write_atomic(&self.dir.join("blobs").join(id), bytes)
    }

    fn load(&self, name: &str) -> Option<Value> {
        serde_json::from_slice(&fs::read(self.dir.join(name)).ok()?).ok()
    }

    fn save(&self, name: &str, value: &Value) -> Result<()> {
        write_atomic(&self.dir.join(name), &serde_json::to_vec(value)?)
    }

    fn known_blobs(&self) -> BTreeSet<String> {
        fs::read_dir(self.dir.join("blobs"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| matches!(n.len(), 40 | 64) && n.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect()
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.part", std::process::id()));
    let part = path.with_file_name(name);
    fs::File::create(&part)?.write_all(bytes)?;
    fs::rename(&part, path)?;
    Ok(())
}

// ------------------------------------------------------------------------ base64

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for c in text
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
    {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(v);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

// ------------------------------------------------------------- reading the forge

/// Counts the requests a run makes.
struct Meter<'a> {
    inner: &'a mut dyn Transport,
    sent: usize,
}

impl Transport for Meter<'_> {
    fn send(&mut self, request: Request) -> Result<Response> {
        self.sent += 1;
        self.inner.send(request)
    }
    fn resolve(&mut self, scope: &str) -> Result<()> {
        self.inner.resolve(scope)
    }
}

/// What a read of one repository found.
enum Fetched {
    Found(BTreeMap<String, Vec<u8>>),
    Absent,
    Failed(String),
}

/// Where repository files come from: the forge, or a directory.
trait Files {
    /// The listing of the forge: repository items as the forge's search returns them.
    fn listing(&mut self) -> Result<Vec<Value>>;
    /// The organisations of the forge as the forge lists them; `None` when it cannot tell.
    fn organisations(&mut self) -> Result<Option<Vec<Value>>>;
    /// The named files of many repository branches (`Found` has only those that exist).
    fn read(
        &mut self,
        targets: &[(String, String)],
        paths: &[String],
    ) -> Result<Vec<(String, Fetched)>>;
    /// The names of the entries of a directory of one branch; `None` when it does not exist.
    fn names(
        &mut self,
        repository: &str,
        branch: &str,
        directory: &str,
    ) -> Result<Option<Vec<String>>>;
}

/// What the last read of a repository found: its branch and the blob id of each dependency file.
#[derive(Debug, Clone, Default)]
struct Tree {
    branch: String,
    files: BTreeMap<String, String>,
}

impl Tree {
    fn to_json(&self) -> Value {
        json!({"branch": self.branch, "files": self.files})
    }

    fn from_json(value: &Value) -> Option<Tree> {
        Some(Tree {
            branch: value["branch"].as_str()?.to_owned(),
            files: value["files"]
                .as_object()?
                .iter()
                .map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect::<Option<_>>()?,
        })
    }
}

struct Live<'a> {
    io: Meter<'a>,
    endpoint: Endpoint,
    state: &'a State,
    /// The dependency files of every repository read (a full run) or remembered (an event run).
    trees: BTreeMap<String, Tree>,
    /// An event run: the one repository that is read from the forge.
    only: Option<String>,
}

/// The fields of a listing item that the derivation and the drift check use. The state holds this,
/// not the owner's account data the forge sends along.
fn slim(item: &Value) -> Value {
    let pick = |from: &Value, keys: &[&str]| -> Value {
        keys.iter()
            .filter(|k| !from[**k].is_null())
            .map(|k| ((*k).to_owned(), from[*k].clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let mut out = pick(
        item,
        &[
            "id",
            "full_name",
            "private",
            "archived",
            "empty",
            "fork",
            "mirror",
            "has_wiki",
            "description",
            "default_branch",
            "release_counter",
            "updated_at",
            "created_at",
            "size",
        ],
    );
    out["owner"] = pick(&item["owner"], &["login", "username", "description"]);
    out
}

fn get(io: &mut dyn Transport, endpoint: &Endpoint, path: String) -> Result<Response> {
    io.send(Request {
        endpoint: endpoint.clone(),
        auth: Auth::Token,
        method: "GET",
        path,
        body: None,
        scope: format!("{}/api", endpoint.origin),
        creation: false,
    })
}

impl Files for Live<'_> {
    fn listing(&mut self) -> Result<Vec<Value>> {
        if let Some(repository) = self.only.clone() {
            let mut all: Vec<Value> = self
                .state
                .load("listing.json")
                .and_then(|v| v.as_array().cloned())
                .ok_or("The state holds no listing: run once without --repository first")?;
            let reply = get(
                &mut self.io,
                &self.endpoint,
                format!("/api/v1/repos/{repository}"),
            )?;
            all.retain(|item| item["full_name"] != repository.as_str());
            match reply.status {
                404 => {}
                _ => all.push(slim(&expect(reply, &[200])?)),
            }
            return Ok(all);
        }
        let mut all = Vec::new();
        let mut seen = BTreeSet::new();
        for page in 1..=200 {
            let body = expect(
                get(
                    &mut self.io,
                    &self.endpoint,
                    format!("/api/v1/repos/search?limit=50&page={page}&sort=id&order=asc"),
                )?,
                &[200],
            )?;
            let data = body["data"]
                .as_array()
                .ok_or("Malformed Forgejo repository search")?;
            if data.is_empty() {
                return Ok(all);
            }
            for item in data {
                let id = item["id"].as_u64().ok_or("Missing repository id")?;
                if !seen.insert(id) {
                    return Err("Repeated repository page".into());
                }
                all.push(item.clone());
            }
        }
        Err("Forgejo repository pagination bound exceeded".into())
    }

    fn organisations(&mut self) -> Result<Option<Vec<Value>>> {
        let mut all = Vec::new();
        let mut seen = BTreeSet::new();
        for page in 1..=100 {
            let body = expect(
                get(
                    &mut self.io,
                    &self.endpoint,
                    format!("/api/v1/orgs?limit=50&page={page}"),
                )?,
                &[200],
            )?;
            let data = body
                .as_array()
                .ok_or("Malformed Forgejo organisation list")?;
            if data.is_empty() {
                return Ok(Some(all));
            }
            for item in data {
                let name = item["name"]
                    .as_str()
                    .or_else(|| item["username"].as_str())
                    .ok_or("An organisation without a name")?;
                if !seen.insert(name.to_owned()) {
                    return Err("Repeated organisation page".into());
                }
                all.push(item.clone());
            }
        }
        Err("Forgejo organisation pagination bound exceeded".into())
    }

    fn read(
        &mut self,
        targets: &[(String, String)],
        paths: &[String],
    ) -> Result<Vec<(String, Fetched)>> {
        // The dependency files are remembered by blob id; other reads (the registry, the fleet
        // data) are small and always go to the forge.
        let dependency = paths == wanted().as_slice();
        let mut out = Vec::new();
        let mut live = Vec::new();
        for target in targets {
            let (repository, _) = target;
            let remembered =
                if dependency && self.only.as_ref().is_some_and(|only| only != repository) {
                    self.trees.get(repository)
                } else {
                    None
                };
            match remembered {
                Some(tree) => out.push((repository.clone(), self.remembered(tree, paths))),
                None => live.push(target.clone()),
            }
        }
        let query = Query {
            targets: live
                .iter()
                .map(|(repository, branch)| Target {
                    repository: repository.clone(),
                    branch: branch.clone(),
                })
                .collect(),
            paths: paths.to_vec(),
            known: self.state.known_blobs(),
        };
        let state = self.state;
        let trees = &mut self.trees;
        contents::read(
            &cfgj::contents::SOURCE,
            &mut self.io,
            &self.endpoint,
            &query,
            &mut |report| {
                let fetched = match &report.outcome {
                    contents::Outcome::Absent => {
                        if dependency {
                            trees.remove(&report.repository);
                        }
                        Fetched::Absent
                    }
                    contents::Outcome::Failed { error } => Fetched::Failed(error.clone()),
                    contents::Outcome::Found { files } => {
                        let mut found = BTreeMap::new();
                        let mut tree = Tree {
                            branch: report.branch.clone(),
                            files: BTreeMap::new(),
                        };
                        let mut missing = None;
                        for file in files {
                            let bytes = match &file.content {
                                Some(b64) => {
                                    let bytes = base64(b64).ok_or("A blob that is not base64")?;
                                    state.keep_blob(&file.blob, &bytes)?;
                                    Some(bytes)
                                }
                                None => state.blob(&file.blob),
                            };
                            match bytes {
                                Some(bytes) => {
                                    tree.files.insert(file.path.clone(), file.blob.clone());
                                    found.insert(file.path.clone(), bytes);
                                }
                                None => missing = Some(file.path.clone()),
                            }
                        }
                        match missing {
                            Some(path) => Fetched::Failed(format!(
                                "{path}: a known blob is not in the state directory"
                            )),
                            None => {
                                if dependency {
                                    trees.insert(report.repository.clone(), tree);
                                }
                                Fetched::Found(found)
                            }
                        }
                    }
                };
                out.push((report.repository.clone(), fetched));
                Ok(())
            },
        )?;
        Ok(out)
    }

    fn names(
        &mut self,
        repository: &str,
        branch: &str,
        directory: &str,
    ) -> Result<Option<Vec<String>>> {
        Ok(contents::directory(
            &cfgj::contents::SOURCE,
            &mut self.io,
            &self.endpoint,
            repository,
            branch,
            directory,
        )?
        .map(|entries| entries.into_iter().map(|e| e.name).collect()))
    }
}

impl Live<'_> {
    /// The files a repository had when it was last read, from the blobs kept in the state.
    fn remembered(&self, tree: &Tree, paths: &[String]) -> Fetched {
        let mut found = BTreeMap::new();
        for path in paths {
            let Some(blob) = tree.files.get(path) else {
                continue;
            };
            match self.state.blob(blob) {
                Some(bytes) => {
                    found.insert(path.clone(), bytes);
                }
                None => {
                    return Fetched::Failed(format!(
                        "{path}: a remembered blob is not in the state directory"
                    ))
                }
            }
        }
        Fetched::Found(found)
    }

    /// Keep what the next event run builds on: the listing and the dependency files of every repository.
    fn remember(&self, listing: &[Value]) -> Result<()> {
        let items: Vec<Value> = listing.iter().map(slim).collect();
        self.state.save("listing.json", &Value::Array(items))?;
        let listed: BTreeSet<&str> = listing
            .iter()
            .filter_map(|i| i["full_name"].as_str())
            .collect();
        let trees: serde_json::Map<String, Value> = self
            .trees
            .iter()
            .filter(|(repository, _)| listed.contains(repository.as_str()))
            .map(|(repository, tree)| (repository.clone(), tree.to_json()))
            .collect();
        self.state.save("trees.json", &Value::Object(trees))
    }
}

struct Offline {
    listing: PathBuf,
    dir: PathBuf,
    organisations: Option<PathBuf>,
}

impl Files for Offline {
    fn listing(&mut self) -> Result<Vec<Value>> {
        let value: Value = serde_json::from_slice(&fs::read(&self.listing)?)?;
        value
            .as_array()
            .cloned()
            .ok_or_else(|| "The listing is not a JSON array".into())
    }

    fn organisations(&mut self) -> Result<Option<Vec<Value>>> {
        let Some(file) = &self.organisations else {
            return Ok(None);
        };
        let value: Value = serde_json::from_slice(&fs::read(file)?)?;
        Ok(Some(
            value
                .as_array()
                .cloned()
                .ok_or("The organisations are not a JSON array")?,
        ))
    }

    fn read(
        &mut self,
        targets: &[(String, String)],
        paths: &[String],
    ) -> Result<Vec<(String, Fetched)>> {
        let mut out = Vec::new();
        for (repository, _branch) in targets {
            let root = self.dir.join(repository);
            if !root.is_dir() {
                out.push((repository.clone(), Fetched::Absent));
                continue;
            }
            let found = paths
                .iter()
                .filter_map(|p| fs::read(root.join(p)).ok().map(|b| (p.clone(), b)))
                .collect();
            out.push((repository.clone(), Fetched::Found(found)));
        }
        Ok(out)
    }

    fn names(
        &mut self,
        repository: &str,
        _branch: &str,
        directory: &str,
    ) -> Result<Option<Vec<String>>> {
        let path = self.dir.join(repository).join(directory);
        let Ok(entries) = fs::read_dir(path) else {
            return Ok(None);
        };
        Ok(Some(
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect(),
        ))
    }
}

// -------------------------------------------------------------- the registry and the fleet

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The registry files of a checkout.
fn registry_from_dir(dir: &Path) -> Result<RegistryFiles> {
    let mut files = RegistryFiles {
        index: fs::read_to_string(dir.join("INDEX.md"))?,
        families: Vec::new(),
    };
    for entry in fs::read_dir(dir.join("families"))?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md") {
            files
                .families
                .push((name, fs::read_to_string(entry.path())?));
        }
    }
    files.families.sort();
    Ok(files)
}

/// The registry files of a repository, through the contents API.
fn registry_from_repo(io: &mut dyn Files, repository: &str, branch: &str) -> Result<RegistryFiles> {
    let names = io
        .names(repository, branch, "families")?
        .ok_or("The registry repository has no families directory")?;
    let mut wanted: Vec<String> = names
        .into_iter()
        .filter(|n| n.ends_with(".md"))
        .map(|n| format!("families/{n}"))
        .collect();
    wanted.sort();
    let mut files = RegistryFiles::default();
    let mut chunks: Vec<Vec<String>> = wanted.chunks(14).map(<[String]>::to_vec).collect();
    chunks.push(vec!["INDEX.md".to_owned()]);
    for chunk in chunks {
        let reads = io.read(&[(repository.to_owned(), branch.to_owned())], &chunk)?;
        for (_, fetched) in reads {
            match fetched {
                Fetched::Found(found) => {
                    for (path, bytes) in found {
                        if path == "INDEX.md" {
                            files.index = text(bytes);
                        } else if let Some(name) = path.strip_prefix("families/") {
                            files.families.push((name.to_owned(), text(bytes)));
                        }
                    }
                }
                Fetched::Absent => return Err("The registry repository is empty or missing".into()),
                Fetched::Failed(error) => return Err(error.into()),
            }
        }
    }
    files.families.sort();
    if files.index.is_empty() {
        return Err("The registry repository has no INDEX.md".into());
    }
    Ok(files)
}

// ------------------------------------------------------------------ the whole run

/// The result of one derivation, before anything is written.
pub struct Derived {
    pub graph: Graph,
    pub public: Rendered,
    pub closed: Rendered,
    pub registry_files: RegistryFiles,
    /// The private projection; empty unless `--registry-output` asked for it.
    pub private: Vec<private::File>,
    pub listing: Vec<Value>,
    pub unread: Vec<(String, String)>,
    pub requests: usize,
    pub mentions: Vec<Mention>,
}

/// The files of a repository that the reader understands, in the order of [`FileKind::ALL`].
fn wanted() -> Vec<String> {
    FileKind::ALL.iter().map(|k| k.path().to_owned()).collect()
}

fn last_push(arg: LastPushArg) -> LastPush {
    match arg {
        LastPushArg::Month => LastPush::Month,
        LastPushArg::Day => LastPush::Day,
        LastPushArg::Hidden => LastPush::Hidden,
    }
}

/// Read, derive and render. Fails when a public output would name a closed repository.
fn derive(options: &Options, io: &mut dyn Files) -> Result<Derived> {
    let listing = io.listing()?;
    let repositories: Vec<Repository> = listing
        .iter()
        .filter_map(Repository::from_listing)
        .collect();
    let branches: BTreeMap<String, String> = repositories
        .iter()
        .map(|r| {
            (
                r.id(),
                if r.default_branch.is_empty() {
                    "main".to_owned()
                } else {
                    r.default_branch.clone()
                },
            )
        })
        .collect();
    // the fleet data and the registry
    let fleet = match (&options.fleet_file, &options.fleet_repo) {
        (Some(file), _) => Fleet::from_channel(&fs::read_to_string(file)?)?,
        (None, Some(repo)) => {
            let branch = branches
                .get(repo)
                .ok_or("The fleet repository is not on the forge")?;
            let read = io.read(
                &[(repo.clone(), branch.clone())],
                &["channel.json".to_owned()],
            )?;
            match read.into_iter().next() {
                Some((_, Fetched::Found(mut files))) => Fleet::from_channel(&text(
                    files
                        .remove("channel.json")
                        .ok_or("The fleet repository has no channel.json")?,
                ))?,
                _ => return Err("The fleet repository could not be read".into()),
            }
        }
        (None, None) => Fleet::default(),
    };
    let registry_files = match (&options.registry_dir, &options.registry_repo) {
        (Some(dir), _) => registry_from_dir(dir)?,
        (None, Some(repo)) => {
            let branch = branches
                .get(repo)
                .ok_or("The registry repository is not on the forge")?;
            registry_from_repo(io, repo, branch)?
        }
        (None, None) => RegistryFiles::default(),
    };
    let registry = Registry::parse(&registry_files);
    let declared = match &options.declared {
        Some(file) => Declared::parse(&fs::read_to_string(file)?)?,
        None => Declared::default(),
    };
    // the dependency files of every repository that has content
    let targets: Vec<(String, String)> = repositories
        .iter()
        .filter(|r| !r.empty && !options.skip_orgs.contains(&r.org))
        .map(|r| (r.id(), branches[&r.id()].clone()))
        .collect();
    let mut readings: BTreeMap<String, Readings> = BTreeMap::new();
    let mut findings: BTreeSet<Finding> = BTreeSet::new();
    let mut unread = Vec::new();
    for (id, fetched) in io.read(&targets, &wanted())? {
        match fetched {
            Fetched::Found(files) => {
                let files: Vec<(FileKind, String)> = files
                    .into_iter()
                    .filter_map(|(path, bytes)| {
                        FileKind::from_path(&path).map(|k| (k, text(bytes)))
                    })
                    .collect();
                let (read, found) = read_files(&id, &files);
                findings.extend(found);
                readings.insert(id, read);
            }
            Fetched::Absent => {}
            Fetched::Failed(error) => unread.push((id, error)),
        }
    }
    let classifier = Classifier::new(&repositories, &fleet, &options.forge_hosts);
    let mut graph = Graph::build(&repositories, &readings, &classifier, &declared);
    graph.findings.extend(findings);
    // Organisations get a profile and an index; other owners (people) only take part in the graph.
    let owners: BTreeSet<String> = repositories.iter().map(|r| r.org.clone()).collect();
    let listed = io.organisations()?;
    let (organisations, personal): (BTreeMap<String, String>, BTreeSet<String>) = match listed {
        Some(listed) => {
            let organisations: BTreeMap<String, String> = listed
                .iter()
                .filter_map(|item| {
                    let name = item["name"]
                        .as_str()
                        .or_else(|| item["username"].as_str())?;
                    let description = item["description"].as_str().unwrap_or("");
                    Some((name.to_owned(), description.to_owned()))
                })
                .collect();
            let personal = owners
                .iter()
                .filter(|o| !organisations.contains_key(*o))
                .cloned()
                .collect();
            (organisations, personal)
        }
        None => {
            let organisations = listing
                .iter()
                .filter_map(|item| {
                    let owner = item["owner"]["login"]
                        .as_str()
                        .or_else(|| item["owner"]["username"].as_str())?;
                    let description = item["owner"]["description"]
                        .as_str()
                        .filter(|d| !d.is_empty())?;
                    Some((owner.to_owned(), description.to_owned()))
                })
                .collect();
            (organisations, BTreeSet::new())
        }
    };
    let web = match (fleet.forge_hosts.first(), &options.origin) {
        (Some(host), _) => format!("https://{host}"),
        (None, Some(origin)) => origin.clone(),
        (None, None) => String::new(),
    };
    let ctx = Context {
        web,
        organisations,
        personal,
        last_push: last_push(options.last_push),
    };
    let public = render::render(&graph, &registry, &ctx, Audience::Public);
    let gate = Gate::new(&graph);
    gate.check_all(public.outputs())?;
    let mentions = gate.mentions(&graph);
    let closed = render::render(&graph, &registry, &ctx, Audience::Closed);
    let private = if options.registry_output.is_some() {
        let values = match &options.values_repo {
            Some(repo) => {
                let branch = branches
                    .get(repo)
                    .ok_or("The values repository is not on the forge")?;
                io.names(repo, branch, &options.values_path)?
                    .map(|names| names.into_iter().collect::<BTreeSet<String>>())
            }
            None => None,
        };
        private::render(&graph, &registry, &values)
    } else {
        Vec::new()
    };
    Ok(Derived {
        graph,
        public,
        closed,
        registry_files,
        private,
        listing,
        unread,
        requests: 0,
        mentions,
    })
}

// ------------------------------------------------------------------------- writing

fn put(path: &Path, text: &str) -> Result<()> {
    write_atomic(path, text.as_bytes())
}

fn wanted_org(options: &Options, org: &str) -> bool {
    options.orgs.is_empty() || options.orgs.iter().any(|o| o == org)
}

/// Write the outputs of one audience below `dir`.
fn write_rendered(options: &Options, dir: &Path, rendered: &Rendered) -> Result<usize> {
    let mut written = 0;
    for (org, outputs) in &rendered.organisations {
        if !wanted_org(options, org) {
            continue;
        }
        put(&dir.join(org).join("index.json"), &outputs.index.text)?;
        put(
            &dir.join(org).join("profile-block.md"),
            &outputs.profile.text,
        )?;
        written += 2;
    }
    for (id, page) in &rendered.pages {
        let (org, name) = id.split_once('/').ok_or("A repository without an owner")?;
        if wanted_org(options, org) {
            put(
                &dir.join("pages").join(org).join(format!("{name}.md")),
                &page.text,
            )?;
            written += 1;
        }
    }
    Ok(written)
}

/// The listing as the registry's own tab-separated snapshot (`forge.tsv`).
fn forge_tsv(origin: &str, listing: &[Value]) -> String {
    let flat = |v: &Value, key: &str| {
        v[key]
            .as_str()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let yes = |v: &Value, key: &str| if v[key] == true { "yes" } else { "no" };
    let mut rows: Vec<String> = listing
        .iter()
        .filter_map(|item| {
            let (org, name) = item["full_name"].as_str()?.split_once('/')?;
            Some(format!(
                "{org}\t{name}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                yes(item, "private"),
                yes(item, "empty"),
                yes(item, "archived"),
                yes(item, "fork"),
                yes(item, "mirror"),
                item["size"].as_u64().unwrap_or(0),
                flat(item, "created_at").get(..10).unwrap_or(""),
                flat(item, "updated_at").get(..10).unwrap_or(""),
                flat(item, "default_branch"),
                flat(item, "description"),
            ))
        })
        .collect();
    rows.sort();
    let owners: BTreeSet<&str> = listing
        .iter()
        .filter_map(|i| i["owner"]["login"].as_str())
        .collect();
    format!(
        "# live listing of {origin}; {} owners, {} repositories\norg\tname\tprivate\tempty\tarchived\tfork\tmirror\tsize_kb\tcreated\tupdated\tdefault_branch\tdescription\n{}\n",
        owners.len(),
        rows.len(),
        rows.join("\n")
    )
}

/// Run the registry's own drift check on the live listing; returns its text and whether it found nothing.
fn drift(origin: &str, derived: &Derived, script: &str) -> Result<(String, bool)> {
    let root = tempfile::tempdir()?;
    put(
        &root.path().join("forge.tsv"),
        &forge_tsv(origin, &derived.listing),
    )?;
    put(&root.path().join("INDEX.md"), &derived.registry_files.index)?;
    for (name, body) in &derived.registry_files.families {
        put(&root.path().join("families").join(name), body)?;
    }
    put(&root.path().join("tools").join("forge-drift.py"), script)?;
    let output = std::process::Command::new("python3")
        .arg("-I")
        .arg(root.path().join("tools").join("forge-drift.py"))
        .arg(root.path())
        .output()
        .map_err(|e| format!("python3 could not be started: {e}"))?;
    let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
    report.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((report, output.status.success()))
}

fn report(
    derived: &Derived,
    wanted: &dyn Fn(&str) -> bool,
    with_pages: bool,
    drift: Option<&(String, bool)>,
    upstream: Option<&Upstream>,
) -> String {
    let graph = &derived.graph;
    let count =
        |f: &dyn Fn(&Repository) -> bool| graph.repositories.values().filter(|r| f(r)).count();
    let direct = graph.edges.values().filter(|e| e.direct).count();
    let mut out = String::from("# cfrg relations\n\n| What | Count |\n|---|---|\n");
    for (what, n) in [
        ("repositories on the forge", graph.repositories.len()),
        ("public", count(&|r| !r.closed)),
        ("closed", count(&|r| r.closed)),
        ("empty (reserved)", count(&|r| r.empty)),
        ("archived", count(&|r| r.archived)),
        ("edges, direct", direct),
        ("edges, all", graph.edges.len()),
        ("repositories not read", derived.unread.len()),
        ("requests made", derived.requests),
        ("public outputs", derived.public.outputs().count()),
    ] {
        out.push_str(&format!("| {what} | {n} |\n"));
    }
    out.push_str("\nThe public/closed gate passed: no public output names a closed repository.\n");
    let words = derived.mentions.iter().filter(|m| !m.named).count();
    if words > 0 {
        out.push_str(&format!(
            "\n{words} public descriptions use a word that is also the name of a closed repository; the gate checks names where a name stands, not words of a sentence.\n"
        ));
    }
    let named: Vec<&Mention> = derived.mentions.iter().filter(|m| m.named).collect();
    if !named.is_empty() {
        out.push_str("\nPublic descriptions that name a closed repository where a name stands (the forge shows that text already; it is forwarded as written):\n\n");
        for m in named {
            out.push_str(&format!("- {} names {}\n", m.repository, m.name));
        }
    }
    if !derived.unread.is_empty() {
        out.push_str("\nNot read:\n\n");
        for (repo, why) in &derived.unread {
            out.push_str(&format!("- {repo}: {why}\n"));
        }
    }
    if !graph.findings.is_empty() {
        out.push_str("\nFindings:\n\n");
        for finding in &graph.findings {
            out.push_str(&format!("- {}\n", finding.text()));
        }
    }
    out.push_str(&plan(derived, wanted, with_pages));
    if let Some(upstream) = upstream {
        let r = &upstream.report;
        out.push_str(&format!(
            "\nUpstream: {} written, {} already there, {} without a place, {} failed, {} left for a later run by the write budget.\n",
            r.written.len(),
            r.unchanged,
            upstream.skipped.len() + r.skipped.len(),
            r.failed.len(),
            r.deferred.len()
        ));
        if let Some(at) = r.next_slot {
            out.push_str(&format!(
                "\nThe next write fits at {} (the bounds are the gate's: `--gate-config`); every run writes what the budget allows and the rest stays different until then.\n",
                utc(at)
            ));
        }
        for (key, why) in upstream.skipped.iter().chain(&r.skipped).take(40) {
            out.push_str(&format!("\n- {key}: {why}"));
        }
        for (key, why) in &r.failed {
            out.push_str(&format!("\n- failed {key}: {why}"));
        }
        out.push('\n');
    }
    if let Some((text, clean)) = drift {
        out.push_str(&format!(
            "\nRegistry drift ({}):\n\n```\n{}```\n",
            if *clean { "none" } else { "found" },
            text
        ));
    }
    out
}

/// Where `--apply` would write, and what it leaves alone: an organisation without a usable
/// `.github` repository is skipped (a run never creates one), a repository without a wiki or an
/// archived one gets no page.
fn plan(derived: &Derived, wanted: &dyn Fn(&str) -> bool, with_pages: bool) -> String {
    let (items, skipped) = apply::items(&derived.public, &derived.graph, wanted, with_pages);
    let organisations = items
        .iter()
        .filter(|i| matches!(i, apply::Item::Organisation { .. }))
        .count();
    let pages = items.len() - organisations;
    let mut out = format!(
        "\nWhere `--apply` would write: {organisations} organisations (profile block and `index.json` in their `.github` repository)"
    );
    if with_pages {
        out.push_str(&format!(", {pages} wiki pages.\n"));
    } else {
        let (all, _) = apply::items(&derived.public, &derived.graph, wanted, true);
        out.push_str(&format!(
            ". Wiki pages are off (`--pages` would add {}).\n",
            all.len() - items.len()
        ));
    }
    let mut by_reason: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, why) in &skipped {
        by_reason.entry(why.as_str()).or_default().push(key);
    }
    for (why, keys) in by_reason {
        if keys.len() <= 12 {
            out.push_str(&format!("\n- {why}, not written: {}", keys.join(", ")));
        } else {
            out.push_str(&format!(
                "\n- {why}, not written: {} repositories",
                keys.len()
            ));
        }
    }
    out.push('\n');
    out
}

/// Unix seconds as `2026-12-11 19:30 UTC`.
fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let minutes = secs % 86_400 / 60;
    // civil date from days since 1970-01-01 (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minutes / 60,
        minutes % 60
    )
}

/// What a run did upstream.
struct Upstream {
    report: apply::Report,
    skipped: Vec<(String, String)>,
}

/// The outputs `--apply` would write: the public ones, of the wanted organisations, and in an
/// event run only those that were written before or belong to the repository of the event.
fn upstream_items(
    options: &Options,
    derived: &Derived,
    applied: &apply::Applied,
) -> (Vec<apply::Item>, Vec<(String, String)>) {
    let wanted = |org: &str| wanted_org(options, org);
    let (mut items, skipped) =
        apply::items(&derived.public, &derived.graph, &wanted, options.pages);
    if let Some(repository) = &options.repository {
        let org = repository.split('/').next().unwrap_or("");
        let own = [
            format!("page/{repository}"),
            format!("profile/{org}"),
            format!("index/{org}"),
        ];
        items.retain(|item| {
            item.keys()
                .iter()
                .any(|key| own.contains(key) || applied.has(key))
        });
    }
    (items, skipped)
}

/// Exit code 0 when everything was read (and written, with `--apply`), 2 when not.
pub fn run(options: Options) -> Result<u8> {
    let state = State::open(options.state_dir.clone(), options.repository.is_none())?;
    let mut drift_result = None;
    let mut upstream = None;
    let (label, derived) = if let Some(origin) = &options.origin {
        if options.forge != Forge::Forgejo {
            return Err("Relations reads Forgejo only".into());
        }
        if let Some(repository) = &options.repository {
            cfrg::native::path(repository, false)?;
        }
        let endpoint = Endpoint {
            origin: origin.clone(),
            token_env: options
                .token_env
                .clone()
                .ok_or("--token-env is required with --origin")?,
        };
        endpoint.validate()?;
        // The write budget's bounds are read before anything is asked of the forge: a missing or
        // broken gate configuration must not cost a full read first.
        let bounds = if options.apply {
            let text = options
                .gate_config
                .as_ref()
                .map(|path| {
                    fs::read_to_string(path).map_err(|e| {
                        format!(
                            "the gate configuration {} cannot be read: {e}",
                            path.display()
                        )
                    })
                })
                .transpose()?;
            Some(pace::Bounds::from_gate_config(text.as_deref())?)
        } else {
            None
        };
        let mut opened =
            crate::contents::open_for(Some(state.dir.join("transport")), options.apply)?;
        let mut spaced =
            crate::contents::Spaced::new(&mut opened.http, Duration::from_millis(options.gap_ms));
        let trees = match &options.repository {
            Some(_) => state
                .load("trees.json")
                .and_then(|v| v.as_object().cloned())
                .ok_or("The state holds no trees: run once without --repository first")?
                .iter()
                .filter_map(|(repository, tree)| Some((repository.clone(), Tree::from_json(tree)?)))
                .collect(),
            None => BTreeMap::new(),
        };
        let mut live = Live {
            io: Meter {
                inner: &mut spaced,
                sent: 0,
            },
            endpoint,
            state: &state,
            trees,
            only: options.repository.clone(),
        };
        let mut derived = derive(&options, &mut live)?;
        live.remember(&derived.listing)?;
        if options.drift && options.repository.is_none() {
            let repo = options
                .registry_repo
                .as_deref()
                .ok_or("--drift needs --registry-repo or --registry-dir")?;
            let branch = derived
                .listing
                .iter()
                .find(|i| i["full_name"] == repo)
                .and_then(|i| i["default_branch"].as_str())
                .unwrap_or("main")
                .to_owned();
            let read = live.read(
                &[(repo.to_owned(), branch)],
                &["tools/forge-drift.py".to_owned()],
            )?;
            if let Some((_, Fetched::Found(mut files))) = read.into_iter().next() {
                if let Some(script) = files.remove("tools/forge-drift.py") {
                    drift_result = Some(drift(origin, &derived, &text(script))?);
                }
            }
        }
        if options.apply {
            let author = apply::Author {
                name: options
                    .author_name
                    .clone()
                    .ok_or("--apply needs --author-name")?,
                email: options
                    .author_email
                    .clone()
                    .ok_or("--apply needs --author-email")?,
            };
            let applied = apply::Applied::open(&state.dir);
            let (items, skipped) = upstream_items(&options, &derived, &applied);
            let endpoint = live.endpoint.clone();
            let mut pace = pace::Pace::open(&state.dir, bounds.clone().ok_or("no write bounds")?)?;
            let report = apply::apply(
                &mut live.io,
                &endpoint,
                &applied,
                &author,
                &items,
                &mut pace,
            )?;
            upstream = Some(Upstream { report, skipped });
        }
        derived.requests = live.io.sent;
        (origin.clone(), derived)
    } else {
        if options.apply || options.repository.is_some() {
            return Err("--apply and --repository read the forge: give --origin".into());
        }
        let (Some(listing), Some(dir)) = (&options.listing, &options.files_dir) else {
            return Err("Give --origin and --token-env, or --listing and --files-dir".into());
        };
        let mut offline = Offline {
            listing: listing.clone(),
            dir: dir.clone(),
            organisations: options.organisations.clone(),
        };
        let derived = derive(&options, &mut offline)?;
        if options.drift {
            let dir = options
                .registry_dir
                .as_ref()
                .ok_or("Offline --drift needs --registry-dir")?;
            let script = fs::read_to_string(dir.join("tools").join("forge-drift.py"))?;
            drift_result = Some(drift("the listing", &derived, &script)?);
        }
        ("the listing".to_owned(), derived)
    };
    let summary = report(
        &derived,
        &|org| wanted_org(&options, org),
        options.pages,
        drift_result.as_ref(),
        upstream.as_ref(),
    );
    let written = match &options.output {
        Some(dir) => {
            let public = write_rendered(&options, &dir.join("public"), &derived.public)?;
            let closed = write_rendered(&options, &dir.join("closed"), &derived.closed)?;
            put(&dir.join("report.md"), &summary)?;
            Some(json!({"public": public, "closed": closed}))
        }
        None => None,
    };
    if let Some(dir) = &options.registry_output {
        for file in &derived.private {
            put(&dir.join(&file.path), &file.text)?;
        }
    }
    let upstream_json = upstream.as_ref().map(|u| {
        json!({
            "written": u.report.written.len(),
            "unchanged": u.report.unchanged,
            "skipped": u.skipped.len() + u.report.skipped.len(),
            "failed": u.report.failed.len(),
            "deferred": u.report.deferred.len(),
            "next_slot": u.report.next_slot,
        })
    });
    println!(
        "{}",
        json!({
            "source": label,
            "repositories": derived.graph.repositories.len(),
            "edges": derived.graph.edges.values().filter(|e| e.direct).count(),
            "unread": derived.unread.len(),
            "requests": derived.requests,
            "findings": derived.graph.findings.len(),
            "written": written,
            "private": derived.private.len(),
            "upstream": upstream_json,
        })
    );
    let failed = upstream
        .as_ref()
        .is_some_and(|u| !u.report.failed.is_empty());
    Ok(if derived.unread.is_empty() && !failed {
        0
    } else {
        2
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        options: Options,
    }

    fn options(extra: &[&str]) -> Options {
        let mut args = vec!["relations"];
        args.extend_from_slice(extra);
        Cli::try_parse_from(args).unwrap().options
    }

    fn item(full_name: &str, private: bool, description: &str) -> Value {
        json!({
            "full_name": full_name, "private": private, "description": description,
            "default_branch": "main", "has_wiki": true, "updated_at": "2026-03-04T05:06:07Z",
            "owner": {"login": full_name.split('/').next().unwrap()},
        })
    }

    /// A forge of three repositories: a public library, a public app that uses it, and a closed
    /// repository that uses it too.
    fn forge(dir: &Path, hidden_description: &str, app_description: &str) -> Options {
        let listing = vec![
            item("o/lib", false, "A library"),
            item("o/app", false, app_description),
            item("o/hidden", true, hidden_description),
        ];
        fs::write(
            dir.join("listing.json"),
            serde_json::to_vec(&listing).unwrap(),
        )
        .unwrap();
        let manifest = |name: &str| {
            format!("[package]\nname = \"{name}\"\n\n[dependencies]\nlib = {{ git = \"https://forge.example/o/lib\", rev = \"abc\" }}\n")
        };
        for name in ["app", "hidden"] {
            fs::create_dir_all(dir.join("files").join("o").join(name)).unwrap();
            fs::write(
                dir.join("files/o").join(name).join("Cargo.toml"),
                manifest(name),
            )
            .unwrap();
        }
        fs::create_dir_all(dir.join("files/o/lib")).unwrap();
        fs::write(
            dir.join("files/o/lib/Cargo.toml"),
            "[package]\nname = \"lib\"\n",
        )
        .unwrap();
        let listing = dir.join("listing.json");
        let files = dir.join("files");
        options(&[
            "--listing",
            listing.to_str().unwrap(),
            "--files-dir",
            files.to_str().unwrap(),
            "--forge-host",
            "forge.example",
        ])
    }

    #[test]
    fn an_offline_run_derives_the_relations_and_keeps_the_closed_name_out_of_public_output() {
        let dir = tempfile::tempdir().unwrap();
        let options = forge(dir.path(), "Closed work", "An app");
        let mut offline = Offline {
            listing: options.listing.clone().unwrap(),
            dir: options.files_dir.clone().unwrap(),
            organisations: None,
        };
        let derived = derive(&options, &mut offline).unwrap();
        assert_eq!(derived.graph.edges.values().filter(|e| e.direct).count(), 2);
        let page = |r: &Rendered, id: &str| r.pages[id].text.clone();
        let public = page(&derived.public, "o/lib");
        assert!(public.contains("[o/app]"), "{public}");
        assert!(
            public.contains("1 closed repository is not listed."),
            "{public}"
        );
        assert!(derived.public.outputs().all(|o| !o.text.contains("hidden")));
        // the private output names it
        assert!(page(&derived.closed, "o/lib").contains("o/hidden"));
        // a closed repository has no page in public output
        assert!(!derived.public.pages.contains_key("o/hidden"));
    }

    #[test]
    fn a_person_who_owns_repositories_has_pages_but_no_profile() {
        let dir = tempfile::tempdir().unwrap();
        let options = forge(dir.path(), "Closed work", "An app");
        let mut listing: Vec<Value> =
            serde_json::from_slice(&fs::read(dir.path().join("listing.json")).unwrap()).unwrap();
        listing.push(item("me/dot", false, "A personal tool"));
        fs::write(
            dir.path().join("listing.json"),
            serde_json::to_vec(&listing).unwrap(),
        )
        .unwrap();
        let organisations = dir.path().join("organisations.json");
        fs::write(
            &organisations,
            r#"[{"name": "o", "description": "The family o."}]"#,
        )
        .unwrap();
        let mut offline = Offline {
            listing: options.listing.clone().unwrap(),
            dir: options.files_dir.clone().unwrap(),
            organisations: Some(organisations),
        };
        let derived = derive(&options, &mut offline).unwrap();
        assert_eq!(
            derived.public.organisations.keys().collect::<Vec<_>>(),
            ["o"]
        );
        // listed, with edges possible, but no profile or index of its own
        assert!(derived.graph.repositories.contains_key("me/dot"));
    }

    #[test]
    fn a_public_output_that_would_name_a_closed_repository_fails_the_run_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = forge(dir.path(), "Closed work", "Wraps o/hidden for the app");
        let out = dir.path().join("out");
        options.output = Some(out.clone());
        let error = run(options).unwrap_err().to_string();
        assert!(error.contains("names a closed repository"), "{error}");
        assert!(!out.exists());
    }

    #[test]
    fn the_private_projection_goes_to_its_own_directory_and_names_the_closed_repository() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = forge(dir.path(), "Closed work", "An app");
        let out = dir.path().join("out");
        let private = dir.path().join("private");
        options.output = Some(out.clone());
        options.registry_output = Some(private.clone());
        assert_eq!(run(options).unwrap(), 0);
        let rows = fs::read_to_string(private.join("repositories.tsv")).unwrap();
        assert!(rows.starts_with("# generated by cfrg relations"), "{rows}");
        assert!(rows.contains("o\thidden\tclosed\t"), "{rows}");
        assert!(private.join("edges.tsv").is_file() && private.join("deployers.md").is_file());
        let report = fs::read_to_string(out.join("report.md")).unwrap();
        assert!(report.contains("Where `--apply` would write: "), "{report}");
        // nothing of it is among the public or closed outputs
        assert!(!out.join("public").join("repositories.tsv").exists());
        assert!(!out.join("repositories.tsv").exists());
    }

    #[test]
    fn a_second_run_writes_byte_identical_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = forge(dir.path(), "Closed work", "An app");
        let out = dir.path().join("out");
        options.output = Some(out.clone());
        assert_eq!(run(options).unwrap(), 0);
        let snapshot = |root: &Path| {
            let mut all = BTreeMap::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(path) = stack.pop() {
                for entry in fs::read_dir(path).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        all.insert(path.clone(), fs::read(&path).unwrap());
                    }
                }
            }
            all
        };
        let first = snapshot(&out);
        assert!(first.keys().any(|p| p.ends_with("public/o/index.json")));
        let mut again = forge(dir.path(), "Closed work", "An app");
        again.output = Some(out.clone());
        assert_eq!(run(again).unwrap(), 0);
        assert_eq!(snapshot(&out), first);
    }

    /// A scripted Forgejo: the replies by path, every request recorded.
    #[derive(Default)]
    struct Forge {
        replies: BTreeMap<String, Value>,
        seen: Vec<String>,
    }

    impl Transport for Forge {
        fn send(&mut self, request: Request) -> Result<Response> {
            self.seen.push(request.path.clone());
            let (status, body) = match self.replies.get(&request.path) {
                Some(body) => (200, body.clone()),
                None => (404, Value::Null),
            };
            Ok(Response { status, body })
        }
    }

    fn blob_id(text: &str) -> String {
        // any 40 hex digits will do for a scripted forge
        let sum: u64 = text.bytes().map(u64::from).sum();
        format!("{sum:040x}")
    }

    /// A repository with one Cargo.toml: the item, the tree and the blob.
    fn serve(forge: &mut Forge, name: &str, manifest: &str) -> Value {
        let id = blob_id(manifest);
        forge.replies.insert(
            format!("/api/v1/repos/o/{name}/git/trees/main"),
            json!({"tree": [{"path": "Cargo.toml", "sha": id, "type": "blob"}]}),
        );
        forge.replies.insert(
            format!("/api/v1/repos/o/{name}/git/blobs/{id}"),
            json!({"encoding": "base64", "content": apply::encode(manifest.as_bytes())}),
        );
        let mut item = item(&format!("o/{name}"), false, "A repository");
        item["id"] = json!(name.len() as u64 * 1000 + u64::from(name.as_bytes()[0]));
        item["has_wiki"] = json!(true);
        item["owner"]["email"] = json!("someone@example.invalid");
        item
    }

    fn event_options(dir: &Path, repository: Option<&str>) -> Options {
        let state = dir.to_str().unwrap();
        let mut args = vec![
            "--origin",
            "https://forge.example",
            "--token-env",
            "TOKEN",
            "--state-dir",
            state,
            "--forge-host",
            "forge.example",
        ];
        if let Some(repository) = repository {
            args.extend(["--repository", repository]);
        }
        options(&args)
    }

    fn live<'a>(forge: &'a mut Forge, state: &'a State, options: &Options) -> Live<'a> {
        let trees = if options.repository.is_some() {
            state
                .load("trees.json")
                .and_then(|v| v.as_object().cloned())
                .unwrap()
                .iter()
                .filter_map(|(r, t)| Some((r.clone(), Tree::from_json(t)?)))
                .collect()
        } else {
            BTreeMap::new()
        };
        Live {
            io: Meter {
                inner: forge,
                sent: 0,
            },
            endpoint: Endpoint {
                origin: "https://forge.example".into(),
                token_env: "TOKEN".into(),
            },
            state,
            trees,
            only: options.repository.clone(),
        }
    }

    const USES_LIB: &str =
        "[package]\nname = \"app\"\n[dependencies]\nlib = { git = \"https://forge.example/o/lib\" }\n";
    const USES_NOTHING: &str = "[package]\nname = \"app\"\n";

    #[test]
    fn an_event_run_reads_one_repository_and_derives_the_rest_from_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(Some(dir.path().to_path_buf()), true).unwrap();
        // the full run
        let mut forge = Forge::default();
        let items = vec![
            serve(&mut forge, "lib", "[package]\nname = \"lib\"\n"),
            serve(&mut forge, "app", USES_LIB),
            serve(&mut forge, "other", "[package]\nname = \"other\"\n"),
        ];
        forge.replies.insert(
            "/api/v1/repos/search?limit=50&page=1&sort=id&order=asc".into(),
            json!({"data": items}),
        );
        forge.replies.insert(
            "/api/v1/repos/search?limit=50&page=2&sort=id&order=asc".into(),
            json!({"data": []}),
        );
        forge.replies.insert(
            "/api/v1/orgs?limit=50&page=1".into(),
            json!([{"name": "o", "description": "Family o."}]),
        );
        forge
            .replies
            .insert("/api/v1/orgs?limit=50&page=2".into(), json!([]));
        let full = event_options(dir.path(), None);
        let derived = {
            let mut live = live(&mut forge, &state, &full);
            let derived = derive(&full, &mut live).unwrap();
            live.remember(&derived.listing).unwrap();
            derived
        };
        assert_eq!(derived.graph.depends_on("o/app").count(), 1);
        // the state holds the listing without the owner's account data
        let saved = fs::read_to_string(dir.path().join("listing.json")).unwrap();
        assert!(!saved.contains("someone@example.invalid"));

        // the event: app stops using lib; only app is asked for
        let mut forge = Forge::default();
        let app = serve(&mut forge, "app", USES_NOTHING);
        forge.replies.insert("/api/v1/repos/o/app".into(), app);
        forge.replies.insert(
            "/api/v1/orgs?limit=50&page=1".into(),
            json!([{"name": "o", "description": "Family o."}]),
        );
        forge
            .replies
            .insert("/api/v1/orgs?limit=50&page=2".into(), json!([]));
        let event = event_options(dir.path(), Some("o/app"));
        let derived = {
            let mut live = live(&mut forge, &state, &event);
            derive(&event, &mut live).unwrap()
        };
        assert_eq!(derived.graph.repositories.len(), 3);
        assert_eq!(derived.graph.depends_on("o/app").count(), 0);
        assert_eq!(derived.graph.used_by("o/lib").count(), 0);
        assert!(derived.unread.is_empty());
        let asked: Vec<&str> = forge.seen.iter().map(String::as_str).collect();
        assert!(asked.contains(&"/api/v1/repos/o/app"));
        assert!(asked.contains(&"/api/v1/repos/o/app/git/trees/main"));
        assert!(
            asked
                .iter()
                .all(|p| !p.contains("/o/lib/") && !p.contains("/o/other/")),
            "{asked:?}"
        );
        // one tree and one changed blob for the repository, plus the organisation list
        assert_eq!(
            asked.iter().filter(|p| p.contains("/o/app/git/")).count(),
            2
        );
    }

    #[test]
    fn an_event_run_writes_only_what_belongs_to_it_or_was_written_before() {
        let dir = tempfile::tempdir().unwrap();
        let offline = forge(dir.path(), "Closed work", "An app");
        let mut files = Offline {
            listing: offline.listing.clone().unwrap(),
            dir: offline.files_dir.clone().unwrap(),
            organisations: None,
        };
        let derived = derive(&offline, &mut files).unwrap();
        let state = tempfile::tempdir().unwrap();
        let applied = apply::Applied::open(state.path());
        let keys = |options: &Options| -> Vec<String> {
            upstream_items(options, &derived, &applied)
                .0
                .into_iter()
                .flat_map(|i| i.keys())
                .collect()
        };
        // pages are off unless asked for: this fixture has no `.github` repository, so nothing is offered
        assert!(keys(&options(&[])).is_empty());
        // a full run offers every public output that has a place (the pages of o/lib and o/app)
        let full = options(&["--pages"]);
        assert_eq!(keys(&full), ["page/o/app", "page/o/lib"]);
        // an event for o/app offers its own page; the page of o/lib only once it was written before
        let state_dir = state.path().to_str().unwrap().to_owned();
        let event = options(&[
            "--origin",
            "https://forge.example",
            "--token-env",
            "T",
            "--state-dir",
            &state_dir,
            "--pages",
            "--repository",
            "o/app",
        ]);
        assert_eq!(keys(&event), ["page/o/app"]);
        applied.put("page/o/lib", "an earlier page").unwrap();
        assert_eq!(keys(&event), ["page/o/app", "page/o/lib"]);
    }

    #[test]
    fn a_repository_that_is_gone_leaves_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(Some(dir.path().to_path_buf()), true).unwrap();
        let mut forge = Forge::default();
        let items = vec![
            serve(&mut forge, "lib", "[package]\nname = \"lib\"\n"),
            serve(&mut forge, "app", USES_LIB),
        ];
        forge.replies.insert(
            "/api/v1/repos/search?limit=50&page=1&sort=id&order=asc".into(),
            json!({"data": items}),
        );
        forge.replies.insert(
            "/api/v1/repos/search?limit=50&page=2&sort=id&order=asc".into(),
            json!({"data": []}),
        );
        let orgs = json!([{"name": "o", "description": "Family o."}]);
        forge
            .replies
            .insert("/api/v1/orgs?limit=50&page=1".into(), orgs.clone());
        forge
            .replies
            .insert("/api/v1/orgs?limit=50&page=2".into(), json!([]));
        let full = event_options(dir.path(), None);
        {
            let mut live = live(&mut forge, &state, &full);
            let derived = derive(&full, &mut live).unwrap();
            assert_eq!(derived.graph.used_by("o/lib").count(), 1);
            live.remember(&derived.listing).unwrap();
        }
        // the event for the deleted repository: the forge no longer knows it
        let mut forge = Forge::default();
        forge
            .replies
            .insert("/api/v1/orgs?limit=50&page=1".into(), orgs);
        forge
            .replies
            .insert("/api/v1/orgs?limit=50&page=2".into(), json!([]));
        let event = event_options(dir.path(), Some("o/app"));
        let mut live = live(&mut forge, &state, &event);
        let derived = derive(&event, &mut live).unwrap();
        live.remember(&derived.listing).unwrap();
        assert!(!derived.graph.repositories.contains_key("o/app"));
        assert_eq!(derived.graph.used_by("o/lib").count(), 0);
        assert!(!fs::read_to_string(dir.path().join("trees.json"))
            .unwrap()
            .contains("o/app"));
    }

    #[test]
    fn an_event_run_without_an_earlier_full_run_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(Some(dir.path().to_path_buf()), true).unwrap();
        let mut forge = Forge::default();
        let event = event_options(dir.path(), Some("o/app"));
        let mut io = Live {
            io: Meter {
                inner: &mut forge,
                sent: 0,
            },
            endpoint: Endpoint {
                origin: "https://forge.example".into(),
                token_env: "TOKEN".into(),
            },
            state: &state,
            trees: BTreeMap::new(),
            only: event.repository.clone(),
        };
        let error = derive(&event, &mut io).err().unwrap().to_string();
        assert!(error.contains("run once without --repository"), "{error}");
    }

    #[test]
    fn a_state_directory_serves_one_run_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let first = State::open(Some(dir.path().to_path_buf()), true).unwrap();
        // an event run does not wait for the run that holds the state
        let error = State::open(Some(dir.path().to_path_buf()), false)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("holds the state directory"), "{error}");
        drop(first);
        assert!(State::open(Some(dir.path().to_path_buf()), false).is_ok());
    }

    #[test]
    fn base64_decodes_what_the_forge_sends() {
        assert_eq!(base64("ZmxvY2s=").unwrap(), b"flock");
        assert_eq!(base64("Zm\nxv\r\nY2s").unwrap(), b"flock");
        assert_eq!(base64("").unwrap(), b"");
        assert!(base64("a*b").is_none());
    }

    #[test]
    fn the_listing_becomes_the_registry_snapshot() {
        let listing: Vec<Value> = serde_json::from_str(
            r#"[{"full_name": "o/n", "private": true, "empty": false, "archived": false, "fork": false, "mirror": false, "size": 7,
                 "created_at": "2026-01-02T03:04:05Z", "updated_at": "2026-02-03T00:00:00Z", "default_branch": "main",
                 "description": "a\tb\nc", "owner": {"login": "o"}}]"#,
        )
        .unwrap();
        let tsv = forge_tsv("https://h.example", &listing);
        let lines: Vec<&str> = tsv.lines().collect();
        assert_eq!(
            lines[0],
            "# live listing of https://h.example; 1 owners, 1 repositories"
        );
        assert!(lines[1].starts_with("org\tname\tprivate"));
        assert_eq!(
            lines[2],
            "o\tn\tyes\tno\tno\tno\tno\t7\t2026-01-02\t2026-02-03\tmain\ta b c"
        );
    }
}
