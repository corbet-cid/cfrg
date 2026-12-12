//! `cfrg native --operation settings`: bring the settings of every copy in line with its
//! Forgejo primary (operating model R42). Without `--apply` it reads only and prints the plan.
//!
//! The copies are found from the primaries, not from the placement: every repository the
//! source lists should have a copy on every forge (R2), at the primary's path unless the
//! placement pins another. A copy that does not exist is reported, never created here.
//! GitHub writes honour the write gate's kill switch and per-organisation pause (an apply
//! that reaches GitHub refuses to start without both), and one run writes to at most
//! `--max-writes` copies when given, and by each service's own request spacing and budget (`pace.rs`). A contributed project (the
//! placement's `contributed`, R10/R11) is neither read nor written, on the source or a copy.
use super::{pace, Options};
use cfrg::{
    contributed::Contributed,
    native::{
        github_copy_owned,
        http::Transport,
        links::{self, PublicGithub},
        owned_by,
        settings::{self, Field, Observed, Plan, Target},
        Destination, Endpoint, Placement, Provider, Repository,
    },
    Result,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const PROVIDERS: [(Provider, &str, &str, &str); 3] = [
    (
        Provider::Github,
        "github",
        "https://api.github.com",
        "CFRG_GITHUB_TOKEN",
    ),
    (
        Provider::Gitlab,
        "gitlab",
        "https://gitlab.com",
        "CFRG_GITLAB_TOKEN",
    ),
    (
        Provider::Bitbucket,
        "bitbucket",
        "https://api.bitbucket.org",
        "CFRG_BITBUCKET_TOKEN",
    ),
];

fn observe(io: &mut dyn Transport, target: &Target) -> Result<Option<Observed>> {
    match target.provider {
        Provider::Github => cghb::settings::observe(io, target),
        Provider::Gitlab => cglb::settings::observe(io, target),
        Provider::Bitbucket => cbkt::settings::observe(io, target),
    }
}

fn head(io: &mut dyn Transport, target: &Target, branch: &str) -> Result<Option<String>> {
    match target.provider {
        Provider::Github => cghb::settings::head(io, target, branch),
        Provider::Gitlab => cglb::settings::head(io, target, branch),
        Provider::Bitbucket => cbkt::settings::head(io, target, branch),
    }
}

/// The state of a copy that does not exist: waiting for the GitHub gate when the gate manages it, else a finding.
fn absent_state(gate_manages_it: bool) -> &'static str {
    if gate_manages_it {
        "waiting-for-gate"
    } else {
        "absent"
    }
}

/// The state of a copy that does not exist, by why: a declared hold first (the owner's word), then an empty primary
/// (nothing to copy yet), then the GitHub gate; any other missing copy is an `absent` finding.
fn missing_copy_state(held: bool, primary_empty: bool, gate_manages_it: bool) -> &'static str {
    if held {
        "held-by-declaration"
    } else if primary_empty {
        "empty"
    } else {
        absent_state(gate_manages_it)
    }
}

/// Whether the native step reports this copy as a DECLARED EXCEPTION: a profile or hidden-name repository, or an LFS one whose
/// copy on this forge is not declared pointers-only, never gets a copy there. The destination declared on the forge decides;
/// with none declared the repository as a whole does.
fn declared_exception(
    placement: &Placement,
    repo: Option<&Repository>,
    dest: Option<&Destination>,
) -> bool {
    repo.is_some_and(|repo| match dest {
        Some(dest) => !placement.destination_mirrorable(repo, dest) || !placement.mirrorable(repo),
        None => !placement.mirrorable(repo),
    })
}

/// Whether a copy in this state leaves the run incomplete. A declared hold (`held-by-declaration`), an empty primary (`empty`) and the gate's own
/// states (`waiting-for-gate`, `gate-paused`, `gate-kill-switch`) are not findings; the write budget is a pacing limit
/// that still means copies are out of line, so it stays one until it has drained.
fn is_finding(state: &str) -> bool {
    matches!(state, "planned" | "absent" | "write-budget-spent")
}

