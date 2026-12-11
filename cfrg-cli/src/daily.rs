//! `cfrg daily`: the one daily run of the bridge as a scheduler runs it (a Kubernetes CronJob, a systemd timer, cron).
//!
//! Eight steps, in this order, each ALONE: a failing step is logged and the next one still runs; the command exits non-zero when any step
//! failed, so the job fails. (Renovate is not one of them: run it as its own job.) A step whose code or credential is not ready is a NO-OP that says so (and succeeds):
//!   native       `cfrg native` drift reconcile (`--operation plan` when dry), when `forgejo-token` is there (it reads the per-credential files of the credentials directory like the relay)
//!   settings     `cfrg native --operation settings --apply` (copy settings, bounded by `--max-writes`), behind the GitHub gate's kill switch and pause folder
//!   wiki         `cfrg native --operation wiki --apply` (copy wikis, bounded pushes), same gate files and the wiki deploy key
//!   sweep        `cfrg relay sweep` (dry: only objects pending for ten years, a connection test of the database login)
//!   releases     `cfrg-serve release-resume`: finishes the release uploads a restart cut off (the journal `release_intents`), when the serve config is there
//!   releases     `cfrg-serve release-resume`: finishes the open release intents
//!   copy         the git copy of every repository (the script of `/hooks/copy` without a repository): the catch-up for a missed push or new-repository event
//!   relations    the relations of every repository (the script of `/hooks/relations` without a repository): the catch-up for a missed event, a rename and a run an event could not make
//!   gitlab-key   the GitLab key renewal (`--gitlab-key-script`), when the credentials gitlab_token and forgejo_push are there; dry: nothing is due (a connection test)
//!
//! `--operation resolve` of `cfrg native` prints the declared and derived rows as one placement.
//! `--only native,settings --repository OWNER/REPO` runs those steps for one repository: `/hooks/place` (a repository placed on the forge's event).
//!
//! The database connection string is built here from the files `host port dbname username password` of the credentials directory
//! (a mounted Secret or a systemd credential directory) and handed to the child as `CFRG_RELAY_DATABASE`; it never appears in an argument or in the output.
use cfrg::Result;
use clap::Args;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Args)]
pub struct Options {
    /// The directory of the credential files (default: `$CREDENTIALS_DIRECTORY`).
    #[arg(long, env = "CFRG_CREDENTIALS_DIRECTORY")]
    credentials_dir: PathBuf,
    #[arg(long, env = "CFRG_RELAY_CONFIG")]
    config: PathBuf,
    #[arg(long, env = "CFRG_PLACEMENT")]
    placement: PathBuf,
    /// Persistent state of `cfrg native`.
    #[arg(long, default_value = "/work/state")]
    state: PathBuf,
    /// CA file the database certificate is verified against (NOT `SSL_CERT_FILE`: that stays the public roots, which the providers and the key renewal need).
    #[arg(long, env = "CFRG_DAILY_CA", default_value = "/ca/ca.crt")]
    ca: PathBuf,
    /// The GitLab key renewal script: a script you provide (run with bash).
    #[arg(long, default_value = "/scripts/gitlab-key-renew.sh")]
    gitlab_key_script: PathBuf,
    /// The GitHub write gate's directory (its volume): `<dir>/kill` is the kill switch (the Frankfurt gate's `/state/kill`), `<dir>/paused` the pause folder. Without the directory the `settings` and `wiki` steps refuse.
    #[arg(long, default_value = "/gate")]
    gate_dir: PathBuf,
    /// The GitHub gate's catalogue (its `gate-config.json`, the ConfigMap `github-gate-files`): the `settings` step writes a GitHub copy
    /// only when the catalogue lists it (`github_copy_owned`). Without the file no GitHub copy is owned and none is written.
    #[arg(long, default_value = "/gate-files/gate-config.json")]
    gate_catalog: PathBuf,
    /// The serve configuration (for the `releases` step: forge addresses, organisations, the relay database login).
    #[arg(long, default_value = "/app/serve-config.json")]
    serve_config: PathBuf,
    /// The git copy's script, the very one `cfrg-serve`'s `/hooks/copy` runs per push (`hook_commands.copy`): the `copy` step runs it
    /// WITHOUT a repository, so it covers every repository the forge lists (the catch-up for a missed event).
    #[arg(long, default_value = "/hooks/copy.sh")]
    copy_script: PathBuf,
    /// The relations script, the very one `cfrg-serve`'s `/hooks/relations` runs per event (`hook_commands.relations`): the `relations`
    /// step runs it WITHOUT a repository, so it derives every repository again (the catch-up for a missed event, a rename and a run an event could not make).
    #[arg(long, default_value = "/hooks/relations.sh")]
    relations_script: PathBuf,
    /// Writes of one `settings` run and pushes of one `wiki` run (bounded per run).
    #[arg(long, default_value_t = 20)]
    max_writes: usize,
    /// Override of the wiki deploy key's id on GitLab (it is otherwise found by the key's fingerprint).
    #[arg(long, env = "DAILY_WIKI_KEY_ID")]
    wiki_key_id: Option<u64>,
    /// The Prometheus text file the run writes at its end (node_exporter's textfile directory); absent: nothing is written.
    #[arg(long, env = "CFRG_METRICS_FILE")]
    metrics_file: Option<PathBuf>,
    /// The directory of the settings lag books (when each pending correction was first seen); it must outlive the run.
    #[arg(long, env = "CFRG_LAG_DIR")]
    lag_dir: Option<PathBuf>,
    /// Look only: every step plans or tests, nothing is written.
    #[arg(long, env = "DAILY_DRY_RUN")]
    dry: bool,
    /// Run only these steps (comma-separated names), in their usual order.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// The `cfrg native` steps (native, settings, wiki) cover this one repository `OWNER/REPO`: the placement of a repository on the
    /// forge's event (`/hooks/place`), with the same credentials and gates as the daily run.
    #[arg(long)]
    repository: Option<String>,
}

