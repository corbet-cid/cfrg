//! The write budget of `cfrg relations --apply`.
//!
//! Every write of this command is counted as one push of its organisation, against the same
//! bounds the GitHub write gate keeps for pushes (`cfrg::gate::Budgets`): so many per hour for one
//! organisation, so many per hour and per day overall, and a gap between two writes to one
//! repository. The bounds come from the gate's own configuration (`--gate-config`), so the owner
//! changes them in one place; without a file the gate's built-in defaults apply.
//!
//! A write that does not fit is not made and not waited for: the output stays different from what
//! the forge holds and the next run offers it again (the daily catch-up, or any later run). A run
//! therefore ends in seconds whatever the size of the change, and a change that touches many
//! outputs reaches the forge over hours, exactly as a burst of pushes would reach GitHub through
//! the gate. The ledger is append-only, one line per write, recorded before the write is made, so a
//! crash can only count a write that did not happen.
use cfrg::{gate::Budgets, Result};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

/// One write: when, for which organisation, to which repository.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    at: u64,
    org: String,
    repository: String,
}

/// The bounds, from the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bounds {
    pub per_hour: u64,
    pub per_day: u64,
    pub per_org_hour: u64,
    pub repository_gap: u64,
}

impl Bounds {
    pub fn from_budgets(budgets: &Budgets) -> Bounds {
        Bounds {
            per_hour: budgets.pushes_per_hour,
            per_day: budgets.pushes_per_day,
            per_org_hour: budgets.org_pushes_per_hour,
            repository_gap: budgets.repo_min_gap_secs,
        }
    }

    /// The `budgets` of a gate configuration file (any other key is not read); the gate's defaults
    /// when no file is given.
    pub fn from_gate_config(text: Option<&str>) -> Result<Bounds> {
        let budgets = match text {
            None => Budgets::default(),
            Some(text) => {
                let value: serde_json::Value = serde_json::from_str(text)?;
                match value.get("budgets") {
                    Some(budgets) => serde_json::from_value(budgets.clone())?,
                    None => Budgets::default(),
                }
            }
        };
        Ok(Bounds::from_budgets(&budgets))
    }
}

/// What the bounds say about one more write.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Go,
    /// Not now: the earliest time (Unix seconds) at which the write fits.
    Later(u64),
}

pub struct Pace {
    bounds: Bounds,
    path: Option<PathBuf>,
    entries: Vec<Entry>,
    clock: Box<dyn Fn() -> u64>,
}

pub fn system_clock() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The earliest time at which fewer than `limit` of the writes (their times, oldest first) are
/// inside a window of `span` seconds; `None` when that is already so at `now`.
fn opens(times: &[u64], now: u64, span: u64, limit: u64) -> Option<u64> {
    let inside: Vec<u64> = times.iter().copied().filter(|t| t + span > now).collect();
    let n = inside.len() as u64;
    if limit == 0 {
        // a bound of nothing: no write ever fits
        return Some(now + span);
    }
    if n < limit {
        return None;
    }
    // drop the oldest (n - limit + 1) writes out of the window
    let last_to_leave = inside[(n - limit) as usize];
    Some(last_to_leave + span)
}

impl Pace {
    /// The ledger of `state` (created on the first write). Writes older than a day no longer count
    /// and are left behind when the ledger is read.
    pub fn open(state: &Path, bounds: Bounds) -> Result<Pace> {
        Pace::with_clock(state, bounds, Box::new(system_clock))
    }