/// Per forge: how many copies are in line, waiting (for the gate, its budget or a stop) or failing, how many corrections are
/// pending and the age in seconds of the oldest, and whether the service stopped this run. The numbers of the metrics file.
fn services_digest(rows: &[Value], lag: &pace::Lag, now: u64, stopped: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    for service in ["github", "gitlab", "bitbucket"] {
        let count = |states: &[&str]| {
            rows.iter()
                .filter(|r| {
                    r["provider"] == service
                        && r["state"].as_str().is_some_and(|s| states.contains(&s))
                })
                .count()
        };
        let (pending, oldest) = lag.report_for(service, now);
        out.insert(
            service.into(),
            json!({
                "in_line": count(&["converged", "applied"]),
                "waiting": count(&["empty", "waiting-for-gate", "gate-paused", "gate-kill-switch", "write-budget-spent", "planned", "stopped-by-service", "pending"]),
                "failing": count(&["absent", "error", "drift"]),
                "pending": pending,
                "oldest_age_seconds_max": oldest,
                "stopped_max": u64::from(stopped.contains(&service)),
            }),
        );
    }
    Value::Object(out)
}

/// What is left, in one object, for the log: only `errors` and `absent` are findings.
fn digest(rows: &[Value]) -> Value {
    let in_state = |states: &[&str]| {
        rows.iter()
            .filter(|r| r["state"].as_str().is_some_and(|s| states.contains(&s)))
            .count()
    };
    json!({
        "errors": in_state(&["error"]),
        "absent": in_state(&["absent"]),
        "declared": in_state(&["held-by-declaration"]),
        "empty": in_state(&["empty"]),
        "waiting_for_gate": in_state(&["waiting-for-gate", "gate-paused", "gate-kill-switch"]),
        "write_budget_spent": in_state(&["write-budget-spent"]),
        "stopped_by_service": in_state(&["stopped-by-service"]),
    })
}

/// Counts for one provider and organisation.
#[derive(Default)]
struct Count {
    copies: u32,
    absent: u32,
    converged: u32,
    to_change: u32,
    changed: u32,
    held: u32,
    errors: u32,
    not_owned: u32,
    by_field: BTreeMap<String, u32>,
    held_by: BTreeMap<String, u32>,
    unsupported: BTreeMap<String, u32>,
}

impl Count {
    fn to_json(&self) -> Value {
        json!({"copies":self.copies, "absent":self.absent, "converged":self.converged,
            "to_change":self.to_change, "changed":self.changed, "held":self.held, "errors":self.errors, "not_owned":self.not_owned,
            "changes_by_field":self.by_field, "held_by_reason":self.held_by, "unsupported":self.unsupported})
    }
}

