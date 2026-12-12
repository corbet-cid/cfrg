//! Event hooks that run an external command per event (slot-a consolidation, R56: cfrg-serve is the ONE receiver).
//!
//! Each hook is its own module: it knows its path and turns a verified Forgejo payload into a [`Job`] (a command key and
//! the arguments to append). The command itself is configuration (`hook_commands`, argv by key), so the service stays
//! free of provider code. Jobs run one at a time in a worker; the release hand-off has a worker of its own, so a minutes-long
//! copy or gate backlog never holds a published release back (or loses it with the pod). A job already queued for the same
//! key is dropped as a duplicate. One attempt per event (R30): nothing is retried; the next event, or the daily drift run, repairs a failure.
use crate::server::{log, Bridge};
use http::HeaderMap;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::mpsc;

pub mod copy;
pub mod downsync;
pub mod enroll;
pub mod gate;
pub mod handoff;
pub mod lockrefresh;
pub mod place;
pub mod rebasered;
pub mod replicate;
pub mod store;

/// One unit of work: run `hook_commands[command]` with `args` appended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub command: &'static str,
    /// Identity for de-duplication of queued jobs.
    pub key: String,
    pub args: Vec<String>,
}

type Planner = fn(&HeaderMap, &Value) -> Option<Job>;

/// path -> planner. THE registration point: one row per hook module.
const HOOKS: &[(&str, Planner)] = &[
    (copy::PATH, copy::plan),
    (downsync::PATH, downsync::plan),
    (enroll::PATH, enroll::plan),
    (gate::PATH, gate::plan),
    (handoff::PATH, handoff::plan),
    (lockrefresh::PATH, lockrefresh::plan),
    (place::PATH, place::plan),
    (rebasered::PATH, rebasered::plan),
    (replicate::PATH, replicate::plan),
    (store::PATH, store::plan),
];

pub fn lookup(path: &str) -> Option<&'static str> {
    HOOKS.iter().find(|(p, _)| *p == path).map(|(p, _)| *p)
}

pub fn plan(path: &str, headers: &HeaderMap, payload: &Value) -> Option<Job> {
    HOOKS
        .iter()
        .find(|(p, _)| *p == path)
        .and_then(|(_, f)| f(headers, payload))
}

pub(crate) fn event(headers: &HeaderMap) -> &str {
    ["x-forgejo-event", "x-gitea-event"]
        .iter()
        .find_map(|n| headers.get(*n).and_then(|v| v.to_str().ok()))
        .unwrap_or("")
}

/// `OWNER/REPO` as the forge spells it.
pub(crate) fn valid_repo(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.len() <= 100
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    matches!(s.split_once('/'), Some((o, r)) if part(o) && part(r) && !r.contains('/'))
}

/// Green runs dropped by [`rebasered::plan`] since the process started; every `filtered` log line carries the running total.
static FILTERED: AtomicU64 = AtomicU64::new(0);
/// Pushes dropped by [`replicate::decide`] (a repository the replication does not cover) since the process started.
static REPLICATE_FILTERED: AtomicU64 = AtomicU64::new(0);

/// Commands with their own worker (seconds-long, time-critical): the rest share the one slow worker.
const FAST: &[&str] = &["handoff"];
/// Commands that hand an event on to the cluster (the deployment's command records it for a separate job starter, so the
/// internet-facing service never holds the right to start a Job): their own worker, so a slow or unreachable cluster API
/// never delays a copy or a handoff.
const JOBS: &[&str] = &["rebasered", "replicate", "store"];

/// The queue: a bounded channel per worker plus the set of keys waiting in them.
pub struct Queue {
    tx: mpsc::Sender<Job>,
    fast_tx: mpsc::Sender<Job>,
    jobs_tx: mpsc::Sender<Job>,
    pending: Mutex<HashSet<String>>,
}

impl Queue {
    /// The queue and its three receivers: the slow worker's, the fast worker's, the jobs worker's.
    pub fn new() -> (
        Self,
        mpsc::Receiver<Job>,
        mpsc::Receiver<Job>,
        mpsc::Receiver<Job>,
    ) {
        let (tx, rx) = mpsc::channel(256);
        let (fast_tx, fast_rx) = mpsc::channel(256);
        let (jobs_tx, jobs_rx) = mpsc::channel(256);
        (
            Self {
                tx,
                fast_tx,
                jobs_tx,
                pending: Mutex::new(HashSet::new()),
            },
            rx,
            fast_rx,
            jobs_rx,
        )
    }

