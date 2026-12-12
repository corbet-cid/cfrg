//! `cfrg gate rename`: rename one GitHub copy in its organisation, at the creation pace.
//!
//! The Forgejo primary is renamed first (see `cfrg rename`); this brings the GitHub copy to the same name so that the gate never
//! sees a name it has not got and creates a second copy. A rename draws on the creation budgets and the creation gap (it is a
//! `Kind::Rename`, counted with the creations), stops for the kill switch and waits out GitHub's rate limit like every other
//! write. Nothing is written before the reads agree: the old name exists, the new name does not, the old one is not archived.
//! A copy that carries the new name already (or whose old name only redirects) is reported and left alone, so the run is repeatable.
//! The ledger entry is written before the PATCH, so a crash can only over-count.
use crate::gate::{api_base, failure, github, now, HttpAnswer};
use cfrg::{
    gate::{self, Config, Entry, Kind, Ledger},
    Result,
};
use serde_json::{json, Value};

/// What the two reads (the old name, the new name) allow.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// The copy carries the new name already (or the old name redirects to it): nothing to do.
    AlreadyRenamed,
    /// Neither name exists on GitHub: the gate will create the copy under the new name when it is listed.
    Absent,
    /// A reason to write nothing.
    Refused(&'static str),
    Rename,
}

pub(crate) fn classify(old: &HttpAnswer, new: &HttpAnswer, org: &str, old_name: &str) -> Plan {
    let full = format!("{org}/{old_name}").to_lowercase();
    let body: Value = serde_json::from_slice(&old.body).unwrap_or(Value::Null);
    let carries = |v: &Value| {
        v.get("full_name")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
    };
    match (old.status, new.status) {
        (200, 200) if carries(&body).is_some_and(|f| f != full) => Plan::AlreadyRenamed,
        (200, 200) => Plan::Refused("the new name exists already on GitHub"),
        (200, 404) if carries(&body).is_some_and(|f| f != full) => Plan::AlreadyRenamed,
        (200, 404) if body.get("archived").and_then(Value::as_bool) == Some(true) => {
            Plan::Refused("the copy is archived; GitHub refuses to rename an archived repository")
        }
        (200, 404) => Plan::Rename,
        (301 | 307 | 308 | 404, 200) => Plan::AlreadyRenamed,
        (404, 404) => Plan::Absent,
        _ => Plan::Refused("GitHub answered something this tool does not act on"),
    }
}

fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn rename_repo(
    config: &Config,
    token_env: &str,
    api: &str,
    name: &str,
    to: &str,
    execute: bool,
) -> Result<()> {
    let (org, old_name) = gate::split(name)?;
    if !plain_name(to) {
        return Err(failure(format!("Invalid new name: {to}")));
    }
    if to.eq_ignore_ascii_case(old_name) {
        return Err(failure("the new name is the old name"));
    }
    let new_full = format!("{org}/{to}");
    if !config.repos.contains_key(name) && !config.repos.contains_key(&new_full) {
        return Err(failure(format!(
            "neither {name} nor {new_full} is listed in the gate configuration"
        )));
    }
    let api = api_base(api)?;
    let now = now();
    let _lock = gate::StateLock::acquire(&config.state_dir)?;
    let ledger = Ledger::new(&config.state_dir);
    let entries = ledger.load(now)?;
    let world = gate::World {
        now,
        ledger: &entries,
        kill_switch_set: config.kill_switch.exists(),
        pace: config.pace(now),
    };
    // The pace and the kill switch stop even the reads: a stopped gate asks GitHub nothing.
    if world.kill_switch_set || world.pace.wait_until > now {
        let deny = gate::decide(
            &config.budgets,
            &world,
            gate::Lane::Bulk,
            org,
            old_name,
            Kind::Rename,
        )
        .expect_err("a stopped gate denies");
        println!(
            "{}",
            json!({"repo": name, "to": to, "verdict": deny.text()})
        );
        return Err(failure(deny.text()));
    }
    let token = std::env::var(token_env).map_err(|_| {
        failure(format!(
            "{token_env} is not set; nothing can be verified or renamed"
        ))
    })?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(failure("Invalid credential format"));
    }
    // Reads happen in the dry run as well: a dry run that cannot verify says nothing.
    let old_answer = github(
        config,
        org,
        &api,
        &token,
        "GET",
        &format!("/repos/{org}/{old_name}"),
        None,
    )?;
    let new_answer = github(
        config,
        org,
        &api,
        &token,
        "GET",
        &format!("/repos/{org}/{to}"),
        None,
    )?;
    match classify(&old_answer, &new_answer, org, old_name) {
        Plan::AlreadyRenamed => {
            println!(
                "{}",
                json!({"repo": name, "to": to, "verdict": "already renamed", "written": false})
            );
            Ok(())
        }
        Plan::Absent => {
            println!(
                "{}",
                json!({"repo": name, "to": to, "verdict": "no GitHub copy under either name", "written": false})
            );
            Ok(())
        }
        Plan::Refused(why) => {
            println!(
                "{}",
                json!({"repo": name, "to": to, "verdict": "refused", "reason": why})
            );
            Err(failure(why))
        }
        Plan::Rename => {
            if let Err(deny) = gate::decide(
                &config.budgets,
                &world,
                gate::Lane::Bulk,
                org,
                old_name,
                Kind::Rename,
            ) {
                println!(
                    "{}",
                    json!({"repo": name, "to": to, "verdict": deny.text()})
                );
                return Err(failure(deny.text()));
            }
            if !execute {
                println!(
                    "{}",
                    json!({"repo": name, "to": to, "verdict": "would rename", "written": false})
                );
                return Ok(());
            }
            // Count first: a crash between this line and the call can only over-count.
            ledger.append(&Entry {
                ts: now,
                kind: Kind::Rename,
                org: org.into(),
                repo: old_name.into(),
                lane: gate::Lane::Bulk,
            })?;
            let answer = github(
                config,
                org,
                &api,
                &token,
                "PATCH",
                &format!("/repos/{org}/{old_name}"),
                Some(&json!({"name": to})),
            )?;
            let renamed: Value = serde_json::from_slice(&answer.body).unwrap_or(Value::Null);
            let now_named = renamed.get("name").and_then(Value::as_str) == Some(to);
            if answer.status != 200 || !now_named {
                return Err(failure(format!(
                    "GitHub API HTTP {} renaming {name} to {to}",
                    answer.status
                )));
            }
            println!(
                "{}",
                json!({"repo": name, "to": to, "verdict": "renamed", "written": true})
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(status: u16, body: Value) -> HttpAnswer {
        HttpAnswer {
            status,
            body: body.to_string().into_bytes(),
            retry_after: None,
            remaining: None,
            reset: None,
        }
    }

    fn plan(old: HttpAnswer, new: HttpAnswer) -> Plan {
        classify(&old, &new, "Org", "old")
    }

    #[test]
    fn the_reads_decide_what_is_written() {
        let here = || answer(200, json!({"full_name": "Org/Old", "archived": false}));
        let gone = || answer(404, json!({}));
        assert_eq!(plan(here(), gone()), Plan::Rename);
        assert_eq!(
            plan(here(), answer(200, json!({"full_name": "Org/new"}))),
            Plan::Refused("the new name exists already on GitHub")
        );
        // GitHub follows its own redirect: the old name answers with the new full name.
        assert_eq!(
            plan(
                answer(200, json!({"full_name": "Org/new"})),
                answer(200, json!({"full_name": "Org/new"}))
            ),
            Plan::AlreadyRenamed
        );
        assert_eq!(
            plan(answer(301, json!({})), answer(200, json!({}))),
            Plan::AlreadyRenamed
        );
        assert_eq!(plan(gone(), answer(200, json!({}))), Plan::AlreadyRenamed);
        assert_eq!(plan(gone(), gone()), Plan::Absent);
        assert!(matches!(
            plan(
                answer(200, json!({"full_name": "Org/old", "archived": true})),
                gone()
            ),
            Plan::Refused(_)
        ));
        assert!(matches!(
            plan(answer(500, json!({})), gone()),
            Plan::Refused(_)
        ));
    }

    #[test]
    fn a_new_name_is_a_plain_repository_name() {
        assert!(plain_name("nixiac"));
        assert!(!plain_name(""));
        assert!(!plain_name("a/b"));
        assert!(!plain_name(".github"));
        assert!(!plain_name("a b"));
    }
}
