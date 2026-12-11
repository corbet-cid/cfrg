//! `/hooks/relations`: the relations of a repository are re-derived when its dependency files change.
//!
//! Forgejo system webhook events `push` and `repository`. The job is `hook_commands.relations` with
//! `--repository OWNER/REPO` appended; the command runs `cfrg relations --repository` (`docs/relations.md`,
//! "One repository"), which reads that repository's tree and the blobs that changed, derives the graph from its
//! cache and writes only the outputs whose text changed. The daily run is the catch-up for a deleted repository and
//! for any event that was missed.
//!
//! * `repository`, any action except `deleted`: created, edited (the description is part of every page that names the
//!   repository), renamed, transferred, or its visibility changed.
//! * `push` to the default branch that creates it, or that adds, removes or changes one of the files the reader
//!   understands (`FileKind::ALL`, at the root). A push whose commit list was cut short by the forge cannot be judged
//!   and counts as a change. Pushes to other branches, and to the profile repository of an organisation, plan nothing:
//!   the outputs this hook writes are never a reason for another run.
use super::{event, valid_repo, Job};
use cfrg::relations::reader::FileKind;
use http::HeaderMap;
use serde_json::Value;

pub const PATH: &str = "/hooks/relations";

fn zeros(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b == b'0'))
}

/// Whether a push to the default branch can have changed what the reader sees.
fn touches_dependency_files(payload: &Value) -> bool {
    let branch = payload["repository"]["default_branch"]
        .as_str()
        .unwrap_or("");
    if branch.is_empty() || payload["ref"].as_str() != Some(&format!("refs/heads/{branch}")) {
        return false;
    }
    if zeros(&payload["after"]) {
        return false; // the branch was deleted
    }
    if zeros(&payload["before"]) {
        return true; // the branch was created
    }
    let Some(commits) = payload["commits"].as_array() else {
        return true;
    };
    let total = payload["total_commits"].as_u64().unwrap_or(0);
    if commits.is_empty() || total > commits.len() as u64 {
        return true; // a list that was cut short, or none: not judged, so counted
    }
    commits.iter().any(|commit| {
        let lists = ["added", "removed", "modified"].map(|k| commit[k].as_array());
        lists.iter().all(Option::is_none)
            || lists.iter().flatten().flat_map(|l| l.iter()).any(|path| {
                path.as_str()
                    .is_some_and(|p| FileKind::ALL.iter().any(|k| k.path() == p))
            })
    })
}

pub fn plan(headers: &HeaderMap, payload: &Value) -> Option<Job> {
    match event(headers) {
        "repository" if payload["action"].as_str() == Some("deleted") => return None,
        "repository" => {}
        "push" if touches_dependency_files(payload) => {}
        _ => return None,
    }
    let repo = payload["repository"]["full_name"].as_str()?;
    valid_repo(repo).then(|| Job {
        command: "relations",
        key: repo.to_owned(),
        args: vec!["--repository".into(), repo.to_owned()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn h(e: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert("x-forgejo-event", e.parse().unwrap());
        m
    }

    fn push(branch: &str, before: &str, after: &str, commits: Value) -> Value {
        let total = commits.as_array().map_or(0, Vec::len);
        json!({"ref": format!("refs/heads/{branch}"), "before": before, "after": after,
               "commits": commits, "total_commits": total,
               "repository": {"full_name": "o/r", "default_branch": "main"}})
    }

    fn commit(added: &[&str], removed: &[&str], modified: &[&str]) -> Value {
        json!({"added": added, "removed": removed, "modified": modified})
    }

    fn planned(payload: &Value) -> bool {
        plan(&h("push"), payload).is_some()
    }

    #[test]
    fn every_repository_change_but_a_deletion_refreshes_the_repository() {
        for action in ["created", "edited", "transferred", "renamed", "visibility"] {
            let p = json!({"action": action, "repository": {"full_name": "o/r"}});
            let job = plan(&h("repository"), &p).unwrap();
            assert_eq!(job.command, "relations");
            assert_eq!(job.args, ["--repository", "o/r"]);
        }
        let gone = json!({"action": "deleted", "repository": {"full_name": "o/r"}});
        assert!(plan(&h("repository"), &gone).is_none());
    }

    #[test]
    fn a_push_counts_when_it_touches_a_file_the_reader_understands() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        for file in FileKind::ALL {
            let changed = commit(&[], &[], &[file.path()]);
            assert!(planned(&push("main", &a, &b, json!([changed]))), "{file:?}");
        }
        let added = commit(&["go.mod"], &[], &[]);
        let removed = commit(&[], &["flake.lock"], &[]);
        assert!(planned(&push("main", &a, &b, json!([added]))));
        assert!(planned(&push("main", &a, &b, json!([removed]))));
        // one commit of several is enough
        let readme = commit(&[], &[], &["README.md"]);
        let lock = commit(&[], &[], &["Cargo.lock"]);
        assert!(planned(&push("main", &a, &b, json!([readme, lock]))));
    }

    #[test]
    fn a_push_to_other_files_deeper_paths_other_branches_or_a_deleted_branch_plans_nothing() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let readme = commit(&[], &[], &["README.md", "src/Cargo.toml", "docs/go.mod"]);
        assert!(!planned(&push("main", &a, &b, json!([readme]))));
        let lock = commit(&[], &[], &["Cargo.lock"]);
        assert!(!planned(&push("topic", &a, &b, json!([lock.clone()]))));
        assert!(!planned(&push("main", &a, &"0".repeat(40), json!([lock]))));
    }

    #[test]
    fn a_push_that_cannot_be_judged_counts() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        // the branch was created
        assert!(planned(&push("main", &"0".repeat(40), &b, json!([]))));
        // the forge cut the list short
        let mut cut = push("main", &a, &b, json!([commit(&[], &[], &["README.md"])]));
        cut["total_commits"] = json!(30);
        assert!(planned(&cut));
        // no list at all, or a commit without file lists
        let mut bare = push("main", &a, &b, json!([]));
        bare.as_object_mut().unwrap().remove("commits");
        assert!(planned(&bare));
        assert!(planned(&push("main", &a, &b, json!([{"id": "x"}]))));
        assert!(planned(&push("main", &a, &b, json!([]))));
    }

    #[test]
    fn other_events_and_unsafe_names_do_nothing() {
        let p = json!({"action": "created", "repository": {"full_name": "o/r"}});
        assert!(plan(&h("issues"), &p).is_none());
        assert!(plan(
            &h("repository"),
            &json!({"action": "created", "repository": {"full_name": "../x"}})
        )
        .is_none());
    }
}
