# Changelog

All notable changes are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project follows
[Semantic Versioning](https://semver.org/); while it is below 1.0 a minor version may change behaviour.

## [0.5.2]

### Added
- `cfrg-serve`: a configuration key `replicate_list`, the path of a JSON file with an array of `OWNER/REPO`. `/hooks/replicate`
  drops a push to any repository that is not on the list, as `/hooks/rebasered` drops a green run it filters: the answer is
  `200 ignored`, nothing is queued, and the line in the log is `filtered` with the repository and the running total since the
  start. The replication covers only a few repositories, so every push to the others started a run that ended with nothing to do.
  The file is read at each event (a mounted ConfigMap that changes is followed without a restart) and names are compared without
  case. Without the key, or when the file is missing, unreadable, malformed or lists no repository, nothing is dropped: every
  repository is queued as before, and a configured list that cannot be used is logged as `unfiltered` with the reason, so a broken
  list can never lose a replication silently.

## [0.5.1]

### Fixed
- `cfrg-serve`: `/hooks/rebasered` read the repository of an `action_run_success` from the top level of the payload, where
  Forgejo does not put it (the payload is `action`, `run`, `prior_status`): no green run ever planned a pass. It reads
  `run.repository.full_name` now.

### Changed
- `cfrg-serve`: `/hooks/rebasered` plans a pass for a green run only when the run can have changed what the pass acts on:
  a run of the repository's default branch (`run.prettyref` equals `run.repository.default_branch`) or of a tag (the full
  `ref` of the original event in `run.event_payload` is `refs/tags/...`, or it is a tag creation or a release). A green run of
  a pull request, of a `queue-batch/*` or `hold/*` branch or of any other branch plans nothing and is not queued, so it cannot
  shadow a real event of the same repository; each one is logged as `filtered` with the repository, the ref and the running
  total since the start.
- `cfrg-serve`: `/hooks/replicate` names the repository the push happened in: one queue key per repository and the command is
  called with `OWNER/REPO` appended (it was one key for every push and no argument). Pushes to one repository still coalesce into
  one run, pushes to different repositories are separate keys, and the command called without a repository is the full sweep (a
  scheduled run keeps it as the net). `/hooks/rebasered` already carried the repository; the deployment hands the set of
  repositories recorded since its last take to the job, so a job's length follows the size of the change.

## [0.5.0]

### Added
- `cfrg-serve`: `start_commands` in the configuration queues the named hook commands once at start, with no arguments
  (`["copy"]` = the git copy of every repository): the catch-up for deliveries sent while the service was down, which Forgejo
  never retries. Unconfigured keys are logged and skipped. The `copy` step of `cfrg daily` stays as the daily audit of the copy.
- `cfrg-serve`: two hooks that wake a cluster job instead of a timer. `/hooks/replicate` (every `push`, one coalesced key) runs
  `hook_commands.replicate`; `/hooks/rebasered` (`action_run_success`, or a `push` to the default branch) runs
  `hook_commands.rebasered` with `OWNER/REPO`, one key per repository. Both run on a third worker of their own, so a
  command that talks to the cluster never delays a copy. The intended command only records the event where a separate,
  unexposed worker sees it and starts the Job: the receiver needs no right to start Jobs.
- `cfrg-serve`: `/hooks/store` (`package`, action `created`; one coalesced key) runs `hook_commands.store` on the same
  worker: the copy of the forge's package objects on publication instead of at the next scheduled run.

## [0.4.0]

### Added
- `renames` in the gate configuration: `cfrg gate flush --execute` renames the listed GitHub copies first, at the creation
  pace (one per creation gap), with the reads and stops of `cfrg gate rename`. When every row of a batch is finished, the flush
  writes `rename-batch-done` with the batch name once into the gate's event log and posts it once to the optional
  `notice_url`. A dry flush lists the due rows without asking GitHub.

## [0.3.1]

### Fixed
- A repository renamed on Forgejo since the placement was written is placed under either name: `cfrg native --repository`
  (and `cfrg daily --repository`, the `/hooks/place` route) selects the declared row by the primary's immutable id
  (`source_id`) when the given path is not declared, and the one-repository listing of the derived pass asks for a declared
  repository by its id. Before, the new name was refused as not declared and the old one failed the run with HTTP 301.
- `cfrg daily --repository` limits the parallel settings sweeps to that repository too; each sweep covered every repository
  before. A dry run (`--dry`) already wrote nothing and still does not.

