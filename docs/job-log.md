# Reading one Actions job log (`scripts/forge-job-log`)

`scripts/forge-job-log <owner/repo> <run-number|task-id> [job-name]` prints the
decompressed log of one Forgejo Actions job. Read-only, works for private
repositories, prints no credential.

- Forgejo's API has no log route, so the log object is read from the forge's S3
  log store inside the forgejo pod (`kubectl exec`, namespace `forgejo`), where
  the store credential lives; only the log text leaves the pod. A forge API read
  token only maps the run number to the task id.
- `run-number` is the number in the run's URL; a task id (8 digits) is accepted as
  well. With several jobs in a run, name one.
- Settings, all required: `FORGE_API` (`https://<forge>/api/v1`),
  `FORGE_KUBE_CONTEXT` (kubectl context of the forge's cluster),
  `FORGE_TOKEN_SOPS` (sops file with the read token under the key `api_token`).
- Needs `kubectl`, `sops`, `jq`, `curl`, `zstd`.
- Strip colours: `forge-job-log … | sed 's/\x1b\[[0-9;]*m//g'`.
- Exit 3: no log object (the job never started or the log was swept); a run whose
  job row has no runner can still have a log. Exit 1: no such run, task or job.
  Exit 2: bad usage, or several jobs without a name.

This is a shell tool kept as it is; it should become a `cfrg` subcommand in a
separate rewrite step.