    /// "queued", "duplicate" or "busy".
    pub fn enqueue(&self, job: Job) -> &'static str {
        let id = format!("{}/{}", job.command, job.key);
        if !self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone())
        {
            return "duplicate";
        }
        let tx = if FAST.contains(&job.command) {
            &self.fast_tx
        } else if JOBS.contains(&job.command) {
            &self.jobs_tx
        } else {
            &self.tx
        };
        if tx.try_send(job).is_err() {
            self.forget(&id);
            return "busy";
        }
        "queued"
    }

    pub fn forget(&self, id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }
}

/// A verified event for `path`: plan it, check the command is configured, queue it. -> (status, text)
pub fn accept(
    bridge: &Arc<Bridge>,
    path: &str,
    headers: &HeaderMap,
    payload: &Value,
) -> (u16, &'static str) {
    let Some(job) = plan(path, headers, payload) else {
        if path == rebasered::PATH {
            if let Some((repository, reference)) = rebasered::filtered(headers, payload) {
                // a green run that can change nothing: not queued, so it cannot shadow a real event of the same key
                let total = FILTERED.fetch_add(1, Ordering::Relaxed) + 1;
                log(
                    "filtered",
                    json!({"kind": "hook", "command": "rebasered", "repository": repository, "ref": reference, "filtered_total": total}),
                );
            }
        }
        return (200, "ignored"); // another event or action: the sender must not retry
    };
    if path == replicate::PATH {
        match replicate::decide(bridge.ctx().cfg.replicate_list.as_deref(), &job.key) {
            replicate::Verdict::Queue => {}
            replicate::Verdict::Unfiltered(reason) => log(
                "unfiltered",
                json!({"kind": "hook", "command": "replicate", "repository": job.key, "reason": reason}),
            ),
            replicate::Verdict::Filtered => {
                // a push to a repository the replication does not cover: not queued, so it starts no run
                let total = REPLICATE_FILTERED.fetch_add(1, Ordering::Relaxed) + 1;
                log(
                    "filtered",
                    json!({"kind": "hook", "command": "replicate", "repository": job.key, "filtered_total": total}),
                );
                return (200, "ignored");
            }
        }
    }
    if !bridge.ctx().cfg.hook_commands.contains_key(job.command) {
        log(
            "refused",
            json!({"path": path, "reason": "no command configured"}),
        );
        return (503, "hook is not configured");
    }
    let (command, key) = (job.command, job.key.clone());
    let state = bridge.hooks.enqueue(job);
    log(
        "accepted",
        json!({"kind": "hook", "command": command, "key": key, "state": state}),
    );
    match state {
        "busy" => (503, "busy"),
        s => (202, s),
    }
}

/// The jobs `start_commands` asks for: one per configured key, no arguments, key `start`. Unconfigured keys are skipped.
pub fn start_jobs(cfg: &crate::config::Config) -> Vec<Job> {
    let mut jobs = Vec::new();
    for name in &cfg.start_commands {
        if !cfg.hook_commands.contains_key(name) {
            log(
                "refused",
                json!({"kind": "start", "command": name, "reason": "no command configured"}),
            );
            continue;
        }
        // Once per process start and bounded by the configuration: leaking the name is the static lifetime `Job` wants.
        let command: &'static str = Box::leak(name.clone().into_boxed_str());
        jobs.push(Job {
            command,
            key: "start".into(),
            args: vec![],
        });
    }
    jobs
}

/// Queue the start jobs (see `start_jobs`); one log line each.
pub fn queue_start(bridge: &Arc<Bridge>) {
    for job in start_jobs(&bridge.ctx().cfg) {
        let command = job.command;
        let state = bridge.hooks.enqueue(job);
        log(
            "accepted",
            json!({"kind": "start", "command": command, "key": "start", "state": state}),
        );
    }
}

