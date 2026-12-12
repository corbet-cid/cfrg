//! `cfrg gate`: the GitHub write gate (budgets, queue, coalescing, priority lane, kill switch; see `cfrg::gate`).
//! `flush` is a dry run unless `--execute` is given. The write credential is read from the environment variable named by
//! `--token-env` at the last moment and goes to git through the environment, never through arguments or files.
use cfrg::{
    gate::{self, Config, Deny, Divergence, Entry, Hold, Kind, Ledger, Lfs, Queued},
    process::Runner,
    Environment, Result,
};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::Write,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Args)]
pub struct Options {
    /// Gate configuration (JSON): budgets, listed repositories with lane and source, state, pause and kill-switch directories.
    #[arg(long, env = "CFRG_GATE_CONFIG")]
    config: PathBuf,
    /// Environment variable that holds the GitHub write credential (only `flush --execute` and `dispatch --execute` read it).
    #[arg(long, default_value = "CFRG_GITHUB_TOKEN")]
    token_env: String,
    /// Base of the destination URLs; GitHub's, except in tests.
    #[arg(long, default_value = "https://github.com")]
    origin: String,
    /// Base of the GitHub API for `dispatch`; must start with `https://`.
    #[arg(long, default_value = "https://api.github.com")]
    api: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Budgets used and left, queue, paused organisations and the kill switch, as one JSON object.
    Status,
    /// Record that repositories have changes (the queue holds names, never commits).
    Enqueue { repositories: Vec<String> },
    /// Create one listed GitHub repository in its organisation, under the creation budgets and gap. A dry run without --execute.
    Create {
        /// `org/repo` listed in the gate configuration.
        repository: String,
        /// Create it private (the Forgejo primary's visibility; visibility is never changed later).
        #[arg(long)]
        private: bool,
        /// Description copied from the Forgejo primary.
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        execute: bool,
    },
    /// Push the newest state of every queued repository that the budgets allow. A dry run without --execute.
    Flush {
        /// Create a listed destination that does not exist yet (visibility and description from the configuration), under the
        /// creation budgets, and fill it in the same run. Without it a missing destination is only reported.
        #[arg(long)]
        create: bool,
        #[arg(long)]
        execute: bool,
    },
    /// Switch GitHub Actions OFF for one listed repository (R6: the gate never turns them on). A dry run without --execute.
    Actions {
        /// `org/repo` listed in the gate configuration.
        repository: String,
        #[arg(long)]
        execute: bool,
    },
    /// Start one provider workflow (`workflow_dispatch`) on a build-lane repository. A dry run without --execute.
    Dispatch {
        /// Listed `org/repo` whose lane must be `build`.
        repository: String,
        /// Workflow file name, for example `ccid-remote.yml`.
        workflow: String,
        /// Branch name (no slash, not starting with `.` or `-`).
        #[arg(value_name = "REF")]
        reference: String,
        /// Workflow input as `key=value`; repeat up to ten times.
        #[arg(long = "input")]
        inputs: Vec<String>,
        #[arg(long)]
        execute: bool,
    },
    /// Rename one GitHub copy in its organisation (after its Forgejo primary was renamed), at the creation pace: it draws on the
    /// creation budgets and gap, stops for the kill switch and GitHub's wait, and writes nothing unless the old name exists, the new
    /// one does not and the copy is not archived. Either name must be listed. A dry run (reading GitHub, writing nothing) without --execute.
    Rename {
        /// `org/old` as GitHub has it today.
        repository: String,
        /// The new repository name (same organisation).
        #[arg(long)]
        to: String,
        #[arg(long)]
        execute: bool,
    },
    /// Delete one OLD PRIVATE GitHub repository named in the delete allowlist, if its default-branch head still equals the listed
    /// commit. Refuses a public repository, an unlisted one and a changed head. A dry run (verifying everything, deleting nothing)
    /// without --execute.
    DeleteRepo {
        /// `org/repo` listed in the allowlist.
        repository: String,
        /// Allowlist (JSON): `{"repos": {"org/repo": {"head": "<40-hex commit>"}}}`.
        #[arg(long)]
        allowlist: PathBuf,
        #[arg(long)]
        execute: bool,
    },
}

