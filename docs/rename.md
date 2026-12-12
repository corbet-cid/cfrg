# Renaming repositories

Two commands, no network in the first, no model in either. A rename of a repository on the forge is four jobs: the primary on the
forge (its API, a person's call), the mirror destinations (`cfrg native --operation rename`, see [native mirrors](native-mirrors.md)),
the GitHub copy (`cfrg gate rename`, below) and every text that names the repository (`cfrg rename`, this page).

## `cfrg rename map`: the map is generated, never typed

```
cfrg rename map --list forge.tsv --strip-suffix -corbet-ch --name-prefix nix --org corbet-nix > map.tsv
```

`--list` is a forge snapshot (tab separated, `org` then `name`, a header row is skipped) or one `org/name` per line; `-` reads
standard input. Every listed name that starts with the prefix and ends with the suffix loses the suffix. The output is
`org/old<TAB>org/new`, sorted. A new name that already exists in the list, or that two old names would make, stops the run
with every clash listed.

## `cfrg rename tree`: rewrite the references in checkouts

```
cfrg rename tree --map map.tsv [--exclude <prefix>]... [--show] <checkout>...            # dry run: report only
cfrg rename tree --map map.tsv --apply <checkout>...                                       # write
cfrg rename tree --map map.tsv --check <checkout>...                                       # fail while a rewrite is due
```

A dry run is the default; nothing is written without `--apply`, and `--apply` refuses a checkout with uncommitted changes
(`--allow-dirty` overrides) so that the resulting diff is only the rename. Every file is read and proven before the first is
written, so a failure leaves the checkout as it was. `--check` writes nothing and exits non-zero while a rewrite is due.
Standard output is one JSON report: per checkout the files scanned and skipped, the files changed with the lines, and the
references that were kept with the reason. `--show` prints every rewritten line before and after on standard error.

What counts as a reference to `org/old` (the old repository name `old`):

| Context | Result |
|---|---|
| the name stands alone, bare or after `<org>/` | rewritten |
| the name is part of a longer name (`old-v3`, `xold`, `oldx`) | left alone |
| the name follows another `<path>/` (another owner, a local directory) | kept and listed |
| `flake.lock` | only the lines with a `"url"` are rewritten; the result must equal the original in everything but `url` strings (revisions and hashes are never touched), or the run stops |
| not UTF-8 text, symbolic links, untracked files | skipped (tracked files only) |
| `gitops/rendered/`, any directory named `done` or `archive`, every `--exclude` prefix | skipped (generated trees and history) |

Changing `flake.nix` without both lock URLs would make Nix re-resolve the input to the newest commit; `cfrg rename tree` changes
both lock URLs in the same pass, and `nix flake metadata --no-update-lock-file` afterwards shows the lock is still consistent.

## `cfrg gate rename`: the GitHub copy

```
cfrg gate --config gate.json rename <org>/<old> --to <new>             # reads GitHub, writes nothing
cfrg gate --config gate.json rename <org>/<old> --to <new> --execute   # PATCH /repos/<org>/<old> {"name": "<new>"}
```

Either name must be listed in the gate configuration. A rename is a `rename` entry in the ledger and draws on the creation
budgets (the organisation's and the overall daily cap, the creation gap) together with the creations; the kill switch and
GitHub's rate-limit wait stop it before it asks GitHub anything, and the entry is written before the call. Nothing is written
unless the reads agree: the old name exists, the new name does not, the copy is not archived. A copy that carries the new name
already, or whose old name only redirects, is reported `already renamed` and left alone, so a run is repeatable; a missing copy
is reported and left to the gate's creation. `cfrg gate status` shows `renamed` beside `created`.

Rename the GitHub copy before the gate configuration lists the new name; otherwise the next flush creates a new copy.

### Renames the gate takes by itself: `renames` in the gate configuration

```json
"renames": [{"from": "org/old", "to": "org/new", "batch": "A2"}],
"notice_url": "https://<ntfy>/<topic>"
```

`cfrg gate flush --execute` takes the due rows FIRST, before it creates or pushes anything, with the same reads, budgets, gap
and stops as `cfrg gate rename --execute`; with the creation gap that is at most one rename per flush. A row that is renamed,
already renamed or has no copy is finished (`<state_dir>/renames.json`) and never read again; a refused row (archived copy, the
new name taken) is reported on every flush and waits for a person. When every row of a batch is finished, the flush appends
`{"event": "rename-batch-done", "batch": "<batch>", ...}` to the gate's event log (`<paused_dir>/../events.log`, beside
`flags.json`) and posts one plain-text line to `notice_url` (optional, `https://` only); both happen once per batch. A dry
flush lists the due rows and asks GitHub nothing; the kill switch or GitHub's wait ends the whole flush. `from` and `to` stay
in one organisation; `batch` is letters and digits. The Forgejo rename and everything after it stay with a person (or a
worker woken by the event).