/// What one step does.
#[derive(Debug, Clone)]
pub enum Action {
    /// Succeeds, saying why nothing was done.
    Noop(String),
    Command {
        program: PathBuf,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    /// Commands that run at the same time (the settings sweep runs one per service, each with its own state file, so
    /// the slow GitHub spacing does not hold GitLab and Bitbucket back); the step fails when any of them fails.
    Parallel(Vec<Action>),
}

#[derive(Debug, Clone)]
pub struct Step {
    pub name: &'static str,
    pub action: Action,
}

/// The prefix of the one stderr line a step's command prints with its counts (a JSON object of numbers): `daily` collects them
/// so that the end of the log says in one line what is left.
const DIGEST: &str = "cfrg-digest ";

/// Print this step's counts for `daily` (`errors`, `declared`, `waiting_for_gate`, `archived`, `empty`; absent keys count 0).
pub fn emit_digest(counts: &serde_json::Value) {
    eprintln!("{DIGEST}{counts}");
}

/// What one step ended in, and the counts its command reported.
#[derive(Debug, Clone)]
pub struct StepResult {
    pub name: &'static str,
    pub ok: bool,
    pub counts: BTreeMap<String, u64>,
}

/// Adds the numbers of one digest line to `into`.
fn absorb(into: &mut BTreeMap<String, u64>, line: &str) {
    let Some(value) = line
        .strip_prefix(DIGEST)
        .and_then(|rest| serde_json::from_str::<serde_json::Value>(rest).ok())
    else {
        return;
    };
    let mut add = |key: String, n: u64| {
        let slot = into.entry(key.clone()).or_default();
        // `*_max` counts (an age, a flag) keep the largest value; every other count is summed.
        if key.ends_with("_max") {
            *slot = (*slot).max(n);
        } else {
            *slot += n;
        }
    };
    for (key, number) in value.as_object().into_iter().flatten() {
        if let Some(n) = number.as_u64() {
            add(key.clone(), n);
        } else if key == "services" {
            // `services`: {service: {count: n}} becomes `svc.<service>.<count>`.
            for (service, counts) in number.as_object().into_iter().flatten() {
                for (name, n) in counts.as_object().into_iter().flatten() {
                    if let Some(n) = n.as_u64() {
                        add(format!("svc.{service}.{name}"), n);
                    }
                }
            }
        }
    }
}

/// The end-of-run summary: per step ok or failed, and the totals of the six counts (a step that reported none shows zeros).
pub fn summary(results: &[StepResult]) -> serde_json::Value {
    let mut steps = serde_json::Map::new();
    for r in results {
        let mut row = serde_json::Map::new();
        row.insert("outcome".into(), json!(if r.ok { "ok" } else { "failed" }));
        for key in [
            "errors",
            "declared",
            "waiting_for_gate",
            "archived",
            "empty",
            "old_keys_left",
            "stopped_by_service",
            "pending_corrections",
        ] {
            row.insert(key.into(), json!(r.counts.get(key).copied().unwrap_or(0)));
        }
        row.insert(
            "oldest_pending_hours".into(),
            json!(r
                .counts
                .get("oldest_pending_hours_max")
                .copied()
                .unwrap_or(0)),
        );
        steps.insert(r.name.into(), row.into());
    }
    json!({"summary": steps})
}

/// Runs every step on its own. Returns the names of the steps that failed.
#[cfg(test)]
pub fn run_steps(steps: &[Step]) -> Vec<&'static str> {
    run_collect(steps)
        .iter()
        .filter(|r| !r.ok)
        .map(|r| r.name)
        .collect()
}

