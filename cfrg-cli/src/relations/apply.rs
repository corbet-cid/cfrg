//! The upstream write path of `cfrg relations --apply`.
//!
//! Only what the public rendering holds is written, and only where the forge has a place for it:
//!
//! | Output | Where | How |
//! |---|---|---|
//! | profile block | `profile/README.md` of the organisation's `.github` repository | between the markers, the rest of the file untouched |
//! | `index.json` | `profile/index.json` beside it | whole file |
//! | `Relations` page | the wiki of the repository | whole page, only where the page is absent or generated |
//!
//! Every output is compared before it is written: first with what this installation wrote last (the
//! `applied` directory of the state), then with what the forge holds now. Nothing that is already
//! there is written again, so a run that changes nothing makes no commit and no mirror push.
use super::{
    base64,
    pace::{Pace, Verdict},
    text,
};
use cfrg::{
    native::{
        component,
        http::{expect, Auth, Request, Response, Transport},
        Endpoint,
    },
    relations::{
        model::Graph,
        render::{apply_block, is_generated_page, Rendered},
    },
    Result,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
};

/// The wiki page every repository gets.
const PAGE: &str = "Relations";
/// Where the organisation's outputs live in its `.github` repository.
const PROFILE_README: &str = "profile/README.md";
const PROFILE_INDEX: &str = "profile/index.json";

/// Who the commits in a `.github` repository are made by.
#[derive(Debug, Clone)]
pub struct Author {
    pub name: String,
    pub email: String,
}

impl Author {
    fn json(&self) -> Value {
        json!({"name": self.name, "email": self.email})
    }
}

/// One output and where it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// The outputs of an organisation: the profile block and `index.json`, in one commit of its
    /// `.github` repository.
    Organisation {
        organisation: String,
        repository: String,
        branch: String,
        block: String,
        index: String,
    },
    /// The `Relations` page of the wiki of a repository.
    Page { repository: String, text: String },
}

impl Item {
    /// The names under which what was written is kept in the `applied` directory, with the text.
    fn kept(&self) -> Vec<(String, &str)> {
        match self {
            Item::Organisation {
                organisation,
                block,
                index,
                ..
            } => vec![
                (format!("profile/{organisation}"), block.as_str()),
                (format!("index/{organisation}"), index.as_str()),
            ],
            Item::Page { repository, text } => vec![(format!("page/{repository}"), text.as_str())],
        }
    }

    /// The names of what this output keeps.
    pub fn keys(&self) -> Vec<String> {
        self.kept().into_iter().map(|(key, _)| key).collect()
    }
}

/// What a run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub written: Vec<String>,
    /// Outputs that were already there (this installation wrote them, or the forge holds them).
    pub unchanged: usize,
    /// Outputs that have no place to go, with the reason.
    pub skipped: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
    /// Outputs that differ from the forge and did not fit the write budget; the next run offers
    /// them again. With the earliest time (Unix seconds) at which one of them fits.
    pub deferred: Vec<String>,
    pub next_slot: Option<u64>,
}

// ---------------------------------------------------------------------- the items

