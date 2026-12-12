//! `cfrg rename`: the deterministic text side of renaming repositories. No network, no model, no heuristics beyond the rules below.
//!
//! * `map` turns a list of the repositories on a forge into a rename map (`org/old<TAB>org/new`), for example "drop the suffix
//!   `-corbet-ch` from every `nix*` name". The map is generated from the list, never typed, and refuses a name that would collide.
//! * `tree` rewrites, in one or more git checkouts, every reference to a name in the map. A dry run unless `--apply` is given.
//!   `--check` exits 1 while a rewrite is still due (the cheap check that fails when an old name reappears).
//!
//! What counts as a reference to `old` in `org/old`: the name stands alone (no letter, digit, `_` or `-` before it, no letter,
//! digit or `_` after it, and no `-` followed by a letter or digit, so `x-corbet-ch-v3` is another repository), and it is either
//! bare or preceded by `<org>/`. A name preceded by any other `<path>/` (another owner, a local directory) is kept and listed.
//! `flake.lock` is rewritten only on its `"url"` lines and the result is proven to differ from the original in nothing but
//! `url` strings (revisions and hashes are never touched). Files that are not UTF-8 text, symbolic links, generated trees
//! (`gitops/rendered/`), history folders (any directory named `done` or `archive`) and every `--exclude` prefix are skipped.
use cfrg::Result;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Args)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Generate the rename map from a list of repositories (stdout: `org/old<TAB>org/new`, sorted).
    Map {
        /// The list: one `org/name` per line, or a forge snapshot (tab separated, `org` then `name`); `-` reads standard input.
        #[arg(long)]
        list: PathBuf,
        /// Rename only names that end with this and drop it (`-corbet-ch`).
        #[arg(long, allow_hyphen_values = true)]
        strip_suffix: String,
        /// Rename only names that start with this (`nix`).
        #[arg(long, default_value = "")]
        name_prefix: String,
        /// Rename only repositories of these organisations (repeatable); default every organisation in the list.
        #[arg(long = "org")]
        orgs: Vec<String>,
    },
    /// Rewrite the references in checkouts. A dry run unless `--apply` is given.
    Tree {
        /// The rename map (`org/old<TAB>org/new`, `#` comments).
        #[arg(long)]
        map: PathBuf,
        /// Write the changes. Without it nothing is written.
        #[arg(long)]
        apply: bool,
        /// Exit 1 while any rewrite is still due (nothing is written).
        #[arg(long, conflicts_with = "apply")]
        check: bool,
        /// Skip files below this path prefix (repeatable); `gitops/rendered/` and history folders are always skipped.
        #[arg(long = "exclude")]
        excludes: Vec<String>,
        /// Allow `--apply` in a checkout with uncommitted changes (default: refused, so a patch is only the rename).
        #[arg(long)]
        allow_dirty: bool,
        /// Print every rewritten line as `file:line: - old` / `+ new` on standard error.
        #[arg(long)]
        show: bool,
        /// Git checkouts (tracked files only).
        #[arg(required = true)]
        checkouts: Vec<PathBuf>,
    },
}

fn failure(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    std::io::Error::other(message.into()).into()
}

pub fn run(options: Options) -> Result<()> {
    match options.action {
        Action::Map {
            list,
            strip_suffix,
            name_prefix,
            orgs,
        } => {
            let text = if list == Path::new("-") {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text)?;
                text
            } else {
                fs::read_to_string(&list)?
            };
            let map = generate_map(&text, &strip_suffix, &name_prefix, &orgs)?;
            for (old, new) in &map {
                println!("{old}\t{new}");
            }
        }
        Action::Tree {
            map,
            apply,
            check,
            excludes,
            allow_dirty,
            show,
            checkouts,
        } => {
            let map = parse_map(&fs::read_to_string(&map)?)?;
            let mut reports = Vec::new();
            let mut due = 0usize;
            for checkout in &checkouts {
                let report = tree(checkout, &map, apply, allow_dirty, &excludes, show)?;
                due += report.replacements;
                reports.push(report.json);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "mode": if apply { "apply" } else { "dry-run" },
                    "replacements": due,
                    "checkouts": reports,
                }))?
            );
            if check && due > 0 {
                return Err(failure(format!(
                    "{due} reference(s) to a renamed repository remain"
                )));
            }
        }
    }
    Ok(())
}