/// Spawns the commands together, passes their standard error on line by line (summing the digest lines into `counts`)
/// and waits for all of them. True when every one succeeded.
fn run_together(name: &str, commands: &[&Action], counts: &mut BTreeMap<String, u64>) -> bool {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let mut children = Vec::new();
    let mut ok = true;
    for action in commands {
        let Action::Command { program, args, env } = action else {
            continue;
        };
        match Command::new(program)
            .args(args)
            .envs(env)
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(stderr) = child.stderr.take() {
                    let sender = sender.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
                            if sender.send(line).is_err() {
                                break;
                            }
                        }
                    });
                }
                children.push(child);
            }
            Err(error) => {
                eprintln!("daily: step {name} could not start: {error}");
                ok = false;
            }
        }
    }
    drop(sender);
    for line in receiver {
        eprintln!("{line}");
        absorb(counts, &line);
    }
    for mut child in children {
        match child.wait() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("daily: step {name} exited with {status}");
                ok = false;
            }
            Err(error) => {
                eprintln!("daily: step {name} could not be waited for: {error}");
                ok = false;
            }
        }
    }
    ok
}

/// Runs every step on its own and returns what each ended in, with the counts its command printed on standard error
/// (the lines are passed on unchanged). A Noop is ok with no counts.
pub fn run_collect(steps: &[Step]) -> Vec<StepResult> {
    let mut results = Vec::new();
    for step in steps {
        let mut counts = BTreeMap::new();
        let outcome = match &step.action {
            Action::Noop(why) => {
                println!(
                    "{}",
                    json!({"step": step.name, "outcome": "noop", "why": why})
                );
                true
            }
            action @ (Action::Command { .. } | Action::Parallel(_)) => {
                println!("{}", json!({"step": step.name, "outcome": "start"}));
                let commands: Vec<&Action> = match action {
                    Action::Parallel(list) => list.iter().collect(),
                    one => vec![one],
                };
                run_together(step.name, &commands, &mut counts)
            }
        };
        if matches!(step.action, Action::Command { .. } | Action::Parallel(_)) {
            println!(
                "{}",
                json!({"step": step.name, "outcome": if outcome { "ok" } else { "failed" }})
            );
        }
        results.push(StepResult {
            name: step.name,
            ok: outcome,
            counts,
        });
    }
    results
}

fn credential(dir: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(name)).ok()?;
    let text = text.trim_end_matches('\n').to_owned();
    (!text.is_empty()).then_some(text)
}

/// libpq connection string from the Secret's files; values quoted (`\` and `'` escaped).
fn database(dir: &Path, ca: &Path) -> Option<String> {
    let quote = |v: String| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "\\'"));
    let mut parts = Vec::new();
    for (key, file) in [
        ("host", "host"),
        ("port", "port"),
        ("dbname", "dbname"),
        ("user", "username"),
        ("password", "password"),
    ] {
        parts.push(format!("{key}={}", quote(credential(dir, file)?)));
    }
    parts.push("sslmode=verify-full".into());
    parts.push(format!("sslrootcert={}", quote(ca.display().to_string())));
    Some(parts.join(" "))
}

