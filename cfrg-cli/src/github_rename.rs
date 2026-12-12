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
use cfrg::{process::Runner, Environment};
use serde_json::{json, Value};
use std::{collections::BTreeMap, time::Duration};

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

/// What one rename step came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing left to do for this row: renamed now (`written`), carried the new name already, or has no copy at all.
    Done {
        verdict: &'static str,
        written: bool,
    },
    /// The reads allow the rename, but this is a dry run.
    Would,
    /// The gate denies it now (budget, gap, pace, kill switch); `stop` = nothing else may be written in this run.
    Held { verdict: String, stop: bool },
    /// The reads forbid any write; a person decides.
    Refused(&'static str),
}

/// One rename, under a state lock the caller holds: reads, gate decision, ledger entry, PATCH. `entries` is the caller's view
/// of the ledger and gets the new entry, so a later decision in the same run sees it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn step(
    config: &Config,
    api: &str,
    token: &str,
    ledger: &Ledger,
    entries: &mut Vec<Entry>,
    name: &str,
    to: &str,
    execute: bool,
) -> Result<Step> {
    let (org, old_name) = gate::split(name)?;
    let now = now();
    let deny = |entries: &[Entry]| {
        let world = gate::World {
            now,
            ledger: entries,
            kill_switch_set: config.kill_switch.exists(),
            pace: config.pace(now),
        };
        gate::decide(
            &config.budgets,
            &world,
            gate::Lane::Bulk,
            org,
            old_name,
            Kind::Rename,
        )
        .err()
    };
    // The pace and the kill switch stop even the reads: a stopped gate asks GitHub nothing.
    if config.kill_switch.exists() || config.pace(now).wait_until > now {
        let verdict = deny(entries).map_or_else(|| "stopped".to_string(), |d| d.text());
        return Ok(Step::Held {
            verdict,
            stop: true,
        });
    }
    // Reads happen in the dry run as well: a dry run that cannot verify says nothing.
    let old_answer = github(
        config,
        org,
        api,
        token,
        "GET",
        &format!("/repos/{org}/{old_name}"),
        None,
    )?;
    let new_answer = github(
        config,
        org,
        api,
        token,
        "GET",
        &format!("/repos/{org}/{to}"),
        None,
    )?;
    match classify(&old_answer, &new_answer, org, old_name) {
        Plan::AlreadyRenamed => Ok(Step::Done {
            verdict: "already renamed",
            written: false,
        }),
        Plan::Absent => Ok(Step::Done {
            verdict: "no GitHub copy under either name",
            written: false,
        }),
        Plan::Refused(why) => Ok(Step::Refused(why)),
        Plan::Rename => {
            if let Some(d) = deny(entries) {
                return Ok(Step::Held {
                    stop: d == gate::Deny::KillSwitch,
                    verdict: d.text(),
                });
            }
            if !execute {
                return Ok(Step::Would);
            }
            // Count first: a crash between this line and the call can only over-count.
            let entry = Entry {
                ts: now,
                kind: Kind::Rename,
                org: org.into(),
                repo: old_name.into(),
                lane: gate::Lane::Bulk,
            };
            ledger.append(&entry)?;
            entries.push(entry);
            let answer = github(
                config,
                org,
                api,
                token,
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
            Ok(Step::Done {
                verdict: "renamed",
                written: true,
            })
        }
    }
}

/// The checked credential from `token_env`.
pub(crate) fn credential(token_env: &str, what: &str) -> Result<String> {
    let token =
        std::env::var(token_env).map_err(|_| failure(format!("{token_env} is not set; {what}")))?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(failure("Invalid credential format"));
    }
    Ok(token)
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
    let _lock = gate::StateLock::acquire(&config.state_dir)?;
    let ledger = Ledger::new(&config.state_dir);
    let mut entries = ledger.load(now())?;
    let stopped = config.kill_switch.exists() || config.pace(now()).wait_until > now();
    let token = if stopped {
        String::new()
    } else {
        credential(token_env, "nothing can be verified or renamed")?
    };
    let (line, error) = match step(
        config,
        &api,
        &token,
        &ledger,
        &mut entries,
        name,
        to,
        execute,
    )? {
        Step::Done { verdict, written } => (
            json!({"repo": name, "to": to, "verdict": verdict, "written": written}),
            None,
        ),
        Step::Would => (
            json!({"repo": name, "to": to, "verdict": "would rename", "written": false}),
            None,
        ),
        Step::Held { verdict, .. } => (
            json!({"repo": name, "to": to, "verdict": verdict}),
            Some(verdict),
        ),
        Step::Refused(why) => (
            json!({"repo": name, "to": to, "verdict": "refused", "reason": why}),
            Some(why.to_string()),
        ),
    };
    println!("{line}");
    match error {
        Some(e) => Err(failure(e)),
        None => Ok(()),
    }
}