// ---- the map ----

/// A valid repository or organisation part, as the forge allows it.
fn plain(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn split_full(name: &str) -> Result<(&str, &str)> {
    match name.split_once('/') {
        Some((org, repo)) if plain(org) && plain(repo) => Ok((org, repo)),
        _ => Err(failure(format!("not an org/repo name: {name:?}"))),
    }
}

/// Rows of a list: `org/name` lines or forge snapshot rows (`org<TAB>name<TAB>...`); comments and the header are skipped.
fn list_names(text: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let first = fields.next().unwrap_or_default();
        let full = if first.contains('/') {
            first.to_string()
        } else if let Some(second) = fields.next() {
            if first == "org" && second == "name" {
                continue;
            }
            format!("{first}/{second}")
        } else {
            return Err(failure(format!("cannot read the list row {line:?}")));
        };
        split_full(&full)?;
        names.push(full);
    }
    Ok(names)
}

/// The rename map of a list: names with the prefix and the suffix lose the suffix. Refuses a collision with any listed name.
pub fn generate_map(
    list: &str,
    suffix: &str,
    prefix: &str,
    orgs: &[String],
) -> Result<BTreeMap<String, String>> {
    if suffix.is_empty() {
        return Err(failure("--strip-suffix must not be empty"));
    }
    let names = list_names(list)?;
    let existing: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let mut map = BTreeMap::new();
    let mut taken = BTreeSet::new();
    let mut problems = Vec::new();
    for full in &names {
        let (org, repo) = split_full(full)?;
        if !orgs.is_empty() && !orgs.iter().any(|o| o == org) {
            continue;
        }
        let Some(short) = repo.strip_suffix(suffix) else {
            continue;
        };
        if !repo.starts_with(prefix) || short.len() <= prefix.len() {
            continue;
        }
        let new = format!("{org}/{short}");
        if existing.contains(new.as_str()) {
            problems.push(format!("{new} exists already (from {full})"));
        } else if !taken.insert(new.clone()) {
            problems.push(format!("{new} would be made twice"));
        } else {
            map.insert(full.clone(), new);
        }
    }
    if problems.is_empty() {
        Ok(map)
    } else {
        Err(failure(problems.join("; ")))
    }
}

/// The rename map file: `org/old<TAB>org/new` per line. Both sides in one organisation, no repeated old name, and no name that is
/// both an old and a new one.
pub fn parse_map(text: &str) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    let mut bare: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (old, new) = line
            .split_once('\t')
            .ok_or_else(|| failure(format!("map row without a tab: {line:?}")))?;
        let (old_org, old_repo) = split_full(old.trim())?;
        let (new_org, new_repo) = split_full(new.trim())?;
        if old_org != new_org {
            return Err(failure(format!("{old}: a rename keeps the organisation")));
        }
        if old_repo == new_repo {
            return Err(failure(format!("{old}: old and new name are the same")));
        }
        if let Some(other) = bare.insert(old_repo.to_string(), new_repo.to_string()) {
            if other != new_repo {
                return Err(failure(format!(
                    "{old_repo} is renamed to two different names"
                )));
            }
        }
        map.insert(old.trim().to_string(), new.trim().to_string());
    }
    for new in map.values() {
        if map.contains_key(new) {
            return Err(failure(format!("{new} is both a new and an old name")));
        }
    }
    Ok(map)
}

// ---- the rewrite ----

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// One reference found in a text.
#[derive(Debug, PartialEq, Eq)]
pub struct Hit {
    /// 1-based line.
    pub line: usize,
    pub old: String,
    pub new: String,
    /// `None`: rewritten; `Some(reason)`: kept.
    pub kept: Option<&'static str>,
    start: usize,
    end: usize,
}

