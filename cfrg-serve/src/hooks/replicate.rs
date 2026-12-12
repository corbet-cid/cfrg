//! `/hooks/replicate`: the content replication of the core repositories, on a push instead of a 15-minute timer.
//!
//! Forgejo system webhook event `push` (any repository, any ref). The event names the repository it happened in; the command
//! (`hook_commands.replicate`) is called with `OWNER/REPO` appended and replicates only that repository (a repository the
//! replication does not cover is a no-op for it). One key per repository: any number of pushes to it that arrive while a run is
//! queued are one run, a push during a run queues exactly one more, and pushes to different repositories are separate keys that
//! the deployment's recorder collects into one set per run. The command called without a repository is the full sweep of every
//! repository (the scheduled run keeps it as the net).
//!
//! The replication covers a few repositories only. `replicate_list` (a configuration key, see [`decide`]) names the file that
//! lists them; a push to any other repository is dropped at the hook (`filtered`), so it never costs a queue slot, a recorded key
//! or a Job. Without a usable list nothing is dropped.
use super::{event, valid_repo, Job};
use http::HeaderMap;
use serde_json::Value;
use std::collections::HashSet;

pub const PATH: &str = "/hooks/replicate";

pub fn plan(headers: &HeaderMap, payload: &Value) -> Option<Job> {
    if event(headers) != "push" {
        return None;
    }
    let repo = payload["repository"]["full_name"].as_str()?;
    valid_repo(repo).then(|| Job {
        command: "replicate",
        key: repo.to_owned(),
        args: vec![repo.to_owned()],
    })
}

/// What the replication list says about one push.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Queue it: the repository is on the list, or no list is configured.
    Queue,
    /// Queue it although a list is configured: the list could not be used (the reason). Dropping on a broken list would lose
    /// replications silently, so the hook behaves as it does without one.
    Unfiltered(String),
    /// Drop it: a list is configured and the repository is not on it.
    Filtered,
}

/// The repositories (lowercase: the forge compares names without case) in the JSON array `text`. Anything but an array of
/// valid `OWNER/REPO` strings, and an array that lists none, is an error.
fn parse_list(text: &str) -> Result<HashSet<String>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    let items = value.as_array().ok_or("not an array")?;
    let mut set = HashSet::new();
    for item in items {
        let name = item
            .as_str()
            .filter(|s| valid_repo(s))
            .ok_or("an entry is not OWNER/REPO")?;
        set.insert(name.to_ascii_lowercase());
    }
    if set.is_empty() {
        return Err("lists no repository".into());
    }
    Ok(set)
}

/// The verdict for a push to `repository` under the list file at `list` (`replicate_list`; `None` = not configured). The file
/// is read per event: it is a few lines, and a mounted ConfigMap that changes is followed without a restart.
pub fn decide(list: Option<&str>, repository: &str) -> Verdict {
    let Some(path) = list else {
        return Verdict::Queue;
    };
    match std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {path}: {e}"))
        .and_then(|text| parse_list(&text))
    {
        Ok(set) if set.contains(&repository.to_ascii_lowercase()) => Verdict::Queue,
        Ok(_) => Verdict::Filtered,
        Err(reason) => Verdict::Unfiltered(reason),
    }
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

    fn push(repo: &str) -> Option<Job> {
        plan(&h("push"), &json!({"repository": {"full_name": repo}}))
    }

    #[test]
    fn a_push_is_one_job_for_its_repository() {
        let a = push("o/a").unwrap();
        assert_eq!(
            (a.command, a.key.as_str(), a.args),
            ("replicate", "o/a", vec!["o/a".to_owned()])
        );
        // pushes to the same repository are the same job (they coalesce in the queue); other repositories are other jobs
        assert_eq!(push("o/a").unwrap(), push("o/a").unwrap());
        let b = push("o/b").unwrap();
        assert_ne!(a.key, b.key);
        assert_eq!(b.args, vec!["o/b".to_owned()]);
    }

    #[test]
    fn pushes_to_several_repositories_queue_one_job_each_and_a_repeat_is_a_duplicate() {
        let (queue, _slow, _fast, mut jobs) = super::super::Queue::new();
        let states: Vec<_> = ["o/a", "o/b", "o/a"]
            .iter()
            .map(|r| queue.enqueue(push(r).unwrap()))
            .collect();
        assert_eq!(states, ["queued", "queued", "duplicate"]);
        let mut keys = vec![jobs.try_recv().unwrap().key, jobs.try_recv().unwrap().key];
        keys.sort();
        assert_eq!(keys, ["o/a", "o/b"]);
        assert!(jobs.try_recv().is_err()); // nothing else is queued
    }

    #[test]
    fn other_events_and_unsafe_names_do_nothing() {
        assert!(plan(
            &h("repository"),
            &json!({"repository": {"full_name": "o/a"}})
        )
        .is_none());
        assert!(plan(&h("push"), &json!({"repository": {"full_name": "../x"}})).is_none());
        assert!(plan(&h("push"), &json!({})).is_none());
    }

    fn listed(text: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.json");
        std::fs::write(&path, text).unwrap();
        let path = path.to_str().unwrap().to_owned();
        (dir, path)
    }

    #[test]
    fn a_push_to_a_repository_off_the_list_is_filtered_and_one_on_it_is_queued() {
        let (_dir, path) = listed(r#"["Corbet-Cid/ccid", "o/b"]"#);
        assert_eq!(decide(Some(&path), "o/b"), Verdict::Queue);
        // the forge compares names without case
        assert_eq!(decide(Some(&path), "corbet-cid/CCID"), Verdict::Queue);
        assert_eq!(decide(Some(&path), "o/other"), Verdict::Filtered);
        assert_eq!(decide(Some(&path), "other/b"), Verdict::Filtered);
        // a prefix of a listed name is another repository
        assert_eq!(decide(Some(&path), "o/b2"), Verdict::Filtered);
    }

    #[test]
    fn no_list_means_every_repository_is_queued() {
        assert_eq!(decide(None, "o/anything"), Verdict::Queue);
    }

    #[test]
    fn a_list_that_cannot_be_used_drops_nothing() {
        let unfiltered = |v: Verdict| matches!(v, Verdict::Unfiltered(_));
        for text in [
            "[]",
            "",
            "not json",
            "{}",
            r#"{"o/a": true}"#,
            r#"["o/a", 3]"#,
            r#"["o/a", "../x"]"#,
            r#"["bare"]"#,
        ] {
            let (_dir, path) = listed(text);
            assert!(
                unfiltered(decide(Some(&path), "o/a")),
                "queued, not dropped, for {text:?}"
            );
            assert!(unfiltered(decide(Some(&path), "o/zzz")), "{text:?}");
        }
        // a file that is not there
        let missing = tempfile::tempdir().unwrap().path().join("gone.json");
        assert!(unfiltered(decide(missing.to_str(), "o/a")));
    }

    #[test]
    fn a_filtered_push_queues_nothing_and_a_listed_one_is_one_job() {
        let (_dir, path) = listed(r#"["o/a"]"#);
        let (queue, _slow, _fast, mut jobs) = super::super::Queue::new();
        for r in ["o/a", "o/b", "o/a", "o/c"] {
            let job = push(r).unwrap();
            if decide(Some(&path), &job.key) != Verdict::Filtered {
                queue.enqueue(job);
            }
        }
        assert_eq!(jobs.try_recv().unwrap().args, vec!["o/a".to_owned()]);
        assert!(jobs.try_recv().is_err()); // o/b and o/c never reached the queue, the repeat of o/a coalesced
    }
}
