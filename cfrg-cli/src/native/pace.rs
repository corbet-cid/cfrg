//! Per-service request pacing for the settings sweep (PROPOSAL of every default: the owner confirms).
//!
//! A service (GitHub, GitLab, Bitbucket) gets a minimum interval between two of its writing requests and an optional budget of
//! writing requests per run. The budget counts REQUESTS, not repositories: a repository whose corrections fit one PATCH costs one.
//! Reads are not paced here (the transport spaces them). The clock is injected, so the spacing is tested without sleeping.
//! A 403, a 429 or a `retry-after` stops the service in the transport itself (no retry loop here).
use cfrg::{
    native::http::{Request, Response, Transport},
    Result,
};

/// The text of the error a spent budget raises; the settings pass turns it into the state `write-budget-spent`.
pub const BUDGET_MARK: &str = "request budget of the service is spent";

pub trait Clock {
    /// Seconds since the epoch.
    fn now(&self) -> u64;
    fn sleep(&mut self, seconds: u64);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
    fn sleep(&mut self, seconds: u64) {
        std::thread::sleep(std::time::Duration::from_secs(seconds));
    }
}

/// The spacing and the budget of one service for one run.
pub struct Gate {
    interval: u64,
    budget: Option<u64>,
    used: u64,
    next: u64,
}

impl Gate {
    pub fn new(interval: u64, budget: Option<u64>) -> Self {
        Self {
            interval,
            budget,
            used: 0,
            next: 0,
        }
    }
    /// The defaults per service name (`github`, `gitlab`, `bitbucket`): GitHub one write every 30 s and at most 240 a run,
    /// the others one every 3 s without a cap. `interval` and `budget` override them when given.
    pub fn for_service(service: &str, interval: Option<u64>, budget: Option<u64>) -> Self {
        let (i, b) = match service {
            "github" => (30, Some(240)),
            _ => (3, None),
        };
        Self::new(interval.unwrap_or(i), budget.or(b))
    }
    pub fn spent(&self) -> bool {
        self.budget.is_some_and(|b| self.used >= b)
    }
    pub fn used(&self) -> u64 {
        self.used
    }
}

/// A transport that spaces and counts the writing requests of one service.
pub struct Paced<'a, C: Clock> {
    pub inner: &'a mut dyn Transport,
    pub gate: &'a mut Gate,
    pub clock: &'a mut C,
}

impl<C: Clock> Transport for Paced<'_, C> {
    fn send(&mut self, request: Request) -> Result<Response> {
        if request.method == "GET" {
            return self.inner.send(request);
        }
        if self.gate.spent() {
            return Err(BUDGET_MARK.into());
        }
        let now = self.clock.now();
        if now < self.gate.next {
            self.clock.sleep(self.gate.next - now);
        }
        self.gate.used += 1;
        let answer = self.inner.send(request);
        self.gate.next = self.clock.now() + self.gate.interval;
        answer
    }
    fn resolve(&mut self, scope: &str) -> Result<()> {
        self.inner.resolve(scope)
    }
    fn note(&mut self, kind: &str, key: &str, value: &str) -> Result<()> {
        self.inner.note(kind, key, value)
    }
    fn recorded(&self, kind: &str, key: &str) -> Option<String> {
        self.inner.recorded(kind, key)
    }
    fn credential(&self, env: &str, path: &str) -> Option<String> {
        self.inner.credential(env, path)
    }
}

/// When each pending correction was first seen, so that the age of the oldest one is a number (the lag the owner alerts on).
/// Kept in a small JSON file beside the state; a destination leaves it when its settings converge.
#[derive(Default)]
pub struct Lag {
    first_seen: std::collections::BTreeMap<String, u64>,
}

/// A pending correction older than this is a finding (red); younger is waiting.
pub const MAX_LAG_SECS: u64 = 24 * 3600;

