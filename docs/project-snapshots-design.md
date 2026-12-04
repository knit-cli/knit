# Project snapshots

Status: decided 2026-11-28, built 2026-11-29 except where "Not built yet"
says otherwise. `docs/reference.md` is the user-facing description. All example
repositories and IDs are synthetic.

## Problem

A monorepo has one commit SHA that names the state of the whole system. A Knit
project has one SHA per repository and no record of which SHAs belonged
together at a given moment.

Knit records *changes* well: a bundle, its commits, its checks, its landing.
It does not record the *state* a landing produced. Three things follow:

- There is no answer to "what was the whole project after bundle X landed?"
  unless someone ran `knit tag` by hand.
- A bundle created while another bundle is half-landed can start from a
  combination that never existed as a finished state. `knit bundle` fetches
  each repository's base on its own (`resolve_repo_plan` in
  `src/commands/track.rs`) and does not look at landings in flight.
- There is no sequence of project states to compare, check out or bisect.

Most of the data already exists. Each merge step in a land run stores the
target's revision before and after the merge (`before.revision` and
`output.revision` in `.knit/land-runs/`). `knit tag` already fetches and pins
every configured base as one set. What is missing is one record that does this
automatically on every landing and links the records into a sequence.

## Decision

Add a **project snapshot**: one record holding the base SHA of every project
repository, written automatically at the end of every terminal landing.
Snapshots form a sequence per project. Bundles record the snapshot they
started from, and tags name a snapshot.

A snapshot is a fact about the project, not about one bundle, so it lives in a
project-level file and not on a bundle ledger. The bundle only points at it.

## The record

Snapshots are stored one JSON object per line in
`.knit/snapshots/<project>.snapshots.jsonl`. The file is append-only and is the
source of truth.

```json
{
  "schemaVersion": "0.1",
  "kind": "KnitProjectSnapshot",
  "id": "snap_7c1e0a52b9d4",
  "stateId": "ks_3f9a1c07e2b84d15",
  "projectId": "venues",
  "parents": ["snap_2b8840f1c6aa"],
  "recordedAt": "2026-11-28T10:15:00.000Z",
  "cause": {
    "kind": "landing",
    "bundleId": "venue-capacity",
    "runId": "land-run-20261128-ab12cd",
    "nodeId": "kg_20261128_f00d01"
  },
  "complete": true,
  "repos": [
    {
      "id": "backend",
      "baseBranch": "main",
      "sha": "9d2c…",
      "source": "fetched",
      "landed": { "before": "41aa…", "revision": "9d2c…" }
    },
    { "id": "frontend", "baseBranch": "main", "sha": "77e0…", "source": "fetched" },
    { "id": "docs", "baseBranch": "main", "sha": "c3b1…", "source": "carried" }
  ]
}
```

Fields:

- `stateId` names the state. It is the SHA-256 of the canonical JSON of
  `projectId` plus the sorted list of `{id, baseBranch, sha}`, shortened for
  display. Two machines that see the same SHAs compute the same `stateId`. This
  is the project's equivalent of a monorepo commit SHA.
- `id` names the record. It is a hash of the record without `recordedAt`, so
  re-running an interrupted landing writes the same line and does not create a
  duplicate.
- `parents` lists the records that were newest when this one was written.
  Normally there is one. See "Two machines" below.
- `cause.kind` is `landing` or `observed` (`backfilled` is reserved).
- `repos` lists every project repository, including observed ones, because an
  observed repository is still part of the system.
- `repos[].source` says where the SHA came from:
  - `fetched`: `origin/<baseBranch>` after a fresh fetch.
  - `local`: the local base of a repository without `origin`, as `knit tag
    --no-push` already does.
  - `carried`: copied from the parent record because this machine has no
    checkout of the repository. A repository that has neither a checkout nor
    an earlier record is left out.
- `repos[].landed` is present for repositories this landing merged. It copies
  `before` and `revision` from the merge receipt.
- `complete` is `false` when any repository is `carried` or left out.