/// The public outputs and where each goes. An organisation without a usable `.github` repository
/// and a repository without a wiki are skipped with the reason, not an error. The `Relations` wiki
/// pages are outputs only when `pages` asks for them: every one of them is a repository's own
/// write, so their number grows with the forge and not with the organisations.
pub fn items(
    rendered: &Rendered,
    graph: &Graph,
    wanted: &dyn Fn(&str) -> bool,
    pages: bool,
) -> (Vec<Item>, Vec<(String, String)>) {
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    for (org, outputs) in &rendered.organisations {
        if !wanted(org) {
            continue;
        }
        let health = format!("{org}/.github");
        let Some(repo) = graph.repositories.get(&health) else {
            skipped.push((org.clone(), "no .github repository".to_owned()));
            continue;
        };
        let why = if repo.empty {
            Some("its .github repository is empty")
        } else if repo.closed {
            Some("its .github repository is closed")
        } else if repo.archived {
            Some("its .github repository is archived")
        } else {
            None
        };
        if let Some(why) = why {
            skipped.push((org.clone(), why.to_owned()));
            continue;
        }
        items.push(Item::Organisation {
            organisation: org.clone(),
            repository: health,
            branch: repo.default_branch.clone(),
            block: outputs.profile.text.clone(),
            index: outputs.index.text.clone(),
        });
    }
    for (id, page) in rendered.pages.iter().filter(|_| pages) {
        let org = id.split('/').next().unwrap_or("");
        if !wanted(org) {
            continue;
        }
        match graph.repositories.get(id) {
            Some(repo) if repo.archived => {
                skipped.push((id.clone(), "the repository is archived".to_owned()));
            }
            Some(repo) if repo.wiki => items.push(Item::Page {
                repository: id.clone(),
                text: page.text.clone(),
            }),
            _ => skipped.push((id.clone(), "its wiki is off".to_owned())),
        }
    }
    (items, skipped)
}

// ------------------------------------------------------------------------- applied

/// What this installation wrote last, one file per output.
pub struct Applied {
    dir: PathBuf,
}

impl Applied {
    pub fn open(state: &Path) -> Applied {
        Applied {
            dir: state.join("applied"),
        }
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        let mut path = self.dir.clone();
        for part in key.split('/') {
            component(part)?;
            path.push(part);
        }
        Ok(path)
    }

    /// Whether this installation has written (or confirmed) the output before.
    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn get(&self, key: &str) -> Option<String> {
        fs::read_to_string(self.path(key).ok()?).ok()
    }

    pub(super) fn put(&self, key: &str, text: &str) -> Result<()> {
        let path = self.path(key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, text)?;
        Ok(())
    }
}

// ------------------------------------------------------------------------ requests