## [0.3.0]

### Changed
- The GitHub write gate stops for nothing but the kill switch, which only a person sets and removes. A pause record per
  organisation (written by the gate on a throttling answer and by the flag probe, removed by a person) is gone: such entries
  hold nothing and an executing flush removes them. A rate-limit answer of GitHub (429, or 403 with `retry-after`, with
  `x-ratelimit-remaining: 0` or with a secondary-limit message; a plain permission 403 is no longer taken for one) is waited out
  exactly as GitHub says (`retry-after`, else `x-ratelimit-reset`, else one minute doubled per earlier answer), and the pace is
  halved for the next hour and grows back as the answers age (`paused_dir/pace.json`, `status` `pace`). What the daily probe
  reads about an organisation (`flagged`) is reported by `status` and holds nothing; unexpected runs or bot pull requests
  after a first push are reported and hold nothing. The settings, wiki and transfer writes of `cfrg native` wait for the same
  record ([gate](docs/gate.md)). `docs/gate.md` states how far below GitHub's documented limits the budgets in use are.

### Added
- The release carries three third-party programs for build clones, cross-built with Go from pinned upstream versions: the Forgejo
  runner for macOS and for FreeBSD (`forgejo-runner-v13.1.0-x86_64-apple-darwin`, `forgejo-runner-v13.1.0-x86_64-unknown-freebsd`)
  and git-lfs for macOS (`git-lfs-v3.8.1-x86_64-apple-darwin`). Upstream publishes the runner for Linux only and Apple's git has no
  `git lfs`. `.ci/release-cross.sh` builds and checks them; the release workflow runs it before anything is published
  ([release](docs/release.md)).
- `cfrg rename`: the deterministic text side of renaming repositories. `map` generates the rename map from a list of repositories;
  `tree` rewrites every reference in checkouts (a dry run unless `--apply`, `--check` for a failing check), with a proven
  `flake.lock` rewrite that touches nothing but `url` strings ([rename](docs/rename.md)).
- `cfrg gate rename`: renames one GitHub copy at the creation pace (shared creation budgets and gap, kill switch, rate-limit wait,
  nothing written unless the reads agree) ([rename](docs/rename.md)).
- Adapter capability `transfer`: a namespace change of a destination is moved by `plan` (`transfer-planned`) and
  `reconcile --apply` (`transferred`) instead of being reported `rename-blocked`. GitLab uses the project transfer, GitHub the
  repository transfer behind the write gate, Bitbucket creates the repository in the target workspace, mirrors it, compares every
  ref and deletes the old copy only on an exact match ([native mirrors](docs/native-mirrors.md)).
- The placement's `org_map`: the namespace a Forgejo organisation has on each provider.

## [0.2.0] - 2026-11-16

The first public release. The workspace carried the number `0.1.0` internally while it was private; no `0.1.0` was ever
published, so the first public version is `0.2.0`, a minor step because it adds the relay, the receiver and take-in and
changes the licence and some defaults.

### Added
- Issue, comment and pull or merge request relay between Forgejo, GitHub and GitLab (`cfrg relay apply`, `cfrg relay sweep`),
  on a PostgreSQL store with per-object leases, a journal written before every provider write, pacing across jobs, a
  kill switch and deletion caps ([relay](docs/relay.md)).
- Outside contributions: a credited sibling request on the other copies and one `contribution` notice on the primary, an
  abuse screen (`screen`: `hold_all` default, or `rate_limit`) and a per-author daily cap.
- `cfrg take-in`: takes exactly the reviewed commit of a contribution into the primary by fast-forward or merge commit,
  never by rebase or squash, and refuses a contribution that moved since the review ([take-in](docs/take-in.md)).
- `cfrg-serve`, the signed receiver: Forgejo, GitHub and GitLab events with one HMAC key per forge and replay protection,
  the relay in-process, release upload to GitHub and GitLab copies against a checksum contract, wiki push, and a hook runner for
  commands you supply ([configuration](docs/configuration.md), [release upload](docs/release-upload.md)).
- `cfrg daily`: one run for a scheduler (drift reconcile, copy settings, wiki push, relay sweep, key
  renewal hook), each step alone.