The record holds project and repository IDs, branch names, SHAs, a bundle ID,
a run ID and a time. It holds no host name, no file paths, no author names and
no email addresses.

## When a snapshot is written

### At the end of a terminal landing

`finish_local` in `src/commands/land/v2/runtime.rs` already runs the journaled
closing steps of a landing: cleanup, bundle sync, tag. Add one step,
`finalization.snapshot`, before the tag step:

1. Fetch `origin/<baseBranch>` for every project repository, the same way
   `fetch_pins` in `src/commands/tag.rs` does.
2. For each repository the run merged, read `output.revision` from its merge
   receipt and check that the fetched tip is that revision or a descendant of
   it. Record both. If the tip is a descendant, something else was pushed after
   the merge; print a warning and record the fetched tip, because that is the
   state that exists now.
3. Build the record, append it to the JSONL file, and write its `stateId` into
   the run file as `finalization.snapshotStateId` and onto the bundle's
   `feature.landed` node as an additive `snapshot` field. `finalization` is
   left out of the receipt a host compares, so recording never changes an
   accepted receipt. A legacy (schema 0.1) landing makes the same
   record at its end, without merge receipts.
4. Mark `finalization.snapshot` as `succeeded`.

Rules:

- The step runs before landing ownership is released. `finish_local` is called
  before the generation record is marked quiescent and before
  `finish_for_plan` hands the claim back, so no other Knit landing in the
  project can merge while the fetch runs.
- Failure is a warning, never a failed landing, as with tagging. Each fetch
  has a two-minute limit, so a stalled remote ends in that warning. The run
  records `finalization.snapshot: "failed"` without the error text, which
  names local paths, and the warning names `knit
  snapshot record`, which captures the state afterwards as an `observed`
  record. A fetch that fails for a repository that is checked out here fails
  the whole capture: a record must not silently hold an old commit.
- A resumed run whose record was already written finds it by run ID and
  writes no second one.
- If the new `stateId` equals the newest record's `stateId`, nothing is
  appended. The landing node points at the existing state. This is the case
  for a landing that only deploys.
- Intermediate landings (a staging lane) write no snapshot. Snapshots describe
  the configured bases. Lane branches are out of scope for this version.
- A paused run (waiting at a release or bump gate) writes no snapshot. The
  snapshot is written when the run finishes.

### On a hosted or artifact runner

Not built yet. `knit land apply --from-artifact` only has checkouts for the
repositories in `roots.json`. The plan: that runner records `fetched` for the
repositories it has and `carried` for the rest, sets `complete: false`, and
puts the record in the run file for the host to store. Until then an artifact
landing records no snapshot, and `knit snapshot record` in a workspace captures
the state afterwards.

### By hand

`knit snapshot record` fetches every project base and appends a record with
`cause.kind: "observed"`. It appends nothing if the state has not changed. Use
it after commits made outside Knit, or to turn an incomplete record into a
complete one.

## Bundles start from a snapshot

`knit bundle` keeps using freshly fetched tips as bases. Two things change.

1. **A landing in flight holds its repositories still.** Before choosing
   bases, `knit bundle` reads the project's landing generation record
   (`landing-ownership/<project-hash>.generation.json`) and, when a sync remote
   is configured, the hosted claim. If a landing is running, the repositories
   that landing merges take their base from the newest snapshot, not from the
   fresh tip. Knit prints which repositories were held and why. A project with
   no snapshot yet behaves as it does today. The generation record held only
   `runId`, `planHash` and `quiescent`, so it gains an additive `repos` list:
   the repository IDs the run merges. A record without that list holds every
   repository in the new bundle. `--offline` and `--from-local-base` name the
   base the user wants and are not held. The held commit must be one the fresh
   tip descends from, and the checkout must be the project's own repository
   of that ID. An intermediate landing moves no configured base and holds
   nothing. A run paused at a gate is quiescent and holds nothing either,
   although its bases can be mixed for as long as it waits; a bundle started
   then begins from the fresh tips, as it did before this change.
