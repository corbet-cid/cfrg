//! `/hooks/rebasered`: rebase the red, behind Renovate pull requests of ONE repository, and run Renovate for its
//! green automerge pull requests, when that repository's state changed instead of twice an hour for all of them.
//!
//! Forgejo webhook events `action_run_success` and `push` to the repository's default branch (the base moved, so a PR may
//! now be behind). A green run starts a pass only if it can have changed what the pass acts on: a run of the default branch
//! (the base is green again, so a red PR may now be rebased onto it) or of a tag. A green run of a pull request, of a
//! `queue-batch/*` or `hold/*` branch or of any other branch changes neither, so it plans nothing; it is counted
//! (`filtered`, see [`filtered`]). The job is `hook_commands.rebasered` with `OWNER/REPO` appended; the command decides per
//! pull request exactly as the scheduled run did. One key per repository: events that arrive while it is queued are one run.
//!
//! The payload of `action_run_success` (Forgejo `ActionPayload`: `action`, `run`, `prior_status`) has no top-level
//! `repository` or `ref`. Everything is under `run`: `repository.full_name`, `repository.default_branch`, `prettyref` (the
//! branch or tag name, or `#<number>` for a pull request) and `event_payload` (the original event as a JSON string, whose
//! `ref` is the full ref).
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

/// A tag run: the original event's full ref is a tag, it is the creation of a tag, or it is a release.
fn tag_run(run: &Value) -> bool {
    if ["event", "trigger_event"]
        .iter()
        .any(|k| run[k].as_str() == Some("release"))
    {
        return true;
    }
    let Some(Ok(original)) = run["event_payload"]
        .as_str()
        .map(serde_json::from_str::<Value>)
    else {
        return false;
    };
    original["ref"]
        .as_str()
        .is_some_and(|r| r.starts_with("refs/tags/"))
        || original["ref_type"].as_str() == Some("tag")
}

/// A green run as `(OWNER/REPO, prettyref, whether it can change what a pass acts on)`.
fn green_run(payload: &Value) -> Option<(&str, &str, bool)> {
    let run = &payload["run"];
    let repo = run["repository"]["full_name"].as_str()?;
    let pretty = run["prettyref"].as_str()?;
    let default = run["repository"]["default_branch"].as_str().unwrap_or("");
    let relevant =
        (!default.is_empty() && pretty == default) || (!pretty.starts_with('#') && tag_run(run));
    Some((repo, pretty, relevant))
}

pub fn plan(headers: &HeaderMap, payload: &Value) -> Option<Job> {
    let repo = match event(headers) {
        "action_run_success" => match green_run(payload)? {
            (repo, _, true) => repo,
            _ => return None,
        },
        "push" if default_branch_push(payload) => payload["repository"]["full_name"].as_str()?,
        _ => return None,
    };
    valid_repo(repo).then(|| Job {
        command: "rebasered",
        key: repo.to_owned(),
        args: vec![repo.to_owned()],
    })
}

