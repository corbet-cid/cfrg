# Foreign wiki commits since a baseline (`scripts/wiki-watch`)

Others with write access may edit an organisation's Forgejo wikis.
`scripts/wiki-watch status` prints a short table of the commits by others that
came after the recorded baseline. Nothing here reviews, corrects, reverts or
imports an edit.

## What it never does
- No clone or fetch of any wiki; no wiki content or foreign text is stored.
- No timer, no service: it runs when somebody runs it.
- Read-only API: GET requests only, at most one per second (redirects count as
  requests). The token comes from a git credential helper, is held in memory and is
  never printed or logged. Redirects never leave the allowed hosts.
- The only file it writes is the baseline.

## Use
```
wiki-watch baseline [--force]     record the current state of every wiki (once)
wiki-watch [status] [--wiki ORG/REPO]... [--ours NAME_OR_EMAIL]... [--json]
cd scripts && python3 -m unittest -v test_wiki_watch     # unit tests, no network
```
Exit status: 0 on a completed run (with or without rows), 2 on an error.

Grandfather rule: everything in the wikis when the baseline was taken counts as
agreed, whoever wrote it. For every page of every watched wiki, `status` reads
the revisions newest first and lists the commits by others that come before the
baseline commit of that page or our own newest commit, whichever comes first.

## Settings (environment)
| Variable | Meaning |
|---|---|
| `WIKI_WATCH_API` | forge API base, `https://<forge>/api/v1` (required) |
| `WIKI_WATCH_HOSTS` | hosts the API and its redirects may use, space or comma separated (required) |
| `WIKI_WATCH_ORGS` | organisations whose wikis `baseline` records |
| `WIKI_WATCH_IDENTITIES` | git names and e-mails that count as "us", comma separated |
| `WIKI_WATCH_LIST` | file of watched wikis, one `ORG/REPO` per line, `#` comments (for `status` without `--wiki`) |
| `WIKI_WATCH_CREDENTIAL` | git credential helper that answers `get` with the forge token (required) |
| `WIKI_WATCH_BASELINE` | the baseline file (required) |
| `WIKI_WATCH_OURS` | extra identities for one run, comma separated |

A Python tool kept as it is; a Rust rewrite inside `cfrg` is a separate step.
