//! `/hooks/store`: copy the forge's package objects to the recovery store when a package is published, instead of at the
//! next hourly run.
//!
//! Forgejo webhook event `package`, action `created`. The event is only a wake-up: the command (`hook_commands.store`)
//! copies the new objects of the package prefix. One key: packages published while a copy is queued are one copy.
//! LFS objects, attachments and avatars send no event of their own (a push does not say whether it carried LFS
//! objects): their copy stays on the store's schedule.
use super::{event, Job};
use http::HeaderMap;
use serde_json::Value;

pub const PATH: &str = "/hooks/store";

pub fn plan(headers: &HeaderMap, payload: &Value) -> Option<Job> {
    (event(headers) == "package" && payload["action"].as_str() == Some("created")).then(|| Job {
        command: "store",
        key: "packages".into(),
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
    fn a_published_package_plans_one_coalesced_copy() {
        let a = plan(
            &h("package"),
            &json!({"action": "created", "package": {"name": "a"}}),
        )
        .unwrap();
        let b = plan(
            &h("package"),
            &json!({"action": "created", "package": {"name": "b"}}),
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!((a.command, a.key.as_str()), ("store", "packages"));
    }

    #[test]
    fn a_deleted_package_and_other_events_do_nothing() {
        assert!(plan(&h("package"), &json!({"action": "deleted"})).is_none());
        assert!(plan(&h("push"), &json!({"action": "created"})).is_none());
    }
}
