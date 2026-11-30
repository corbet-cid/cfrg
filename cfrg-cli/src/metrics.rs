//! The metrics file of the nightly run: Prometheus TEXT format for node_exporter's textfile collector (PROPOSAL of every name is
//! the observability session's, fixed by it). Rules: base units only (seconds, never days); no timestamp on a sample line; the whole
//! file is built once at the end of the run and written to a temporary name in the same directory, then renamed, so a reader never
//! sees half a file; the run's end timestamp is written only when the run reached its summary. The numbers are the very ones of the
//! summary (`daily::StepResult.counts`), so the file and the log cannot disagree.
use crate::daily::StepResult;
use std::fmt::Write as _;
use std::path::Path;

/// The steps the file reports.
const STEPS: [&str; 5] = ["native", "settings", "wiki", "copy", "releases"];
/// The services of `cfrg_copies` and the forges of the settings gauges.
const COPY_SERVICES: [&str; 4] = ["gitlab", "bitbucket", "github", "srv"];
const FORGES: [&str; 3] = ["gitlab", "bitbucket", "github"];

fn count(step: &StepResult, key: &str) -> u64 {
    step.counts.get(key).copied().unwrap_or(0)
}

/// Sums a per-service count over the steps that report it (each service's numbers come from one step; the others report zeros).
fn service(results: &[StepResult], service: &str, name: &str) -> u64 {
    let key = format!("svc.{service}.{name}");
    let values = results.iter().map(|r| count(r, &key));
    if name.ends_with("_max") {
        values.max().unwrap_or(0)
    } else {
        values.sum()
    }
}

/// The whole file. `end` is `None` when the run did not reach its summary: then no end timestamp is written.
pub fn render(results: &[StepResult], start: u64, end: Option<u64>) -> String {
    let mut out = String::new();
    let mut gauge = |name: &str, help: &str| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
    };
    gauge(
        "cfrg_run_start_timestamp_seconds",
        "Unix time the nightly cfrg run started.",
    );
    let _ = writeln!(out, "cfrg_run_start_timestamp_seconds {start}");
    if let Some(end) = end {
        let mut gauge = |name: &str, help: &str| {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
        };
        gauge(
            "cfrg_run_end_timestamp_seconds",
            "Unix time the nightly cfrg run reached its summary; the newest file wins.",
        );
        let _ = writeln!(out, "cfrg_run_end_timestamp_seconds {end}");
    }
    let mut section = |name: &str, help: &str, lines: Vec<String>| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
        for line in lines {
            let _ = writeln!(out, "{name}{line}");
        }
    };
    section(
        "cfrg_step_ok",
        "1 when the step of the run succeeded, 0 when it failed.",
        STEPS
            .iter()
            .filter_map(|s| results.iter().find(|r| r.name == *s))
            .map(|r| format!("{{step=\"{}\"}} {}", r.name, u8::from(r.ok)))
            .collect(),
    );
    section(
        "cfrg_step_errors",
        "Real errors the step counted (a failed step with no count shows 1).",
        STEPS
            .iter()
            .filter_map(|s| results.iter().find(|r| r.name == *s))
            .map(|r| {
                let errors = count(r, "errors");
                let errors = if !r.ok && errors == 0 { 1 } else { errors };
                format!("{{step=\"{}\"}} {errors}", r.name)
            })
            .collect(),
    );
    let mut copies = Vec::new();
    for svc in COPY_SERVICES {
        for (state, name) in [
            ("in_line", "in_line"),
            ("waiting", "waiting"),
            ("failing", "failing"),
        ] {
            copies.push(format!(
                "{{service=\"{svc}\",state=\"{state}\"}} {}",
                service(results, svc, name)
            ));
        }
    }
    section(
        "cfrg_copies",
        "Repositories per service and state (waiting = waiting for the gate, its budget, a stop, or empty/archived).",
        copies,
    );
    let per_forge = |name: &str| -> Vec<String> {
        FORGES
            .iter()
            .map(|svc| format!("{{service=\"{svc}\"}} {}", service(results, svc, name)))
            .collect()
    };
    section(
        "cfrg_settings_pending",
        "Settings corrections still pending per service.",
        per_forge("pending"),
    );
    section(
        "cfrg_settings_pending_oldest_age_seconds",
        "Age in seconds of the oldest pending correction per service (0 when none).",
        per_forge("oldest_age_seconds_max"),
    );
    section(
        "cfrg_service_stopped",
        "1 when the service answered with a rate limit or refusal and was stopped in this run.",
        per_forge("stopped_max"),
    );
    out
}