pub(crate) fn failure(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    std::io::Error::other(message.into()).into()
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn run(options: Options) -> Result<()> {
    let config = Config::load(&options.config)?;
    match options.action {
        Action::Status => println!("{}", status(&config)?),
        Action::Enqueue { repositories } => {
            let _lock = gate::StateLock::acquire(&config.state_dir)?;
            let mut queue = gate::load_queue(&config.state_dir)?;
            for name in &repositories {
                gate::split(name)?;
                if !config.repos.contains_key(name) {
                    return Err(failure(format!(
                        "{name} is not listed in the gate configuration"
                    )));
                }
                gate::enqueue(&mut queue, name, now());
            }
            gate::save_queue(&config.state_dir, &queue)?;
            println!("{}", json!({"queued": queue.len()}));
        }
        Action::Create {
            repository,
            private,
            description,
            execute,
        } => create(
            &config,
            &options.token_env,
            &options.api,
            &repository,
            private,
            &description,
            execute,
        )?,
        Action::Flush { create, execute } => flush(
            &config,
            &options.token_env,
            &options.api,
            &options.origin,
            execute,
            create,
        )?,
        Action::Actions {
            repository,
            execute,
        } => actions(
            &config,
            &options.token_env,
            &options.api,
            &repository,
            execute,
        )?,
        Action::Dispatch {
            repository,
            workflow,
            reference,
            inputs,
            execute,
        } => dispatch(
            &config,
            &options.token_env,
            &options.api,
            &repository,
            &workflow,
            &reference,
            &inputs,
            execute,
        )?,
        Action::Rename {
            repository,
            to,
            execute,
        } => crate::github_rename::rename_repo(
            &config,
            &options.token_env,
            &options.api,
            &repository,
            &to,
            execute,
        )?,
        Action::DeleteRepo {
            repository,
            allowlist,
            execute,
        } => crate::delete::delete_repo(
            &config,
            &options.token_env,
            &options.api,
            &allowlist,
            &repository,
            execute,
        )?,
    }
    Ok(())
}

fn count(entries: &[Entry], since: u64, kind: Kind) -> usize {
    entries
        .iter()
        .filter(|e| e.ts > since && e.kind == kind)
        .count()
}

fn status(config: &Config) -> Result<Value> {
    let now = now();
    let entries = Ledger::new(&config.state_dir).load(now)?;
    let queue = gate::load_queue(&config.state_dir)?;
    // GitHub's own wait and the halved pace after a rate-limit answer; both end by themselves.
    let pace = config.pace(now);
    let paced = config.budgets.paced(pace.halvings);
    let mut diverged = gate::load_diverged(&config.state_dir)?;
    diverged.retain(|name, _| config.repos.contains_key(name));
    let b = &config.budgets;
    let hour = now.saturating_sub(gate::HOUR);
    let day = now.saturating_sub(gate::DAY);
    Ok(json!({
        "kill_switch": config.kill_switch.exists(),
        "hold_tags": config.hold_tags,
        // Information only: what the daily probe reads. A flagged organisation takes writes like any other.
        "flagged": gate::flagged_orgs(&config.paused_dir),
        // `wait_seconds`: GitHub asked for it and nothing is written until it is over. `halvings`: the rate-limit answers of the last
        // hour, each halves the pace (the effective figures follow) and the pace grows back as they age.
        "pace": {"wait_seconds": pace.wait_until.saturating_sub(now), "halvings": pace.halvings,
                 "pushes_per_hour": paced.pushes_per_hour, "org_pushes_per_hour": paced.org_pushes_per_hour,
                 "repo_min_gap_secs": paced.repo_min_gap_secs, "create_min_gap_secs": paced.create_min_gap_secs},
        "queue": queue,
        "max_prune": config.max_prune,
        // Repositories the gate holds back (diverged copy, too many copy-only branches, a rejected push): `diverged.json`.
        "diverged": diverged,
        "pushes": {"hour": count(&entries, hour, Kind::Push), "hour_budget": b.pushes_per_hour,
                   "day": count(&entries, day, Kind::Push), "day_budget": b.pushes_per_day},
        "created": {"day": count(&entries, day, Kind::Create), "day_budget": b.new_repos_per_day},
        // A rename is counted with the creations (`created` above includes none of them; both draw on the creation budgets).
        "renamed": {"day": count(&entries, day, Kind::Rename), "day_budget": b.new_repos_per_day},
        "actions_runs": {"day": count(&entries, day, Kind::ActionsRun), "day_budget": b.actions_runs_per_day},
    }))
}

fn git_env(extra: &[(&str, String)]) -> Environment {
    let mut environment: Environment = std::env::vars_os().collect();
    environment.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    for (k, v) in extra {
        environment.insert((*k).into(), v.into());
    }
    environment
}

/// Git environment that authenticates HTTPS GitHub operations through an extra header, so the credential never enters argv or a file.
fn auth_environment(token: &str) -> Environment {
    let header = format!(
        "AUTHORIZATION: basic {}",
        base64(format!("x-access-token:{token}").as_bytes())
    );
    git_env(&[
        ("GIT_CONFIG_COUNT", "1".into()),
        (
            "GIT_CONFIG_KEY_0",
            "http.https://github.com/.extraheader".into(),
        ),
        ("GIT_CONFIG_VALUE_0", header),
    ])
}

/// refname to object name, from `for-each-ref` output or `ls-remote` output (peeled tag lines and the `ref:` line of `--symref`
/// dropped).
fn refs(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (sha, name) = l.split_once(char::is_whitespace)?;
            let name = name.trim();
            (sha != "ref:"
                && !name.ends_with("^{}")
                && (name.starts_with("refs/heads/") || name.starts_with("refs/tags/")))
            .then(|| (name.to_string(), sha.to_string()))
        })
        .collect()
}

/// The destination's default branch from `ls-remote --symref <url> HEAD`: the line `ref: refs/heads/main<TAB>HEAD`.
fn default_branch(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| match l.split_whitespace().collect::<Vec<_>>()[..] {
            ["ref:", target, "HEAD"] => Some(target.to_string()),
            _ => None,
        })
}

/// Whether the destination refused the push. `git push --porcelain` lists every refused ref on stdout as `!<TAB>from:to<TAB>[rejected]
/// (reason)` or `[remote rejected] (reason)`, and `Runner` keeps that stdout behind the first line of the error. A transport failure
/// in the middle of a push also exits 1 (a remote helper that dies does) but lists no ref, so the status lines are the signal, not
/// the exit status: only a refusal is held until a ref changes, a network failure is tried again by the next flush.
fn rejected(error: &str) -> bool {
    error.lines().any(|l| {
        l.starts_with("!\t") && (l.contains("[rejected]") || l.contains("[remote rejected]"))
    })
}

/// The refs that count for a repository: branches and tags, or branches only while the operator holds tags; never the relay's
/// namespace, on either side.
fn counted(
    mut refs: BTreeMap<String, String>,
    hold_tags: bool,
    source: bool,
) -> BTreeMap<String, String> {
    // The bot's branches are dropped from the source (never pushed) and kept on the destination (the plan prunes them).
    refs.retain(|name, _| {
        !name.starts_with(gate::RELAY_PREFIX)
            && !(source && name.starts_with(gate::BOT_PREFIX))
            && !(hold_tags && name.starts_with("refs/tags/"))
    });
    refs
}

/// The tags the push brings to GitHub: on the source, and not at that object on GitHub before the push (new or moved).
fn arriving_tags(
    local: &BTreeMap<String, String>,
    remote: Option<&BTreeMap<String, String>>,
) -> Vec<String> {
    local
        .iter()
        .filter(|(name, sha)| remote.and_then(|r| r.get(*name)) != Some(*sha))
        .filter_map(|(name, _)| name.strip_prefix("refs/tags/").map(String::from))
        .collect()
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn workflow_file(value: &str) -> bool {
    !value.contains('/')
        && (value.ends_with(".yml") || value.ends_with(".yaml"))
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn branch_ref(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn dispatch_inputs(inputs: &[String]) -> Result<BTreeMap<String, String>> {
    if inputs.len() > 10 {
        return Err(failure("At most 10 workflow inputs are allowed"));
    }
    let mut result = BTreeMap::new();
    for input in inputs {
        let (key, value) = input
            .split_once('=')
            .ok_or_else(|| failure(format!("Workflow input must be key=value: {input}")))?;
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(failure(format!("Invalid workflow input name: {key}")));
        }
        if value.chars().count() > 200 {
            return Err(failure(format!(
                "Workflow input {key} is longer than 200 characters"
            )));
        }
        if value.chars().any(|c| c.is_control()) {
            return Err(failure(format!(
                "Workflow input {key} contains a control character"
            )));
        }
        if result.insert(key.to_string(), value.to_string()).is_some() {
            return Err(failure(format!("Duplicate workflow input: {key}")));
        }
    }
    Ok(result)
}

pub(crate) fn api_base(api: &str) -> Result<String> {
    let value = api.trim_end_matches('/');
    let authority = value
        .strip_prefix("https://")
        .ok_or_else(|| failure("--api must start with https://"))?;
    if authority.is_empty()
        || authority.starts_with('/')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(failure("--api must be an HTTPS base URL"));
    }
    Ok(value.to_string())
}

pub(crate) struct HttpAnswer {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    /// The headers that tell a rate limit: `retry-after` (seconds), `x-ratelimit-remaining`, `x-ratelimit-reset` (Unix seconds).
    pub(crate) retry_after: Option<u64>,
    pub(crate) remaining: Option<u64>,
    pub(crate) reset: Option<u64>,
}

/// The last numeric value of the header `name` in a dumped header block.
fn header_number(headers: &str, name: &str) -> Option<u64> {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .filter_map(|(_, value)| value.trim().parse().ok())
        .next_back()
}

fn gate_environment(token: &str) -> Environment {
    let mut environment = Environment::new();
    for key in ["PATH", "TMPDIR", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            environment.insert(key.into(), value);
        }
    }
    environment.insert("CFRG_GATE_TOKEN".into(), token.into());
    environment
}

