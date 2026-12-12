//! `/hooks/replicate` with and without the replication list (`replicate_list`): the whole accept path, no sockets.
mod common;
use cfrg_serve::{
    config::{Config, Credentials},
    hooks,
    server::{Bridge, Workers},
};
use http::HeaderMap;
use serde_json::{json, Value};
use std::sync::Arc;

/// The bridge and its workers' receivers: they must stay alive, or the queue's channels are closed and every job is `busy`.
fn bridge(list: Option<&str>) -> (Arc<Bridge>, Workers) {
    // the placement document the release side needs to start; the hooks do not read it
    let dir = tempfile::tempdir().unwrap();
    let placement = dir.path().join("placement.json");
    std::fs::write(&placement, common::placement_text()).unwrap();
    let mut cfg = json!({
        "placement": placement,
        "forge_api": "https://forge.example.org/api/v1", "forge_web": "https://forge.example.org",
        "github": {"api": "http://127.0.0.1:1", "uploads": "http://127.0.0.1:1", "orgs": ["o"]},
        "gitlab": {"api": "http://127.0.0.1:1/api/v4", "groups": ["o"]},
        "hook_commands": {"replicate": ["/bin/true"]},
    });
    if let Some(list) = list {
        cfg["replicate_list"] = json!(list);
    }
    let cfg: Config = serde_json::from_value(cfg).unwrap();
    // read once, here; the workers are not run: an accepted job waits in its channel
    Bridge::new(cfg, Credentials::from_pairs(&[]), None).unwrap()
}

fn push(bridge: &Arc<Bridge>, repo: &str) -> (u16, &'static str) {
    let mut headers = HeaderMap::new();
    headers.insert("x-forgejo-event", "push".parse().unwrap());
    let payload: Value = json!({"repository": {"full_name": repo}, "ref": "refs/heads/main"});
    hooks::accept(bridge, "/hooks/replicate", &headers, &payload)
}

fn list_file(text: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replicate-list.json");
    std::fs::write(&path, text).unwrap();
    let path = path.to_str().unwrap().to_owned();
    (dir, path)
}

#[test]
fn with_no_list_every_repository_is_queued() {
    let (bridge, _workers) = bridge(None);
    assert_eq!(push(&bridge, "o/a"), (202, "queued"));
    assert_eq!(push(&bridge, "o/b"), (202, "queued"));
    assert_eq!(push(&bridge, "o/a"), (202, "duplicate"));
}

#[test]
fn with_a_list_only_the_listed_repositories_are_queued() {
    let (_dir, path) = list_file(r#"["o/a", "O/Case"]"#);
    let (bridge, _workers) = bridge(Some(&path));
    assert_eq!(push(&bridge, "o/b"), (200, "ignored")); // filtered: not queued, answered like any other ignored event
    assert_eq!(push(&bridge, "o/a"), (202, "queued"));
    assert_eq!(push(&bridge, "o/case"), (202, "queued"));
    assert_eq!(push(&bridge, "o/b"), (200, "ignored")); // still not queued
    assert_eq!(push(&bridge, "o/a"), (202, "duplicate")); // the listed one coalesces as before
}

#[test]
fn a_list_that_cannot_be_used_queues_every_repository() {
    for text in ["[]", "", "not json", r#"{"o/a": 1}"#, r#"["../x"]"#] {
        let (_dir, path) = list_file(text);
        let (bridge, _workers) = bridge(Some(&path));
        assert_eq!(push(&bridge, "o/b"), (202, "queued"), "{text:?}");
    }
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone.json");
    let (bridge, _workers) = bridge(gone.to_str());
    assert_eq!(push(&bridge, "o/b"), (202, "queued"));
}

#[test]
fn the_list_is_read_at_each_event() {
    let (dir, path) = list_file(r#"["o/a"]"#);
    let (bridge, _workers) = bridge(Some(&path));
    assert_eq!(push(&bridge, "o/b"), (200, "ignored"));
    std::fs::write(dir.path().join("replicate-list.json"), r#"["o/a", "o/b"]"#).unwrap();
    assert_eq!(push(&bridge, "o/b"), (202, "queued"));
}