2. **The bundle records where it started.** The `repo.added` node, which is
   written when bases are chosen, gains an additive `snapshot` field:
   `{ "stateId": "ks_…", "exact": true }`. `exact` is `true` when every
   repository in the bundle has the `baseSha` that snapshot pins. It is `false`
   when a fresh tip was newer, which happens after commits made outside Knit.

`knit bundle add` follows the same two rules for the repositories it adds.

Two parts of this are not built yet. Only the local generation record is read;
the hosted claim is not, so a landing running on another machine does not hold
bundles here. And `knit rebase` moves bases without writing a new pointer, so
the `repo.added` pointer says where the bundle started, not where it stands
after a rebase.

## Tags name a snapshot

`knit tag <name>` pins the same data a snapshot holds. After this change it
writes or reuses a snapshot first, then records that `stateId` on the
`tag.created` node and in the tag annotation. The git tags `knit/<name>` stay
as they are. A tag becomes "this snapshot was verified and given a name".

Snapshots do not create git refs. A snapshot SHA stays reachable as long as
the base branch is not rewritten. Tags remain the way to protect a state from
garbage collection.

## Commands

```sh
knit snapshot                    # newest state: id, cause, per-repo SHAs
knit snapshot record             # fetch all bases, append an observed record
knit snapshot show <id>          # one record; accepts a state id, record id or tag name
knit snapshot diff <a> <b>       # per-repo commit ranges and the bundles landed between
knit log --all --scope snapshots # the sequence, through the existing query engine
```

`knit snapshot` with no record yet says so and names `knit snapshot record`.
All four read commands accept `--json`.

`knit snapshot diff` uses the records to find the SHA range per repository and
the `cause` of every record between the two to list the bundles. It does not
fetch; a commit count is shown only when both commits are in the local
checkout.

## History, sync and schema

- **History.** Recording a snapshot appends one `project.snapshot` event with
  the record in `metadata.snapshot`, and `knit history refresh` derives the same
  event for every record on disk. The JSONL file stays the source of truth;
  `knit history refresh --rebuild` regenerates the events from it.
- **Sync.** Snapshots travel inside those history events, so `knit sync push
  --history` and `knit sync pull --history` move them and no new artifact
  family or server endpoint is needed. Whenever history events are appended
  locally, the records they carry are added to the snapshot file; a record
  whose IDs do not match its content is skipped. Records are immutable and have
  deterministic IDs, so merging two machines' records is a union. The first
  version of this design added a `--snapshots` family; that was dropped because
  it needed a server change for data the history ledger already carries.
- **Schema.** `schemas/snapshot.schema.json`, listed in `knit schema print`.
  `snapshot` on `feature.landed`, `repo.added` and `tag.created` nodes and on
  the land run are optional fields; old artifacts stay valid and `knit migrate`
  has nothing to rewrite.
- **Doctor.** `knit doctor` checks that every line parses, that every parent
  exists, and that `stateId` matches the record's content.

## Two machines

With a sync remote, hosted landing ownership already allows one landing per
project at a time, so the sequence has one newest record. Two cases can still
produce two newest records: workspaces that never sync, and `knit snapshot
record` run on two machines.

Knit keeps both. The newest records are those no other record names as a
parent. When there is more than one, the next record lists all of them in
`parents`, and `knit snapshot` shows the fork until then. Nothing is
overwritten and nothing is chosen at random.

## What this does not do

- **It does not make landing atomic.** Between the first and last merge of a
  landing the bases are in a mixed state. The snapshot marks the finished
  states on either side; it does not hide the gap from other tools reading
  `main` directly.
- **It does not prove the state works.** A snapshot says which SHAs were
  together. Whether they work together is still the job of checks and tags.
- **It does not order commits made outside Knit.** They show up as a larger
  step in the next record, with `cause.kind: "observed"` or a drift warning.
- **It does not cover lane branches.** A `line` field can be added later for
  staging and preproduction sequences.

## Alternatives considered

- **Store the snapshot as a bundle node, like `tag.created`.** It would sync
  for free. But a snapshot taken by hand, or one that follows a landing run by
  another machine, has no bundle to sit on, and reading the sequence would mean
  scanning every bundle. Rejected; the bundle points at the record instead.
