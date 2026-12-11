# Relations

`cfrg relations` answers, for every repository of a forge, which other repositories of the same
forge it depends on and which depend on it. The answer is read from the dependency files each
repository already carries, so it cannot drift from them, and it is rendered three ways: an
`index.json` per organisation, the block of an organisation's profile README, and a `Relations`
page for each repository.

By default the command only reads and writes the rendered files into a directory you name
(`--output`). The forge is written only with `--apply`, and then only the public outputs that
changed (below).

```sh
cfrg relations --origin https://forge.example --token-env FORGE_TOKEN \
  --state-dir STATE --output OUT [--org ORGANISATION ...]
```

## What is read

| File | What counts as a reference | Direct |
|---|---|---|
| `flake.lock` | every root input, through `follows` | the root inputs |
| `flake.nix` | `url = "..."` of an input; comments and `''...''` strings are not read | all of them |
| `Cargo.toml` | `git = "..."` of a dependency, at any table depth | all of them |
| `Cargo.lock` | `git+` sources of packages, and registry crates named like a repository | the ones a workspace member names |
| `package.json` | dependency values that are URLs, `github:` or `owner/name` | all of them |
| `go.mod` | `require` and `replace` module paths | the ones without `// indirect` |

A reference counts only when it names a repository the forge lists (by host, owner and name; a
host alias and a renamed owner are resolved from the release channel's fleet data, `--fleet-repo`
or `--fleet-file`). Anything else is not ours and is dropped. Only direct edges are shown; the
transitive ones stay in the graph.

A registry crate whose name equals a crate this forge publishes is reported as a relation found
by `crate name`, because the registry does not say which repository it came from. It is left out
for forks and mirrors, for crates with `publish = false`, for crates whose `repository` field
points elsewhere, and for names that more than one repository publishes.

The reader does not see a relation that no dependency file shows: a name inside a module option
value, a service calling another at run time. A relation like that can be declared in a small JSON
file (`--declared`): `{"owner/repo": {"softwareRequirements": ["owner/other"]}}`. Unknown keys are
refused, and a declared relation is shown as found by `declared`.

## Where names and families come from

`--registry-repo OWNER/NAME` (or `--registry-dir`) points at a names registry: an `INDEX.md` table
with a row per name (`| name | kind | organisation | what | family and letter | state | source |`)
and a `families/` directory with one file per family prefix plus an optional `LIBRARIES.md` whose
`## headings` group libraries by purpose. A repository is placed by its row. The registry's own
words are never copied wholesale into public output: of a letter's meaning only the word before the
first `:`, `;` or `(` is shown, and of a purpose heading only the words before a parenthesis.

`--drift` runs the registry's own `tools/forge-drift.py` against the listing the run has just read
and prints its findings in the report. The registry is never edited.

## The public and the closed rule

A repository that is private on the forge is closed. Public output counts closed repositories
(`+2 closed`) and never names them; private output (`closed/` below) may. The rule is enforced in
one place (`cfrg::relations::gate`), after rendering and before anything is written: a public
output that contains `owner/name` of a closed repository, or its bare name where a name stands (a
table cell, a link text, a code span, a JSON string), fails the run. A repository description is
forwarded as the forge shows it, so only the `owner/name` spelling is checked there; descriptions
that use a closed name are listed in the report for a person to look at.

## Output

```
OUT/public/<owner>/index.json
OUT/public/<owner>/profile-block.md
OUT/public/pages/<owner>/<name>.md
OUT/closed/...                       the same, naming closed repositories
OUT/report.md                        counts, repositories not read, where `--apply` would write and what it leaves alone, findings, drift
```

| File | Content |
|---|---|
| `index.json` | one record per repository with CodeMeta keys: `name`, `description`, `codeRepository`, `isPartOf` (family, letter, role, purpose), `softwareRequirements`, `usedBy`, `status` (archived, empty, a release exists, month of the last change); `edges` with the files each was found in; counts |
| `profile-block.md` | the generated block between `<!-- cfrg-relations:begin ... -->` and `<!-- cfrg-relations:end -->`, grouped by family or purpose, four names then `+N`, `+N closed`, long groups folded, reserved (empty) names in one folded table; the purpose groups of reserved or placeholder names and of forks and mirrors come last and are always folded |
| `pages/<owner>/<name>.md` | the `Relations` page of a built repository; its first line says it is generated; a repository with no relation either way gets one sentence instead of two empty sections |

Nothing in an output depends on the time of the run, so a second run over unchanged repositories
produces byte-identical files. Status uses only what the forge states: archived, empty, has a
release, and the month of the last change (`--last-push day|hidden` changes the resolution).

Owners that the forge does not list as organisations (people) take part in the graph and have
pages, but no profile and no index.

## The private projection

`--registry-output DIR` also writes what the names registry's readers want from the same derivation.
Closed repositories are named in it, so it is a directory of its own and never an input of
`--apply`.

