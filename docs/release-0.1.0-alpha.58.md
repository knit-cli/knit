# Knit 0.1.0-alpha.58

`knit log --all` now says when its history is behind. It reads the recorded
history and does not refresh it, so a workspace that had landed work and never
run `knit history refresh` answered "No history entries matched." and gave no
reason. After the listing it now names, on stderr, the repositories whose base
branch has commits that are not recorded, and points at `knit history refresh`.
It still writes nothing, and `--json` output never carries the note.

The generated `AGENTS.md` guide now gives `knit log --all --scope activity` for
past bundles and their per-repo commits, which needs no refresh. Run
`knit agents` to update a workspace's copy.

A checkout that has not caught up with the bundle ledger now reads as behind,
not as rewound or diverged. This happens when the ledger arrives from another
machine before the commits do. `knit status` reports
``behind recorded head by N; run `knit pull` ``, `knit sync` and `knit commit`
record nothing for it, and `knit push`, `knit land` and `knit handoff out` stop
until the checkout is brought forward. Before, `knit sync` could record a
rewind and supersede the commit groups made on the other machine.

Unrecorded and observed commits now follow the branch's first-parent line.
Merging the base branch into a feature branch counts as one commit, the merge,
instead of the base's recent history.

Requests to a sync remote that stall now fail instead of hanging.

A command step in a landing plan can carry `"cache": "unchanged"`.
`knit land apply` then reuses the latest record of that step when it succeeded
with the same inputs, and does not run the command again. `--no-cache` runs it
anyway.

Landing now records a review that an upstream maintainer rebased or squashed
before merging it, when the merged commits still carry the reviewed change.
This applies where your account cannot merge and the maintainers do.

`knit squash` and `knit rebase --squash` accept `-m <repo>=<message>` to give
one repository its own commit message. A plain `-m` stays the default for the
rest.

A date-only `--until` now includes the whole day.
