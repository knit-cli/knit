# Knit 0.1.0-alpha.66

## Sync one bundle

Use `knit --bundle feature-a sync push --bundles --history` to upload one
bundle and its history. The selection now covers feature branches, ledger
writes, leases, plans and runs, including pushes with `--force` or
`--force-with-lease`. A missing or mismatched selection stops the push
before any upload. The project history cursor stays unchanged.

For a project-wide push, omit `--bundle` and leave `KNIT_BUNDLE` unset.
Views, architecture and landing recipes remain shared project data.

## Hosted landing plans

Project sync preserves optional source and target remotes. Validation treats
an empty landing recipe and an absent recipe alike, including in older plans.
Changes to repository destinations, base branches or recipe settings still
block landing. Diagnostics identify the changed remote field without printing
its URL. Review existing metadata differences before reconciling them.

## Output through a pipe

A new regression test covers long plans piped to a reader that exits early.
With `knit land | head -20`, Knit keeps its own exit status and stops writing
to the closed pipe. Other output errors still surface.