/// Writes `text` to a temporary file in the directory of `path` and renames it over `path`.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = directory.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("metrics")
    ));
    std::fs::write(&temporary, text)?;
    // node_exporter runs as another user: the file must be readable by it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o644))?;
    }
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn step(name: &'static str, ok: bool, counts: &[(&str, u64)]) -> StepResult {
        StepResult {
            name,
            ok,
            counts: counts
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    /// A tiny parser of the text format: `name{labels} value`, comments skipped; fails on a timestamp or a malformed line.
    fn parse(text: &str) -> BTreeMap<String, f64> {
        let mut samples = BTreeMap::new();
        for line in text
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            let (name, value) = line.rsplit_once(' ').expect("name and value");
            assert!(!name.contains(' '), "no timestamp, no stray space: {line}");
            samples.insert(name.to_string(), value.parse().expect("a number"));
        }
        samples
    }

    #[test]
    fn the_file_carries_the_summary_numbers_in_base_units_without_timestamps() {
        let results = vec![
            step("native", false, &[("errors", 9)]),
            step(
                "settings",
                true,
                &[
                    ("svc.github.in_line", 5),
                    ("svc.github.waiting", 3),
                    ("svc.github.pending", 4),
                    ("svc.github.oldest_age_seconds_max", 90_000),
                    ("svc.github.stopped_max", 1),
                    ("svc.gitlab.failing", 2),
                ],
            ),
            step(
                "copy",
                true,
                &[
                    ("svc.srv.in_line", 330),
                    ("svc.srv.waiting", 19),
                    ("svc.srv.failing", 0),
                ],
            ),
            step("releases", false, &[]),
        ];
        let text = render(&results, 1_000, Some(2_000));
        let m = parse(&text);
        assert_eq!(m["cfrg_run_start_timestamp_seconds"], 1000.0);
        assert_eq!(m["cfrg_run_end_timestamp_seconds"], 2000.0);
        assert_eq!(m["cfrg_step_ok{step=\"native\"}"], 0.0);
        assert_eq!(m["cfrg_step_ok{step=\"settings\"}"], 1.0);
        assert_eq!(m["cfrg_step_errors{step=\"native\"}"], 9.0);
        assert_eq!(
            m["cfrg_step_errors{step=\"releases\"}"], 1.0,
            "a failed step is at least one error"
        );
        assert!(
            !m.contains_key("cfrg_step_ok{step=\"wiki\"}"),
            "a step that did not run is not reported"
        );
        assert_eq!(m["cfrg_copies{service=\"github\",state=\"in_line\"}"], 5.0);
        assert_eq!(m["cfrg_copies{service=\"github\",state=\"waiting\"}"], 3.0);
        assert_eq!(m["cfrg_copies{service=\"srv\",state=\"in_line\"}"], 330.0);
        assert_eq!(m["cfrg_copies{service=\"srv\",state=\"waiting\"}"], 19.0);
        assert_eq!(m["cfrg_copies{service=\"gitlab\",state=\"failing\"}"], 2.0);
        assert_eq!(m["cfrg_settings_pending{service=\"github\"}"], 4.0);
        assert_eq!(
            m["cfrg_settings_pending_oldest_age_seconds{service=\"github\"}"],
            90_000.0
        );
        assert_eq!(
            m["cfrg_settings_pending_oldest_age_seconds{service=\"gitlab\"}"],
            0.0
        );
        assert_eq!(m["cfrg_service_stopped{service=\"github\"}"], 1.0);
        assert_eq!(m["cfrg_service_stopped{service=\"bitbucket\"}"], 0.0);
        assert!(!text.contains("_days"), "base units only");
    }

    #[test]
    fn a_run_that_did_not_reach_its_summary_has_no_end_timestamp() {
        let text = render(&[], 5, None);
        assert!(text.contains("cfrg_run_start_timestamp_seconds 5"));
        assert!(!text.contains("cfrg_run_end_timestamp_seconds"));
    }

    #[test]
    fn the_file_is_replaced_whole_through_a_temporary_name_in_the_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cfrg.prom");
        write_atomic(&file, "old 1\n").unwrap();
        write_atomic(&file, "new 2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new 2\n");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["cfrg.prom"], "no temporary file is left behind");
    }
}
