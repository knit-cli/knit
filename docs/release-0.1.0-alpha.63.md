# Knit 0.1.0-alpha.63

A reliability release. It fixes bugs that were open in the tracker and the ones
found while fixing them. Changes to what a command does are marked.

## Landing

`knit land apply` checks the saved plan before it does anything slow. A default
plan that nobody edited is regenerated when the bundle got new commits or the
project's landing configuration changed, with one line saying so. A plan with
edits, or one given with `--plan`, is refused at once with the command that
regenerates it. Before, the command waited for checks and then stopped with
`["stale bundle fingerprint"]`. Bare `knit land` does the same and never shows a
default plan that cannot be applied.

Plan validation errors are sentences. "stale project fingerprint" lists the
repositories, base branches and landing keys that differ and the commands for
each way out. New plans store the project shape they were made from
(`projectShape`) for this.

A commit that Knit has not recorded is refused before the wait, with the
commands to run in order.

**Changed:** schema 0.1 plans and `knit land apply --from-artifact` without
`--plan` refuse a review whose head is not the commit the plan or artifact
records, and merge the recorded commit only.

## Pushing

`knit push` starts 13 git processes per repository on a first push instead of
17, and 6 instead of 11 when nothing is new. With a sync remote the numbers are
15 and 8. It lists the base and the feature branch with one `ls-remote` when
they share a URL and does not check again the branches it has just pushed.

**Changed:** a forced push is refused when the remote branch holds recorded
commits this checkout never had (another machine pushed them). The message
names the repository, the count and `knit pull --feature --rebase <repo>`.
A local amend, squash or rebase can still be force-pushed. `knit status` keeps
reporting such missing commits after a local commit.

`knit pull --feature` no longer depends on the branch having an upstream, so it
works right after `knit publish create`.

## The recorded base

A repository's recorded base is always the newest base commit its feature
branch contains. `knit land update` records the base it merged, and `knit sync`
does the same after a merge made by hand, so `knit diff` shows only the bundle's
own changes afterwards. `knit pull` no longer moves the base to a commit the
branch lacks, which made `diff`, `sign`, `squash` and `rebase --offline` go
wrong. A bundle written by an older version repairs itself.

`knit status` shows how many commits a bundle is behind its base and names the
command that brings them in. `--json` has `commitsBehindBase`.

The ledger entry of `knit land update` lists the merge commit only, not the
upstream commits it brought in.

## Reviews

`knit publish create` and `knit land update --push` wait up to 30 seconds for
the host to show the commit they pushed instead of failing on the previous
head; on timeout the error names both commits and `knit publish sync`.

The bundle artifact records each review's head commit as `headSha`. Bitbucket's
short commit ids are expanded to full ones, which also fixes landing a
Bitbucket bundle: the head comparison always failed before.

Publishing to Bitbucket with a token that exists only in the environment prints
the `knit auth add` command that saves it. `knit auth status` no longer calls a
repository without a saved credential authenticated.

## Other fixes

- Output to a closed pipe (`knit log | head`) no longer panics. The command
  finishes its work and exits with its normal status.
- `knit check run` records its verdict against the commits it started from and
  warns when a checkout moved during the run.
- `knit revert` and `knit cherrypick` work on an entry that contains a merge
  commit.
- `knit bundle prune` recognises work merged on the fetched base before the
  local base branch moved, and fork work merged upstream without a recorded
  review.