/// `KEY=VALUE` lines of a credential file, for the child's environment only.
pub fn plan(options: &Options, exe: &Path) -> Vec<Step> {
    let dir = &options.credentials_dir;
    let dry = options.dry;
    let common = |env: &mut BTreeMap<String, String>| {
        env.insert(
            "CFRG_RELAY_CONFIG".into(),
            options.config.display().to_string(),
        );
        env.insert(
            "CFRG_PLACEMENT".into(),
            options.placement.display().to_string(),
        );
        env.insert(
            "CFRG_CREDENTIALS_DIRECTORY".into(),
            dir.display().to_string(),
        );
    };
    // `cfrg native` reads the same per-credential files as the relay and serve (forgejo-token, gitlab-token, the GitHub App's github-app-id and
    // github-app-key; a Bitbucket credential is skipped by native itself with one log line); the step needs the Forgejo token at least.
    let missing_native = credential(dir, "forgejo-token").is_none();
    let native = if missing_native {
        Action::Noop("refused: forgejo-token is not in the credentials directory".into())
    } else {
        let mut env = BTreeMap::new();
        common(&mut env);
        let mut args: Vec<String> = ["native", "--placement"].map(String::from).to_vec();
        args.push(options.placement.display().to_string());
        args.extend([
            "--state".into(),
            options.state.join("native.json").display().to_string(),
        ]);
        if options.gate_catalog.is_file() {
            args.extend([
                "--github-gate-catalog".into(),
                options.gate_catalog.display().to_string(),
            ]);
        }
        if dry {
            args.extend(["--operation".into(), "plan".into()]);
        } else {
            args.extend(["--operation".into(), "reconcile".into(), "--apply".into()]);
        }
        Action::Command {
            program: exe.to_owned(),
            args,
            env,
        }
    };
    // settings and wiki: the copy settings and the copy wikis, only behind the gate's files (kill switch, pause folder) and, for the wiki, the deploy key.
    let gate_missing = if options.gate_dir.join("paused").is_dir() {
        None
    } else {
        Some(format!(
            "the GitHub gate's pause folder {} is missing",
            options.gate_dir.join("paused").display()
        ))
    };
    let gated = |operation: &str, state_file: &str, extra: Vec<String>| -> Action {
        if missing_native {
            return Action::Noop(
                "refused: forgejo-token is not in the credentials directory".into(),
            );
        }
        let mut env = BTreeMap::new();
        if let Some(why) = &gate_missing {
            return Action::Noop(format!("refused: {why}"));
        }
        common(&mut env);
        let mut args: Vec<String> = ["native", "--placement"].map(String::from).to_vec();
        args.push(options.placement.display().to_string());
        args.extend([
            "--state".into(),
            options.state.join(state_file).display().to_string(),
            "--operation".into(),
            operation.into(),
        ]);
        args.extend([
            "--github-kill-switch".into(),
            options.gate_dir.join("kill").display().to_string(),
        ]);
        args.extend([
            "--github-paused-dir".into(),
            options.gate_dir.join("paused").display().to_string(),
        ]);
        args.extend(extra);
        if !dry {
            args.push("--apply".into());
        }
        Action::Command {
            program: exe.to_owned(),
            args,
            env,
        }
    };
    let mut settings_args: Vec<String> = Vec::new();
    if let Some(dir) = &options.lag_dir {
        settings_args.extend(["--lag-dir".into(), dir.display().to_string()]);
    }
    if options.gate_catalog.is_file() {
        settings_args.extend([
            "--github-gate-catalog".into(),
            options.gate_catalog.display().to_string(),
        ]);
    }
    // One settings sweep per service, at the same time: each has its own spacing, request budget, state and lag files.
    let mut sweeps = Vec::new();
    for service in ["github", "gitlab", "bitbucket"] {
        let mut args = settings_args.clone();
        args.extend(["--provider".into(), service.into()]);
        sweeps.push(gated("settings", &format!("settings-{service}.json"), args));
    }
    let settings = match sweeps.iter().find(|a| matches!(a, Action::Noop(_))) {
        Some(noop) => noop.clone(),
        None => Action::Parallel(sweeps),
    };
    // The id of the wiki deploy key on GitLab is found at run time by the key's fingerprint (the mounted public half); DAILY_WIKI_KEY_ID only overrides it.
    let wiki = match (credential(dir, "wiki_deploy_key"), credential(dir, "wiki_known_hosts")) {
        (Some(_), Some(_)) => {
            let mut extra = vec![
                "--wiki-key".into(),
                dir.join("wiki_deploy_key").display().to_string(),
                "--wiki-known-hosts".into(),
                dir.join("wiki_known_hosts").display().to_string(),
                "--wiki-max-pushes".into(),
                options.max_writes.to_string(),
            ];
            if let Some(id) = options.wiki_key_id {
                extra.extend(["--wiki-key-id".into(), id.to_string()]);
            }
            gated("wiki", "native.json", extra)
        }
        _ => Action::Noop("refused: the wiki credentials (wiki_deploy_key, wiki_known_hosts) are not both in the credentials directory".into()),
    };
    let sweep = match database(dir, &options.ca) {
        None => Action::Noop("the database credentials (host port dbname username password) are not in the credentials directory".into()),
        Some(url) => {
            let mut env = BTreeMap::new();
            common(&mut env);
            env.insert("CFRG_RELAY_DATABASE".into(), url);
            // the relay reads its provider credentials from $CREDENTIALS_DIRECTORY (docs/relay.md); without it every forge was refused
            env.insert("CREDENTIALS_DIRECTORY".into(), dir.display().to_string());
            let mut args = vec!["relay".to_owned(), "sweep".into()];
            if dry {
                args.extend(["--older-than".into(), "315360000".into()]);
            }
            Action::Command { program: exe.to_owned(), args, env }
        }
    };
    let releases = if options.serve_config.is_file() {
        let mut env = BTreeMap::new();
        env.insert(
            "FORGE_BRIDGE_CONFIG".into(),
            options.serve_config.display().to_string(),
        );
        env.insert("FORGE_BRIDGE_SECRETS".into(), dir.display().to_string());
        Action::Command {
            // next to cfrg when it is there; else by name on PATH (the image links cfrg from its own store path, where cfrg-serve is not a sibling)
            program: {
                let sibling = exe.with_file_name("cfrg-serve");
                if sibling.is_file() {
                    sibling
                } else {
                    PathBuf::from("cfrg-serve")
                }
            },
            args: vec!["release-resume".into()],
            env,
        }
    } else {
        Action::Noop(format!(
            "the serve configuration {} is not mounted",
            options.serve_config.display()
        ))
    };
    let gitlab_key =
        if credential(dir, "gitlab_token").is_none() || credential(dir, "forgejo_push").is_none() {
            Action::Noop(
            "the credentials gitlab_token and forgejo_push are not in the credentials directory"
                .into(),
        )
        } else {
            let mut env = BTreeMap::new();
            for (var, file) in [
                ("PGHOST", "host"),
                ("PGPORT", "port"),
                ("PGDATABASE", "dbname"),
                ("PGUSER", "username"),
            ] {
                if let Some(value) = credential(dir, file) {
                    env.insert(var.to_owned(), value);
                }
            }
            env.insert(
                "PGPASSWORD_FILE".into(),
                dir.join("password").display().to_string(),
            );
            env.insert("PGSSLMODE".into(), "verify-full".into());
            env.insert("PGSSLROOTCERT".into(), options.ca.display().to_string());
            env.insert("CREDENTIALS_DIRECTORY".into(), dir.display().to_string());
            env.insert("WORK".into(), "/work/gitlab-key".into());
            env.insert("HOME".into(), "/work".into());
            if dry {
                // Nothing is due, so nothing is rotated: the run reads both keys and the lease only.
                env.insert("THRESHOLD_DAYS".into(), "0".into());
            }
            Action::Command {
                program: "bash".into(),
                args: vec![options.gitlab_key_script.display().to_string()],
                env,
            }
        };
    // copy: the hook's own script, no repository argument = all of them. Dry: the script is told to plan only (`COPY_DRY=1`).
    let copy = if options.copy_script.is_file() {
        let mut env = BTreeMap::new();
        if dry {
            env.insert("COPY_DRY".into(), "1".into());
        }
        Action::Command {
            program: "/bin/sh".into(),
            args: vec![options.copy_script.display().to_string()],
            env,
        }
    } else {
        Action::Noop(format!(
            "the git copy script {} is not mounted",
            options.copy_script.display()
        ))
    };
    // relations: the hook's own script, no repository argument = all of them. Dry: the script is told to derive only (`RELATIONS_DRY=1`).
    let relations = if options.relations_script.is_file() {
        let mut env = BTreeMap::new();
        if dry {
            env.insert("RELATIONS_DRY".into(), "1".into());
        }
        Action::Command {
            program: "/bin/sh".into(),
            args: vec![options.relations_script.display().to_string()],
            env,
        }
    } else {
        Action::Noop(format!(
            "the relations script {} is not mounted",
            options.relations_script.display()
        ))
    };
    vec![
        Step {
            name: "native",
            action: native,
        },
        Step {
            name: "settings",
            action: settings,
        },
        Step {
            name: "wiki",
            action: wiki,
        },
        Step {
            name: "sweep",
            action: sweep,
        },
        Step {
            name: "releases",
            action: releases,
        },
        Step {
            name: "gitlab-key",
            action: gitlab_key,
        },
        Step {
            name: "relations",
            action: relations,
        },
        Step {
            name: "copy",
            action: copy,
        },
    ]
}