/// The rename rows of the gate configuration that a flush has finished, by `from` (`<state_dir>/renames.json`).
fn load_done(config: &Config) -> Result<BTreeMap<String, String>> {
    match std::fs::read_to_string(config.state_dir.join("renames.json")) {
        Ok(text) => Ok(serde_json::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn save_done(config: &Config, done: &BTreeMap<String, String>) -> Result<()> {
    let path = config.state_dir.join("renames.json");
    let tmp = config.state_dir.join("renames.json.new");
    std::fs::create_dir_all(&config.state_dir)?;
    std::fs::write(&tmp, serde_json::to_string_pretty(done)? + "\n")?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Whether the event log already holds the end of `batch`.
fn batch_recorded(log: &str, batch: &str) -> bool {
    log.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .any(|v| v["event"] == "rename-batch-done" && v["batch"] == batch)
}

/// One plain-text POST to the notice URL; the HTTP status, or the error as text. Never fails the flush.
fn notice(url: &str, text: &str) -> Value {
    let args: Vec<String> = [
        "curl",
        "--disable",
        "--silent",
        "--globoff",
        "--proto",
        "=https",
        "--connect-timeout",
        "10",
        "--max-time",
        "30",
        "--dump-header",
        "/dev/null",
        "--output",
        "/dev/null",
        "--write-out",
        "%{http_code}",
        "--request",
        "POST",
        "--data-binary",
        text,
        "--url",
        url,
    ]
    .map(String::from)
    .to_vec();
    let environment: Environment = std::env::vars_os().collect();
    match Runner::new(".".into(), environment, Duration::from_secs(45)).and_then(|r| {
        r.with_stderr_events()
            .without_child_stderr()
            .run(&args, true)
    }) {
        Ok(out) => json!({"status": out.trim()}),
        Err(e) => json!({"error": e.to_string()}),
    }
}

/// The renames phase of `cfrg gate flush` (runs before creations and pushes, under the flush's state lock). Without a
/// credential (a dry flush) the due rows are only listed. Returns the report rows and whether the whole flush must stop (the
/// kill switch or GitHub's wait).
pub(crate) fn flush_renames(
    config: &Config,
    api: &str,
    token: Option<&str>,
    ledger: &Ledger,
    entries: &mut Vec<Entry>,
) -> Result<(Vec<Value>, bool)> {
    let mut report = Vec::new();
    if config.renames.is_empty() {
        return Ok((report, false));
    }
    let mut done = load_done(config)?;
    let listed = done.len();
    done.retain(|from, _| config.renames.iter().any(|r| &r.from == from));
    let mut changed = done.len() != listed;
    let mut stop_all = false;
    for row in &config.renames {
        if done.contains_key(&row.from) {
            continue;
        }
        let Some(token) = token else {
            report.push(json!({"rename": row.from, "to": row.to, "batch": row.batch, "verdict": "due (dry run: nothing read)"}));
            continue;
        };
        let (_, to) = gate::split(&row.to)?;
        match step(config, api, token, ledger, entries, &row.from, to, true) {
            Ok(Step::Done { verdict, written }) => {
                done.insert(row.from.clone(), verdict.into());
                changed = true;
                report.push(json!({"rename": row.from, "to": row.to, "batch": row.batch, "verdict": verdict, "written": written}));
            }
            Ok(Step::Would) => unreachable!("an executing step never answers would"),
            Ok(Step::Held { verdict, stop }) => {
                // The creation gap or a budget: the rest waits for the next flush; the kill switch and GitHub's wait stop it all.
                report.push(json!({"rename": row.from, "to": row.to, "batch": row.batch, "verdict": format!("rename held: {verdict}")}));
                stop_all = stop;
                break;
            }
            Ok(Step::Refused(why)) => {
                report.push(json!({"rename": row.from, "to": row.to, "batch": row.batch, "verdict": "rename refused", "reason": why}));
            }
            Err(e) => {
                report.push(json!({"rename": row.from, "to": row.to, "batch": row.batch, "verdict": "rename failed", "error": e.to_string()}));
                break;
            }
        }
    }
    if changed {
        save_done(config, &done)?;
    }
    if token.is_none() {
        return Ok((report, stop_all));
    }
    let log_path = config.events_log();
    let mut log = std::fs::read_to_string(&log_path).unwrap_or_default();
    let mut batches: Vec<&str> = config.renames.iter().map(|r| r.batch.as_str()).collect();
    batches.dedup();
    for batch in batches {
        let rows: Vec<&gate::Rename> = config.renames.iter().filter(|r| r.batch == batch).collect();
        if !rows.iter().all(|r| done.contains_key(&r.from)) || batch_recorded(&log, batch) {
            continue;
        }
        let event = json!({"event": "rename-batch-done", "batch": batch, "at": now(),
                           "repositories": rows.iter().map(|r| json!({"from": r.from, "to": r.to, "verdict": done[&r.from]})).collect::<Vec<_>>()});
        let line = format!("{event}\n");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        std::io::Write::write_all(&mut file, line.as_bytes())?;
        log.push_str(&line);
        let mut row = json!({"event": "rename-batch-done", "batch": batch});
        if let Some(url) = &config.notice_url {
            row["notice"] = notice(
                url,
                &format!(
                    "GitHub rename batch {batch} is complete ({} repositories)",
                    rows.len()
                ),
            );
        }
        report.push(row);
    }
    Ok((report, stop_all))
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
