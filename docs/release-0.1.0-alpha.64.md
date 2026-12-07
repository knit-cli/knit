# Knit 0.1.0-alpha.64

One fix for bundles that are finished on both sides.

A sync remote that watches the reviews archives a bundle itself when every
review has merged, and records that in the bundle's ledger. When that happened
before the last upload of `knit land apply`, the upload was refused ("the remote
ledger contains nodes missing locally") and a landing that had succeeded exited
with an error and advice that did not fit.

**Changed:** a finished bundle (landed or archived here) whose ledger and the
remote's have both gained entries is merged automatically: Knit takes the union
of the two ledgers, saves it and uploads it, and prints one line saying how many
entries the remote had recorded. This applies to the end of a landing, to
`knit bundle archive`, to `knit push` and to the `knit sync push --bundles`
sweep, so finished bundles that diverged this way earlier repair themselves on
the next sweep. `knit land apply` exits 0 in that case.

An open bundle with a diverged ledger is still refused, because its branches may
have diverged too. The message now says how many entries each side has that the
other lacks and names `knit --bundle <bundle> pull --merge`.

When the last upload of a landing fails for another reason, the output says that
the landing succeeded and only the upload is pending, and names
`knit sync push --bundles`. It no longer suggests `knit land resume`.

The Release workflow marks a pre-release once, in the job that creates the
release.
