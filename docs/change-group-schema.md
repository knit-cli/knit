# ChangeGroup Bundle Schema

Knit writes a bundle as a language-neutral JSON file:

```txt
.knit/bundles/<slug>.bundle.json
```

The user-facing name is bundle. The technical schema type is `ChangeGroup`.

Project-wide history is stored separately from bundle artifacts. Local history events live in `.knit/history/<project>.history.jsonl`, and compatible remotes store the same event shape. Those events point back to bundle nodes and Git commit SHAs; they do not store patches or file contents.

## Top-Level Fields

```json
{
  "schemaVersion": "0.1",
  "kind": "ChangeGroup",
  "id": "venue-capacity",
  "title": "venue capacity",
  "state": "open",
  "createdAt": "2026-05-05T00:00:00.000Z",
  "updatedAt": "2026-05-05T00:00:00.000Z",
  "headNodeId": "kg_20260505_abc123",
  "repos": [],
  "commitGroups": [],
  "nodes": [],
  "publications": []
}
```

- `repos` is the current tracked repo state.
- `commitGroups` is the flat list of logical cross-repo commits.
- `nodes` is the append-only-ish feature ledger.
- `headNodeId` points at the latest ledger node.
- `publications` records provider metadata for published tracked branches.
- `state` is `open`, `closed`, `archived`, or `deleted`; the timestamp fields are present when that lifecycle transition has happened.

## Repo Entry

```json
{
  "id": "backend",
  "path": "/absolute/path/to/backend",
  "remote": "git@github.com:org/backend.git",
  "baseBranch": "main",
  "checkoutMode": "worktree",
  "baseSha": "000aaa",
  "featureBranch": "knit/venue-capacity",
  "worktreePath": ".knit/worktrees/venue-capacity/backend",
  "headSha": "abc123"
}
```

`path` is absolute. `checkoutMode` is `worktree` for generated Knit worktrees or `inPlace` for operating in the original repo checkout. `worktreePath` is relative to the Knit workspace in `worktree` mode and is the original absolute repo path in `inPlace` mode.

`baseSha` is the starting commit for the repo's feature branch. `headSha` is the last feature-branch tip recorded by Knit. When a checkout moves away from `headSha`, Knit reports unrecorded git commits and `knit sync` records them. A checkout that was never on `headSha` and has not caught up with the published branch (the ledger arrived from another machine before the commits did) is reported as behind and nothing is recorded, whether or not it has commits of its own.

Optional `sourceRemote` and `targetRemote` are portable repository URLs, not Git
remote names. The source holds contribution commits and the feature branch; the
target owns the review and base branch. Source defaults to legacy `remote`, and
target defaults to source. Missing fields preserve legacy artifacts; explicit
empty/null values are invalid. `remote`, repo IDs, commit history, and paths are
not rewritten when contribution identities are configured. Both fields survive
artifact create/sync and localization. Same-repository values are supported on
ordinary forges; cross-repository publication requires GitHub and a full recorded
`headSha`. An explicit publishing destination may supply an otherwise blank saved
`baseBranch`; the saved base remains unchanged.

## Commit Group

```json
{
  "id": "kg_20260505_abc123",
  "message": "Add venue capacity integration",
  "createdAt": "2026-05-05T00:00:00.000Z",
  "commits": [
    {
      "repoId": "backend",
      "sha": "abc123"
    }
  ]
}
```

Knit creates the repo commits sequentially, but records them as one logical group.

## Nodes

Node shape is intentionally simple:

```json
{
  "id": "kg_20260505_abc123",
  "type": "commit.group",
  "createdAt": "2026-05-05T00:00:00.000Z"
}
```

Current node types:

- `feature.created`
- `repo.added`
- `worktree.materialized`
- `commit.group`
- `git.observed`
- `land.update`
- `revert.group`
- `feature.landed`
- `pr.revert`
- `feature.closed`
- `repo.removed`
- `check.recorded`
- `tag.created`

