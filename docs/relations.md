# Relations

`cfrg relations` answers, for every repository of a forge, which other repositories of the same
forge it depends on and which depend on it. The answer is read from the dependency files each
repository already carries, so it cannot drift from them, and it is rendered three ways: an
`index.json` per organisation, the block of an organisation's profile README, and a `Relations`
page for each repository.

The command only reads. It writes the rendered files into a directory you name (`--output`) and
nothing else; the forge is never written.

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
OUT/report.md                        counts, repositories not read, findings, drift
```

| File | Content |
|---|---|
| `index.json` | one record per repository with CodeMeta keys: `name`, `description`, `codeRepository`, `isPartOf` (family, letter, role, purpose), `softwareRequirements`, `usedBy`, `status` (archived, empty, a release exists, month of the last change); `edges` with the files each was found in; counts |
| `profile-block.md` | the generated block between `<!-- cfrg-relations:begin ... -->` and `<!-- cfrg-relations:end -->`, grouped by family or purpose, four names then `+N`, `+N closed`, long groups folded, reserved (empty) names in one folded table |
| `pages/<owner>/<name>.md` | the `Relations` page of a built repository; its first line says it is generated |

Nothing in an output depends on the time of the run, so a second run over unchanged repositories
produces byte-identical files. Status uses only what the forge states: archived, empty, has a
release, and the month of the last change (`--last-push day|hidden` changes the resolution).

Owners that the forge does not list as organisations (people) take part in the graph and have
pages, but no profile and no index.

## Reading cost

One listing (50 repositories per request), one tree request per non-empty repository, and one
request per file whose blob id has not been seen. Blobs are kept by blob id in `--state-dir`, so a
run after the first fetches only what changed. `--gap-ms` (default 100) is the pause between
requests. Without `--state-dir` a temporary directory is used and nothing is kept.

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