/// The steps named by `only` (all when empty); with a repository, every `cfrg native` step is limited to it.
pub fn select(steps: Vec<Step>, only: &[String], repository: Option<&str>) -> Vec<Step> {
    steps
        .into_iter()
        .filter(|step| only.is_empty() || only.iter().any(|name| name == step.name))
        .map(|mut step| {
            if let (Some(repository), Action::Command { args, .. }) = (repository, &mut step.action)
            {
                if args.first().map(String::as_str) == Some("native") {
                    args.extend(["--repository".into(), repository.to_owned()]);
                }
            }
            step
        })
        .collect()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn run(options: Options) -> Result<()> {
    let exe = std::env::current_exe()?;
    fs::create_dir_all(&options.state).ok();
    fs::create_dir_all("/work/gitlab-key").ok();
    let steps = select(
        plan(&options, &exe),
        &options.only,
        options.repository.as_deref(),
    );
    let started = unix_now();
    let results = run_collect(&steps);
    let summary = summary(&results);
    println!("{summary}");
    eprintln!("daily: summary {summary}");
    if let Some(file) = &options.metrics_file {
        // The end timestamp only here: the run reached its summary. A failed write is logged, never fatal.
        let text = crate::metrics::render(&results, started, Some(unix_now()));
        if let Err(error) = crate::metrics::write_atomic(file, &text) {
            eprintln!(
                "daily: metrics file {} not written: {error}",
                file.display()
            );
        }
    }
    let failed: Vec<&str> = results.iter().filter(|r| !r.ok).map(|r| r.name).collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("daily: failed steps: {}", failed.join(", ")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(program: &str, args: &[&str]) -> Action {
        Action::Command {
            program: program.into(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn digest_lines_are_collected_per_step_summed_and_summarised() {
        let steps = [
            Step {
                name: "native",
                action: cmd(
                    "sh",
                    &[
                        "-c",
                        r#"echo 'cfrg-digest {"errors":2,"declared":23}' >&2; echo 'cfrg-digest {"empty":5,"archived":1}' >&2; echo 'cfrg-digest {"errors":1}' >&2; echo noise >&2; exit 2"#,
                    ],
                ),
            },
            Step {
                name: "sweep",
                action: Action::Noop("nothing".into()),
            },
            Step {
                name: "copy",
                action: cmd("true", &[]),
            },
        ];
        let results = run_collect(&steps);
        assert_eq!(
            results.iter().map(|r| r.ok).collect::<Vec<_>>(),
            [false, true, true]
        );
        let s = summary(&results);
        assert_eq!(
            s["summary"]["native"],
            json!({"outcome":"failed","errors":3,"declared":23,"waiting_for_gate":0,"archived":1,"empty":5,"old_keys_left":0,"stopped_by_service":0,"pending_corrections":0,"oldest_pending_hours":0})
        );
        assert_eq!(s["summary"]["sweep"]["outcome"], "ok");
        assert_eq!(s["summary"]["copy"]["errors"], 0);
        // A line that is not a digest, or has no numbers, adds nothing.
        let mut c = BTreeMap::new();
        absorb(&mut c, "cfrg-digest not json");
        absorb(&mut c, r#"cfrg-digest {"errors":"x"}"#);
        absorb(&mut c, "something else");
        assert!(c.is_empty());
    }

    #[test]
    fn per_service_counts_are_flattened_summed_and_the_max_ones_keep_the_largest() {
        let mut c = BTreeMap::new();
        for line in [
            r#"cfrg-digest {"services":{"github":{"in_line":2,"oldest_age_seconds_max":50,"stopped_max":0}}}"#,
            r#"cfrg-digest {"services":{"github":{"in_line":3,"oldest_age_seconds_max":90,"stopped_max":1}}}"#,
        ] {
            absorb(&mut c, line);
        }
        assert_eq!(c["svc.github.in_line"], 5);
        assert_eq!(c["svc.github.oldest_age_seconds_max"], 90);
        assert_eq!(c["svc.github.stopped_max"], 1);
    }

    #[test]
    fn a_failing_step_does_not_stop_the_next_and_fails_the_run() {
        let steps = [
            Step {
                name: "a",
                action: cmd("false", &[]),
            },
            Step {
                name: "b",
                action: Action::Noop("later".into()),
            },
            Step {
                name: "c",
                action: cmd("true", &[]),
            },
            Step {
                name: "d",
                action: cmd("/nonexistent/program", &[]),
            },
        ];
        assert_eq!(run_steps(&steps), vec!["a", "d"]);
    }

    #[test]
    fn every_step_ok_means_no_failures() {
        let steps = [
            Step {
                name: "a",
                action: cmd("true", &[]),
            },
            Step {
                name: "b",
                action: Action::Noop("x".into()),
            },
        ];
        assert!(run_steps(&steps).is_empty());
    }

    fn options(dir: &Path, dry: bool) -> Options {
        Options {
            credentials_dir: dir.to_owned(),
            config: "/app/config.json".into(),
            placement: "/app/placement.json".into(),
            state: "/work/state".into(),
            ca: "/ca/ca.crt".into(),
            gitlab_key_script: "/scripts/gitlab-key-renew.sh".into(),
            gate_dir: "/nonexistent-gate".into(),
            gate_catalog: "/nonexistent-gate-config.json".into(),
            serve_config: "/nonexistent-serve-config.json".into(),
            copy_script: "/nonexistent-copy.sh".into(),
            relations_script: "/nonexistent-relations.sh".into(),
            max_writes: 20,
            metrics_file: None,
            lag_dir: None,
            wiki_key_id: None,
            dry,
            only: Vec::new(),
            repository: None,
        }
    }

    #[test]
    fn only_and_repository_limit_the_native_steps_to_one_repository() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["forgejo-token", "gitlab-token"] {
            fs::write(dir.path().join(file), "t").unwrap();
        }
        let steps = plan(&options(dir.path(), false), Path::new("/bin/cfrg"));
        let chosen = select(
            steps.clone(),
            &["native".into(), "settings".into()],
            Some("o/r"),
        );
        assert_eq!(
            chosen.iter().map(|s| s.name).collect::<Vec<_>>(),
            ["native", "settings"]
        );
        for step in &chosen {
            let Action::Command { args, .. } = &step.action else {
                continue;
            };
            assert_eq!(
                &args[args.len() - 2..],
                ["--repository", "o/r"],
                "{}",
                step.name
            );
        }
        // Without both, nothing changes.
        assert_eq!(select(steps.clone(), &[], None).len(), steps.len());
    }

    #[test]
    fn missing_credentials_make_every_step_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let steps = plan(&options(dir.path(), false), Path::new("/bin/cfrg"));
        assert_eq!(
            steps.iter().map(|s| s.name).collect::<Vec<_>>(),
            [
                "native",
                "settings",
                "wiki",
                "sweep",
                "releases",
                "gitlab-key",
                "relations",
                "copy"
            ]
        );
        assert!(steps.iter().all(|s| matches!(s.action, Action::Noop(_))));
    }

    #[test]
    fn credentials_make_commands_and_the_password_stays_out_of_arguments() {
        let dir = tempfile::tempdir().unwrap();
        for (k, v) in [
            ("host", "db"),
            ("port", "5432"),
            ("dbname", "forge_bridge"),
            ("username", "u"),
            ("password", "p'w\\x"),
            ("forgejo-token", "t"),
            ("gitlab_token", "g"),
            ("forgejo_push", "f"),
            ("gitlab_token", "g"),
            ("forgejo_push", "f"),
        ] {
            fs::write(dir.path().join(k), v).unwrap();
        }
        let steps = plan(&options(dir.path(), true), Path::new("/bin/cfrg"));
        let Action::Command { args, env, .. } = &steps[5].action else {
            panic!("gitlab-key must run")
        };
        assert_eq!(args, &["/scripts/gitlab-key-renew.sh"]);
        assert_eq!(env["THRESHOLD_DAYS"], "0");
        assert!(!env.values().any(|v| v.contains("p'w")));
        for step in [&steps[0], &steps[3]] {
            let Action::Command { args, .. } = &step.action else {
                panic!("{} must run", step.name)
            };
            assert!(args
                .iter()
                .all(|a| !a.contains("p'w") && !a.contains("tok")));
        }
        let Action::Command { args, env, .. } = &steps[3].action else {
            unreachable!()
        };
        assert_eq!(args, &["relay", "sweep", "--older-than", "315360000"]);
        assert!(env["CFRG_RELAY_DATABASE"].contains("password='p\\'w\\\\x'"));
        assert!(env["CFRG_RELAY_DATABASE"].contains("sslmode=verify-full"));
        assert_eq!(
            env["CREDENTIALS_DIRECTORY"],
            dir.path().display().to_string(),
            "the relay finds its provider credentials"
        );
        let Action::Command { args, env, .. } = &steps[0].action else {
            unreachable!()
        };
        assert!(
            args.windows(2).any(|w| w == ["--operation", "plan"])
                && !args.contains(&"--apply".to_string())
        );
        assert_eq!(
            env["CFRG_CREDENTIALS_DIRECTORY"],
            dir.path().display().to_string()
        );
        assert!(
            !env.keys().any(|k| k.ends_with("TOKEN")),
            "no token travels in the environment"
        );
    }

    fn gate_world(dir: &Path, gate: &Path, wiki: bool) {
        for (k, v) in [("forgejo-token", "t"), ("host", "db")] {
            fs::write(dir.join(k), v).unwrap();
        }
        if wiki {
            for (k, v) in [("wiki_deploy_key", "k"), ("wiki_known_hosts", "h")] {
                fs::write(dir.join(k), v).unwrap();
            }
        }
        fs::create_dir_all(gate.join("paused")).unwrap();
    }

    #[test]
    fn the_settings_step_passes_the_gate_catalogue_when_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let gate = tempfile::tempdir().unwrap();
        gate_world(dir.path(), gate.path(), false);
        let catalog = gate.path().join("gate-config.json");
        fs::write(&catalog, "{}").unwrap();
        let mut o = options(dir.path(), false);
        o.gate_dir = gate.path().to_owned();
        o.gate_catalog = catalog.clone();
        let steps = plan(&o, Path::new("/bin/cfrg"));
        let Action::Parallel(sweeps) = &steps[1].action else {
            panic!("settings must run")
        };
        for sweep in sweeps {
            let Action::Command { args, .. } = sweep else {
                panic!("a sweep is a command")
            };
            assert!(args
                .windows(2)
                .any(|w| w[0] == "--github-gate-catalog" && w[1] == catalog.display().to_string()));
        }
    }

    #[test]
    fn settings_and_wiki_run_behind_the_gate_files_with_bounded_limits() {
        let dir = tempfile::tempdir().unwrap();
        let gate = tempfile::tempdir().unwrap();
        gate_world(dir.path(), gate.path(), true);
        let mut o = options(dir.path(), false);
        o.gate_dir = gate.path().to_owned();
        let steps = plan(&o, Path::new("/bin/cfrg"));
        assert_eq!(
            steps.iter().map(|s| s.name).collect::<Vec<_>>(),
            [
                "native",
                "settings",
                "wiki",
                "sweep",
                "releases",
                "gitlab-key",
                "relations",
                "copy"
            ]
        );
        let Action::Parallel(sweeps) = &steps[1].action else {
            panic!("settings must run")
        };
        // One sweep per service, each with its own state file; no global write cap (each service paces itself).
        assert_eq!(sweeps.len(), 3);
        let Action::Command { args, .. } = &sweeps[0] else {
            panic!("a sweep is a command")
        };
        let providers: Vec<_> = sweeps
            .iter()
            .map(|a| match a {
                Action::Command { args, .. } => {
                    let i = args.iter().position(|x| x == "--provider").unwrap();
                    args[i + 1].clone()
                }
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(providers, ["github", "gitlab", "bitbucket"]);
        assert!(args.iter().any(|a| a.ends_with("settings-github.json")));
        assert!(
            args.windows(2).any(|w| w == ["--operation", "settings"])
                && args.contains(&"--apply".to_string())
        );
        assert!(!args.contains(&"--max-writes".to_string()));
        // The catalogue is passed only when the file is there; the test world has none.
        assert!(!args.contains(&"--github-gate-catalog".to_string()));
        assert!(
            args.contains(&"--github-kill-switch".to_string())
                && args.contains(&"--github-paused-dir".to_string())
        );
        let Action::Command { args, .. } = &steps[2].action else {
            panic!("wiki must run")
        };
        assert!(
            args.windows(2).any(|w| w == ["--operation", "wiki"])
                && args.contains(&"--apply".to_string())
        );
        assert!(
            args.windows(2).any(|w| w == ["--wiki-max-pushes", "20"])
                && !args.contains(&"--wiki-key-id".to_string())
        );
        // dry: neither writes
        o.dry = true;
        let steps = plan(&o, Path::new("/bin/cfrg"));
        for i in [1, 2] {
            let commands: Vec<&Action> = match &steps[i].action {
                Action::Parallel(list) => list.iter().collect(),
                one => vec![one],
            };
            for command in commands {
                let Action::Command { args, .. } = command else {
                    panic!()
                };
                assert!(!args.contains(&"--apply".to_string()));
            }
        }
    }

    #[test]
    fn without_the_gate_or_the_wiki_credentials_these_steps_refuse_with_a_log_line() {
        let dir = tempfile::tempdir().unwrap();
        let gate = tempfile::tempdir().unwrap();
        gate_world(dir.path(), gate.path(), false);
        let mut o = options(dir.path(), false);
        o.gate_dir = gate.path().to_owned();
        let steps = plan(&o, Path::new("/bin/cfrg"));
        assert!(matches!(steps[1].action, Action::Parallel(_)));
        let Action::Noop(why) = &steps[2].action else {
            panic!("wiki without credentials must refuse")
        };
        assert!(why.starts_with("refused"));
        o.gate_dir = "/nonexistent-gate".into();
        let steps = plan(&o, Path::new("/bin/cfrg"));
        for i in [1, 2] {
            let Action::Noop(why) = &steps[i].action else {
                panic!("no gate: refuse")
            };
            assert!(why.starts_with("refused"), "{why}");
        }
    }

    #[test]
    fn a_real_run_reconciles_and_applies() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("forgejo-token"), "t").unwrap();
        let steps = plan(&options(dir.path(), false), Path::new("/bin/cfrg"));
        let Action::Command { args, .. } = &steps[0].action else {
            panic!()
        };
        assert!(args.contains(&"--apply".to_string()) && args.contains(&"reconcile".to_string()));
    }

    #[test]
    fn the_releases_step_finishes_open_release_intents_with_the_serve_binary_next_to_cfrg() {
        let dir = tempfile::tempdir().unwrap();
        // no serve configuration mounted: a no-op that says so
        let steps = plan(&options(dir.path(), false), Path::new("/bin/cfrg"));
        let Action::Noop(why) = &steps[4].action else {
            panic!("not a no-op");
        };
        assert!(why.contains("serve configuration"));
        // mounted: `cfrg-serve release-resume` with the config and the credentials directory in the environment
        let serve = dir.path().join("serve-config.json");
        fs::write(&serve, "{}").unwrap();
        let mut o = options(dir.path(), false);
        o.serve_config = serve.clone();
        let steps = plan(&o, Path::new("/bin/cfrg"));
        assert_eq!(steps[4].name, "releases");
        let Action::Command { program, args, env } = &steps[4].action else {
            panic!("not a command");
        };
        assert_eq!(
            program,
            Path::new("cfrg-serve"),
            "no sibling in /bin here: found by name on PATH"
        );
        assert_eq!(args, &["release-resume"]);
        assert_eq!(env["FORGE_BRIDGE_CONFIG"], serve.display().to_string());
        assert_eq!(
            env["FORGE_BRIDGE_SECRETS"],
            dir.path().display().to_string()
        );
        assert!(env.values().all(|v| !v.contains("password")));
    }

    #[test]
    fn the_relations_step_runs_the_hook_script_without_a_repository_and_derives_only_when_dry() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("relations.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        for dry in [false, true] {
            let mut o = options(dir.path(), dry);
            o.relations_script = script.clone();
            let steps = plan(&o, Path::new("/bin/cfrg"));
            let step = steps.iter().find(|s| s.name == "relations").unwrap();
            let Action::Command { program, args, env } = &step.action else {
                panic!("relations must run")
            };
            assert_eq!(program, Path::new("/bin/sh"));
            assert_eq!(args, &[script.display().to_string()], "all repositories");
            assert_eq!(
                env.get("RELATIONS_DRY").map(String::as_str),
                dry.then_some("1")
            );
        }
        // without the script the step says so and succeeds
        let steps = plan(&options(dir.path(), false), Path::new("/bin/cfrg"));
        let step = steps.iter().find(|s| s.name == "relations").unwrap();
        assert!(matches!(step.action, Action::Noop(_)));
    }

    #[test]
    fn the_copy_step_runs_the_hook_script_without_a_repository_and_plans_only_when_dry() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("copy.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        for dry in [false, true] {
            let mut o = options(dir.path(), dry);
            o.copy_script = script.clone();
            let steps = plan(&o, Path::new("/bin/cfrg"));
            let copy = steps.last().unwrap();
            assert_eq!(copy.name, "copy");
            let Action::Command { program, args, env } = &copy.action else {
                panic!("copy must run")
            };
            assert_eq!(program, Path::new("/bin/sh"));
            assert_eq!(
                args,
                &[script.display().to_string()],
                "no repository argument: all of them"
            );
            assert_eq!(env.get("COPY_DRY").map(String::as_str), dry.then_some("1"));
        }
    }
}