`commit.group` nodes include `commitGroupId`, `message`, `commits`, and `repoChanges`. `revert.group` nodes include the same fields plus `targetNodeId`, pointing at the bundle node that was reverted. `git.observed` nodes include `repoChanges`. `land.update` nodes include `provider` and `repoChanges` for feature-branch updates performed during landing preparation. Repo/worktree nodes include `repoIds`. `feature.landed` nodes include `planId`, `runId`, `provider`, `repoIds`, and `publicationUrls`. `pr.revert` nodes include `targetNodeId`, `provider`, `repoIds`, and the newly created revert PR `publicationUrls`. `feature.closed` nodes include an optional `reason`. `check.recorded` nodes carry the check name in `title`, the verdict in `message` (a machine-parsable `pass`/`fail` prefix followed by detail), and the per-repo head pins the verdict applies to in `commits`. `tag.created` nodes carry the tag name in `title` (exported as git tag `knit/<title>` in each repo), the full annotation text in `message`, and the per-repo tagged origin-base SHAs in `commits`.

Three node types can carry an optional `snapshot` object that points at a project snapshot (see the Snapshots section of the reference):

```json
{ "snapshot": { "stateId": "ks_3f9a1c07e2b84d15", "exact": true } }
```

On `feature.landed` it is the state the landing produced. On `tag.created` it is the state the tag names. On `repo.added` it is the state the added repositories' bases came from, and `exact` says whether every repository in the bundle starts from the commit that snapshot pins. The snapshot record itself lives in `.knit/snapshots/<project>.snapshots.jsonl`, not in the bundle.

`repoChanges` records how a repo moved:

```json
{
  "repoId": "frontend",
  "movement": "advanced",
  "beforeSha": "abc123",
  "afterSha": "def456",
  "commits": ["def456"],
  "commitDetails": {
    "def456": { "subject": "Add capacity form", "authoredAt": "2026-08-17T09:12:44+02:00" }
  }
}
```

`commitDetails` records each listed commit's subject line and Git author date, keyed by SHA, captured while the checkout was in hand. It is optional and omitted when empty: older artifacts have none, and readers must fall back to Git (or to the node's own message and time). It is what lets project history name and time a commit after its branch is gone.

Movement values:

- `advanced`: the branch moved forward from `beforeSha` to `afterSha`; `commits` lists newly added commits.
- `rewound`: the branch was reset to an ancestor; `droppedCommits` lists commits no longer reachable from the branch head.
- `diverged`: the branch was rewritten to a different line; `commits` lists new commits and `droppedCommits` lists replaced commits.

`commits` and `droppedCommits` follow the branch's first-parent line: the commits made on the feature branch, plus merge commits. What a merge brings in is not listed, so merging the base branch into the feature branch adds one commit, not the base's recent history. A `land.update` node is the exception: it records the base commits its merge integrated.

Rewind example:

```json
{
  "repoId": "frontend",
  "movement": "rewound",
  "beforeSha": "def456",
  "afterSha": "abc123",
  "commits": [],
  "droppedCommits": ["def456"]
}
```

## Rewrites

A rewrite appends a `git.observed` node with optional `rewrite` metadata:

```json
{
  "rewrite": {
    "kind": "rebase",
    "supersededGroups": [
      {
        "id": "kg_old",
        "message": "Add widget",
        "createdAt": "2026-09-01T00:00:00Z",
        "commits": [{ "repoId": "backend", "sha": "abc123" }]
      }
    ]
  },
  "repoChanges": [{
    "repoId": "backend",
    "movement": "diverged",
    "beforeSha": "abc123",
    "afterSha": "def456",
    "baseBeforeSha": "000aaa",
    "baseAfterSha": "000bbb",
    "commits": [],
    "droppedCommits": ["abc123"]
  }]
}
```

`rewrite.kind` is `squash`, `rebase`, or `observed`. `supersededGroups` preserves
full retired commit-group records, including optional authors. Groups spanning
unaffected repositories retain those repositories' commits in `commitGroups`.
`baseBeforeSha` and `baseAfterSha` are optional and present only when the base
moves; `repos[].baseSha` and `headSha` then reflect the new base and head.

The observation drops the old bundle commits, excluding upstream commits from
the replacement range. Observed partial rewinds retain identical SHAs in place:
they are omitted from both additions and drops, so replay cannot remove retained
ungrouped work. New `commit.group` nodes follow it, each with a fresh ID,
inline commits and captured details. Only new commits that could not be mapped
into groups remain in the observation's `commits`. Squash creates one group;
rebase preserves group messages and authors through patch matching, with a
positional fallback when counts match. Explicit rebase groups any remaining
commits under the bundle title; observed rewrites leave them as observed work.