/// One GitHub API call. The credential enters curl through `--variable`/`--expand-header`, never argv,
/// files or logs; redirects, ambient proxies and response-body diagnostics stay off.
fn api_request(
    api: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<HttpAnswer> {
    let runner = Runner::new(
        std::env::current_dir()?,
        gate_environment(token),
        Duration::from_secs(45),
    )?
    .with_stderr_events()
    .without_child_stderr();
    let output = tempfile::NamedTempFile::new()?;
    let headers = tempfile::NamedTempFile::new()?;
    let mut input = tempfile::NamedTempFile::new()?;
    let mut args: Vec<String> = [
        "curl",
        "--disable",
        "--silent",
        "--globoff",
        "--connect-timeout",
        "10",
        "--max-time",
        "30",
        "--max-filesize",
        "4194304",
        "--proto",
        "=https",
        "--variable",
        "%CFRG_GATE_TOKEN",
        "--expand-header",
        "Authorization: token {{CFRG_GATE_TOKEN}}",
        "--header",
        "Accept: application/json",
        "--output",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    args.push(output.path().to_string_lossy().into_owned());
    args.extend([
        "--dump-header".into(),
        headers.path().to_string_lossy().into_owned(),
        "--write-out".into(),
        "%{http_code}".into(),
        "--request".into(),
        method.into(),
        "--url".into(),
        format!("{api}{path}"),
    ]);
    if let Some(body) = body {
        serde_json::to_writer(&mut input, body)?;
        input.flush()?;
        args.extend([
            "--header".into(),
            "Content-Type: application/json".into(),
            "--data-binary".into(),
            format!("@{}", input.path().display()),
        ]);
    }
    let status: u16 = runner
        .run(&args, true)?
        .trim()
        .parse()
        .map_err(|_| failure("Unknown HTTP outcome"))?;
    if status == 0 {
        return Err(failure("Unknown HTTP outcome"));
    }
    let dumped = std::fs::read_to_string(headers.path()).unwrap_or_default();
    Ok(HttpAnswer {
        status,
        body: std::fs::read(output.path())?,
        retry_after: header_number(&dumped, "retry-after"),
        remaining: header_number(&dumped, "x-ratelimit-remaining"),
        reset: header_number(&dumped, "x-ratelimit-reset"),
    })
}

/// One GitHub API call through the gate. A rate-limit answer (403 or 429 with `retry-after`, with `x-ratelimit-remaining` at 0,
/// or a secondary-limit message) is written down: nothing is written to GitHub before the time it asked for, and the pace is
/// halved for the next hour (`gate::Pace`). The call then fails, so the flush ends; the delayed writes go out at the next flush
/// after the wait. Any other answer, a plain permission refusal included, is returned to the caller as it is.
pub(crate) fn github(
    config: &Config,
    org: &str,
    api: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<HttpAnswer> {
    let answer = api_request(api, token, method, path, body)?;
    let limited = answer.status == 403 || answer.status == 429;
    let text = if limited {
        String::from_utf8_lossy(&answer.body).into_owned()
    } else {
        String::new()
    };
    let now = now();
    let wait = gate::rate_limit_wait(
        &gate::Answer {
            status: answer.status,
            retry_after: answer.retry_after,
            remaining: answer.remaining,
            reset: answer.reset,
            body: &text,
        },
        now,
        config.pace(now).halvings,
    );
    if let Some(wait) = wait {
        config.record_rate_limit(now, wait, &format!("HTTP {}", answer.status))?;
        return Err(failure(format!(
            "GitHub answered HTTP {} to {org}: no write for {wait} s, then at a halved pace for an hour",
            answer.status
        )));
    }
    Ok(answer)
}

#[allow(clippy::too_many_arguments)]
fn create(
    config: &Config,
    token_env: &str,
    api: &str,
    name: &str,
    private: bool,
    description: &str,
    execute: bool,
) -> Result<()> {
    let (org, repo) = gate::split(name)?;
    if !config.repos.contains_key(name) {
        return Err(failure(format!(
            "{name} is not listed in the gate configuration"
        )));
    }
    if description.chars().count() > 350 || description.chars().any(char::is_control) {
        return Err(failure(
            "Description must be at most 350 characters without control characters",
        ));
    }
    let api = api_base(api)?;
    let _lock = gate::StateLock::acquire(&config.state_dir)?;
    let now = now();
    let ledger = Ledger::new(&config.state_dir);
    let entries = ledger.load(now)?;
    let world = gate::World {
        now,
        ledger: &entries,
        kill_switch_set: config.kill_switch.exists(),
        pace: config.pace(now),
    };
    if let Err(deny) = gate::decide(
        &config.budgets,
        &world,
        gate::Lane::Bulk,
        org,
        repo,
        Kind::Create,
    ) {
        println!("{}", json!({"repo": name, "verdict": deny.text()}));
        return Err(failure(deny.text()));
    }
    if !execute {
        println!(
            "{}",
            json!({"repo": name, "verdict": "would create", "private": private})
        );
        return Ok(());
    }
    let token = std::env::var(token_env)
        .map_err(|_| failure(format!("{token_env} is not set; nothing was created")))?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(failure("Invalid credential format"));
    }
    // Read first: never spend a creation on an existing repository (the POST would answer 422).
    let existing = github(
        config,
        org,
        &api,
        &token,
        "GET",
        &format!("/repos/{org}/{repo}"),
        None,
    )?;
    if existing.status == 200 {
        return Err(failure(format!(
            "{name} already exists; visibility is never changed"
        )));
    }
    if existing.status != 404 {
        return Err(failure(format!(
            "GitHub API HTTP {} reading the destination",
            existing.status
        )));
    }
    // Count first: a crash between this line and the call can only over-count.
    ledger.append(&Entry {
        ts: now,
        kind: Kind::Create,
        org: org.into(),
        repo: repo.into(),
        lane: gate::Lane::Bulk,
    })?;
    let created = create_repository(config, &api, &token, org, repo, private, description)?;
    println!(
        "{}",
        json!({"repo": name, "verdict": "created",
               "id": created.get("id").cloned().unwrap_or(Value::Null),
               "private": created.get("private").cloned().unwrap_or(Value::Null)})
    );
    Ok(())
}

/// One `POST /orgs/<org>/repos` after a read that refuses an existing destination. No ledger work: the caller has already counted the creation.
fn create_repository(
    config: &Config,
    api: &str,
    token: &str,
    org: &str,
    repo: &str,
    private: bool,
    description: &str,
) -> Result<Value> {
    // Read first: never spend a creation on an existing repository (the POST would answer 422).
    let existing = github(
        config,
        org,
        api,
        token,
        "GET",
        &format!("/repos/{org}/{repo}"),
        None,
    )?;
    if existing.status == 200 {
        return Err(failure(format!(
            "{org}/{repo} already exists; visibility is never changed"
        )));
    }
    if existing.status != 404 {
        return Err(failure(format!(
            "GitHub API HTTP {} reading the destination",
            existing.status
        )));
    }
    let body = json!({
        "name": repo,
        "private": private,
        "description": description,
        // R38/R40/R42: issues are on; the wiki stays off on GitHub (its edit rights cannot be
        // restricted through the API, so the description links to the Forgejo wiki); projects off.
        "has_issues": true,
        "has_projects": false,
        "has_wiki": false,
        "auto_init": false,
    });
    let answer = github(
        config,
        org,
        api,
        token,
        "POST",
        &format!("/orgs/{org}/repos"),
        Some(&body),
    )?;
    if answer.status != 201 {
        return Err(failure(format!(
            "GitHub API HTTP {} creating the repository",
            answer.status
        )));
    }
    let created: Value = serde_json::from_slice(&answer.body)
        .map_err(|_| failure("Malformed GitHub repository response"))?;
    Ok(created)
}

/// Switch GitHub Actions at repository level. A fill disables them for the first push, because a new
/// destination receives every historical branch and tag: those commits still carry the old workflow
/// files, and a tag push would start release runs. The gate only ever switches Actions off (R6), never on.
fn actions_enabled(config: &Config, org: &str, api: &str, token: &str, repo: &str) -> Result<bool> {
    let answer = github(
        config,
        org,
        api,
        token,
        "GET",
        &format!("/repos/{org}/{repo}/actions/permissions"),
        None,
    )?;
    if answer.status != 200 {
        return Err(failure(format!(
            "GitHub API HTTP {} reading Actions permissions",
            answer.status
        )));
    }
    let value: Value = serde_json::from_slice(&answer.body)
        .map_err(|_| failure("Malformed GitHub Actions permissions response"))?;
    value
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| failure("GitHub Actions permissions response lacks enabled"))
}

/// Switch Actions off and prove it: the setting is not strongly consistent, so a push sent in the same second still starts runs
/// from the historical workflow files. The first push of a fresh destination therefore waits for the NEXT flush, and this
/// function refuses the push when the switch cannot be seen as off.
fn ensure_actions_disabled(
    config: &Config,
    org: &str,
    api: &str,
    token: &str,
    repo: &str,
) -> Result<()> {
    for attempt in 0..5 {
        if !actions_enabled(config, org, api, token, repo)? {
            return Ok(());
        }
        switch_actions_off(config, org, api, token, repo)?;
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    Err(failure(format!(
        "Actions could not be switched off at {org}/{repo}; nothing was pushed"
    )))
}

fn switch_actions_off(
    config: &Config,
    org: &str,
    api: &str,
    token: &str,
    repo: &str,
) -> Result<()> {
    let path = format!("/repos/{org}/{repo}/actions/permissions");
    let answer = github(
        config,
        org,
        api,
        token,
        "PUT",
        &path,
        Some(&json!({"enabled": false})),
    )?;
    if !matches!(answer.status, 200 | 204) {
        return Err(failure(format!(
            "GitHub API HTTP {} switching Actions off",
            answer.status
        )));
    }
    Ok(())
}

/// What a fresh destination shows right after its first push. A plain push must start no workflow run. Dependabot's own
/// version-update jobs are not workflow runs; they are accepted only while they open no pull request (the GitHub copies are
/// push mirrors, so a Dependabot PR there can never be merged back and is pure bot traffic). Any other run, and any bot pull
/// request, is a STOP signal.
#[derive(Default, Debug, PartialEq, Eq)]
struct InitialScan {
    offending_runs: u64,
    dependabot_runs: u64,
    dependabot_running: u64,
    bot_pulls: u64,
}

fn initial_scan(
    config: &Config,
    org: &str,
    api: &str,
    token: &str,
    repo: &str,
) -> Result<InitialScan> {
    let mut scan = InitialScan::default();
    let answer = github(
        config,
        org,
        api,
        token,
        "GET",
        &format!("/repos/{org}/{repo}/actions/runs?per_page=100"),
        None,
    )?;
    if answer.status != 200 {
        return Err(failure(format!(
            "GitHub API HTTP {} reading Actions runs",
            answer.status
        )));
    }
    let value: Value = serde_json::from_slice(&answer.body)
        .map_err(|_| failure("Malformed GitHub Actions runs response"))?;
    for run in value
        .get("workflow_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let event = run.get("event").and_then(Value::as_str).unwrap_or_default();
        let actor = run
            .get("actor")
            .and_then(|a| a.get("login"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if event == "dynamic" && actor == "dependabot[bot]" {
            scan.dependabot_runs += 1;
            if run.get("status").and_then(Value::as_str) != Some("completed") {
                scan.dependabot_running += 1;
            }
        } else {
            scan.offending_runs += 1;
        }
    }
    let answer = github(
        config,
        org,
        api,
        token,
        "GET",
        &format!("/repos/{org}/{repo}/pulls?state=all&per_page=100"),
        None,
    )?;
    if answer.status != 200 {
        return Err(failure(format!(
            "GitHub API HTTP {} reading pull requests",
            answer.status
        )));
    }
    let pulls: Value = serde_json::from_slice(&answer.body)
        .map_err(|_| failure("Malformed GitHub pull request response"))?;
    for pull in pulls.as_array().into_iter().flatten() {
        let user = pull.get("user");
        let kind = user
            .and_then(|u| u.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let login = user
            .and_then(|u| u.get("login"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "Bot" || login.ends_with("[bot]") {
            scan.bot_pulls += 1;
        }
    }
    Ok(scan)
}

/// Switch Actions OFF for one listed repository through the gate. The gate never turns Actions on (R6: no CI on any copy).
/// Refuses while the kill switch is set or GitHub's wait is running.
fn actions(config: &Config, token_env: &str, api: &str, name: &str, execute: bool) -> Result<()> {
    let (org, repo) = gate::split(name)?;
    if !config.repos.contains_key(name) {
        return Err(failure(format!(
            "{name} is not listed in the gate configuration"
        )));
    }
    if config.kill_switch.exists() {
        return Err(failure("kill switch is set"));
    }
    let pace = config.pace(now());
    if pace.wait_until > now() {
        return Err(failure(format!(
            "GitHub asked to wait: {} s to wait",
            pace.wait_until - now()
        )));
    }
    if !execute {
        println!(
            "{}",
            json!({"repo": name, "verdict": "would disable Actions"})
        );
        return Ok(());
    }
    let token = std::env::var(token_env).map_err(|_| {
        failure(format!(
            "the credential environment variable {token_env} is not set"
        ))
    })?;
    if token.is_empty() {
        return Err(failure(format!(
            "the credential environment variable {token_env} is empty"
        )));
    }
    let api = api_base(api)?;
    switch_actions_off(config, org, &api, &token, repo)?;
    if actions_enabled(config, org, &api, &token, repo)? {
        return Err(failure(format!(
            "Actions could not be switched off at {org}/{repo}"
        )));
    }
    println!("{}", json!({"repo": name, "verdict": "Actions disabled"}));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    config: &Config,
    token_env: &str,
    api: &str,
    name: &str,
    workflow: &str,
    reference: &str,
    inputs: &[String],
    execute: bool,
) -> Result<()> {
    let (org, repo) = gate::split(name)?;
    let Some(entry) = config.repos.get(name) else {
        return Err(failure(format!(
            "{name} is not listed in the gate configuration"
        )));
    };
    if entry.lane != gate::Lane::Build {
        return Err(failure(format!(
            "only build-lane repositories run GitHub Actions: {name}"
        )));
    }
    if !workflow_file(workflow) {
        return Err(failure(format!("Invalid workflow file name: {workflow}")));
    }
    if !branch_ref(reference) {
        return Err(failure(format!("Invalid ref: {reference}")));
    }
    let inputs = dispatch_inputs(inputs)?;
    let api = api_base(api)?;
    let _lock = gate::StateLock::acquire(&config.state_dir)?;
    let now = now();
    let ledger = Ledger::new(&config.state_dir);
    let entries = ledger.load(now)?;
    let world = gate::World {
        now,
        ledger: &entries,
        kill_switch_set: config.kill_switch.exists(),
        pace: config.pace(now),
    };
    if let Err(deny) = gate::decide(
        &config.budgets,
        &world,
        gate::Lane::Build,
        org,
        repo,
        Kind::ActionsRun,
    ) {
        println!("{}", json!({"repo": name, "verdict": deny.text()}));
        return Err(failure(deny.text()));
    }
    if !execute {
        println!(
            "{}",
            json!({"repo": name, "verdict": "would dispatch", "workflow": workflow, "ref": reference})
        );
        return Ok(());
    }
    let token = std::env::var(token_env)
        .map_err(|_| failure(format!("{token_env} is not set; nothing was dispatched")))?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(failure("Invalid credential format"));
    }
    // Count first: a crash between this line and the calls can only over-count.
    ledger.append(&Entry {
        ts: now,
        kind: Kind::ActionsRun,
        org: org.into(),
        repo: repo.into(),
        lane: gate::Lane::Build,
    })?;

    let permissions_path = format!("/repos/{org}/{repo}/actions/permissions");
    let permissions = github(config, org, &api, &token, "GET", &permissions_path, None)?;
    if permissions.status != 200 {
        return Err(failure(format!(
            "GitHub API HTTP {} reading Actions permissions",
            permissions.status
        )));
    }
    let permissions: Value = serde_json::from_slice(&permissions.body)
        .map_err(|_| failure("Malformed GitHub Actions permissions response"))?;
    let enabled = permissions
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| failure("GitHub Actions permissions response lacks enabled"))?;
    if !enabled {
        // R6: the gate never turns Actions on. A dispatch on a repository whose Actions are off is refused.
        return Err(failure(format!(
            "Actions are off at {org}/{repo}; the gate never switches them on, nothing was dispatched"
        )));
    }

    let dispatch_path = format!("/repos/{org}/{repo}/actions/workflows/{workflow}/dispatches");
    let answer = github(
        config,
        org,
        &api,
        &token,
        "POST",
        &dispatch_path,
        Some(&json!({"ref": reference, "inputs": inputs})),
    )?;
    if !matches!(answer.status, 200 | 204) {
        return Err(failure(format!(
            "GitHub API HTTP {} dispatching workflow",
            answer.status
        )));
    }
    println!(
        "{}",
        json!({"repo": name, "verdict": "dispatched", "workflow": workflow, "ref": reference})
    );
    Ok(())
}

fn flush(
    config: &Config,
    token_env: &str,
    api: &str,
    origin: &str,
    execute: bool,
    create_missing: bool,
) -> Result<()> {
    let api = api_base(api)?;
    let _lock = gate::StateLock::acquire(&config.state_dir)?;
    let ledger = Ledger::new(&config.state_dir);
    let mut entries = ledger.load(now())?;
    let mut queue = gate::load_queue(&config.state_dir)?;
    let order = gate::order(config, &queue);
    // What the old gate and probe left in the pause folder holds nothing any more: remove it (an executing flush only, a dry run
    // changes nothing).
    let released = if execute {
        gate::clear_legacy_pauses(&config.paused_dir)
    } else {
        Vec::new()
    };
    // An executing flush reads the credential once: the destination read (ls-remote), every creation and every push use it, so a
    // fill never falls back to anonymous requests (STOP 7 of ds-ghfill: no anonymous probing of missing destinations).
    let token = if execute {
        let value = std::env::var(token_env)
            .map_err(|_| failure(format!("{token_env} is not set; nothing was pushed")))?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(failure("Invalid credential format"));
        }
        Some(value)
    } else {
        None
    };
    let read_env = match &token {
        Some(token) => auth_environment(token),
        None => git_env(&[]),
    };
    let mut diverged = gate::load_diverged(&config.state_dir)?;
    // A repository that left the configuration (held, renamed, retired) has no hold of its own any more.
    let listed = diverged.len();
    diverged.retain(|name, _| config.repos.contains_key(name));
    if execute && diverged.len() != listed {
        gate::save_diverged(&config.state_dir, &diverged)?;
    }
    let mut report = Vec::new();
    // Due renames first (their pace is the creations'): a copy must carry its new name before anything else is written.
    let (renamed, stop) =
        crate::github_rename::flush_renames(config, &api, token.as_deref(), &ledger, &mut entries)?;
    report.extend(renamed);
    let order = if stop { Vec::new() } else { order };
    for Queued { repo: name, .. } in order {
        let (org, repo) = gate::split(&name)?;
        let Some(entry) = config.repos.get(&name) else {
            report.push(json!({"repo": name, "verdict": Deny::UnknownRepo.text()}));
            continue;
        };
        let url = format!("{origin}/{name}.git");
        if !entry.source.exists() {
            // The local git copy follows the primary's renames; a fill may list a repository before its copy arrives.
            report.push(json!({"repo": name, "verdict": "source missing on this host (git copy not there yet)"}));
            continue;
        }
        let local = Runner::new(entry.source.clone(), git_env(&[]), Duration::from_secs(120))?
            .with_stderr_events()
            .run(
                &[
                    "git".into(),
                    "for-each-ref".into(),
                    "--format=%(objectname) %(refname)".into(),
                    "refs/heads".into(),
                    "refs/tags".into(),
                ],
                true,
            )?;
        let local = counted(refs(&local), config.hold_tags, true);
        // A source without any branch pushes nothing and never prunes: an empty or broken copy must not empty a destination.
        if !local.keys().any(|n| n.starts_with("refs/heads/")) {
            report.push(json!({"repo": name, "verdict": "source has no branches yet"}));
            continue;
        }
        let remote = Runner::new(
            entry.source.clone(),
            read_env.clone(),
            Duration::from_secs(120),
        )?
        .with_stderr_events()
        .without_child_stderr()
        .run(
            &[
                "git".into(),
                "ls-remote".into(),
                "--symref".into(),
                url.clone(),
                "HEAD".into(),
                "refs/heads/*".into(),
                "refs/tags/*".into(),
            ],
            true,
        )
        .ok();
        // The destination's default branch is never pruned: GitHub refuses to delete it, which would fail the whole atomic push.
        let default_branch = remote.as_deref().and_then(default_branch);
        let mut remote = remote.map(|t| counted(refs(&t), config.hold_tags, false));
        let mut created = false;
        if remote.is_none() {
            // The destination does not exist. Creation is its own budgeted mutation; with --create the fill does it here.
            if !create_missing {
                let now = now();
                let world = gate::World {
                    now,
                    ledger: &entries,
                    kill_switch_set: config.kill_switch.exists(),
                    pace: config.pace(now),
                };
                let verdict =
                    gate::decide(&config.budgets, &world, entry.lane, org, repo, Kind::Create);
                report.push(json!({"repo": name, "verdict": "destination missing: create it first (cfrg gate create)",
                                   "creation_allowed": verdict.is_ok()}));
                continue;
            }
            let now = now();
            let world = gate::World {
                now,
                ledger: &entries,
                kill_switch_set: config.kill_switch.exists(),
                pace: config.pace(now),
            };
            if let Err(deny) = gate::decide(
                &config.budgets,
                &world,
                gate::Lane::Bulk,
                org,
                repo,
                Kind::Create,
            ) {
                report.push(
                    json!({"repo": name, "verdict": format!("creation held: {}", deny.text())}),
                );
                if deny == Deny::KillSwitch {
                    break;
                }
                continue;
            }
            if !execute {
                report.push(json!({"repo": name, "verdict": "would create and fill", "private": entry.private}));
                continue;
            }
            let token = token.as_deref().unwrap_or_default();
            // Count first: a crash between this line and the POST can only over-count.
            let creation = Entry {
                ts: now,
                kind: Kind::Create,
                org: org.into(),
                repo: repo.into(),
                lane: gate::Lane::Bulk,
            };
            ledger.append(&creation)?;
            entries.push(creation);
            let created_repo = create_repository(
                config,
                &api,
                token,
                org,
                repo,
                entry.private,
                &entry.description,
            )?;
            created = true;
            remote = Some(BTreeMap::new());
            report.push(json!({"repo": name, "verdict": "created",
                               "id": created_repo.get("id").cloned().unwrap_or(Value::Null),
                               "private": created_repo.get("private").cloned().unwrap_or(Value::Null)}));
            if config.quiet_fill {
                // Do not push in the same run: the Actions switch must be seen off first, and GitHub propagates it asynchronously.
                // The repository stays queued; the next flush pushes it with Actions off and enables them afterwards.
                ensure_actions_disabled(config, org, &api, token, repo)?;
                report.push(json!({"repo": name, "verdict": "Actions off and verified; the first push waits for the next flush"}));
                continue;
            }
        }
        let destination = remote.clone().unwrap_or_default();
        // What a push would do, decided locally and without spending anything: a branch of the destination that is not an
        // ancestor of the source's is a divergence, which the source's own object database tells (a tip it lacks cannot be one).
        let plan = gate::plan(
            &local,
            &destination,
            default_branch.as_deref(),
            |theirs, ours| {
                Runner::new(entry.source.clone(), git_env(&[]), Duration::from_secs(60))
                    .and_then(|runner| {
                        runner.with_stderr_events().without_child_stderr().run(
                            &[
                                "git".into(),
                                "merge-base".into(),
                                "--is-ancestor".into(),
                                theirs.into(),
                                ours.into(),
                            ],
                            true,
                        )
                    })
                    .is_ok()
            },
        );
        let fingerprint = plan.fingerprint(&local, &destination);
        // R3: a copy that a push without force cannot bring to the primary's state has diverged. It is held and reported, and no
        // push slot is spent on it (the 2026-11-13 ccvl copy burned 37 slots on a push that could only fail). Reading the
        // destination is free, so the hold clears itself the flush after the cause is gone.
        if let Some((hold, names)) = plan.hold(config.max_prune) {
            let record = Divergence::new(diverged.get(&name), now(), hold, names, fingerprint);
            report.push(json!({"repo": name, "verdict": format!("held: diverged from the primary ({}); not pushed, see status", hold.text()),
                               "diverged": record}));
            if execute {
                diverged.insert(name.clone(), record);
                gate::save_diverged(&config.state_dir, &diverged)?;
            }
            continue;
        }
        // The destination rejected exactly this push before: it is not repeated until a ref it names changes (R30: nothing
        // retries on a clock; a new commit on the primary or a change on the destination is the event).
        let rejected_before = diverged
            .get(&name)
            .filter(|d| d.hold == Hold::PushRejected && d.fingerprint == fingerprint)
            .cloned();
        // Whatever held the repository before is gone, except a rejection of this very push.
        if rejected_before.is_none() && diverged.remove(&name).is_some() && execute {
            gate::save_diverged(&config.state_dir, &diverged)?;
        }
        if plan.is_empty() {
            queue.retain(|q| q.repo != name);
            report.push(json!({"repo": name, "verdict": "in sync, dequeued"}));
            continue;
        }
        if let Some(previous) = rejected_before {
            report.push(json!({"repo": name, "verdict": "held: the destination rejected this exact push; not repeated until a ref changes",
                               "diverged": previous}));
            continue;
        }
        let now = now();
        let world = gate::World {
            now,
            ledger: &entries,
            kill_switch_set: config.kill_switch.exists(),
            pace: config.pace(now),
        };
        if let Err(deny) = gate::decide(&config.budgets, &world, entry.lane, org, repo, Kind::Push)
        {
            report.push(json!({"repo": name, "verdict": format!("held: {}", deny.text())}));
            if deny == Deny::KillSwitch {
                break;
            }
            continue;
        }
        let changed = plan.updates.len();
        if !execute {
            let mut row = json!({"repo": name, "verdict": "would push", "lane": entry.lane, "refs_changed": changed});
            if !plan.prune.is_empty() {
                row["pruned"] = json!(plan.prune);
            }
            report.push(row);
            continue;
        }
        let token = token
            .as_deref()
            .ok_or_else(|| failure("an executing flush needs the credential"))?;
        // Count first: a crash between this line and the push can only over-count.
        let mut mutations = vec![Entry {
            ts: now,
            kind: Kind::Push,
            org: org.into(),
            repo: repo.into(),
            lane: entry.lane,
        }];
        if entry.lane == gate::Lane::Build {
            mutations.push(Entry {
                ts: now,
                kind: Kind::ActionsRun,
                org: org.into(),
                repo: repo.into(),
                lane: entry.lane,
            });
        }
        for m in &mutations {
            ledger.append(m)?;
            entries.push(m.clone());
        }
        // A fresh destination receives every historical branch and tag. Those commits still carry the old workflow files, so a tag
        // push would start release runs and branch pushes could start branch CI. The first push runs with Actions verifiably off;
        // they stay off afterwards (R6) and `actions/runs` must stay empty.
        let initial =
            config.quiet_fill && (created || remote.as_ref().is_some_and(|r| r.is_empty()));
        if initial {
            ensure_actions_disabled(config, org, &api, token, repo)?;
        }
        let environment = auth_environment(token);
        // Push exactly what was planned: every changed ref by its object name, so a branch the primary moves or recreates after the plan
        // was made can neither slip in nor (a deletion refspec beats a glob for the same ref) be deleted by accident. The copy-only
        // branches go in the same push as deletions (R3), each under a lease on the object the plan saw. Tags, `refs/pull/*` and the
        // relay's namespace are never named.
        //  --atomic     every ref or none: a rejected ref can no longer leave the copy half updated (the 2026-11-13 ccvl push
        //               landed a tag and three branches while `main` failed)
        //  --no-verify  no pre-push hook of the source: the one `git lfs install` writes would upload LFS payloads (R4)
        //  --porcelain  the destination's refusals are listed per ref on stdout; `rejected` reads them
        let mut push_args: Vec<String> = [
            "git",
            "push",
            "--quiet",
            "--porcelain",
            "--atomic",
            "--no-verify",
        ]
        .map(String::from)
        .into();
        push_args.extend(
            plan.prune
                .iter()
                .map(|branch| format!("--force-with-lease={branch}:{}", destination[branch])),
        );
        push_args.push(url.clone());
        push_args.extend(
            plan.updates
                .iter()
                .map(|name| format!("{}:{name}", local[name])),
        );
        push_args.extend(plan.prune.iter().map(|branch| format!(":{branch}")));
        let pushed = Runner::new(
            entry.source.clone(),
            environment.clone(),
            Duration::from_secs(900),
        )?
        .with_stderr_events()
        .with_output_in_errors()
        .run(&push_args, true);
        // R4: LFS payloads are not replicated to a copy; the push carries the pointer files. Only a repository that declares
        // `"lfs": "payload"` gets its objects uploaded after a successful push.
        let lfs = if pushed.is_ok() && entry.lfs == Lfs::Payload {
            let listed = Runner::new(
                entry.source.clone(),
                environment.clone(),
                Duration::from_secs(300),
            )?
            .with_stderr_events()
            .without_child_stderr()
            .run(
                &[
                    "git".into(),
                    "lfs".into(),
                    "ls-files".into(),
                    "--all".into(),
                    "--long".into(),
                ],
                true,
            )?;
            let objects: Vec<String> = listed
                .lines()
                .filter_map(|line| line.split_whitespace().next().map(String::from))
                .filter(|oid| oid.len() == 64 && oid.bytes().all(|b| b.is_ascii_hexdigit()))
                .collect();
            if objects.is_empty() {
                Ok(())
            } else {
                let mut args: Vec<String> = [
                    "git".into(),
                    "lfs".into(),
                    "push".into(),
                    "--object-id".into(),
                    url.clone(),
                ]
                .into_iter()
                .collect();
                args.extend(objects);
                Runner::new(
                    entry.source.clone(),
                    environment.clone(),
                    Duration::from_secs(900),
                )?
                .with_stderr_events()
                .run(&args, true)
                .map(|_| ())
            }
        } else {
            Ok(())
        };
        if initial {
            // Let the run index catch up before the verdict: a run created by the push appears a few seconds late (the cmeet incident of
            // 2026-11-08 03:45Z: one run started because the disable had not propagated; this check now waits and the push itself only
            // happens a flush after the verified disable). Dependabot's own version-update jobs are tolerated only when they close
            // without opening a pull request; any other run, and any bot pull request, pauses the organisation.
            let mut scan = InitialScan::default();
            for _ in 0..3 {
                std::thread::sleep(std::time::Duration::from_secs(10));
                scan = initial_scan(config, org, &api, token, repo)?;
                if scan.offending_runs > 0 || scan.bot_pulls > 0 || scan.dependabot_running > 0 {
                    break;
                }
            }
            if scan.offending_runs == 0 && scan.bot_pulls == 0 && scan.dependabot_running > 0 {
                for _ in 0..12 {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    scan = initial_scan(config, org, &api, token, repo)?;
                    if scan.offending_runs > 0 || scan.bot_pulls > 0 || scan.dependabot_running == 0
                    {
                        break;
                    }
                }
            }
            if scan.offending_runs > 0 || scan.bot_pulls > 0 || scan.dependabot_running > 0 {
                // Reported, never a reason to stop: the organisation goes on at the paced speed, and the Actions of the copy stay off.
                report.push(json!({"repo": name, "verdict": "first push: unexpected activity (reported, nothing held)",
                                   "workflow_runs": scan.offending_runs,
                                   "dependabot_running": scan.dependabot_running,
                                   "bot_pulls": scan.bot_pulls}));
            } else {
                report.push(json!({"repo": name, "verdict": "first push clean",
                                   "workflow_runs": scan.offending_runs,
                                   "dependabot_runs": scan.dependabot_runs,
                                   "bot_pulls": scan.bot_pulls}));
            }
            // R6: Actions stay off after the push; the gate only ever switches them off. Verify that they still are.
            if actions_enabled(config, org, &api, token, repo)? {
                switch_actions_off(config, org, &api, token, repo)?;
            }
        }
        match (pushed, lfs) {
            (Ok(_), Ok(())) => {
                queue.retain(|q| q.repo != name);
                let mut row = json!({"repo": name, "verdict": "pushed", "lane": entry.lane, "refs_changed": changed});
                if !plan.prune.is_empty() {
                    row["pruned"] = json!(plan.prune);
                }
                // R45: each tag that just reached GitHub may complete a release there; a failed hint never fails the push.
                if let Some(hint) = &config.sync_hint {
                    let hints: Vec<Value> = arriving_tags(&local, remote.as_ref())
                        .into_iter()
                        .map(|tag| match hint.send(&name, &tag) {
                            Ok(status) => json!({"tag": tag, "status": status}),
                            Err(e) => json!({"tag": tag, "error": e.to_string()}),
                        })
                        .collect();
                    if !hints.is_empty() {
                        row["sync_hints"] = Value::Array(hints);
                    }
                }
                report.push(row);
            }
            (pushed, _) => {
                let rejection = pushed
                    .as_ref()
                    .err()
                    .is_some_and(|e| rejected(&e.to_string()));
                if rejection {
                    // Nothing was pushed (atomic) and the destination said no: hold this exact push, keep the queue entry.
                    let refs = plan.updates.iter().chain(&plan.prune).cloned().collect();
                    let record = Divergence::new(
                        diverged.get(&name),
                        now,
                        Hold::PushRejected,
                        refs,
                        fingerprint.clone(),
                    );
                    report.push(
                        json!({"repo": name, "verdict": "push rejected; held until a ref changes",
                                       "diverged": record}),
                    );
                    diverged.insert(name.clone(), record);
                    gate::save_diverged(&config.state_dir, &diverged)?;
                } else {
                    report.push(json!({"repo": name, "verdict": "push failed"}));
                }
            }
        }
    }
    gate::save_queue(&config.state_dir, &queue)?;
    let mut summary = json!({"flush": report, "executed": execute});
    if !released.is_empty() {
        summary["legacy_pauses_removed"] = json!(released);
    }
    println!("{summary}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gate_never_turns_actions_on() {
        // R6 guard: no production code in this file may send an enabling body to the Actions permissions endpoint.
        let source = include_str!("gate.rs");
        let production = source.split("\nmod tests {").next().unwrap();
        for forbidden in [
            "\"enabled\": true",
            "\"enabled\":true",
            "json!({\"enabled\": enabled",
            "set_actions_enabled",
        ] {
            assert!(
                !production.contains(forbidden),
                "the gate must never enable Actions: found {forbidden}"
            );
        }
    }

    use super::*;

    #[test]
    fn the_gate_never_sets_its_own_kill_switch() {
        // The kill switch is the one hold that waits for a person: no production line of the gate may create or write it.
        for source in [include_str!("gate.rs"), include_str!("delete.rs")] {
            let production = source.split("\nmod tests {").next().unwrap();
            for line in production.lines().filter(|l| l.contains("kill_switch")) {
                assert!(
                    !line.contains("create") && !line.contains("write") && !line.contains("File::"),
                    "the gate must never set the kill switch: {line}"
                );
            }
        }
    }

    #[test]
    fn base64_matches_the_reference_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn refs_keep_heads_and_tags_and_drop_peeled_lines() {
        let text =
            "aaa refs/heads/main\nbbb refs/tags/v1\nccc refs/tags/v1^{}\nddd refs/pull/1/head\n";
        let map = refs(text);
        assert_eq!(map.len(), 2);
        assert_eq!(map["refs/heads/main"], "aaa");
    }

    #[test]
    fn the_relay_namespace_never_counts_and_held_tags_drop_out() {
        let map = refs("a refs/heads/main\nb refs/heads/cforge/gitlab-7\nc refs/heads/cforgeish\nd refs/tags/v1\n");
        let names = |m: BTreeMap<String, String>| m.into_keys().collect::<Vec<_>>();
        assert_eq!(
            names(counted(map.clone(), false, true)),
            ["refs/heads/cforgeish", "refs/heads/main", "refs/tags/v1"]
        );
        assert_eq!(
            names(counted(map, true, true)),
            ["refs/heads/cforgeish", "refs/heads/main"]
        );
    }

    #[test]
    fn only_a_listed_refusal_is_a_rejection_not_a_failed_transport() {
        // What `Runner` reports for `git push --porcelain` that the destination refused: the first line, then the status lines.
        let refused = "git failed: exit status: 1\nTo https://github.com/o/r.git\n!\tabc:refs/heads/main\t[rejected] (non-fast-forward)\nDone\n";
        assert!(rejected(refused));
        let hook =
            "git failed: exit status: 1\n!\tabc:refs/heads/x\t[remote rejected] (hook declined)\n";
        assert!(rejected(hook));
        // A transport that dies mid-push exits 1 too, and lists nothing.
        assert!(!rejected("git failed: exit status: 1"));
        assert!(!rejected("git failed: exit status: 128"));
        // A ref called like a refusal is not one: only a status line that starts with `!` counts.
        assert!(!rejected(
            "git failed: exit status: 1\n=\tabc:refs/heads/[rejected]\t[up to date]\n"
        ));
    }

    #[test]
    fn arriving_tags_are_the_new_and_the_moved_ones() {
        let local = refs("a refs/heads/main\n1 refs/tags/v1\n2 refs/tags/v2\n3 refs/tags/v3\n");
        let remote = refs("1 refs/tags/v1\nold refs/tags/v2\n");
        assert_eq!(arriving_tags(&local, Some(&remote)), ["v2", "v3"]);
        assert_eq!(arriving_tags(&local, None), ["v1", "v2", "v3"]);
    }

    #[test]
    fn the_rate_limit_headers_are_read_without_regard_to_case() {
        let dumped = "HTTP/2 403 \r\ncontent-type: application/json\r\nRetry-After: 37\r\nX-RateLimit-Remaining: 0\r\nx-ratelimit-reset: 1797000000\r\nx-ratelimit-limit: 5000\r\n\r\n";
        assert_eq!(header_number(dumped, "retry-after"), Some(37));
        assert_eq!(header_number(dumped, "x-ratelimit-remaining"), Some(0));
        assert_eq!(
            header_number(dumped, "x-ratelimit-reset"),
            Some(1_797_000_000)
        );
        assert_eq!(header_number("HTTP/2 200 \r\n\r\n", "retry-after"), None);
        // An HTTP date is no number of seconds: it is left out, never guessed.
        assert_eq!(
            header_number(
                "retry-after: Wed, 21 Oct 2026 07:28:00 GMT\r\n",
                "retry-after"
            ),
            None
        );
        // The newest of two blocks (a redirect, then the answer) wins.
        assert_eq!(
            header_number("retry-after: 5\r\n\r\nretry-after: 9\r\n", "retry-after"),
            Some(9)
        );
    }
}