/// Every reference to a name of the map in `text`. `names`: old bare name to (organisation, new bare name).
pub fn find(text: &str, names: &BTreeMap<String, (String, String)>) -> Vec<Hit> {
    let mut hits = Vec::new();
    for (old, (org, new)) in names {
        for (start, _) in text.match_indices(old.as_str()) {
            let end = start + old.len();
            let before = text[..start].chars().next_back();
            if before.is_some_and(|c| name_char(c) || c == '-') {
                continue;
            }
            let mut after = text[end..].chars();
            match after.next() {
                Some(c) if name_char(c) => continue,
                Some('-') if after.next().is_some_and(name_char) => continue,
                _ => {}
            }
            let kept = if before == Some('/') {
                let head = &text[..start - 1];
                let run = head
                    .rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
                    .next()
                    .unwrap_or_default();
                if run.is_empty() || run == org {
                    None
                } else {
                    Some("another owner or a local path")
                }
            } else {
                None
            };
            hits.push(Hit {
                line: text[..start].bytes().filter(|b| *b == b'\n').count() + 1,
                old: old.clone(),
                new: new.clone(),
                kept,
                start,
                end,
            });
        }
    }
    hits.sort_by_key(|h| h.start);
    hits
}

/// The text with every rewritten hit replaced.
fn substitute(text: &str, hits: &[Hit]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for hit in hits.iter().filter(|h| h.kept.is_none()) {
        out.push_str(&text[at..hit.start]);
        out.push_str(&hit.new);
        at = hit.end;
    }
    out.push_str(&text[at..]);
    out
}

/// `flake.lock`: only the lines that carry a `"url"` are rewritten; every other hit is kept.
fn rewrite_lock(
    text: &str,
    names: &BTreeMap<String, (String, String)>,
) -> Result<(String, Vec<Hit>)> {
    let mut out = String::with_capacity(text.len());
    let mut hits = Vec::new();
    let mut line_no = 0usize;
    for line in text.split_inclusive('\n') {
        line_no += 1;
        let mut found = find(line, names);
        for hit in &mut found {
            hit.line = line_no;
            if !line.trim_start().starts_with("\"url\":") {
                hit.kept = Some("a flake.lock line that is not a url");
            }
        }
        out.push_str(&substitute(line, &found));
        hits.extend(found);
    }
    // The proof: nothing but strings under the key `url` differs.
    let before: Value = serde_json::from_str(text)?;
    let after: Value = serde_json::from_str(&out)?;
    if !same_but_urls(&before, &after, false) {
        return Err(failure(
            "the rewritten flake.lock differs from the original in more than url strings",
        ));
    }
    Ok((out, hits))
}

fn same_but_urls(a: &Value, b: &Value, url: bool) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_but_urls(v, w, k == "url")))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same_but_urls(v, w, false))
        }
        (Value::String(_), Value::String(_)) if url => true,
        _ => a == b,
    }
}

struct TreeReport {
    replacements: usize,
    json: Value,
}

