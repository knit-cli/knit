# Inspect local history

`knit log` inspects the current bundle. Add `--all` to inspect the current
project's locally recorded base ledger. Use `--scope activity`
for the complete activity ledger, including archived bundles and preserved
events from deleted bundles. Neither command fetches from Git, contacts a sync
remote, or regenerates the history ledger.

```sh
knit log
knit log --all --oneline -n 20
knit log --all --project demo --repo api
knit log --all --view backend --since="2 weeks ago"
knit log --all --grep="authentication" --oneline
```

Project inspection works from the workspace root even when several bundles are
open. Bundle inspection uses the usual explicit bundle, environment, worktree,
and workspace context rules. An ad-hoc bundle without a project remains
inspectable with `knit log`.

## Select repositories and views

Repeat `--repo` to select several repository IDs. The default matches entries
involving any selected repository. Use `--repo-match all` to require every
selected repository in the same entry.

```sh
knit log --all --repo api --repo web
knit log --all --repo api --repo web --repo-match all
```

Repository matching uses recorded history. Including a repository in a project's
default bundle shape does not mean it participated in every commit. Historical
repository IDs remain searchable after removal from the project.

`--view` resolves a named local view against the project's current repository
set. Personal views override shared templates of the same name. The view's
`base`, `include`, and `exclude` rules are the same as for bundle creation.
Selecting a view means "history involving this repository set", not "bundles
originally created from this view". The default bundle-creation view does not
implicitly filter history.

When `--view` and `--repo` are combined, only repositories in both selections
match. An empty selection produces no results.

## Choose the unit of history

`--group` controls the entry being selected and counted:

| Group | Entry |
| --- | --- |
| `commit` (default) | One recorded node or commit group within a bundle |
| `event` | One history event, such as one repository's commit |
| `bundle` | One bundle's recorded history |

For example, the first command below finds a single recorded group involving
both repositories; the second finds a bundle involving both, possibly in
different groups.

```sh
knit log --all --repo api --repo web --repo-match all
knit log --all --repo api --repo web --repo-match all --group bundle
```

Repository selection normally limits the displayed event details to those
repositories. Add `--full-context` to include companion events from other
repositories in each matching entry. This does not broaden which entries match.

```sh
knit log --all --repo api --full-context
```

## Combine filters and control output

Date bounds (`--since`/`--after`, `--until`/`--before`), message searches
(`--grep`), and repeated event kinds (`--kind`) combine with repository and view
selection. Repeated `--grep` patterns match any pattern unless `--all-match` is
set. Patterns use basic regular expressions by default, like Git; `-E` selects
extended regular expressions. `-i` ignores message case; `-F` treats patterns
as fixed strings. Matching examines each message line, so `^` and `$` anchor
individual lines.

```sh
knit log --all --kind commit.recorded --kind commit.reverted
knit log --all --since=2026-01-01 --until=2026-06-30 --grep=cache -i
knit log --all --grep=api --grep=timeout --all-match
knit log --all -E --grep='api|web'
```

Dates accept ISO 8601 timestamps, `YYYY-MM-DD` (a whole UTC day), `now`, `today`,
`yesterday`, `tomorrow`, and relative forms such as `2 weeks ago`. Both bounds
are inclusive. This is a defined local date syntax, not Git's complete natural
language date parser.

The regular expression dialect does not support backreferences,
collation/equivalence classes, GNU buffer anchors, or PCRE extensions; unsupported
constructs report errors. Word/space escapes are available in basic mode;
extended mode uses POSIX bracket classes instead. Unicode matching is independent
of the process locale, and POSIX named classes use ASCII definitions.

Entries are newest first. Current-bundle commit groups follow the bundle's
recorded node sequence, consistent with `HEAD` selectors; their date bounds use
node timestamps. Project-wide and individual-event queries use recorded event
timestamps. Original event timestamps remain available in JSON payloads.
`-n`/`--max-count` limits entries after selection;
`--skip` skips matching entries. `--reverse` reverses the selected page, so
`-n 10 --reverse` shows the newest ten entries in chronological order.
Existing `--limit`, `-N`, and bare `-n` (ten entries) remain accepted.

`--oneline` prints a compact subject per entry. `--json` emits a JSON array with
entry IDs, bundle context, timestamps, messages, and recorded event payloads.
It does not mix terminal headings or progress messages into standard output.

Inspect a selected entry with `knit show <id>` in its bundle, or
`knit show --all <id>` across the project's preserved history. Project inspection
also accepts `--project` and `--json`. Recorded metadata remains available when
a checkout or Git object is missing; patches require local Git objects. `HEAD`
and relative selectors retain their current-bundle meaning.

To see everything a past bundle changed, run `knit --bundle <bundle> diff --stat`
(drop `--stat` for patches, or name a repository to limit it). It shows each
repository's change from the recorded base to the bundle's last commit, also for
an archived bundle whose worktrees are gone, reading only local Git objects; a
repository whose commits are not available locally is named, with the `git fetch`
command that would bring them back.

## Local storage and refresh