    pub fn with_clock(state: &Path, bounds: Bounds, clock: Box<dyn Fn() -> u64>) -> Result<Pace> {
        let path = state.join("writes.jsonl");
        let now = clock();
        let mut entries = Vec::new();
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                let value: serde_json::Value = match serde_json::from_str(line) {
                    Ok(value) => value,
                    // a line cut off by a crash counts for nothing
                    Err(_) => continue,
                };
                let (Some(at), Some(org), Some(repository)) = (
                    value["at"].as_u64(),
                    value["org"].as_str(),
                    value["repository"].as_str(),
                ) else {
                    continue;
                };
                if at + DAY > now {
                    entries.push(Entry {
                        at,
                        org: org.to_owned(),
                        repository: repository.to_owned(),
                    });
                }
            }
        }
        Ok(Pace {
            bounds,
            path: Some(path),
            entries,
            clock,
        })
    }

    /// A pace that keeps its ledger in memory only.
    #[cfg(test)]
    pub fn in_memory(bounds: Bounds, clock: Box<dyn Fn() -> u64>) -> Pace {
        Pace {
            bounds,
            path: None,
            entries: Vec::new(),
            clock,
        }
    }

    /// May one write to `repository` of `org` be made now?
    pub fn verdict(&self, org: &str, repository: &str) -> Verdict {
        let now = (self.clock)();
        let all: Vec<u64> = self.entries.iter().map(|e| e.at).collect();
        let of_org: Vec<u64> = self
            .entries
            .iter()
            .filter(|e| e.org == org)
            .map(|e| e.at)
            .collect();
        let mut latest: Option<u64> = None;
        let mut later = |slot: Option<u64>| {
            if let Some(slot) = slot {
                latest = Some(latest.map_or(slot, |l| l.max(slot)));
            }
        };
        later(opens(&all, now, HOUR, self.bounds.per_hour));
        later(opens(&all, now, DAY, self.bounds.per_day));
        later(opens(&of_org, now, HOUR, self.bounds.per_org_hour));
        let last_here = self
            .entries
            .iter()
            .filter(|e| e.repository == repository)
            .map(|e| e.at)
            .max();
        later(last_here.and_then(|at| {
            let slot = at + self.bounds.repository_gap;
            (slot > now).then_some(slot)
        }));
        match latest {
            None => Verdict::Go,
            Some(slot) => Verdict::Later(slot),
        }
    }

    /// Record a write that is about to be made. The line is on disk before this returns.
    pub fn record(&mut self, org: &str, repository: &str) -> Result<()> {
        let at = (self.clock)();
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            writeln!(
                file,
                "{}",
                serde_json::json!({"at": at, "org": org, "repository": repository})
            )?;
            file.sync_data()?;
        }
        self.entries.push(Entry {
            at,
            org: org.to_owned(),
            repository: repository.to_owned(),
        });
        Ok(())
    }

    /// The writes in the ledger: `(time, organisation, repository)`.
    #[cfg(test)]
    pub fn writes(&self) -> Vec<(u64, String, String)> {
        self.entries
            .iter()
            .map(|e| (e.at, e.org.clone(), e.repository.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    fn bounds() -> Bounds {
        Bounds {
            per_hour: 12,
            per_day: 60,
            per_org_hour: 6,
            repository_gap: 600,
        }
    }

    fn clock(now: &Rc<Cell<u64>>) -> Box<dyn Fn() -> u64> {
        let now = Rc::clone(now);
        Box::new(move || now.get())
    }

    #[test]
    fn the_bounds_are_the_budgets_of_the_gate_configuration_or_the_gates_defaults() {
        let bounds = Bounds::from_gate_config(Some(
            r#"{"budgets": {"pushes_per_hour": 12, "pushes_per_day": 60, "org_pushes_per_hour": 6, "repo_min_gap_secs": 600}, "repos": {}}"#,
        ))
        .unwrap();
        assert_eq!(bounds, self::bounds());
        let defaults = Bounds::from_gate_config(None).unwrap();
        assert_eq!(
            defaults,
            Bounds::from_budgets(&Budgets::default()),
            "no file: the gate's own defaults"
        );
        assert!(Bounds::from_gate_config(Some("{")).is_err());
        assert!(
            Bounds::from_gate_config(Some(r#"{"budgets": {"pushes_per_hour": "x"}}"#)).is_err()
        );
    }

    #[test]
    fn a_window_opens_when_enough_old_writes_have_left_it() {
        // limit 3 in an hour: three writes at 0, 100, 200
        assert_eq!(opens(&[0, 100, 200], 300, HOUR, 3), Some(HOUR));
        // two inside: room
        assert_eq!(opens(&[0, 100], 300, HOUR, 3), None);
        // the first has left at 3600: only two inside
        assert_eq!(opens(&[0, 100, 200], HOUR, HOUR, 3), None);
        // limit 1: the only write must leave
        assert_eq!(opens(&[500], 600, HOUR, 1), Some(500 + HOUR));
    }

    #[test]
    fn the_per_organisation_hour_the_overall_hour_and_the_repository_gap_each_hold() {
        let now = Rc::new(Cell::new(10_000));
        let mut pace = Pace::in_memory(bounds(), clock(&now));
        for i in 0..6 {
            assert_eq!(pace.verdict("a", &format!("a/r{i}")), Verdict::Go);
            pace.record("a", &format!("a/r{i}")).unwrap();
        }
        // the seventh of the same organisation waits for the first to leave the hour
        assert_eq!(pace.verdict("a", "a/r9"), Verdict::Later(10_000 + HOUR));
        // another organisation is free
        assert_eq!(pace.verdict("b", "b/r"), Verdict::Go);
        for i in 0..6 {
            pace.record("b", &format!("b/r{i}")).unwrap();
        }
        // twelve in the hour: nobody writes
        assert_eq!(pace.verdict("c", "c/r"), Verdict::Later(10_000 + HOUR));
        // the gap of one repository: after the hour it is free again
        now.set(10_000 + HOUR);
        assert_eq!(pace.verdict("a", "a/r0"), Verdict::Go);
        pace.record("a", "a/r0").unwrap();
        now.set(10_000 + HOUR + 599);
        assert_eq!(
            pace.verdict("a", "a/r0"),
            Verdict::Later(10_000 + HOUR + 600)
        );
    }

    #[test]
    fn the_ledger_survives_a_run_and_ignores_a_cut_off_line_and_old_writes() {
        let dir = tempfile::tempdir().unwrap();
        let now = Rc::new(Cell::new(1_000_000));
        {
            let mut pace = Pace::with_clock(dir.path(), bounds(), clock(&now)).unwrap();
            pace.record("a", "a/x").unwrap();
        }
        // an old write, and a line that a crash cut off
        let path = dir.path().join("writes.jsonl");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"at\": 5, \"org\": \"a\", \"repository\": \"a/old\"}\n{\"at\": 99");
        fs::write(&path, text).unwrap();
        let pace = Pace::with_clock(dir.path(), bounds(), clock(&now)).unwrap();
        assert_eq!(
            pace.writes(),
            vec![(1_000_000, "a".to_owned(), "a/x".to_owned())]
        );
        assert_eq!(pace.verdict("a", "a/x"), Verdict::Later(1_000_600));
    }
}