fn git(checkout: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()?;
    if !out.status.success() {
        return Err(failure(format!(
            "git {} failed in {}: {}",
            args.join(" "),
            checkout.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

fn skipped(path: &str, excludes: &[String]) -> bool {
    path.starts_with("gitops/rendered/")
        || excludes.iter().any(|e| path.starts_with(e.as_str()))
        || path
            .split('/')
            .rev()
            .skip(1)
            .any(|part| part == "done" || part == "archive")
}

fn tree(
    checkout: &Path,
    map: &BTreeMap<String, String>,
    apply: bool,
    allow_dirty: bool,
    excludes: &[String],
    show: bool,
) -> Result<TreeReport> {
    let top = String::from_utf8(git(checkout, &["rev-parse", "--show-toplevel"])?)?;
    let top = PathBuf::from(top.trim());
    if apply && !allow_dirty && !git(&top, &["status", "--porcelain"])?.is_empty() {
        return Err(failure(format!(
            "{} has uncommitted changes; commit them first (or --allow-dirty)",
            top.display()
        )));
    }
    let names: BTreeMap<String, (String, String)> = map
        .iter()
        .filter_map(|(old, new)| {
            let (org, old_repo) = old.split_once('/')?;
            let (_, new_repo) = new.split_once('/')?;
            Some((
                old_repo.to_string(),
                (org.to_string(), new_repo.to_string()),
            ))
        })
        .collect();
    let listing = git(&top, &["ls-files", "-z"])?;
    let mut scanned = 0usize;
    let mut replacements = 0usize;
    let mut changed = Vec::new();
    let mut kept = Vec::new();
    let mut skipped_files = 0usize;
    // Every file is read and proven before the first one is written: a failure leaves the checkout as it was.
    let mut pending: Vec<(PathBuf, String)> = Vec::new();
    for raw in listing.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let rel = String::from_utf8_lossy(raw).into_owned();
        if skipped(&rel, excludes) {
            skipped_files += 1;
            continue;
        }
        let path = top.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            skipped_files += 1;
            continue;
        };
        scanned += 1;
        let base = rel.rsplit('/').next().unwrap_or(&rel);
        let (new_text, hits) = if base == "flake.lock" {
            rewrite_lock(&text, &names).map_err(|e| failure(format!("{rel}: {e}")))?
        } else {
            let hits = find(&text, &names);
            (substitute(&text, &hits), hits)
        };
        let done: Vec<&Hit> = hits.iter().filter(|h| h.kept.is_none()).collect();
        for hit in hits.iter().filter(|h| h.kept.is_some()) {
            kept.push(json!({"file": rel, "line": hit.line, "name": hit.old, "reason": hit.kept}));
        }
        if done.is_empty() {
            continue;
        }
        replacements += done.len();
        if show {
            let old_lines: Vec<&str> = text.lines().collect();
            let new_lines: Vec<&str> = new_text.lines().collect();
            let mut shown = BTreeSet::new();
            for hit in &done {
                if shown.insert(hit.line) {
                    eprintln!(
                        "{rel}:{}: - {}",
                        hit.line,
                        old_lines.get(hit.line - 1).unwrap_or(&"")
                    );
                    eprintln!(
                        "{rel}:{}: + {}",
                        hit.line,
                        new_lines.get(hit.line - 1).unwrap_or(&"")
                    );
                }
            }
        }
        changed.push(json!({"file": rel, "replacements": done.len(),
            "lines": done.iter().map(|h| h.line).collect::<BTreeSet<_>>()}));
        pending.push((path, new_text));
    }
    if apply {
        for (path, text) in pending {
            fs::write(path, text)?;
        }
    }
    Ok(TreeReport {
        replacements,
        json: json!({
            "checkout": top,
            "files_scanned": scanned,
            "files_skipped": skipped_files,
            "files_changed": changed.len(),
            "replacements": replacements,
            "changed": changed,
            "kept": kept,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(pairs: &[(&str, &str, &str)]) -> BTreeMap<String, (String, String)> {
        pairs
            .iter()
            .map(|(o, a, b)| (a.to_string(), (o.to_string(), b.to_string())))
            .collect()
    }

    fn one() -> BTreeMap<String, (String, String)> {
        names(&[("corbet-nix", "nixsample-corbet-ch", "nixsample")])
    }

    #[test]
    fn a_name_is_matched_only_where_it_stands_alone() {
        let text = "cnix-corbet-ch nixsample-corbet-ch nixsample-corbet-ch-v3 nixsample-corbet-chx xnixsample-corbet-ch nixsample-corbet-ch.git nixsample-corbet-ch - x";
        let hits = find(text, &one());
        assert_eq!(hits.len(), 3);
        assert_eq!(
            substitute(text, &hits),
            "cnix-corbet-ch nixsample nixsample-corbet-ch-v3 nixsample-corbet-chx xnixsample-corbet-ch nixsample.git nixsample - x"
        );
    }

    #[test]
    fn only_the_own_organisation_or_no_path_is_rewritten() {
        let text = "git+https://forge/corbet-nix/nixsample-corbet-ch.git github:corbet-nix/nixsample-corbet-ch/rev \
                    github:other-owner/nixsample-corbet-ch ~/nix/nixsample-corbet-ch";
        let hits = find(text, &one());
        let kept: Vec<bool> = hits.iter().map(|h| h.kept.is_some()).collect();
        assert_eq!(kept, vec![false, false, true, true]);
        assert_eq!(
            substitute(text, &hits),
            "git+https://forge/corbet-nix/nixsample.git github:corbet-nix/nixsample/rev \
             github:other-owner/nixsample-corbet-ch ~/nix/nixsample-corbet-ch"
        );
    }

    #[test]
    fn a_name_that_is_a_prefix_of_another_does_not_swallow_it() {
        let map = names(&[
            ("o", "nixsample-corbet-ch", "nixsample"),
            ("o", "nixsamples-corbet-ch", "nixsamples"),
        ]);
        let hits = find("o/nixsample-corbet-ch o/nixsamples-corbet-ch", &map);
        assert_eq!(
            substitute("o/nixsample-corbet-ch o/nixsamples-corbet-ch", &hits),
            "o/nixsample o/nixsamples"
        );
    }

    #[test]
    fn the_rewrite_is_idempotent() {
        let text = "corbet-nix/nixsample-corbet-ch";
        let once = substitute(text, &find(text, &one()));
        assert!(find(&once, &one()).is_empty());
    }

    const LOCK: &str = r#"{
  "nodes": {
    "nixsample": {
      "locked": {
        "rev": "0123456789012345678901234567890123456789",
        "type": "git",
        "url": "https://forge/corbet-nix/nixsample-corbet-ch.git"
      },
      "original": {
        "type": "git",
        "url": "https://forge/corbet-nix/nixsample-corbet-ch.git"
      },
      "note": "corbet-nix/nixsample-corbet-ch"
    }
  },
  "version": 7
}
"#;

    #[test]
    fn a_flake_lock_changes_only_on_its_url_lines() {
        let (out, hits) = rewrite_lock(LOCK, &one()).unwrap();
        assert_eq!(hits.iter().filter(|h| h.kept.is_none()).count(), 2);
        assert_eq!(out.matches("corbet-nix/nixsample.git").count(), 2);
        assert!(out.contains(r#""note": "corbet-nix/nixsample-corbet-ch""#));
        assert!(out.contains("0123456789012345678901234567890123456789"));
        assert_eq!(out.lines().count(), LOCK.lines().count());
    }

    #[test]
    fn the_lock_proof_refuses_a_change_outside_the_url_keys() {
        let a: Value = serde_json::from_str(r#"{"a":{"url":"x","rev":"1"}}"#).unwrap();
        let ok: Value = serde_json::from_str(r#"{"a":{"url":"y","rev":"1"}}"#).unwrap();
        let bad: Value = serde_json::from_str(r#"{"a":{"url":"y","rev":"2"}}"#).unwrap();
        assert!(same_but_urls(&a, &ok, false));
        assert!(!same_but_urls(&a, &bad, false));
    }

    #[test]
    fn the_map_drops_the_suffix_and_refuses_a_collision() {
        let list = "org\tname\tprivate\ncorbet-nix\tnixa-corbet-ch\tno\ncorbet-nix\tnixb\tno\ncorbet-nix\tnixc-corbet-ch\tno\n\
                    other\tnixd-corbet-ch\tno\ncorbet-nix\tcnix-corbet-ch\tno\n";
        let map = generate_map(list, "-corbet-ch", "nix", &["corbet-nix".into()]).unwrap();
        assert_eq!(
            map.into_iter().collect::<Vec<_>>(),
            vec![
                ("corbet-nix/nixa-corbet-ch".into(), "corbet-nix/nixa".into()),
                ("corbet-nix/nixc-corbet-ch".into(), "corbet-nix/nixc".into()),
            ]
        );
        let clash = "corbet-nix/nixb-corbet-ch\ncorbet-nix/nixb\n";
        assert!(generate_map(clash, "-corbet-ch", "nix", &[])
            .unwrap_err()
            .to_string()
            .contains("exists already"));
    }

    #[test]
    fn a_map_file_is_validated() {
        assert!(parse_map("# c\no/a-x\to/a\n").is_ok());
        assert!(parse_map("o/a-x\tp/a\n").is_err());
        assert!(parse_map("o/a\to/a\n").is_err());
        assert!(parse_map("o/a-x\to/a\no/a\to/b\n").is_err());
        assert!(parse_map("o/a-x\to/a\np/a-x\tp/b\n").is_err());
        assert!(parse_map("no tab here\n").is_err());
    }

    #[test]
    fn generated_trees_history_and_excludes_are_skipped() {
        assert!(skipped("gitops/rendered/x.yaml", &[]));
        assert!(skipped("todo/done/a.md", &[]));
        assert!(skipped("a/archive/b.md", &[]));
        assert!(skipped("docs/old/x.md", &["docs/old/".into()]));
        assert!(!skipped("done", &[]));
        assert!(!skipped("src/done.rs", &[]));
    }
}
