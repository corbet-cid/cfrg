//! `/hooks/replicate`: the content replication of the core repositories, on a push instead of a 15-minute timer.
//!
//! Forgejo system webhook event `push` (any repository, any ref). The event names the repository it happened in; the command
//! (`hook_commands.replicate`) is called with `OWNER/REPO` appended and replicates only that repository (a repository the
//! replication does not cover is a no-op for it). One key per repository: any number of pushes to it that arrive while a run is
//! queued are one run, a push during a run queues exactly one more, and pushes to different repositories are separate keys that
//! the deployment's recorder collects into one set per run. The command called without a repository is the full sweep of every
//! repository (the scheduled run keeps it as the net).
use super::{event, valid_repo, Job};
use http::HeaderMap;
use serde_json::Value;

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
}