Git owns commits, file contents, and patches. Knit retains portable history in
`.knit/history/<project>.history.jsonl` and bundle metadata in `.knit/bundles/`.
The SQLite files beneath `.knit/cache/history/` are derived query indexes.
They need no database server or configuration and are not synchronized.

The next query incorporates appended history and detects rewritten ledgers.
Removing the cache causes automatic reconstruction from the local ledger;
events from deleted bundles survive because reconstruction uses preserved
history, not just the remaining bundle artifacts.

Use explicit commands to change what history is available:

```sh
knit sync                            # record external Git work in this bundle
knit history refresh                 # record missing events from local bundles
knit history refresh --rebuild       # refresh event detail, preserving orphan events
knit sync pull --history             # download recorded history from a sync remote
```

`knit history list` remains available as a flat event listing for compatibility.
It uses the same indexed query engine and does not implicitly refresh history.

Landings record the base commits they create (see
[Base ledger and open bundles](#base-ledger-and-open-bundles)), so
`knit log --all` lists a `knit merge --push` or `knit land apply` right after it
ran. Because inspection never refreshes, `knit log --all` can still be behind
when commits reach a base some other way, such as a direct push or a review
merged on the code host outside Knit: a workspace in that state that never
refreshed answers "No history entries matched."
When the commit a repository's configured base points at is not in the recorded
ledger, `knit log --all` says so on stderr after the listing, names those
repositories and points at `knit history refresh`. The check is one
`git rev-parse` per repository and writes nothing. It covers the `base`,
`base-and-ongoing` and `activity` scopes, and `--json` output never carries it.

## Hosted history

The project's History page accepts the same Boolean expressions as `--query`.
Use `repo:api OR repo:web` for either repository, or `repo:api AND repo:web` for
both. In the Bundles reading, these predicates select whole bundles; in the
Events reading, they select recorded commit groups. Boolean selection keeps all
visible companion events in matching entries.

A `view:` predicate matches any current member of that effective saved view.
Personal views override shared templates with the same name. For example,
`repo:api AND view:backend` requires API participation and participation from a
view member, which can be a different event in the same unit. The legacy CLI
`--repo` and `--view` flags retain their repository-set intersection semantics.

Expression date bounds include the entire selected UTC day in both the page and
CLI. Legacy CLI `--since`/`--until` date-only bounds do too: `--since` starts at
midnight UTC and `--until` includes the whole day. Use an explicit timestamp for
a precise cutoff with those flags.

Hosted filtering runs against the server's existing history database before
pagination. Repository visibility still applies to every matching entry and
companion event. The local SQLite cache is not uploaded: local inspection uses
the locally preserved ledger, while the hosted page uses synchronized history.
Run `knit sync push --history` or `knit sync pull --history` explicitly to move
records between them. To upload only one bundle, use
`knit sync push --history --bundle <slug>` (the existing global flag also works
before `sync`). This sends only events with that bundle ID, with no base events,
and leaves `.knit/history/<project>.history-sync.json` untouched. A subset is
not a prefix of the project ledger, so it cannot advance the project-wide
incremental cursor; repeated subset pushes safely upsert the same event IDs.
Cwd, environment, and workspace bundle context alone do not request a subset.
Before uploading, Knit reports the event and request counts for this push.

## Boolean expressions

Use `--query` on `knit log` (including `--all`) or `knit history list`:

```sh
knit log --all --query '(repo:api OR view:backend) AND NOT "retry timeout"'
knit log --query 'repo:api repo:web since:2026-09-01 until:2026-09-30'
knit history list --query 'bundle:release-a AND "Fix login"'
```

`NOT` binds more tightly than `AND`, which binds more tightly than `OR`.
Adjacent terms mean `AND`; parentheses override precedence. Operators and field
names are case-insensitive. Double quotes use JSON string escapes and make
operator words literal (`"AND"`). Quote values containing colons. Only double
quotes have syntax inside the expression; shell quoting is separate.

Bare text searches literal, case-insensitive substrings of bundle ID/title,
repo ID, branch, commit SHA, and message. `%`, `_`, and regex characters are
literal. `repo:`, `bundle:`, and `view:` values are exact, case-sensitive IDs.
Views use current project membership, with personal views overriding shared
templates. All referenced views must exist, even inside an OR branch that
already matches; an empty view matches nothing.

Each leaf matches the whole selected grouping unit. Thus `repo:api AND repo:web`
can match two different events in one commit or bundle. `NOT` excludes matching
units. Boolean selection keeps companion events. Legacy CLI `--repo`/`--view`
filters narrow displayed details; `--full-context` restores companions without
changing qualification. Expression predicates combine with all legacy filters
using AND; `--grep` keeps its independent Git pattern rules.

Expression `since:` and `until:` require valid `YYYY-MM-DD` dates and compare the
unit's latest event activity in UTC: each event uses `occurredAt`, falling back
to `recordedAt` when absent. Both calendar days are inclusive. These use original
event activity even when current-bundle log ordering uses
ledger node dates. Legacy `--since`/`--until` retain their existing semantics.
Reversed date conjunctions match nothing. Qualification happens before skip and
limit; the disposable SQLite index never replaces the canonical JSONL ledger.

Queries are limited to 4096 UTF-8 bytes, 256 tokens, and 32 nested parentheses or
NOT operators. Invalid syntax reports a byte position. `match:` is replaced by
AND/OR. `context:` is not a predicate: Boolean selection keeps companions.
For legacy CLI `--repo`/`--view` detail narrowing, use `--full-context` to include
companions.

## Base ledger and open bundles

`knit log --all` defaults to the **base ledger only**. Open bundle activity is available
with `--scope ongoing` or `--scope base-and-ongoing`.
These are distinct records: base commits were observed on a configured base
branch; an open bundle's commits are authoring activity and do not establish
that a merge happened. Bundle-scoped `knit log` keeps its activity reading.

```sh
knit log --all --scope base                 # configured bases only (project default)
knit log --all --scope ongoing              # activity in currently open bundles
knit log --all --scope base-and-ongoing     # configured bases plus open bundles
knit log --all --scope landings             # recorded merges, every destination
knit log --all --scope snapshots            # recorded project snapshots
knit log --all --scope activity             # complete preserved activity ledger
```

The scope applies before repository/expression selection, grouping, and paging.
`--full-context` cannot bring ongoing activity into a base-only query.
Archiving a bundle does not make its work part of the base ledger. Historical
activity from archived or deleted bundles remains available with `--scope activity`.
An open bundle can already have some work on a base branch; the overlay labels
its activity as open bundle work, not proof that every commit is still unmerged.

`knit history refresh` and history sync record `base.commit` events from each
project repository's cached `origin/<baseBranch>` first-parent Git history.
Repositories without a configured remote use their local configured base.
By default, the walk includes the oldest usable recorded bundle `baseSha` for
that repository and all newer first-parent commits. Open, landed, and archived
bundles all contribute. A usable anchor must be present on the observed
first-parent chain; unavailable or rewritten-away anchors are ignored. With no
usable anchor, only the latest 200 commits are observed. Project repositories
currently do not record a separate base tip at the time they are added.

Override this rule in `.knit/projects/<project>.project.json` with `"history": { "baseCommitDepth": 50 }`
for the latest 50 first-parent commits, or `"history": { "baseCommitDepth": "all" }`
for an unbounded walk. The number overrides bundle anchors; zero disables new
base observations; integer values range from 0 to 2147483647. The setting can
also be imported from `knit.project.json` with `knit project pull`.
Existing ledger events are never deleted by a narrower
bound and can still be uploaded by a project-wide push. Event IDs are unchanged.

This includes direct commits and merges outside Knit. A missing remote ref
never falls back to unpushed local commits. Inspection and refresh do not fetch;
refresh Git explicitly when current remote state is needed. Shallow clones can
only contribute the history they contain. The ledger preserves observations,
including commits subsequently reverted or removed by a branch rewrite.

Landings record base commits too, at the time they land, for each repository
they landed in on its configured base branch. They use the same walk, bounds
and event ids as a refresh, so a later refresh adds none of them again:

- `knit merge <source> --into <base>` records once the merge is on the base:
  after `--push` or `knit merge push` for a repository with a remote, or after
  it moved the local base branch for a repository without one. An unpushed
  merge in a repository with a remote is not on its base and is not recorded.
- A local `knit land apply` or `knit land resume` records for every `merge_pr`
  or `merge_branch` step that succeeded, even when a later step fails. The walk
  also starts at the step's merged revision (the code host's merge commit for
  a review, the pushed merge for a branch merge), which the run already reads
  from the provider and fetches to pin the step, so a review merged on the code
  host is recorded before anything fetches `origin/<baseBranch>`. Nothing is
  fetched to record it; a revision that is not in the local repository is
  skipped. A repository that lands through a contribution destination records
  only what its cached `origin/<baseBranch>` already shows.

Saved v0.1 plans, landings run from a bundle artifact, and landings into any
other branch record no base commits; `knit history refresh` covers them. A
landing that cannot record its base commits says so in a warning and still
succeeds.

Successful landing steps also record one `branch.landed` receipt per repository,
with its destination and observed source head when available. Receipts survive
later merge or deployment failures; they do not assert deployment success.
Completed older landings can be reconstructed when their recorded review and
landing target establish the destination. Unknown destinations remain in the
all-landings reading, never inferred from archive state. Rebuild and sync to
enrich existing hosted records:

```sh
knit history refresh --rebuild
knit sync push --history
```

## Squash-landed work in related queries

A base commit made by a squash or rebase merge is recorded as a `base.commit`
event without a bundle: the commits the bundle recorded stayed on its feature
branch. `knit related` ties such a commit to its bundle at query time, by the
merged revision a landing run in this workspace recorded for the bundle's
review, else by the `Knit-Bundle:` and `Knit-Group:` trailers in its message,
and only for a bundle in this project's history with work in that repository.
The link is shown with the evidence (`Linked by:`) and never written to the
ledger. See [`knit related`](reference.md) for the path forms and output.