Current-work readers replay nodes in order: add referenced group commits,
inline node commits and `repoChanges[].commits`, then remove `droppedCommits`
for `git.observed` rewinds or divergences. Tag, check and branch-landing pins do
not add bundle work. This preserves the historical nodes while superseding old
SHAs. History derives `commit.recorded` events from the new group nodes and
`commit.dropped` events from the rewrite observation.

## Publications

`knit publish create` and `knit publish sync` record review-object (PR/MR) metadata in `publications`:

```json
{
  "repoId": "backend",
  "provider": "github",
  "kind": "pull_request",
  "number": 123,
  "url": "https://github.com/org/backend/pull/123",
  "baseBranch": "main",
  "headBranch": "knit/venue-capacity",
  "state": "OPEN",
  "title": "venue capacity (backend)",
  "author": {
    "login": "dana",
    "name": "Dana Ruiz",
    "avatarUrl": "https://github.com/dana.png",
    "url": "https://github.com/dana"
  },
  "updatedAt": "2026-05-05T00:00:00.000Z"
}
```

`author` is the host account that opened the review object, as the host reports it. It is optional, and only `login` is always present. It can differ from the person who made the bundle, for example when a bundle takes in a PR someone else opened. A refresh that gets no author from the host keeps the one already recorded.

Publication metadata is publishing state, not code state. Git branches, SHAs, and bundle nodes remain the source of truth for what changed. Knit uses this field to sync the managed cross-link block in each review body. The `provider` and `kind` identify the host adapter and review object: `github`/`pull_request`, `gitlab`/`merge_request`, `forgejo`/`pull_request`, or `bitbucket`/`pull_request`. Knit records at most one review object per repo per bundle.

The `baseBranch` field is the review target recorded by the provider. `knit land` uses that metadata, so a review object lands into the same base branch shown on its host.

## Project History Events

Project history events are metadata-only records derived from bundle ledgers. They include fields such as `eventId`, `projectId`, `kind`, `bundleId`, `repoId`, `branch`, `commit`, `beforeSha`, `afterSha`, `nodeId`, `nodeType`, `commitGroupId`, `occurredAt`, and `recordedAt`.

Knit uses deterministic event ids so local JSONL history and remote history can be merged idempotently. `knit related` joins Git path history to these events by commit SHA, then expands the result to the related bundle and commit-group context.

## Merge Runs

`knit merge` writes operational run files under `.knit/merge-runs/`:

```json
{
  "schemaVersion": "0.1",
  "kind": "KnitMergeRun",
  "id": "merge_20260511_ab12cd",
  "source": "feature-x",
  "into": "staging",
  "manual": false,
  "status": "succeeded",
  "sourceBundleId": "feature-x",
  "createdAt": "2026-05-11T00:00:00.000Z",
  "updatedAt": "2026-05-11T00:00:00.000Z",
  "steps": [
    {
      "repoId": "backend",
      "repoPath": "/repos/backend",
      "sourceRef": "knit/feature-x",
      "target": "staging",
      "targetKind": "branch",
      "checkoutPath": ".knit/merge-worktrees/staging/backend",
      "beforeSha": "abc123",
      "afterSha": "def456",
      "status": "succeeded",
      "pushedAt": "2026-05-11T00:10:00.000Z",
      "pushedSha": "def456",
      "pushRemote": "origin"
    }
  ]
}
```

Merge run files are operational logs. For branch targets, the branch checkout is stored under `.knit/merge-worktrees/<target>/<repo>/`. `knit merge --push` and `knit merge push` record push state on each branch-target step. For bundle targets, a successful run advances the target bundle's feature branches and appends a `git.observed` node to the target bundle.

## Schemas And Migration

Knit ships JSON Schema files under `schemas/` and prints them with `knit schema print <name>`. The Rust models remain the source of truth for reading and writing workspace files. `knit migrate` rewrites older additive JSON files into the current shape, while `knit migrate --check` reports files that would be changed.

## Landing Plans And Runs

`knit land plan` writes an editable plan under `.knit/land-plans/`:

```json
{
  "schemaVersion": "0.1",
  "kind": "KnitLandPlan",
  "id": "land-venue-capacity",
  "provider": "github",
  "bundleId": "venue-capacity",
  "sourceProjectId": "venues",
  "createdAt": "2026-05-05T00:00:00.000Z",
  "steps": [
    {
      "id": "merge-backend",
      "type": "merge_pr",
      "repoId": "backend",
      "method": "merge",
      "waitForChecks": true,
      "requiredChecksOnly": true,
      "deleteBranch": false
    },
    {
      "id": "deploy-backend",
      "type": "deploy",
      "repoId": "backend",
      "deploymentMode": "command",
      "checkout": { "branch": "main", "remote": "origin", "update": "pull" },
      "command": ["bin/deploy", "staging"],
      "needs": ["merge-backend"]
    }
  ]
}
```

Project files can carry a reusable `landing` template with merge priority, merge defaults, and deployment entries. The generated land plan is still bundle-local and editable, so a one-off release can alter dependencies, commands, checkout branches, or deployment modes without changing the project default. `deploy` steps are structured: `deploymentMode: "command"` runs an argv command, while `deploymentMode: "push"` records a deployment triggered by the merge itself. A command step may carry `"cache": "unchanged"` (the only allowed value): apply compares the latest record of that step across `.knit/land-runs` runs of the same project and environment — by start time, regardless of run status — and reuses it only when it succeeded with a matching fingerprint over id, repoId, type, deploymentMode, argv, env, cwd, checkout, `sourceRepos` and pinned source revisions; the output records `reused` provenance and the journal the step's fingerprint and environment key; `knit land apply --no-cache` bypasses the reuse. A `run` or `deploy` step of a schema 0.2 plan may carry `requirements` (`programs`, `files`, `env`), copied from its project recipe: what the machine running it needs. Knit checks it locally when it shows, preflights or applies the plan; the result is never written to the plan or the run.

A land plan step is `merge_pr` (merge a recorded review object), `merge_branch` (merge the bundle's feature branch into that step's `targetBranch` and push it, which is how a bundle reaches an environment it only passes through), `wait_checks`, `run`, or `deploy`. `knit land apply` and `knit land resume` write run logs under `.knit/land-runs/`. Run files are operational logs, not the source of truth for code state. The bundle records a `feature.landed` summary node after every step succeeds. That node carries an optional `landing` object — `terminal`, plus the `lane` or `targetBranch` it went to — which says whether the landing finished the bundle; nodes written before this field existed always landed on the configured bases and read as terminal. A successful `knit land apply` into a terminal destination then archives the bundle with a `feature.archived` node while preserving the landed node for log selectors and provider reverts. A landing into an intermediate destination records only the landed node and leaves the bundle open. A later `knit revert <feature.landed> --apply` can create provider-native revert PRs across the landed repos and records that follow-up review group as `pr.revert`.

Gloss should treat the bundle as read-only input. Gloss can analyze the current `headNodeId`, a specific `commit.group` node, or the full current bundle.

## Handoff attribution and requirements

New ledger nodes carry optional `origin` (`environmentId`, `hostname`,
`platform`). `KNIT_ENVIRONMENT_ID` supplies the stable environment identity;
plain CLI usage records hostname and normalized OS/architecture. Old nodes
remain unchanged.

`checkpoint` references its normal commit group via `commitGroupId`.
`handoff.out` and `handoff.in` carry a structured `handoff` payload:

```json
{
  "id": "handoff-unique-id",
  "source": { "hostname": "laptop", "platform": "darwin/arm64" },
  "destination": "vps",
  "checkpointCommitGroupIds": ["kg_checkpoint"],
  "sizeMib": 2048
}
```

The acceptance copies the same payload and adds `outNodeId`, referencing its
outgoing node. Incoming nodes also set `targetNodeId` to that outgoing node;
an outgoing node sets `targetNodeId` to the preceding handoff node, if any.
These causal links make the advisory location independent of array order or
clock skew. A single outgoing tip means `pending`; an incoming tip means
`active`. Competing tips mean `conflict`, never an arbitrarily chosen owner.
This is an advisory record, not a distributed lock.

Projects may declare `requirements` with `platforms`, `tools` (name,
minVersion, optional, and `for: "runtime"`), `diskMib`, `memoryMib`, `agents`,
and `env` variable names. Requirement declarations contain no secret values.
