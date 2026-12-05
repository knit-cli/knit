# Knit 0.1.0-alpha.61

A reliability and speed release. Nothing new to learn; the same commands lose
fewer records, wait instead of failing, stop when a remote or a forge hangs,
say what really happened, and run several times faster on a workspace with
many repositories. Changes to what a command does by default are marked.

## Running several Knit commands at once

Knit processes now wait for each other. A command that needs a bundle or the
project history while another command holds it waits (up to a minute), prints
`waiting for <command> (pid N) to finish…` after a second, and then carries
on. Before, the second command failed at once, often after its git commit had
already been made, and told you to delete a lock file.

Locks are operating-system file locks: when a process dies, its lock is gone
with it. No lock can be left behind by a crash, and two commands can no longer
both believe they hold the same lock, which lost ledger records. A lock file
is removed on release and holds only the holder's process id, so an older
Knit working in the same workspace is neither blocked by this version nor
ignored by it.

**Changed:** `KNIT_BUNDLE` no longer silently wins over the directory you are
standing in. When it names one bundle and the current directory is inside
another bundle's worktree, Knit stops and asks for `--bundle`.

The bundle file is read after its lock is taken, bundle and config files are
written through a synced temporary file, and a history update is one write. A
history line cut short by a crash is skipped with a warning and removed by the
next update; before, it made every later commit, publish and landing end with
an error. Saving a bundle no longer fails because the history could not be
updated: it warns and `knit history refresh` records what is missing.

## Git commands

Every `git` that Knit starts runs in the repository Knit means. Variables that
git exports to hooks and to `rebase --exec` (`GIT_DIR`, `GIT_INDEX_FILE` and
the others that name a repository) are no longer passed on, so Knit run from a
hook cannot stage or commit in the wrong repository.

**Changed:** every git command that talks to a remote (fetch, pull, push,
ls-remote, clone) has a deadline, `KNIT_GIT_NETWORK_TIMEOUT` seconds (default
300; clones get twelve times as long; `KNIT_GIT_PUSH_TIMEOUT` still works),
and never stops to ask for credentials. A stalled remote ends with an error
that names the repository and the remote instead of holding the command open.

## Commands across repositories

Per-repository work goes through one bounded pool. `knit fetch`, `pull`,
`commit`, `add` and tag pushes print each repository as it finishes; a
problem in one repository is reported for that repository and the others
finish. `KNIT_LOCAL_JOBS` limits local git work and hooks (default: the
machine's parallelism, at most 8).

Status commands read each checkout with two git calls. On a workspace with 16
repositories, `knit workspace status` went from 112 git processes to 32 and
from 1.8 s to under 0.2 s; `knit status` on a five-repository bundle from 41
to 10; `knit commit --all` on five repositories from 110 to about 55. Reading
status no longer takes the index lock of a checkout someone is committing in.

**Changed:** `knit pull` exits non-zero when any repository or bundle could
not be updated, after finishing the others. `knit status`, `knit workspace
status` and `knit diff` show a broken checkout as a row with the command that
repairs it, list every other repository, and exit non-zero.

`knit sync` records commits that carry a `Knit-Group` trailer for the bundle
as that commit group, so a `knit commit` interrupted half way keeps its group.

## Credentials

`knit auth status` only looks at real checkouts of open bundles. A leftover
directory under `.knit/worktrees/` is named in a warning and skipped; before,
the command failed and advised running itself, and a leftover directory
inside another git repository could make Knit write its credential include
into that repository. On a workspace without saved credentials the command
starts no git process at all (it used to start 280 and take four seconds).

**Changed:** `knit auth status` exits 0 unless `--check` finds a problem, and
the commands that save a credential warn instead of failing when the plain-git
integration of one checkout cannot be refreshed.

`knit clean --archived --worktrees` lists leftover directories of finished
bundles with their size; `--leftovers` removes them. Real checkouts are never
touched by it. Removing a worktree also removes its credential include.

## Forges

Every `gh`, `glab` and `tea` call has a deadline, `KNIT_FORGE_CLI_TIMEOUT`
seconds (default 120, 600 for merges). A hung CLI is stopped with everything
it started, and Ctrl-C takes it down with Knit.

**Changed:** a review's checks that could not be read are "not read" and block
landing with the reason; they used to count as passed. Check and status lists
are read across pages on GitHub, GitLab, Forgejo and Bitbucket, and the GitHub
API transport waits only for required checks, as the `gh` path does.

Forgejo finds and views a review however old it is. `knit publish status
--live` and `knit land check` read every repository in parallel. After a
publish that failed for some repositories, the reviews that were created are
cross-linked and the output artifact is written.

## Landing

A landing that fails can always be continued with a Knit command.

- A merge that failed, or was interrupted, is checked on the host before
  anything is repeated: merged means done, open means try again.
- A deployment command that exited with an error is run again by `knit land
  resume`, as a new `knit land apply` already did.
- `knit land resume --run <file> --mark <step>=applied|absent` records your
  decision for the rare step Knit cannot check by itself.
- `knit land recover` refuses, with nothing changed, when it could not undo
  every step, and its preview says so.
- Every failed apply ends with a `Next:` line that names the command.

A stuck landing blocks only its own workspace and project; it used to block
every landing of ad-hoc bundles on the machine. Whether the process that
holds a landing lock is alive is decided by a file lock, on every platform.

Waiting for checks survives a failed reading (three in a row end the wait).
Landing commands run in their own process group, which ends with the command.
The run file keeps the last 64 KiB of a step's output and the full output goes
to files next to it. Preflight reads, merge simulations and `knit land update`
fetches and pushes run in parallel.

A landing plan validates against a project that lists repositories the
planning workspace never set up. Before, a sync remote that knew one more
repository rejected every plan as "stale project fingerprint".

`knit revert landed --apply` can be run again after a partial failure: it
keeps the revert reviews that exist, adopts one the host opened before the
reply was lost, and opens only the missing ones.

## Syncing with a remote

**Changed:** `knit push` exits non-zero when the branches were pushed but the
bundle did not reach the sync remote, and says so; `--no-remote` is still the
way to push branches only. Before, it printed "remote sync skipped" and
exited 0.

A sweep (`knit sync push`, `knit sync pull --bundles`) no longer writes back a
copy of a bundle it read before its network work, which erased commits made
in that bundle meanwhile. It skips a bundle another command is working on,
goes on past a bundle that fails, lists the failures and exits non-zero.

A push that changes nothing sends nothing: bundles whose content was already
pushed are skipped, pushed artifacts no longer carry the previous push's
receipt, and each repository's origin is asked once for all bundle branches.
On a workspace with 3 repositories and 20 open bundles, a no-op `knit sync
push --bundles` went from 44 requests and 60 `ls-remote` calls to 2 and 3, and
a no-op `knit pull --bundles` from 21 requests and 60 fetches to 2 and 3.

Each sync remote keeps one connection pool, and reads and artifact uploads
are retried when the remote is busy or restarting. `knit clone` clones
repositories in parallel, and a bundle whose artifact cannot be fetched is
reported with `knit bundle pull <slug>` instead of ending the clone.

## Doctor

`knit doctor` now reports a worktree that lost its git directory, worktree
directories no open bundle owns, temporary files left by an interrupted
write, a history ledger that does not parse, and locks that are held right
now with what holds them. A lock file that is merely present is not a problem
any more.

## Building and testing Knit

The minimum Rust version is 1.89. Tests ignore git configuration injected
through the environment and the system git config, build their fixtures from
a template, and no longer wait through retry delays. CI runs the tests with
cargo-nextest, split across parallel jobs per platform.