fn field_name(field: Field) -> String {
    serde_json::to_value(field)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

pub fn run(options: &Options) -> Result<()> {
    let creds = super::creds::Creds::new(options.credentials_dir.clone());
    let mut placement = creds.placement(&std::fs::read(&options.placement)?)?;
    placement.validate()?;
    let contributed = Contributed::from_placement(&placement, &[])?;
    let write = options.apply;
    // The repositories the GitHub gate manages (keys of its catalogue); none without the option.
    let gate_repos: Vec<String> = match &options.github_gate_catalog {
        Some(path) => {
            let catalog: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            catalog["repos"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default()
        }
        None => Vec::new(),
    };
    // GitHub organisations the gate expects `flagged`: GitHub refuses App installations there.
    let flagged_orgs = super::flagged_orgs(options.github_gate_catalog.as_deref());
    // Fail closed: a GitHub write needs the write gate's kill switch and pause directory.
    if write
        && options
            .provider
            .as_deref()
            .is_none_or(|only| only == "github")
        && (options.github_kill_switch.is_none() || options.github_paused_dir.is_none())
    {
        return Err(
            "settings --apply on GitHub needs --github-kill-switch and --github-paused-dir (the write gate's files)"
                .into(),
        );
    }
    let mut io = creds.open(&options.state, write)?;
    super::derive::apply(&creds, &mut placement, &mut io, None)?;
    placement.validate()?;
    let mut rows = Vec::new();
    let mut counts: BTreeMap<(String, String), Count> = BTreeMap::new();
    let mut incomplete = false;
    let mut bitbucket_logged = false;

    // Per-service request gates (spacing and budget) and the lag book: when each pending correction was first seen.
    let mut gates: BTreeMap<&'static str, pace::Gate> = BTreeMap::new();
    let mut clock = pace::SystemClock;
    let lag_name = options
        .state
        .with_extension("lag.json")
        .file_name()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "settings.lag.json".into());
    let lag_file = match &options.lag_dir {
        Some(dir) => dir.join(lag_name),
        None => options.state.with_extension("lag.json"),
    };
    let mut lag = pace::Lag::load(&lag_file);
    let started = pace::Clock::now(&clock);
    let mut primaries = cfgj::native::list_primaries(&mut io, &placement.source)?;
    // The oldest pending correction first, so that nothing starves behind newer ones (stable: the rest keeps the id order).
    primaries.sort_by_key(|p| lag.first_seen_of(&p.path).unwrap_or(u64::MAX));
    let mut stopped: BTreeMap<&'static str, String> = BTreeMap::new();
    let mut written = 0usize;
    let budget = options.max_writes.unwrap_or(usize::MAX);

    for primary in &primaries {
        if options
            .repository
            .as_ref()
            .is_some_and(|only| !only.eq_ignore_ascii_case(&primary.path))
        {
            continue;
        }
        if primary.contributed
            || contributed
                .classify(&placement.source.origin, &primary.path)
                .is_some()
        {
            rows.push(json!({"source":primary.path, "state":"contributed-project", "note":"R10, R11: somebody else's project has no copies of ours"}));
            continue;
        }
        let declared = placement
            .repositories
            .iter()
            .find(|r| r.source_id == primary.id);
        // The derive policy's exclusions (scratch and probe repositories) hold for EVERY provider, not
        // only for the derived Bitbucket and GitLab rows: an undeclared, excluded primary gets no copy
        // settings anywhere (a declared row is the owner's explicit word and stays).
        if declared.is_none()
            && placement
                .derive
                .as_ref()
                .is_some_and(|derive| cfrg::native::derive::is_excluded(derive, &primary.path))
        {
            rows.push(json!({"source":primary.path, "state":"excluded", "note":"derive.exclude: this repository has no copies"}));
            continue;
        }
        // What a Bitbucket copy's description may link to: the GitHub copy of this primary
        // when anyone can see it (GitHub is read before Bitbucket), and whether the primary
        // has wiki pages at all (read once, only when a link needs it).
        let mut github_public: Option<(String, bool)> = None;
        let mut wiki_pages: Option<bool> = None;
        // The push mirrors Forgejo holds for this primary, read once and only for an apply: a
        // copy is written only when one of them is ours (`owned_by`, R56) and points at it.
        let mut mirrors_cache: Option<Vec<Value>> = None;
        for (provider, name, origin, token_env) in PROVIDERS {
            if options.provider.as_deref().is_some_and(|only| only != name) {
                continue;
            }
            if provider == Provider::Bitbucket && !creds.available(token_env) {
                if !bitbucket_logged {
                    eprintln!("Bitbucket: skipped: no Bitbucket credential mounted");
                    bitbucket_logged = true;
                }
                continue;
            }
            let dest = declared.and_then(|r| {
                r.destinations
                    .iter()
                    .find(|d| d.provider == provider)
                    .map(|d| (r, d))
            });
            let (path, endpoint, hold) = match dest {
                Some((repo, d)) => {
                    let mut live = repo.clone();
                    live.path = primary.path.clone();
                    (
                        live.destination_path(d),
                        d.endpoint.clone(),
                        d.hold.clone().or(repo.hold.clone()),
                    )
                }
                // No destination declared on this forge: the copy sits at the primary's path,
                // and a hold on the repository holds it too.
                None => (
                    primary.path.clone(),
                    Endpoint {
                        origin: origin.into(),
                        token_env: token_env.into(),
                    },
                    declared.and_then(|r| r.hold.clone()),
                ),
            };
            if contributed.classify(&endpoint.origin, &path).is_some() {
                rows.push(json!({"source":primary.path, "provider":name, "destination":path, "state":"contributed-project", "note":"R10, R11: this location is somebody else's project"}));
                continue;
            }
            let org = path.split('/').next().unwrap_or_default().to_string();
            if provider == Provider::Github && flagged_orgs.contains(&org) {
                rows.push(json!({"source":primary.path, "provider":name, "destination":path, "state":"skipped", "reason":"flagged-org-no-app-installation"}));
                continue;
            }
            let count = counts.entry((name.into(), org.clone())).or_default();
            if let Some(why) = stopped.get(name) {
                rows.push(json!({"source":primary.path, "provider":name, "destination":path, "state":"stopped-by-service", "reason":why}));
                continue;
            }
            let target = Target {
                provider,
                endpoint,
                path: path.clone(),
            };
            // A failed read of our own primary (Forgejo) fails this row only: it is no refusal
            // by the copy's forge, so that forge keeps going.
            let mut on_primary = false;
            let outcome = (|| -> Result<Value> {
                let Some(seen) = observe(&mut io, &target)? else {
                    // A missing copy that was never meant to exist is no finding: a declared hold covers it, or the
                    // primary has no commit yet (the native step reports the same repositories as `empty`).
                    // The branch is read only when no hold already answers.
                    let excepted = hold.is_some()
                        || declared_exception(&placement, declared, dest.map(|(_, d)| d));
                    let empty = !excepted
                        && cfgj::native::branch_head(
                            &mut io,
                            &placement.source,
                            &primary.path,
                            &primary.settings.default_branch,
                        )
                        .inspect_err(|_| on_primary = true)?
                        .is_none();
                    let state = missing_copy_state(
                        excepted,
                        empty,
                        // A GitHub copy the gate manages (its catalogue lists it) is created by the gate under its own
                        // budgets: it is waiting for the gate, not a failure.
                        provider == Provider::Github
                            && github_copy_owned(&primary.path, dest.map(|(_, d)| d), &gate_repos),
                    );
                    if state != "held-by-declaration" && state != "empty" {
                        count.absent += 1;
                    }
                    return Ok(
                        json!({"source":primary.path, "provider":name, "destination":path, "state":state}),
                    );
                };
                count.copies += 1;
                let wiki_repo = provider != Provider::Github
                    || seen.private != Some(false)
                    || github_wiki_repo_exists(&path);
                if provider == Provider::Github
                    && seen.private == Some(false)
                    && !options
                        .github_paused_dir
                        .as_ref()
                        .is_some_and(|dir| dir.join(&org).exists())
                {
                    github_public = Some((path.clone(), seen.issues == Some(true)));
                }
                // ONE writer of descriptions: the wanted text, links included, comes from
                // `links::copy_description`; the planner only compares it.
                if provider != Provider::Gitlab && primary.has_wiki && wiki_pages.is_none() {
                    wiki_pages = Some(
                        cfgj::native::wiki_exists(&mut io, &placement.source, &primary.path)
                            .inspect_err(|_| on_primary = true)?,
                    );
                }
                let copy_wiki =
                    provider == Provider::Github && seen.private == Some(false) && wiki_repo;
                let facts = links::Facts {
                    provider,
                    private: primary.settings.private,
                    forge_origin: &placement.source.origin,
                    source_path: &primary.path,
                    issues: primary.issues,
                    wiki: wiki_pages.unwrap_or(false),
                    github: github_public.as_ref().map(|(path, issues)| PublicGithub {
                        path,
                        issues: *issues,
                        wiki: false,
                    }),
                    copy_wiki,
                };
                let mut wanted = primary.settings.clone();
                wanted.description = links::copy_description(&primary.settings.description, &facts);
                let mut plan = settings::plan_with_wiki_repo(provider, &wanted, &seen, wiki_repo);
                // A copy is archived only once it carries everything the primary has.
                if plan.changes.iter().any(|c| c.field == Field::Archive) {
                    let want = cfgj::native::branch_head(
                        &mut io,
                        &placement.source,
                        &primary.path,
                        &primary.settings.default_branch,
                    )
                    .inspect_err(|_| on_primary = true)?;
                    let has = head(&mut io, &target, &primary.settings.default_branch)?;
                    if want.is_none() || want != has {
                        plan.changes.retain(|c| c.field != Field::Archive);
                        plan.held.push(settings::Held {
                            field: Field::Archive,
                            reason: "copy-not-yet-at-the-primary-head",
                            wanted: json!(true),
                        });
                    }
                }
                for held in &plan.held {
                    *count.held_by.entry(held.reason.into()).or_default() += 1;
                }
                for field in &plan.unsupported {
                    *count.unsupported.entry(field_name(*field)).or_default() += 1;
                }
                for change in &plan.changes {
                    *count.by_field.entry(field_name(change.field)).or_default() += 1;
                }
                if !plan.held.is_empty() {
                    count.held += 1;
                }
                if plan.changes.is_empty() {
                    if plan.held.is_empty() {
                        count.converged += 1;
                    }
                    return Ok(row(&primary.path, name, &path, "converged", &plan, None));
                }
                count.to_change += 1;
                let gate_owned = provider == Provider::Github
                    && github_copy_owned(&primary.path, dest.map(|(_, d)| d), &gate_repos);
                if !write {
                    let mut planned = row(&primary.path, name, &path, "planned", &plan, None);
                    if provider == Provider::Github {
                        planned["owned"] = json!(gate_owned);
                        planned["paused"] = json!(options
                            .github_paused_dir
                            .as_ref()
                            .is_some_and(|dir| dir.join(&org).exists()));
                    }
                    return Ok(planned);
                }
                if mirrors_cache.is_none() && provider != Provider::Github {
                    mirrors_cache = Some(match declared {
                        Some(repo) => {
                            let mut live = repo.clone();
                            live.path = primary.path.clone();
                            cfgj::native::Mirrors {
                                endpoint: &placement.source,
                                repository: &live,
                            }
                            .list(&mut io)
                            .inspect_err(|_| on_primary = true)?
                        }
                        None => Vec::new(),
                    });
                }
                let owned = gate_owned
                    || (provider != Provider::Github
                        && declared.is_some_and(|repo| {
                            let mut live = repo.clone();
                            live.path = primary.path.clone();
                            let wanted = format!(
                                "{}/{}",
                                copy_host(provider, &target.endpoint.origin),
                                path
                            );
                            mirrors_cache.iter().flatten().any(|m| {
                                owned_by(&live, placement.copy.as_ref(), m)
                                    && m["remote_address"]
                                        .as_str()
                                        .and_then(cfrg::replicate::address_of)
                                        .is_some_and(|a| a.eq_ignore_ascii_case(&wanted))
                            })
                        }));
                if !owned {
                    count.not_owned += 1;
                    return Ok(row(&primary.path, name, &path, "not-owned", &plan, None));
                }
                let gate = gates.entry(name).or_insert_with(|| {
                    pace::Gate::for_service(name, options.min_interval_secs, options.max_requests)
                });
                if let Some(why) = refused(
                    options,
                    provider,
                    &org,
                    hold.as_deref(),
                    written,
                    budget,
                    gate.spent(),
                ) {
                    return Ok(row(&primary.path, name, &path, why, &plan, None));
                }
                let mut paced = pace::Paced {
                    inner: &mut io,
                    gate,
                    clock: &mut clock,
                };
                let applied = match provider {
                    Provider::Github => {
                        cghb::settings::apply(&mut paced, &target, &primary.settings, &plan.changes)
                    }
                    Provider::Gitlab => {
                        cglb::settings::apply(&mut paced, &target, &primary.settings, &plan.changes)
                    }
                    Provider::Bitbucket => {
                        cbkt::settings::apply(&mut paced, &target, &primary.settings, &plan.changes)
                    }
                };
                written += 1;
                let applied = match applied {
                    Ok(applied) => applied,
                    // The credential lacks the right to change this copy (R65: the GitHub App holds
                    // `Administration: read`): the row is drift, named by field and wanted value in
                    // `plan`, reported and not failed. The run goes on with the next repository.
                    Err(error) if error.to_string().contains(cfrg::native::http::REFUSED_MARK) => {
                        let mut drift = row(&primary.path, name, &path, "drift", &plan, None);
                        drift["refused"] =
                            json!("HTTP 403: the credential may not change these settings");
                        return Ok(drift);
                    }
                    // The service's request budget ran out in the middle of this copy: the rest waits for the next run.
                    Err(error) if error.to_string().contains(pace::BUDGET_MARK) => {
                        return Ok(row(
                            &primary.path,
                            name,
                            &path,
                            "write-budget-spent",
                            &plan,
                            None,
                        ));
                    }
                    Err(error) => return Err(error),
                };
                count.changed += 1;
                Ok(row(
                    &primary.path,
                    name,
                    &path,
                    "applied",
                    &plan,
                    Some(serde_json::to_value(applied)?),
                ))
            })();
            match outcome {
                Ok(value) => {
                    let state = value["state"].as_str().unwrap_or_default();
                    incomplete |= is_finding(state)
                        || value["held"].as_array().is_some_and(|h| !h.is_empty());
                    // The lag book: a copy with corrections not yet written is pending, a converged or written one is forgotten.
                    let key = format!(
                        "{}:{}",
                        value["provider"].as_str().unwrap_or_default(),
                        value["source"].as_str().unwrap_or_default()
                    );
                    match state {
                        "planned" | "write-budget-spent" | "gate-paused" | "gate-kill-switch" => {
                            lag.observe(&key, true, started)
                        }
                        "converged" | "applied" => lag.observe(&key, false, started),
                        _ => {}
                    }
                    rows.push(value);
                }
                Err(error) => {
                    let message = error.to_string();
                    // The GitHub copy does not exist yet (the gate creates it under its own budgets) while the App is
                    // installed on its owner: pending, not an error. A missing installation stays an error.
                    if message.contains(cghb::relay::REPOSITORY_ABSENT) {
                        rows.push(json!({"source":primary.path, "provider":name, "destination":path, "state":"pending", "reason":"copy-not-created-yet"}));
                        continue;
                    }
                    // A refusal by the forge (auth, rate limit with or without `retry-after`, plan, server) stops that forge for
                    // the rest of the run: no retry, the window is recorded in the state. It is "stopped by the service", not a
                    // failure of this copy: the lag report turns it red once a correction is more than a day old.
                    // (`expect` failures, like a 422 on one repository, name the status too but
                    // are no refusal: only the transport's "stopped without retry" is.)
                    if !on_primary
                        && (message.contains("stopped without retry")
                            || message.contains("hold for"))
                    {
                        stopped.insert(name, message.clone());
                        rows.push(json!({"source":primary.path, "provider":name, "destination":path, "state":"stopped-by-service", "reason":message}));
                        continue;
                    }
                    counts.entry((name.into(), org)).or_default().errors += 1;
                    incomplete = true;
                    let side = if on_primary { "primary" } else { "copy" };
                    rows.push(json!({"source":primary.path, "provider":name, "destination":path, "state":"error", "on":side, "error":message}));
                }
            }
        }
    }

    let mut summary = serde_json::Map::new();
    let mut totals: BTreeMap<String, Count> = BTreeMap::new();
    for ((provider, org), count) in &counts {
        summary
            .entry(provider.clone())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .map(|orgs| orgs.insert(org.clone(), count.to_json()));
        let total = totals.entry(provider.clone()).or_default();
        total.copies += count.copies;
        total.absent += count.absent;
        total.converged += count.converged;
        total.to_change += count.to_change;
        total.changed += count.changed;
        total.held += count.held;
        total.errors += count.errors;
        for (k, v) in &count.by_field {
            *total.by_field.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &count.held_by {
            *total.held_by.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &count.unsupported {
            *total.unsupported.entry(k.clone()).or_default() += v;
        }
    }
    let totals: serde_json::Map<String, Value> = totals
        .iter()
        .map(|(provider, count)| (provider.clone(), count.to_json()))
        .collect();
    // What is left, in one object: only `errors` and `absent` are findings. A declared hold, a copy the GitHub gate has not
    // created yet or has paused, are waiting states that exit 0.
    let (pending, oldest) = lag.report(pace::Clock::now(&clock));
    if write {
        lag.save(&lag_file);
    }
    // A pending correction older than a day is a finding: copies must never lag more than that.
    if oldest > pace::MAX_LAG_SECS {
        incomplete = true;
    }
    let mut digest = digest(&rows);
    digest["pending"] = json!(pending);
    digest["oldest_pending_hours"] = json!(oldest / 3600);
    digest["requests"] = json!(gates.values().map(pace::Gate::used).sum::<u64>());
    eprintln!("cfrg settings: {digest}");
    let services = services_digest(
        &rows,
        &lag,
        pace::Clock::now(&clock),
        &stopped.keys().copied().collect::<Vec<_>>(),
    );
    crate::daily::emit_digest(&json!({
        "services": services,
        "errors": digest["errors"].as_u64().unwrap_or(0) + digest["absent"].as_u64().unwrap_or(0),
        "declared": digest["declared"],
        "empty": digest["empty"],
        "waiting_for_gate": digest["waiting_for_gate"],
        "stopped_by_service": digest["stopped_by_service"],
        "pending_corrections": pending,
        "oldest_pending_hours_max": oldest / 3600,
    }));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "complete": !incomplete, "applied": write, "digest": digest,
            "totals": totals, "by_organisation": summary, "copies": rows,
        }))?
    );
    if incomplete && write {
        return Err("Some copies were not brought in line; see the report".into());
    }
    Ok(())
}