impl Lag {
    pub fn load(path: &std::path::Path) -> Self {
        let first_seen = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["first_seen"].as_object().cloned())
            .map(|m| {
                m.into_iter()
                    .filter_map(|(k, v)| v.as_u64().map(|t| (k, t)))
                    .collect()
            })
            .unwrap_or_default();
        Self { first_seen }
    }
    pub fn save(&self, path: &std::path::Path) {
        let _ = std::fs::write(
            path,
            serde_json::json!({"first_seen": self.first_seen}).to_string(),
        );
    }
    /// `pending`: the destination has corrections not yet written. A converged one is forgotten.
    pub fn observe(&mut self, destination: &str, pending: bool, now: u64) {
        if pending {
            self.first_seen.entry(destination.into()).or_insert(now);
        } else {
            self.first_seen.remove(destination);
        }
    }
    /// When the oldest pending correction of this repository (any service) was first seen.
    pub fn first_seen_of(&self, path: &str) -> Option<u64> {
        self.first_seen
            .iter()
            .filter(|(k, _)| k.rsplit_once(':').is_some_and(|(_, p)| p == path))
            .map(|(_, t)| *t)
            .min()
    }
    /// How many are pending on one service (`github`, `gitlab`, `bitbucket`) and the age in seconds of the oldest.
    pub fn report_for(&self, service: &str, now: u64) -> (u64, u64) {
        let prefix = format!("{service}:");
        let times: Vec<u64> = self
            .first_seen
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, t)| *t)
            .collect();
        let oldest = times
            .iter()
            .map(|t| now.saturating_sub(*t))
            .max()
            .unwrap_or(0);
        (times.len() as u64, oldest)
    }
    /// How many are pending and the age in seconds of the oldest.
    pub fn report(&self, now: u64) -> (u64, u64) {
        let oldest = self
            .first_seen
            .values()
            .map(|t| now.saturating_sub(*t))
            .max()
            .unwrap_or(0);
        (self.first_seen.len() as u64, oldest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cfrg::native::Endpoint;
    use serde_json::Value;

    struct FakeClock {
        now: u64,
        slept: Vec<u64>,
    }
    impl Clock for FakeClock {
        fn now(&self) -> u64 {
            self.now
        }
        fn sleep(&mut self, seconds: u64) {
            self.slept.push(seconds);
            self.now += seconds;
        }
    }
    struct Fake {
        sent: Vec<&'static str>,
    }
    impl Transport for Fake {
        fn send(&mut self, request: Request) -> Result<Response> {
            self.sent.push(request.method);
            Ok(Response {
                status: 200,
                body: Value::Null,
            })
        }
    }
    fn request(method: &'static str) -> Request {
        Request {
            endpoint: Endpoint {
                origin: "https://x".into(),
                token_env: "T".into(),
            },
            auth: cfrg::native::http::Auth::Token,
            method,
            path: "/p".into(),
            body: None,
            scope: "s".into(),
            creation: false,
        }
    }

    #[test]
    fn writes_are_spaced_by_the_interval_reads_are_not_and_the_budget_counts_requests() {
        let mut inner = Fake { sent: vec![] };
        let mut gate = Gate::new(30, Some(3));
        let mut clock = FakeClock {
            now: 1000,
            slept: vec![],
        };
        let mut paced = Paced {
            inner: &mut inner,
            gate: &mut gate,
            clock: &mut clock,
        };
        for method in ["PATCH", "GET", "PUT", "GET", "PUT"] {
            paced.send(request(method)).unwrap();
        }
        let error = paced.send(request("PATCH")).err().unwrap().to_string();
        assert!(error.contains(BUDGET_MARK), "{error}");
        assert_eq!(
            clock.slept,
            [30, 30],
            "the first write does not wait, the next two wait the interval"
        );
        assert_eq!(
            inner.sent.len(),
            5,
            "the refused request never reaches the service"
        );
        assert_eq!(gate.used(), 3);
        assert!(gate.spent());
    }

    #[test]
    fn the_defaults_are_per_service_and_can_be_overridden() {
        assert_eq!(
            (
                Gate::for_service("github", None, None).interval,
                Gate::for_service("github", None, None).budget
            ),
            (30, Some(240))
        );
        let gitlab = Gate::for_service("gitlab", None, None);
        assert_eq!((gitlab.interval, gitlab.budget), (3, None));
        let custom = Gate::for_service("bitbucket", Some(5), Some(7));
        assert_eq!((custom.interval, custom.budget), (5, Some(7)));
    }

    #[test]
    fn the_lag_keeps_the_first_sighting_forgets_converged_and_orders_oldest_first() {
        let mut lag = Lag::default();
        lag.observe("o/b", true, 200);
        lag.observe("o/a", true, 100);
        lag.observe("o/b", true, 900); // still pending: the first sighting stays
        lag.observe("o/c", true, 300);
        lag.observe("o/c", false, 400); // converged
        assert_eq!(lag.report(1100), (2, 1000));
        assert!(lag.report(100 + MAX_LAG_SECS + 1).1 > MAX_LAG_SECS);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lag.json");
        lag.save(&file);
        assert_eq!(Lag::load(&file).report(1100), (2, 1000));
        assert_eq!(lag.report_for("github", 1100), (0, 0));
        assert_eq!(Lag::load(&dir.path().join("none")).report(5), (0, 0));
        assert_eq!(lag.first_seen_of("a"), None);
        lag.observe("github:o/a", true, 50);
        lag.observe("gitlab:o/a", true, 70);
        assert_eq!(
            lag.first_seen_of("o/a"),
            Some(50),
            "the oldest of any service orders the repository"
        );
    }
}