/// A green run that [`plan`] dropped because it can change nothing: `(OWNER/REPO, prettyref)`, for the log line and its count.
pub fn filtered(headers: &HeaderMap, payload: &Value) -> Option<(String, String)> {
    if event(headers) != "action_run_success" {
        return None;
    }
    match green_run(payload)? {
        (repo, pretty, false) if valid_repo(repo) => Some((repo.to_owned(), pretty.to_owned())),
        _ => None,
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

    /// The real `action_run_success` payload of Forgejo (`ActionPayload`): no top-level `repository` or `ref`; the run's
    /// ref is `prettyref` and the full ref of the original event is inside the JSON string `event_payload`.
    fn green(trigger: &str, pretty: &str, original: Option<Value>) -> Value {
        let mut run = json!({
            "event": if trigger == "workflow_dispatch" { "" } else { trigger },
            "trigger_event": trigger,
            "prettyref": pretty,
            "repository": {"full_name": "o/r", "default_branch": "main"},
        });
        if let Some(o) = original {
            run["event_payload"] = json!(o.to_string());
        }
        json!({"action": "success", "run": run, "prior_status": "running"})
    }

    fn pushed(r: &str) -> Value {
        json!({"ref": r, "commits": []})
    }

    fn plans(payload: &Value) -> bool {
        plan(&h("action_run_success"), payload).is_some()
    }

    #[test]
    fn a_green_run_of_the_default_branch_or_of_a_tag_plans_its_repository() {
        let job = plan(
            &h("action_run_success"),
            &green("push", "main", Some(pushed("refs/heads/main"))),
        )
        .unwrap();
        assert_eq!(
            (job.command, job.key.as_str(), job.args),
            ("rebasered", "o/r", vec!["o/r".to_owned()])
        );
        // a dispatch or a schedule on the default branch, with or without the original event
        assert!(plans(&green(
            "workflow_dispatch",
            "main",
            Some(json!({"ref": "refs/heads/main"}))
        )));
        assert!(plans(&green("schedule", "main", None)));
        // a tag: pushed, created, dispatched on, or released
        assert!(plans(&green(
            "push",
            "v1.2.0",
            Some(pushed("refs/tags/v1.2.0"))
        )));
        assert!(plans(&green(
            "create",
            "v1.2.0",
            Some(json!({"ref": "v1.2.0", "ref_type": "tag"}))
        )));
        assert!(plans(&green(
            "workflow_dispatch",
            "v1.2.0",
            Some(json!({"ref": "refs/tags/v1.2.0"}))
        )));
        assert!(plans(&green(
            "release",
            "v1.2.0",
            Some(json!({"action": "published"}))
        )));
        // a tag that is named like the default branch is still the default branch's name: recorded, never lost
        assert!(plans(&green(
            "push",
            "main",
            Some(pushed("refs/tags/main"))
        )));
    }

    #[test]
    fn several_repositories_are_one_job_each_and_a_repeat_is_a_duplicate() {
        let run_of = |repo: &str| {
            let mut p = green("push", "main", None);
            p["run"]["repository"]["full_name"] = json!(repo);
            plan(&h("action_run_success"), &p).unwrap()
        };
        let (queue, _slow, _fast, mut jobs) = super::super::Queue::new();
        let states: Vec<_> = ["o/a", "o/b", "o/a"]
            .iter()
            .map(|r| queue.enqueue(run_of(r)))
            .collect();
        assert_eq!(states, ["queued", "queued", "duplicate"]);
        let (a, b) = (jobs.try_recv().unwrap(), jobs.try_recv().unwrap());
        assert_eq!(
            (a.args, b.args),
            (vec!["o/a".to_owned()], vec!["o/b".to_owned()])
        );
        assert!(jobs.try_recv().is_err()); // an event that is filtered out queues nothing, so no job at all
    }

    #[test]
    fn a_green_run_that_can_change_nothing_plans_nothing_and_is_counted() {
        let drops = [
            green(
                "pull_request",
                "#38",
                Some(json!({"action": "synchronize", "number": 38})),
            ),
            green("pull_request", "#38", Some(pushed("refs/tags/v1"))), // a pull request never counts as a tag
            green(
                "push",
                "queue-batch/x",
                Some(pushed("refs/heads/queue-batch/x")),
            ),
            green(
                "workflow_dispatch",
                "queue-batch/x",
                Some(json!({"ref": "refs/heads/queue-batch/x"})),
            ),
            green("push", "hold/a/b", Some(pushed("refs/heads/hold/a/b"))),
            green("push", "renovate/x", Some(pushed("refs/heads/renovate/x"))),
            green("push", "v1", Some(pushed("refs/heads/v1"))), // a branch named like a tag
            green("push", "dev", None), // no original event: not provably a tag
            green("push", "dev", Some(json!({}))),
        ];
        for p in &drops {
            assert!(!plans(p), "{p}");
            assert_eq!(filtered(&h("action_run_success"), p).unwrap().0, "o/r");
        }
        let (repo, pretty) = filtered(&h("action_run_success"), &drops[2]).unwrap();
        assert_eq!((repo.as_str(), pretty.as_str()), ("o/r", "queue-batch/x"));
        // what is planned is not counted as filtered
        let kept = green("push", "main", None);
        assert!(filtered(&h("action_run_success"), &kept).is_none());
    }

    #[test]
    fn a_push_to_the_default_branch_plans_its_repository() {
        let push = |r: &str| json!({"ref": r, "repository": {"full_name": "o/r", "default_branch": "main"}});
        let job = plan(&h("push"), &push("refs/heads/main")).unwrap();
        assert_eq!((job.command, job.key.as_str()), ("rebasered", "o/r"));
        assert!(plan(&h("push"), &push("refs/heads/renovate/x")).is_none());
        assert!(plan(&h("push"), &push("refs/tags/v1")).is_none());
        assert!(filtered(&h("push"), &push("refs/heads/renovate/x")).is_none());
    }

    #[test]
    fn other_events_unsafe_names_and_the_wrong_shape_do_nothing() {
        let top = json!({"repository": {"full_name": "o/r", "default_branch": "main"}});
        assert!(plan(&h("pull_request"), &top).is_none());
        // the old assumption: a top-level repository is not what Forgejo sends for a green run
        assert!(!plans(&top));
        assert!(filtered(&h("action_run_success"), &top).is_none());
        let mut bad = green("push", "main", None);
        bad["run"]["repository"]["full_name"] = json!("../x");
        assert!(!plans(&bad));
        assert!(filtered(&h("action_run_success"), &bad).is_none());
        assert!(filtered(&h("pull_request"), &green("push", "dev", None)).is_none());
    }
}