fn row(
    source: &str,
    provider: &str,
    destination: &str,
    state: &str,
    plan: &Plan,
    applied: Option<Value>,
) -> Value {
    let mut row =
        json!({"source":source, "provider":provider, "destination":destination, "state":state});
    if !plan.converged() || !plan.unsupported.is_empty() {
        row["plan"] = plan.to_json();
    }
    if let Some(applied) = applied {
        row["applied"] = applied;
    }
    row
}

/// Whether `<repo>.wiki.git` of a public GitHub copy can be read (anonymous `git ls-remote`, no
/// credential; GitHub creates the repository with the first wiki page). Any failure counts as
/// "not there", so the copy is treated like a private one until a later run sees it.
fn github_wiki_repo_exists(path: &str) -> bool {
    std::process::Command::new("git")
        .args([
            "ls-remote",
            "--exit-code",
            "--",
            &format!("https://github.com/{path}.wiki.git"),
            "HEAD",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The host a copy's address on this forge starts with (as `address_of` prints it).
fn copy_host(provider: Provider, origin: &str) -> String {
    match provider {
        Provider::Github => "github.com".into(),
        Provider::Bitbucket => "bitbucket.org".into(),
        Provider::Gitlab => origin
            .split_once("://")
            .map_or(origin, |(_, rest)| rest)
            .trim_end_matches('/')
            .to_ascii_lowercase(),
    }
}

/// Why a write must wait, if it must. GitHub honours the write gate's files.
fn refused(
    options: &Options,
    provider: Provider,
    org: &str,
    hold: Option<&str>,
    written: usize,
    budget: usize,
    service_spent: bool,
) -> Option<&'static str> {
    if hold.is_some() {
        return Some("held-by-declaration");
    }
    if provider == Provider::Github {
        if options
            .github_kill_switch
            .as_ref()
            .is_some_and(|p| p.exists())
        {
            return Some("gate-kill-switch");
        }
        if options
            .github_paused_dir
            .as_ref()
            .is_some_and(|dir| cfrg::gate::org_paused_now(dir, org))
        {
            return Some("gate-paused");
        }
    }
    (written >= budget || service_spent).then_some("write-budget-spent")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn options(dir: &std::path::Path, provider: Option<&str>) -> Options {
        let placement = dir.join("placement.json");
        std::fs::write(
            &placement,
            r#"{"schema":1,"source":{"origin":"https://forge.example","token_env":"T"},"repositories":[]}"#,
        )
        .unwrap();
        Options {
            placement,
            state: dir.join("state.json"),
            credentials_dir: None,
            repository: None,
            provider: provider.map(String::from),
            existing_only: false,
            operation: super::super::Operation::Settings,
            apply: true,
            max_writes: None,
            min_interval_secs: None,
            max_requests: None,
            lag_dir: None,
            github_kill_switch: None,
            github_paused_dir: None,
            github_gate_catalog: None,
            identities: None,
            copies_from: None,
            operator: None,
            wiki_key: None,
            wiki_known_hosts: None,
            wiki_key_id: None,
            wiki_max_pushes: 20,
            wiki_push_gap_secs: 2,
        }
    }

    #[test]
    fn a_profile_or_unpointered_lfs_repository_is_a_declared_exception_on_every_forge() {
        let document = |content: &str, external: &str| {
            format!(
                r#"{{"schema":1,"source":{{"origin":"https://forge.example","token_env":"T"}},"external_content":{external},"repositories":[{{"path":"o/r","source_id":1,"private":false,"default_branch":"main","content":"{content}","hold":null,"destinations":[
                {{"provider":"bitbucket","endpoint":{{"origin":"https://api.bitbucket.org","token_env":"B"}},"path":"o/r","namespace":"PUB","repository_id":null,"mirror_user":"u","password_env":"B","use_ssh":true,"interval_seconds":3600,"branch_filter":"","hold":null,"absent":false,"remote_name":null}}]}}]}}"#
            )
        };
        let check = |content: &str, external: &str| {
            let placement =
                Placement::from_document(document(content, external).as_bytes()).unwrap();
            let repo = &placement.repositories[0];
            (
                declared_exception(&placement, Some(repo), Some(&repo.destinations[0])),
                declared_exception(&placement, Some(repo), None),
            )
        };
        // A profile repository: no copy on the declared forge and none on the forges that declare nothing.
        assert_eq!(check("profile", "{}"), (true, true));
        // LFS without a pointers-only declaration: an exception; with it, the declared forge is a real copy.
        assert_eq!(check("lfs", "{}"), (true, true));
        assert_eq!(
            check("lfs", r#"{"o/r":{"bitbucket":"pointers-only"}}"#),
            (false, false)
        );
        // An ordinary repository whose copy is missing stays a finding, declared on the forge or not.
        assert_eq!(check("native-git", "{}"), (false, false));
        let placement = Placement::from_document(document("native-git", "{}").as_bytes()).unwrap();
        assert!(!declared_exception(&placement, None, None));
    }

    #[test]
    fn declared_holds_and_the_gates_waiting_states_are_not_findings() {
        for waiting in [
            "held-by-declaration",
            "empty",
            "waiting-for-gate",
            "gate-paused",
            "gate-kill-switch",
            "converged",
        ] {
            assert!(!is_finding(waiting), "{waiting}");
        }
        for finding in ["absent", "planned", "write-budget-spent"] {
            assert!(is_finding(finding), "{finding}");
        }
        assert_eq!(absent_state(true), "waiting-for-gate");
        assert_eq!(
            absent_state(false),
            "absent",
            "a copy nobody will create stays red"
        );
    }

    #[test]
    fn the_services_digest_sorts_copies_per_forge_and_carries_the_lag() {
        let row = |p: &str, s: &str| json!({"provider": p, "state": s});
        let rows = vec![
            row("github", "converged"),
            row("github", "waiting-for-gate"),
            row("github", "drift"),
            row("gitlab", "applied"),
            row("gitlab", "write-budget-spent"),
            row("bitbucket", "absent"),
            row("bitbucket", "not-owned"),
        ];
        let mut lag = pace::Lag::default();
        lag.observe("github:o/a", true, 100);
        lag.observe("gitlab:o/b", true, 400);
        let d = services_digest(&rows, &lag, 1000, &["github"]);
        assert_eq!(
            d["github"],
            json!({"in_line":1,"waiting":1,"failing":1,"pending":1,"oldest_age_seconds_max":900,"stopped_max":1})
        );
        assert_eq!(d["gitlab"]["in_line"], 1);
        assert_eq!(d["gitlab"]["waiting"], 1);
        assert_eq!(d["gitlab"]["oldest_age_seconds_max"], 600);
        assert_eq!(d["gitlab"]["stopped_max"], 0);
        assert_eq!(d["bitbucket"]["failing"], 1, "not-owned counts nowhere");
        assert_eq!(d["bitbucket"]["pending"], 0);
    }

    #[test]
    fn a_missing_copy_is_a_finding_unless_a_hold_or_an_empty_primary_explains_it() {
        // An empty primary has nothing to copy: not a finding, not an error.
        assert_eq!(missing_copy_state(false, true, false), "empty");
        // A declared exception: the hold wins, even over an empty primary and over the gate.
        assert_eq!(
            missing_copy_state(true, false, false),
            "held-by-declaration"
        );
        assert_eq!(missing_copy_state(true, true, true), "held-by-declaration");
        // A copy that is really missing where one is declared is still a finding; the gate's own wait is not.
        assert_eq!(missing_copy_state(false, false, false), "absent");
        assert!(is_finding(missing_copy_state(false, false, false)));
        assert_eq!(missing_copy_state(false, false, true), "waiting-for-gate");
        assert!(!is_finding(missing_copy_state(false, true, true)));
        assert!(!is_finding(missing_copy_state(true, false, false)));
    }

    #[test]
    fn only_real_absent_rows_become_errors_in_the_run_summary() {
        let rows: Vec<Value> = ["empty", "empty", "held-by-declaration", "absent", "error"]
            .iter()
            .map(|s| json!({"state": s}))
            .collect();
        let d = digest(&rows);
        // The `errors` sent to the daily summary is errors + absent (run, below the digest print).
        assert_eq!(
            d["errors"].as_u64().unwrap() + d["absent"].as_u64().unwrap(),
            2
        );
        assert_eq!(d["empty"], 2);
        assert_eq!(d["declared"], 1);
        // A correction pending longer than the lag threshold still reddens the run, independent of these states.
        assert_eq!(pace::MAX_LAG_SECS, 24 * 3600);
    }

    #[test]
    fn the_digest_counts_each_waiting_kind_apart() {
        let rows: Vec<Value> = [
            "error",
            "absent",
            "absent",
            "held-by-declaration",
            "empty",
            "empty",
            "waiting-for-gate",
            "gate-paused",
            "write-budget-spent",
            "converged",
        ]
        .iter()
        .map(|s| json!({"state": s}))
        .collect();
        assert_eq!(
            digest(&rows),
            json!({"errors":1,"absent":2,"declared":1,"empty":2,"waiting_for_gate":2,"write_budget_spent":1,"stopped_by_service":0})
        );
    }

    #[test]
    fn an_apply_that_reaches_github_needs_the_write_gate_files_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        for provider in [None, Some("github")] {
            let mut o = options(dir.path(), provider);
            let error = run(&o).unwrap_err().to_string();
            assert!(error.contains("--github-kill-switch"), "{error}");
            o.github_kill_switch = Some(PathBuf::from("/nonexistent/kill"));
            assert!(run(&o)
                .unwrap_err()
                .to_string()
                .contains("--github-paused-dir"));
        }
        // Nothing was opened: no state, no lock.
        assert!(!dir.path().join("state.json").exists());
        assert!(!dir.path().join("state.lock").exists());
    }
}