pub fn encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(ALPHABET[((group >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The transport refused or broke: no output after it can be written either.
#[derive(Debug)]
struct Fatal(String);

impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Fatal {}

fn send(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    method: &'static str,
    path: String,
    body: Option<Value>,
) -> Result<Response> {
    io.send(Request {
        endpoint: endpoint.clone(),
        auth: Auth::Token,
        method,
        path,
        body,
        scope: format!("{}/api", endpoint.origin),
        creation: false,
    })
    .map_err(|error| Fatal(error.to_string()).into())
}

/// A branch name the contents API is asked about: letters, digits and `._-/`, no `..`.
fn branch_ok(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.contains("..")
        && !branch.starts_with('/')
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}

/// What the forge holds at a place: its text and, for a file, the blob id to replace.
struct Held {
    text: String,
    sha: Option<String>,
}

fn held_file(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    repository: &str,
    branch: &str,
    path: &str,
) -> Result<Option<Held>> {
    let reply = send(
        io,
        endpoint,
        "GET",
        format!("/api/v1/repos/{repository}/contents/{path}?ref={branch}"),
        None,
    )?;
    match reply.status {
        404 => Ok(None),
        200 => {
            let sha = reply.body["sha"]
                .as_str()
                .ok_or("A file without a blob id")?;
            let bytes = base64(
                reply.body["content"]
                    .as_str()
                    .ok_or("A file without content")?,
            )
            .ok_or("A file that is not base64")?;
            Ok(Some(Held {
                text: text(bytes),
                sha: Some(sha.to_owned()),
            }))
        }
        other => Err(format!("Forgejo answered {other} for a file of {repository}").into()),
    }
}

fn held_page(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    repository: &str,
) -> Result<Option<Held>> {
    let reply = send(
        io,
        endpoint,
        "GET",
        format!("/api/v1/repos/{repository}/wiki/page/{PAGE}"),
        None,
    )?;
    match reply.status {
        404 => Ok(None),
        200 => {
            let bytes = base64(
                reply.body["content_base64"]
                    .as_str()
                    .ok_or("A wiki page without content")?,
            )
            .ok_or("A wiki page that is not base64")?;
            Ok(Some(Held {
                text: text(bytes),
                sha: None,
            }))
        }
        other => Err(format!("Forgejo answered {other} for the wiki of {repository}").into()),
    }
}

fn write_page(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    repository: &str,
    exists: bool,
    content: &str,
) -> Result<()> {
    let body = json!({
        "title": PAGE,
        "content_base64": encode(content.as_bytes()),
        "message": "Update the generated relations",
    });
    let reply = if exists {
        send(
            io,
            endpoint,
            "PATCH",
            format!("/api/v1/repos/{repository}/wiki/page/{PAGE}"),
            Some(body),
        )?
    } else {
        send(
            io,
            endpoint,
            "POST",
            format!("/api/v1/repos/{repository}/wiki/new"),
            Some(body),
        )?
    };
    expect(reply, if exists { &[200] } else { &[201] }).map(|_| ())
}

// -------------------------------------------------------------------------- apply

/// The outcome of one output.
enum Done {
    Written,
    Same,
    Skipped(String),
    /// Not within the write budget now; fits at this time.
    Deferred(u64),
}

/// The write budget's answer for one write: record it and go, or the time it fits.
fn permit(pace: &mut Pace, repository: &str) -> Result<Option<u64>> {
    let org = repository.split('/').next().unwrap_or(repository);
    match pace.verdict(org, repository) {
        Verdict::Go => {
            pace.record(org, repository)?;
            Ok(None)
        }
        Verdict::Later(at) => Ok(Some(at)),
    }
}

/// What of an organisation's two files differs from the forge, written as ONE commit.
fn organisation(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    author: &Author,
    (repository, branch): (&str, &str),
    (block, index): (&str, &str),
    pace: &mut Pace,
) -> Result<Done> {
    if !branch_ok(branch) {
        return Ok(Done::Skipped("an unsupported branch name".to_owned()));
    }
    let readme = held_file(io, endpoint, repository, branch, PROFILE_README)?;
    let json = held_file(io, endpoint, repository, branch, PROFILE_INDEX)?;
    let current = readme.as_ref().map_or("", |h| h.text.as_str());
    let wanted = apply_block(current, block)?;
    let mut files = Vec::new();
    for (path, held, content) in [
        (PROFILE_README, &readme, wanted.as_str()),
        (PROFILE_INDEX, &json, index),
    ] {
        if held.as_ref().is_some_and(|h| h.text == content) {
            continue;
        }
        let mut file = json!({
            "path": path,
            "content": encode(content.as_bytes()),
            "operation": if held.is_some() { "update" } else { "create" },
        });
        if let Some(sha) = held.as_ref().and_then(|h| h.sha.as_ref()) {
            file["sha"] = json!(sha);
        }
        files.push(file);
    }
    if files.is_empty() {
        return Ok(Done::Same);
    }
    if let Some(at) = permit(pace, repository)? {
        return Ok(Done::Deferred(at));
    }
    let reply = send(
        io,
        endpoint,
        "POST",
        format!("/api/v1/repos/{repository}/contents"),
        Some(json!({
            "message": "Update the generated relations",
            "branch": branch,
            "author": author.json(),
            "committer": author.json(),
            "files": files,
        })),
    )?;
    expect(reply, &[201])?;
    Ok(Done::Written)
}

fn page(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    repository: &str,
    text: &str,
    pace: &mut Pace,
) -> Result<Done> {
    let held = held_page(io, endpoint, repository)?;
    match &held {
        Some(h) if h.text == text => return Ok(Done::Same),
        Some(h) if !is_generated_page(&h.text) => {
            return Ok(Done::Skipped(
                "a Relations page that is not generated is there".to_owned(),
            ))
        }
        _ => {}
    }
    if let Some(at) = permit(pace, repository)? {
        return Ok(Done::Deferred(at));
    }
    write_page(io, endpoint, repository, held.is_some(), text)?;
    Ok(Done::Written)
}

fn one(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    author: &Author,
    item: &Item,
    pace: &mut Pace,
) -> Result<Done> {
    match item {
        Item::Organisation {
            repository,
            branch,
            block,
            index,
            ..
        } => organisation(
            io,
            endpoint,
            author,
            (repository, branch),
            (block, index),
            pace,
        ),
        Item::Page { repository, text } => page(io, endpoint, repository, text, pace),
    }
}

/// The items in the order they are offered to the write budget: one organisation after the other,
/// the organisation's own commit first, so that a budget that runs out leaves every organisation
/// with its profile before any organisation has all its pages.
fn interleaved(items: &[Item]) -> Vec<&Item> {
    let mut by_org: BTreeMap<&str, VecDeque<&Item>> = BTreeMap::new();
    for item in items {
        let org = match item {
            Item::Organisation { organisation, .. } => organisation.as_str(),
            Item::Page { repository, .. } => repository.split('/').next().unwrap_or(""),
        };
        let queue = by_org.entry(org).or_default();
        if matches!(item, Item::Organisation { .. }) {
            queue.push_front(item);
        } else {
            queue.push_back(item);
        }
    }
    let mut out = Vec::with_capacity(items.len());
    while by_org.values().any(|q| !q.is_empty()) {
        for queue in by_org.values_mut() {
            if let Some(item) = queue.pop_front() {
                out.push(item);
            }
        }
    }
    out
}

/// Write every output that differs from what was written last and from what the forge holds, as
/// far as the write budget allows (`pace`). A refusal of the transport (a rate window, an uncertain
/// earlier write) ends the run with an error; anything else that goes wrong is that output's
/// failure and the run goes on.
pub fn apply(
    io: &mut dyn Transport,
    endpoint: &Endpoint,
    applied: &Applied,
    author: &Author,
    items: &[Item],
    pace: &mut Pace,
) -> Result<Report> {
    let mut report = Report::default();
    for item in interleaved(items) {
        let kept = item.kept();
        let name = kept[0].0.clone();
        if kept
            .iter()
            .all(|(key, text)| applied.get(key).as_deref() == Some(text))
        {
            report.unchanged += 1;
            continue;
        }
        let remember = |applied: &Applied| -> Result<()> {
            kept.iter()
                .try_for_each(|(key, text)| applied.put(key, text))
        };
        match one(io, endpoint, author, item, pace) {
            Ok(Done::Written) => {
                remember(applied)?;
                report.written.push(name);
            }
            Ok(Done::Same) => {
                remember(applied)?;
                report.unchanged += 1;
            }
            Ok(Done::Skipped(why)) => report.skipped.push((name, why)),
            Ok(Done::Deferred(at)) => {
                report.next_slot = Some(report.next_slot.map_or(at, |first| first.min(at)));
                report.deferred.push(name);
            }
            // a refusal of the transport stops everything; a reply that is not expected fails the item
            Err(error) if error.downcast_ref::<Fatal>().is_some() => return Err(error),
            Err(error) => report.failed.push((name, error.to_string())),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cfrg::relations::render::{BLOCK_BEGIN, BLOCK_END, PAGE_HEADER};
    use std::collections::BTreeMap;

    /// A scripted forge: replies by "METHOD path"; every request is recorded.
    #[derive(Default)]
    struct Fake {
        replies: BTreeMap<String, (u16, Value)>,
        seen: Vec<(String, String, Option<Value>)>,
    }

    impl Fake {
        fn reply(&mut self, call: &str, status: u16, body: Value) {
            self.replies.insert(call.to_owned(), (status, body));
        }
        fn writes(&self) -> Vec<&(String, String, Option<Value>)> {
            self.seen.iter().filter(|(m, _, _)| m != "GET").collect()
        }
    }

    impl Transport for Fake {
        fn send(&mut self, request: Request) -> Result<Response> {
            let call = format!("{} {}", request.method, request.path);
            self.seen
                .push((request.method.to_owned(), request.path, request.body));
            let (status, body) = self
                .replies
                .get(&call)
                .cloned()
                .unwrap_or((404, Value::Null));
            Ok(Response { status, body })
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint {
            origin: "https://forge.example".into(),
            token_env: "TOKEN".into(),
        }
    }

    fn author() -> Author {
        Author {
            name: "A Name".into(),
            email: "a@example.invalid".into(),
        }
    }

    fn block(body: &str) -> String {
        format!("{BLOCK_BEGIN}\n{body}\n{BLOCK_END}\n")
    }

    fn file(text: &str, sha: &str) -> Value {
        json!({"sha": sha, "content": encode(text.as_bytes())})
    }

    /// A budget nothing can exhaust.
    fn free() -> Pace {
        Pace::in_memory(
            super::super::pace::Bounds {
                per_hour: u64::MAX,
                per_day: u64::MAX,
                per_org_hour: u64::MAX,
                repository_gap: 0,
            },
            Box::new(|| 0),
        )
    }

    fn state() -> (tempfile::TempDir, Applied) {
        let dir = tempfile::tempdir().unwrap();
        let applied = Applied::open(dir.path());
        (dir, applied)
    }

    fn organisation_item(org: &str, block: &str, index: &str) -> Item {
        Item::Organisation {
            organisation: org.into(),
            repository: format!("{org}/.github"),
            branch: "main".into(),
            block: block.into(),
            index: index.into(),
        }
    }

    fn page_item(repository: &str, text: &str) -> Item {
        Item::Page {
            repository: repository.into(),
            text: text.into(),
        }
    }

    const README: &str = "GET /api/v1/repos/o/.github/contents/profile/README.md?ref=main";
    const INDEX: &str = "GET /api/v1/repos/o/.github/contents/profile/index.json?ref=main";
    const COMMIT: &str = "POST /api/v1/repos/o/.github/contents";

    fn decoded(file: &Value) -> String {
        text(base64(file["content"].as_str().unwrap()).unwrap())
    }

    #[test]
    fn base64_round_trips_every_length() {
        for bytes in [
            &b""[..],
            b"a",
            b"ab",
            b"abc",
            b"abcd",
            "m\u{e4}il \u{2192} ok".as_bytes(),
        ] {
            assert_eq!(base64(&encode(bytes)).unwrap(), bytes);
        }
        assert_eq!(encode(b"flock"), "Zmxv".to_owned() + "Y2s=");
    }

    #[test]
    fn a_new_profile_and_index_are_one_commit_of_two_created_files() {
        let (_dir, applied) = state();
        let mut forge = Fake::default();
        forge.reply(COMMIT, 201, json!({}));
        let item = organisation_item("o", &block("rows"), "{}\n");
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &[item],
            &mut free(),
        )
        .unwrap();
        assert_eq!(report.written, ["profile/o"]);
        let writes = forge.writes();
        assert_eq!(writes.len(), 1, "one commit, not one per file");
        let body = writes[0].2.as_ref().unwrap();
        assert_eq!(body["branch"], "main");
        assert_eq!(body["author"]["name"], "A Name");
        assert_eq!(body["committer"]["email"], "a@example.invalid");
        let files = body["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert!(files
            .iter()
            .all(|f| f["operation"] == "create" && f.get("sha").is_none()));
        assert_eq!(files[0]["path"], "profile/README.md");
        assert_eq!(decoded(&files[0]), block("rows"));
        assert_eq!(files[1]["path"], "profile/index.json");
    }

    #[test]
    fn an_existing_profile_keeps_everything_outside_the_markers_and_only_changed_files_are_in_the_commit(
    ) {
        let (_dir, applied) = state();
        let mut forge = Fake::default();
        let held = format!("# Our work\n\nHand text.\n\n{}\nTail.\n", block("old rows"));
        forge.reply(README, 200, file(&held, "abc123"));
        forge.reply(INDEX, 200, file("{}\n", "def456"));
        forge.reply(COMMIT, 201, json!({}));
        let item = organisation_item("o", &block("new rows"), "{}\n");
        apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &[item],
            &mut free(),
        )
        .unwrap();
        let writes = forge.writes();
        let files = writes[0].2.as_ref().unwrap()["files"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(files.len(), 1, "the index is the same and stays out");
        assert_eq!(files[0]["operation"], "update");
        assert_eq!(files[0]["sha"], "abc123");
        assert_eq!(
            decoded(&files[0]),
            format!("# Our work\n\nHand text.\n\n{}\nTail.\n", block("new rows"))
        );
    }

    #[test]
    fn what_the_forge_already_holds_is_not_written_and_not_asked_for_twice() {
        let (_dir, applied) = state();
        let mut forge = Fake::default();
        let item = organisation_item("o", &block("rows"), "{}\n");
        forge.reply(README, 200, file(&block("rows"), "s1"));
        forge.reply(INDEX, 200, file("{}\n", "s2"));
        let first = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            std::slice::from_ref(&item),
            &mut free(),
        )
        .unwrap();
        assert_eq!((first.unchanged, first.written.len()), (1, 0));
        assert!(forge.writes().is_empty());
        let asked = forge.seen.len();
        // the second run knows it confirmed this text and asks nothing
        let second = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &[item],
            &mut free(),
        )
        .unwrap();
        assert_eq!(second.unchanged, 1);
        assert_eq!(forge.seen.len(), asked);
        // a changed output is asked about again
        let changed = organisation_item("o", &block("other rows"), "{}\n");
        forge.reply(COMMIT, 201, json!({}));
        let third = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &[changed],
            &mut free(),
        )
        .unwrap();
        assert_eq!(third.written, ["profile/o"]);
    }

    #[test]
    fn a_wiki_page_is_created_replaced_when_generated_and_left_when_it_is_somebody_elses() {
        let (_dir, applied) = state();
        let mut forge = Fake::default();
        let generated = format!("{PAGE_HEADER}\n\n# Relations\n");
        // absent: created
        forge.reply("POST /api/v1/repos/o/new/wiki/new", 201, json!({}));
        // generated earlier: replaced
        forge.reply(
            "GET /api/v1/repos/o/old/wiki/page/Relations",
            200,
            json!({"content_base64": encode(format!("{PAGE_HEADER}\n\nstale\n").as_bytes())}),
        );
        forge.reply(
            "PATCH /api/v1/repos/o/old/wiki/page/Relations",
            200,
            json!({}),
        );
        // written by a person: left alone
        forge.reply(
            "GET /api/v1/repos/o/hand/wiki/page/Relations",
            200,
            json!({"content_base64": encode(b"# Our own notes\n")}),
        );
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &[
                page_item("o/new", &generated),
                page_item("o/old", &generated),
                page_item("o/hand", &generated),
            ],
            &mut free(),
        )
        .unwrap();
        assert_eq!(report.written, ["page/o/new", "page/o/old"]);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].0, "page/o/hand");
        let kinds: Vec<&str> = forge.writes().iter().map(|w| w.0.as_str()).collect();
        assert_eq!(kinds, ["POST", "PATCH"]);
        assert_eq!(forge.writes()[0].2.as_ref().unwrap()["title"], "Relations");
    }

    #[test]
    fn a_broken_profile_or_an_unexpected_reply_fails_that_output_and_the_run_goes_on() {
        let (_dir, applied) = state();
        let mut forge = Fake::default();
        // markers that do not pair: never overwritten
        let broken = format!("{BLOCK_BEGIN}\nno end\n");
        forge.reply(README, 200, file(&broken, "s"));
        forge.reply(
            "GET /api/v1/repos/p/.github/contents/profile/README.md?ref=main",
            500,
            json!({}),
        );
        forge.reply("POST /api/v1/repos/q/.github/contents", 201, json!({}));
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &[
                organisation_item("o", &block("rows"), "{}\n"),
                organisation_item("p", &block("rows"), "{}\n"),
                organisation_item("q", &block("rows"), "{}\n"),
            ],
            &mut free(),
        )
        .unwrap();
        assert_eq!(report.failed.len(), 2);
        assert_eq!(report.written, ["profile/q"]);
        assert_eq!(forge.writes().len(), 1);
    }

    #[test]
    fn a_refusal_of_the_transport_ends_the_run() {
        struct Refuses;
        impl Transport for Refuses {
            fn send(&mut self, _: Request) -> Result<Response> {
                Err("Native API HTTP 429; stopped without retry".into())
            }
        }
        let (_dir, applied) = state();
        let items = [page_item("o/a", "text"), page_item("o/b", "text")];
        let error = apply(
            &mut Refuses,
            &endpoint(),
            &applied,
            &author(),
            &items,
            &mut free(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("429"));
        assert!(!applied.has("page/o/a"));
    }

    #[test]
    fn the_applied_directory_refuses_a_key_that_leaves_it() {
        let (_dir, applied) = state();
        assert!(applied.path("page/o/..").is_err());
        assert!(applied.path("page/o/ok").is_ok());
        assert!(applied.put("../x", "t").is_err());
    }
    // ------------------------------------------------------------------ the write budget

    use super::super::pace::Bounds;
    use std::{cell::Cell, rc::Rc};

    const HOUR: u64 = 3600;

    /// `orgs` organisations with a profile and `pages` pages each, every one different from the
    /// (empty) forge.
    fn many(orgs: &[&str], pages: usize) -> (Fake, Vec<Item>) {
        let mut forge = Fake::default();
        let mut items = Vec::new();
        for org in orgs {
            forge.reply(
                &format!("POST /api/v1/repos/{org}/.github/contents"),
                201,
                Value::Null,
            );
            items.push(organisation_item(org, &block("x"), "{}"));
            for n in 0..pages {
                let repository = format!("{org}/r{n}");
                forge.reply(
                    &format!("POST /api/v1/repos/{repository}/wiki/new"),
                    201,
                    Value::Null,
                );
                items.push(page_item(&repository, &format!("page {repository}")));
            }
        }
        (forge, items)
    }

    /// Whether the writes in the ledger obey the bounds in every window that starts at a write.
    fn obeys(writes: &[(u64, String, String)], bounds: &Bounds) -> std::result::Result<(), String> {
        for (at, org, repository) in writes {
            let within = |span: u64, same: &dyn Fn(&(u64, String, String)) -> bool| {
                writes
                    .iter()
                    .filter(|w| w.0 <= *at && w.0 + span > *at && same(w))
                    .count() as u64
            };
            let (hour, day, org_hour) = (
                within(HOUR, &|_| true),
                within(24 * HOUR, &|_| true),
                within(HOUR, &|w| &w.1 == org),
            );
            if hour > bounds.per_hour || day > bounds.per_day || org_hour > bounds.per_org_hour {
                return Err(format!(
                    "at {at}: {hour} in the hour, {org_hour} for {org} in the hour, {day} in the day"
                ));
            }
            let again = writes
                .iter()
                .filter(|w| &w.2 == repository && w.0 < *at && w.0 + bounds.repository_gap > *at)
                .count();
            if again > 0 {
                return Err(format!("{repository} written twice inside the gap"));
            }
        }
        Ok(())
    }

    fn bounds() -> Bounds {
        Bounds {
            per_hour: 12,
            per_day: 60,
            per_org_hour: 6,
            repository_gap: 600,
        }
    }

    #[test]
    fn many_differing_outputs_reach_the_forge_over_hours_and_every_write_obeys_the_bounds() {
        let (mut forge, items) = many(&["a", "b", "c"], 12);
        assert_eq!(items.len(), 39);
        let (_dir, applied) = state();
        let now = Rc::new(Cell::new(1_000_000));
        let clock = Rc::clone(&now);
        let mut pace = Pace::in_memory(bounds(), Box::new(move || clock.get()));
        let mut per_run = Vec::new();
        for _ in 0..10 {
            let report = apply(
                &mut forge,
                &endpoint(),
                &applied,
                &author(),
                &items,
                &mut pace,
            )
            .unwrap();
            per_run.push(report.written.len());
            if report.deferred.is_empty() {
                assert_eq!(report.next_slot, None);
                break;
            }
            // the report names when one more write fits: an hour after the first of this run
            assert_eq!(report.next_slot, Some(now.get() + HOUR));
            now.set(now.get() + HOUR);
        }
        // twelve an hour, three organisations served alike, then the rest: nothing is lost
        assert_eq!(per_run, [12, 12, 12, 3]);
        assert_eq!(forge.writes().len(), 39);
        obeys(&pace.writes(), &bounds()).unwrap();
        // the first run gave every organisation its profile and the same number of pages
        let first: Vec<_> = forge.writes().into_iter().take(12).collect();
        for org in ["a", "b", "c"] {
            assert!(
                first
                    .iter()
                    .any(|w| w.1 == format!("/api/v1/repos/{org}/.github/contents")),
                "{org} has its profile in the first run"
            );
            assert_eq!(
                first
                    .iter()
                    .filter(|w| w.1.starts_with(&format!("/api/v1/repos/{org}/")))
                    .count(),
                4
            );
        }
    }

    #[test]
    fn the_daily_bound_holds_and_the_rest_waits_for_the_next_day() {
        let (mut forge, items) = many(&["a", "b", "c"], 12);
        let (_dir, applied) = state();
        let now = Rc::new(Cell::new(5_000_000));
        let clock = Rc::clone(&now);
        let bounds = Bounds {
            per_day: 20,
            ..bounds()
        };
        let mut pace = Pace::in_memory(bounds.clone(), Box::new(move || clock.get()));
        let start = now.get();
        let mut written = 0;
        for hour in 0..4 {
            now.set(start + hour * HOUR);
            written += apply(
                &mut forge,
                &endpoint(),
                &applied,
                &author(),
                &items,
                &mut pace,
            )
            .unwrap()
            .written
            .len();
        }
        assert_eq!(written, 20, "four hours of twelve, but twenty in the day");
        // the day's first write leaves the window a day after it was made
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &items,
            &mut pace,
        )
        .unwrap();
        assert!(report.written.is_empty());
        assert_eq!(report.next_slot, Some(start + 24 * HOUR));
        now.set(start + 24 * HOUR);
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &items,
            &mut pace,
        )
        .unwrap();
        assert!(!report.written.is_empty());
        obeys(&pace.writes(), &bounds).unwrap();
    }

    #[test]
    fn a_repository_is_not_written_twice_inside_the_gap() {
        let (mut forge, items) = many(&["a"], 0);
        let (_dir, applied) = state();
        let now = Rc::new(Cell::new(100));
        let clock = Rc::clone(&now);
        let mut pace = Pace::in_memory(bounds(), Box::new(move || clock.get()));
        assert_eq!(
            apply(
                &mut forge,
                &endpoint(),
                &applied,
                &author(),
                &items,
                &mut pace
            )
            .unwrap()
            .written,
            ["profile/a"]
        );
        // the organisation's outputs change at once again
        let changed = vec![organisation_item("a", &block("y"), "{}")];
        now.set(300);
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &changed,
            &mut pace,
        )
        .unwrap();
        assert_eq!((report.written.len(), report.deferred.len()), (0, 1));
        assert_eq!(report.next_slot, Some(700));
        now.set(700);
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &changed,
            &mut pace,
        )
        .unwrap();
        assert_eq!(report.written, ["profile/a"]);
    }

    #[test]
    fn what_was_deferred_is_never_marked_as_written() {
        let (mut forge, items) = many(&["a"], 8);
        let (dir, applied) = state();
        let mut pace = Pace::in_memory(
            Bounds {
                per_org_hour: 3,
                ..bounds()
            },
            Box::new(|| 10),
        );
        let report = apply(
            &mut forge,
            &endpoint(),
            &applied,
            &author(),
            &items,
            &mut pace,
        )
        .unwrap();
        assert_eq!((report.written.len(), report.deferred.len()), (3, 6));
        let kept = fs::read_dir(dir.path().join("applied"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(kept, 3, "only the profile and two pages are on record");
    }
}