- **Store snapshots only as history events.** `knit history refresh --rebuild`
  regenerates events from their sources. Snapshots cannot be regenerated from
  Git or from bundles, so they need their own source file. Events are derived
  from it.
- **A superproject repository with submodules or a manifest file.** It gives a
  real single SHA and works with plain Git. It also adds a repository every
  project must host, a commit on every landing, and merge conflicts on the
  pointer file. Rejected for now. A snapshot can be exported to that form
  later, the way a tag is exported to git tags.
- **Copy the parent's SHA for repositories the landing did not touch.** No
  fetch needed, but wrong whenever someone pushed outside Knit. Used only when
  the runner cannot reach the repository, and marked `carried`.
- **Store only the changed repositories per record.** Smaller, but every read
  would have to walk the chain. A full record for a 20-repository project is
  about 3 KB, so 1,000 landings is about 3 MB.

## Delivery

Built:

1. **Record and read.** The JSONL file and schema, `finalization.snapshot` in
   landing, `knit snapshot`, `record`, `show`, the `feature.landed` pointer,
   doctor checks.
2. **Sequence and sync.** `knit snapshot diff`, the `project.snapshot` history
   event, `--scope snapshots`, and sync through the history ledger.
3. **Bundles and tags.** The starting snapshot on `repo.added`, holding
   repositories during a local landing in flight, the `tag.created` pointer.

Not built yet:

- The artifact-runner path (`knit land apply --from-artifact`).
- Reading the hosted landing claim when holding bundle bases.
- A new pointer when `knit rebase` moves a bundle's bases.
- `knit snapshot backfill`, which would build `backfilled`, incomplete records
  from existing land runs, using each run's `before` and `revision` receipts
  and carrying the rest.
- Fork contributions: capture reads `origin/<baseBranch>`, which for a fork
  checkout is the fork's branch, not the upstream's.

## What this makes possible later

These are separate designs. They are listed because the record is shaped to
support them.

- **Checks on the merged result.** Run a check on "snapshot plus this bundle's
  merges" in the temporary checkouts `landing.preflight` already creates, and
  pin the verdict to the `stateId` as well as the bundle heads.
- **A landing queue.** Take ready bundles in order; check each against the
  newest snapshot; land or reject. The snapshot is what "newest" means.
- **Checkout and bisect.** `knit snapshot checkout <id>` materialises detached
  worktrees at a past state. Bisect walks the sequence, one landing per step.
- **Bundle dependencies.** A bundle that builds on another can name the
  snapshot the first one is expected to produce.

## Acceptance scenarios

- A terminal landing of a two-repository bundle in a three-repository project
  appends one record with three repositories, two of them with `landed`.
- The run is killed after the record is appended and before
  `finalization.snapshot` is marked. `knit land resume` appends nothing new and
  finishes.
- The fetch fails during the snapshot step. The landing still succeeds, prints
  a warning, and `knit land resume` writes the record.
- A commit is pushed to a merged repository between the merge and the snapshot
  step. The record pins the fetched tip, keeps the receipt revision under
  `landed`, and Knit prints a drift warning.
- A deploy-only landing changes no base. No record is appended and the landing
  node points at the existing `stateId`.
- A staging-lane landing appends nothing.
- (Not built yet.) An artifact runner with one of three checkouts writes an
  incomplete record with two `carried` repositories.
- `knit bundle` runs while a landing of `backend` and `frontend` is in flight
  after `backend` merged. The new bundle's `backend` base is the previous
  snapshot's SHA, not the fresh tip, and Knit says so.
- `knit bundle` with no landing in flight and no outside commits records
  `snapshot.exact: true` on its `repo.added` node.
- `knit tag v2` after a landing reuses the landing's snapshot and records its
  `stateId`.
- Two workspaces each record an observed snapshot, then sync. Both records are
  kept, `knit snapshot` shows two newest records, and the next record names
  both as parents.
- The JSONL file and a pushed history event are inspected: neither contains a
  host name, an absolute path or an email address.
