//! `/hooks/replicate`: the content replication of the core repositories, on a push instead of a 15-minute timer.
//!
//! Forgejo system webhook event `push` (any repository, any ref). The event is only a wake-up: the command
//! (`hook_commands.replicate`) runs the whole replication, which reads its own list of repositories and checks
//! parity itself. One key for every push: any number of pushes that arrive while a run is queued are one run,
//! and a push during a run queues exactly one more.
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
        key: "all".into(),
        args: vec![],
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

    #[test]
    fn every_push_is_the_same_job() {
        let a = plan(&h("push"), &json!({"repository": {"full_name": "o/a"}})).unwrap();
        let b = plan(&h("push"), &json!({"repository": {"full_name": "o/b"}})).unwrap();
        assert_eq!(a, b);
        assert_eq!((a.command, a.key.as_str()), ("replicate", "all"));
        assert!(a.args.is_empty());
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