- Native mirror management beyond push mirrors: copy settings (visibility, description, topics, default branch, links back
  to the primary, CI and Dependabot off), a member plan that never grants write, a default-branch protection check, wiki push, and
  mirror ownership derived from Forgejo's own mirror list instead of recorded state ([native mirrors](docs/native-mirrors.md)).
- A Nix flake: packages `cfrg`, `cfrg-serve` and `cfrg-serve-image` (a container image), and a NixOS module
  ([deployment](docs/deployment.md)).
- Documentation for publication: README, concepts, configuration reference, deployment, security model, a quick start that
  runs end to end ([quick start](docs/quickstart.md)), CONTRIBUTING with the AI-assistance disclosure.

### Changed
- The four drivers `cfgj`, `cghb`, `cglb` and `cbkt` moved out of the workspace into their own public repositories
  and are depended on by pinned git revision.
- Licence changed from FSL-1.1-ALv2 to LGPL-3.0-only WITH LGPL-3.0-linking-exception. Licence texts in `LICENSES/`,
  per-file declarations in `REUSE.toml`, `license` field in every `Cargo.toml`.
- `cfrg native --operation members` requires `--operator LOGIN` (the login that is never touched); it no longer has a default.
- `cfrg take-in` requires `--forge`, `--primary-host` and `--reviewer`, reads its Forgejo token from `CFRG_FORGEJO_TOKEN`
  only, and commits with the git identity you have configured. Nothing is preset.
- `cfrg-serve`: `forge_hosts` defaults to the host of `forge_web` instead of a preset host name.

- Native API: an HTTP 403 that is not a rate limit (no `Retry-After`, `x-ratelimit-remaining` not 0) refuses that one request
  instead of stopping the provider for the run; three such refusals in a row on one scope, without a success in between (a
  flagged or suspended account), still end the run. `settings` reports a refused write as a `drift` row naming the fields and
  wanted values, not as an error. The `derive.exclude` patterns now also hold for the `settings` rows of every provider.

- `cfrg gate`: `budgets.new_repos_per_day_by_org` gives single organisations their own daily creation cap (a ramp for a
  fresh GitHub App installation); an organisation without an entry keeps `new_repos_per_day_org`.

- `cfrg native --operation members --apply`: writes the planned GitHub grants (triage only, paced, `--max-writes` per run, never lowering a role),
  with the token in `CFRG_GITHUB_MEMBERS_TOKEN`.

- `cfrg gate`: every command that decides on the ledger or the queue (flush, create, dispatch, delete, enqueue) now holds an
  exclusive lock on the state directory while it loads and uses them. Before, the receiver's hook and a hand call could decide
  on the same stale snapshot and together exceed a budget (66 pushes against 60 a day, 18 against 12 an hour).

- `cfrg native`: creating a push mirror for an ARCHIVED Forgejo primary (HTTP 423) lifts the archive for that one call and puts
  it back, also when the creation fails.

- `derive.bitbucket_public_namespace`: the Bitbucket project a PUBLIC copy is created in (a project never holds public and
  private repositories); private copies keep the owner's project.

- `derive.bitbucket_private_namespace` and the PUB/PRV layout: a Bitbucket copy's project follows the primary's visibility,
  is created on demand, and a visibility change moves the copy between the projects in the safe order (`docs/native-mirrors.md`).

- `native members --apply`: an invitation the person has not accepted yet is reported as `invitation-pending` and not sent again
  (the repository's invitations are read once per run); before, every run re-sent the pending ones and spent its write budget on them.

- `native` mirrors LFS repositories that the placement's `external_content` declares `pointers-only` for every forge they are copied to,
  when all their destinations are SSH push mirrors (`Placement::mirrorable`); undeclared LFS repositories stay exceptions.

- `native`: the pointers-only/SSH test for LFS repositories is per destination (`Placement::destination_mirrorable`); a pointers-only
  GitLab copy has `lfs_enabled` switched off on create and corrected when it drifted.

### Not provided
- Prebuilt release binaries. Build from the flake or from source ([deployment](docs/deployment.md)).
- Writing member roles to copies: `cfrg native --operation members --apply` is refused; only the plan exists.
- A private channel for vulnerability reports; use the issue tracker ([security](docs/security.md)).

### Earlier, internal
Native push mirrors, the GitHub write gate, `land`, `serve` (the land lane), `release`, `switch`, access sync, `collect`,
`contents`, `observe`, `status` and the experimental GitLab contribution bridge existed before this release; they are
described in the pages of `docs/`.
