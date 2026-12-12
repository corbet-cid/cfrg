//! `/hooks/rebasered`: rebase the red, behind Renovate pull requests of ONE repository, and run Renovate for its
//! green automerge pull requests, when that repository's state changed instead of twice an hour for all of them.
//!
//! Forgejo webhook events `action_run_success` (a run turned green: the base branch, so a red PR may now be rebased onto
//! green; or a PR head, so an automerge PR may be merged) and `push` to the repository's default branch (the base moved,
//! so a PR may now be behind). The job is `hook_commands.rebasered` with `OWNER/REPO` appended; the command decides per
//! pull request exactly as the scheduled run did. One key per repository: events that arrive while it is queued are one run.
use super::{event, valid_repo, Job};
use http::HeaderMap;
use serde_json::Value;

pub const PATH: &str = "/hooks/rebasered";

fn default_branch_push(payload: &Value) -> bool {
    let branch = payload["repository"]["default_branch"]
        .as_str()
        .unwrap_or("");
    !branch.is_empty() && payload["ref"].as_str() == Some(&format!("refs/heads/{branch}"))
}

pub fn plan(headers: &HeaderMap, payload: &Value) -> Option<Job> {
    match event(headers) {
        "action_run_success" => {}
        "push" if default_branch_push(payload) => {}
        _ => return None,
    }
    let repo = payload["repository"]["full_name"].as_str()?;
    valid_repo(repo).then(|| Job {
        command: "rebasered",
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

    #[test]
    fn a_green_run_or_a_base_push_plans_its_repository() {
        let run = json!({"repository": {"full_name": "o/r"}});
        assert_eq!(plan(&h("action_run_success"), &run).unwrap().args, ["o/r"]);
        let push = |r: &str| json!({"ref": r, "repository": {"full_name": "o/r", "default_branch": "main"}});
        let job = plan(&h("push"), &push("refs/heads/main")).unwrap();
        assert_eq!((job.command, job.key.as_str()), ("rebasered", "o/r"));
        assert!(plan(&h("push"), &push("refs/heads/renovate/x")).is_none());
        assert!(plan(&h("push"), &push("refs/tags/v1")).is_none());
    }

    #[test]
    fn other_events_and_unsafe_names_do_nothing() {
        let p = json!({"repository": {"full_name": "o/r"}});
        assert!(plan(&h("pull_request"), &p).is_none());
        assert!(plan(
            &h("action_run_success"),
            &json!({"repository": {"full_name": "../x"}})
        )
        .is_none());
    }
}