| File | Content |
|---|---|
| `repositories.tsv` | one row per repository: visibility, state (built, empty, archived), kind, family, letter, role, purpose, what it depends on, who uses it |
| `edges.tsv` | one row per relation with the files that show it |
| `families/<prefix>.md` | the letter table of a family from the forge: letter, repository, state, the registry's meaning, relations |
| `deployers.md` | the `nix*` repositories with the repositories they take; with `--values-repo OWNER/NAME` (and `--values-path`, default `configs`) also whether the values file of their subject exists |

Every file begins with a line that says it is generated. The files are complete outputs: a file the
registry keeps by hand is never one of them, and the run never edits the registry.

## Reading cost

One listing (50 repositories per request), one tree request per non-empty repository, and one
request per file whose blob id has not been seen. Blobs are kept by blob id in `--state-dir`, so a
run after the first fetches only what changed. `--gap-ms` (default 100) is the pause between
requests. Without `--state-dir` a temporary directory is used and nothing is kept.

## Writing to the forge

`--apply --author-name NAME --author-email EMAIL` (with `--origin` and `--state-dir`) writes the
public outputs where the forge has a place for them:

| Output | Where | How |
|---|---|---|
| profile block | `profile/README.md` of the organisation's `.github` repository | between the markers; everything outside them is kept; a missing file is created holding only the block; markers that do not pair fail that organisation and write nothing |
| `index.json` | `profile/index.json` of the same repository | whole file, in the same single commit as the README (`POST /repos/{owner}/{repo}/contents`) |
| `Relations` page, only with `--pages` | the wiki of the repository (`wiki/new`, `wiki/page/Relations`) | whole page; a page whose first line is not the generator header is somebody else's and is left alone |

The wiki pages are off unless `--pages` is given: each one is a write of its own repository (and a
wiki that did not exist before), so their number grows with the forge, while the profile and
`index.json` grow with the organisations. The organisation outputs are what a first write needs.

An organisation with no `.github` repository (or an empty, closed or archived one), a repository
whose wiki is switched off and an archived repository are reported as without a place; nothing is
created for them. `--org` limits a run to some organisations, which is how a first write is staged.

Every output is compared before it is written: first with what this installation wrote last (the
`applied` directory of the state), then with what the forge holds now. What is already there is
not written again, so a run that changes nothing makes no commit and no mirror push. A refusal of
the transport (a rate window, an uncertain earlier write) ends the run; any other failure is that
output's and the run goes on. Exit code 2 reports a failure.

### The write budget

Every write counts against the bounds the GitHub write gate keeps for pushes, because a commit
to a repository that is mirrored becomes a push downstream. `--gate-config FILE` reads the
`budgets` of the gate's configuration (`pushes_per_hour`, `pushes_per_day`, `org_pushes_per_hour`,
`repo_min_gap_secs`); without a file the gate's built-in defaults apply, so the bounds are never
looser than the gate's and are changed in one place.

| Bound | Meaning |
|---|---|
| per organisation and hour | writes into repositories of one organisation inside any hour |
| per hour, per day | writes of the whole run inside any hour and any day |
| repository gap | two writes to one repository are at least this far apart |

The budget is built into the apply path and applies to the first write exactly as to every later
one. Writes are offered one organisation after the other, an organisation's profile before its
pages, so a budget that runs out leaves every organisation with its profile before any has all
its pages. A write that does not fit is not made and not waited for: the output stays different
from the forge, the report counts it as left for a later run with the time at which the next
write fits, and the next run (any event, or the daily catch-up) offers it again. A run therefore
ends in seconds whatever the size of the change. The ledger is `writes.jsonl` in the state
directory, append-only, one line per write, recorded before the write is made.

## One repository

`--repository OWNER/NAME` (with `--origin` and `--state-dir`) is the run for one event. A state
directory serves one run at a time: a full run waits for the run that holds it, an event run stops
at once (its repository is read again by the next full run). The state
of the last full run holds the listing (without account data) and, for every repository, the blob
id of each dependency file, next to the blobs themselves. The run asks the forge for the item of
that repository, its tree and the blobs that changed, the organisation list and the small registry
and fleet files, derives the whole graph from the state, and offers for writing only the outputs of
that repository and its organisation and those that were written before. Of those, only the ones
whose text changed cost a request. On the live forge this is about a dozen requests and the public
output equals that of a full run byte for byte.

`cfrg-serve` plans such a run for a `push` event (`/hooks/relations`, `hook_commands.relations`,
`cfrg-serve/src/hooks/relations.rs`) when it reaches the default branch and adds, removes or
changes one of the files the reader understands at the root of the repository, when it creates the
branch, or when the forge cut the commit list short; and for any `repository` event
(a deleted repository is found gone and dropped from the graph). Writes by this command land in the profile repository and in wikis and never touch
those files, so they start no further run. A rename (the old name stays in the state) and
anything missed are corrected by the full run: `cfrg daily` runs the same
script without a repository as its `relations` step (`docs/configuration.md`).

## Offline

`--listing FILE --files-dir DIR` reads a saved listing (a JSON array of the forge's repository
items) and files laid out as `DIR/<owner>/<name>/<path>`; `--organisations FILE` lists the
organisations. This is how the reader is checked against a snapshot without a forge.