/// A worker: jobs in order, each a child process, one log line with the exit status.
pub fn run(bridge: Arc<Bridge>, mut rx: mpsc::Receiver<Job>) {
    tokio::spawn(async move {
        while let Some(job) = rx.recv().await {
            bridge.hooks.forget(&format!("{}/{}", job.command, job.key));
            let exit = match bridge.ctx().cfg.hook_commands.get(job.command) {
                Some(argv) if !argv.is_empty() => tokio::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .args(&job.args)
                    .status()
                    .await
                    .ok()
                    .and_then(|s| s.code())
                    .unwrap_or(1),
                _ => 1,
            };
            log(
                "done",
                json!({"kind": "hook", "command": job.command, "key": job.key, "exit": exit}),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_jobs_queue_only_configured_keys_without_arguments() {
        let cfg: crate::config::Config = serde_json::from_value(json!({
            "forge_api": "https://forge.example.org/api/v1",
            "forge_web": "https://forge.example.org",
            "github": {"api": "https://api.example.org", "uploads": "https://up.example.org", "orgs": []},
            "gitlab": {"api": "https://gl.example.org/api/v4", "groups": []},
            "hook_commands": {"copy": ["/hooks/copy.sh"]},
            "start_commands": ["copy", "absent"],
        }))
        .unwrap();
        let jobs = start_jobs(&cfg);
        assert_eq!(
            jobs,
            vec![Job {
                command: "copy",
                key: "start".into(),
                args: vec![],
            }]
        );
        let (q, mut rx, _fast, _jobs) = Queue::new();
        assert_eq!(q.enqueue(jobs[0].clone()), "queued");
        assert_eq!(rx.try_recv().unwrap().command, "copy");
    }

    #[test]
    fn cluster_job_commands_have_their_own_lane() {
        let (q, mut rx, mut fast, mut jobs) = Queue::new();
        let job = |command| Job {
            command,
            key: "all".into(),
            args: vec![],
        };
        assert_eq!(q.enqueue(job("replicate")), "queued");
        assert_eq!(q.enqueue(job("replicate")), "duplicate");
        assert_eq!(q.enqueue(job("rebasered")), "queued");
        assert_eq!(q.enqueue(job("copy")), "queued");
        assert_eq!(jobs.try_recv().unwrap().command, "replicate");
        assert_eq!(jobs.try_recv().unwrap().command, "rebasered");
        assert_eq!(rx.try_recv().unwrap().command, "copy");
        assert!(fast.try_recv().is_err());
    }

    #[test]
    fn no_start_commands_means_no_start_jobs() {
        let cfg: crate::config::Config = serde_json::from_value(json!({
            "forge_api": "https://forge.example.org/api/v1",
            "forge_web": "https://forge.example.org",
            "github": {"api": "https://api.example.org", "uploads": "https://up.example.org", "orgs": []},
            "gitlab": {"api": "https://gl.example.org/api/v4", "groups": []},
            "hook_commands": {"copy": ["/hooks/copy.sh"]},
        }))
        .unwrap();
        assert!(start_jobs(&cfg).is_empty());
    }

    #[test]
    fn queue_drops_a_duplicate_until_taken() {
        let (q, mut rx, _fast, _jobs) = Queue::new();
        let job = || Job {
            command: "copy",
            key: "a/b".into(),
            args: vec![],
        };
        assert_eq!(q.enqueue(job()), "queued");
        assert_eq!(q.enqueue(job()), "duplicate");
        let taken = rx.try_recv().unwrap();
        q.forget(&format!("{}/{}", taken.command, taken.key));
        assert_eq!(q.enqueue(job()), "queued");
    }

    #[test]
    fn handoff_has_its_own_lane() {
        let (q, mut rx, mut fast, _jobs) = Queue::new();
        let job = |command| Job {
            command,
            key: "a/b".into(),
            args: vec![],
        };
        assert_eq!(q.enqueue(job("gate")), "queued");
        assert_eq!(q.enqueue(job("handoff")), "queued");
        assert_eq!(rx.try_recv().unwrap().command, "gate");
        assert_eq!(fast.try_recv().unwrap().command, "handoff");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn repo_shape() {
        assert!(valid_repo("corbet-cid/cfrg"));
        assert!(!valid_repo("a/b/c") && !valid_repo("../x") && !valid_repo("a/"));
    }
}
