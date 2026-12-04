# Knit 0.1.0-alpha.60

Ten changes for people and agents who commit, land and read history with
Knit. Several change what a command does by default; those are marked.

## Committing

`knit commit` takes repositories: `knit commit --all -m "…" backend` or
`-r backend` commits only there, and leaves every other checkout of the bundle
untouched. Before committing it prints what it is about to commit in each
repository, and `--dry-run` prints that and stops. A bare `--all` still covers
every repository of the bundle.

After committing it reports each repository: the files changed with
insertions and deletions, and whether the checkout is clean or what is still
uncommitted or untracked. A repository that got no commit says why. The
existing `committed` and `Recorded commit group` lines are unchanged.

**Changed:** `knit commit` refuses, before creating anything, when a
repository it would commit in has no `user.name` or `user.email` in its git
config, and names each such repository. Before, git made up an identity from
the computer's user and host name and only `knit publish create` refused.
`knit merge`, `knit land update`, `knit squash`, a local `knit revert --apply`
and branch-merge landing steps check the same way.

## Landing

`knit land apply --wait` waits while every review that is not ready is only
waiting on its host (checks running, mergeability being computed), then
applies the plan that was inspected. `--timeout` sets how long (default 1h).
It stops at once on a failed check, a closed review, requested changes, a
conflict, a timeout or an interrupt, and it never weakens a gate.

A `run` or `deploy` step can declare what it needs on the machine that runs
it:

```json
"requirements": { "programs": ["docker"], "files": ["~/.ssh/deploy_key"], "env": ["DEPLOY_TOKEN"] }
```

`knit land` and `knit land show` mark a step whose requirements are missing,
`knit land preflight` reports it, and **`knit land apply` refuses such a plan
before any merge**. Take the step out with `knit land remove <step>`, or pass
`--skip-requirements`. A step without the field behaves as before.

A landing records the base commits it creates. After a pushed `knit merge` or
a local `knit land apply`, `knit log --all` lists the landing without
`knit history refresh`. Nothing is fetched for this, and a commit Knit cannot
see locally is not recorded.

## The workspace

**Changed:** creating a bundle makes it the workspace's fallback bundle only
when no other bundle is open. With others open, `knit bundle "<title>"` leaves
the fallback where it was, prints `Bundle:` in place of `Active bundle:`, and
says how to reach the new bundle: from its worktree, with `--bundle <slug>`,
or `knit switch <slug> --workspace` to make it the fallback. One session
creating a bundle no longer redirects another session's commands.

`knit status` at the workspace base and `knit workspace status` name each
source checkout that is behind its base branch, as of the last fetch, and the
command that brings it up to date (`knit pull --current` for a clean one).
Landing still never moves a checkout Knit does not own.

## History

**Changed:** with `--repo`, `knit related` reads the path inside that
repository exactly as written, from the repository root. A folder named like
the repository is no longer dropped: in repository `catalog`,
`knit related --repo catalog catalog/schema.py` is `catalog/schema.py`. Use
`./path` for a path relative to the current directory. A path without
`--repo` that could mean two existing things is refused, naming both.

`knit related` links a commit on the base that no bundle recorded, such as a
squash merge, to its bundle: by the merged revision a landing run recorded, or
by the `Knit-Bundle:` trailers in the commit message. A `Linked by:` line
names which.

**Changed:** `knit --bundle <b> diff` shows a finished bundle's change. When a
repository has no checkout, or the bundle is archived, it reads the committed
change from local git objects, and says how to fetch a commit that is not
there. Add `--stat` for an overview. The generated guide names it.

## Guides

The generated `AGENTS.md` text changed in several places. Run `knit agents` to
update a workspace's copy.