## What backs each claim

| Claim | Code and test |
|---|---|
| Each file kind is read as described, comments and `''...''` strings skipped, a broken file is an error | `cfrg/src/relations/reader.rs`, the `reader` tests |
| A reference counts only for a repository the forge lists, on any host spelling, with owner aliases | `cfrg/src/relations/classify.rs`, `classify` tests |
| Crate-name edges and the cases where they are not taken | `cfrg/src/relations/model.rs`, `a_registry_crate_with_the_name_of_a_crate_of_ours_is_an_edge_by_name`, `a_crate_name_that_cannot_be_ours_is_not_taken` |
| Declared relations, unknown keys refused | `cfrg/src/relations/declared.rs`, `anything_else_is_refused` |
| Words taken from the registry, parentheses dropped | `cfrg/src/relations/registry.rs`, `a_library_has_the_purpose_of_its_heading_and_a_name_in_two_organisations_keeps_both`; `render.rs`, `the_piece_word_is_the_meaning_up_to_its_first_stop` |
| A public output never names a closed repository; a leak fails the run before anything is written | `cfrg/src/relations/gate.rs`, `a_closed_path_or_name_in_a_public_output_fails`; `render.rs`, `a_renderer_that_forgets_the_rule_is_caught_by_the_gate`; `cfrg-cli/src/relations.rs`, `a_public_output_that_would_name_a_closed_repository_fails_the_run_and_writes_nothing` |
| Four names then `+N`, grouping and folding of the profile block | `render.rs`, `a_long_relation_list_is_cut_to_four_names`, `the_profile_block_groups_folds_and_is_stable` |
| A second run writes identical files | `render.rs`, `the_block_goes_between_its_markers_and_a_second_run_changes_nothing`; `cfrg-cli/src/relations.rs`, `a_second_run_writes_byte_identical_outputs` |
| People have pages but no profile | `render.rs`, `a_personal_owner_has_pages_but_no_organisation_outputs`; `cfrg-cli/src/relations.rs`, `a_person_who_owns_repositories_has_pages_but_no_profile` |
| A warm read asks only for trees and changed blobs | `cfrg/src/contents.rs`, `known_blobs_are_listed_and_never_fetched` |
| An organisation's two files are one commit; only changed files are in it; text outside the markers is kept | `cfrg-cli/src/relations/apply.rs`, `a_new_profile_and_index_are_one_commit_of_two_created_files`, `an_existing_profile_keeps_everything_outside_the_markers_and_only_changed_files_are_in_the_commit` |
| Nothing already there is written again | `apply.rs`, `what_the_forge_already_holds_is_not_written_and_not_asked_for_twice` |
| A page that is not generated is left; created, replaced | `apply.rs`, `a_wiki_page_is_created_replaced_when_generated_and_left_when_it_is_somebody_elses` |
| A broken profile fails only that organisation; a transport refusal ends the run | `apply.rs`, `a_broken_profile_or_an_unexpected_reply_fails_that_output_and_the_run_goes_on`, `a_refusal_of_the_transport_ends_the_run` |
| An event run asks the forge only about its repository | `cfrg-cli/src/relations.rs`, `an_event_run_reads_one_repository_and_derives_the_rest_from_the_state`, `an_event_run_without_an_earlier_full_run_says_so` |
| An event run offers only its own outputs and those written before | `relations.rs`, `an_event_run_writes_only_what_belongs_to_it_or_was_written_before` |
| Which pushes and repository events plan a run | `cfrg-serve/src/hooks/relations.rs`, the four planner tests |
| The daily run has a `relations` step | `cfrg-cli/src/daily.rs`, `the_relations_step_runs_the_hook_script_without_a_repository_and_derives_only_when_dry` |
| Writes obey the gate's bounds in every window, whatever the number of differing outputs; the rest waits for a later run | `cfrg-cli/src/relations/apply.rs`, `many_differing_outputs_reach_the_forge_over_hours_and_every_write_obeys_the_bounds`, `the_daily_bound_holds_and_the_rest_waits_for_the_next_day`, `a_repository_is_not_written_twice_inside_the_gap`, `what_was_deferred_is_never_marked_as_written`; `cfrg-cli/src/relations/pace.rs`, the three tests |
| A state directory serves one run at a time | `cfrg-cli/src/relations.rs`, `a_state_directory_serves_one_run_at_a_time` |
| A deleted repository leaves the graph on its event | `relations.rs`, `a_repository_that_is_gone_leaves_the_graph` |
| Reserved names and forks come last and folded | `render.rs`, `reserved_names_and_forks_come_last_and_folded` |
| A page with no relation says so once | `render.rs`, `a_page_with_no_relation_at_all_says_so_in_one_line` |
| The private projection names closed repositories, says it is generated, stays out of the public outputs | `cfrg/src/relations/private.rs`, the four tests; `cfrg-cli/src/relations.rs`, `the_private_projection_goes_to_its_own_directory_and_names_the_closed_repository` |
