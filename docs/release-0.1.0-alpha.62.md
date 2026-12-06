# Knit 0.1.0-alpha.62

A structure release that follows alpha.61. Four parts of Knit that were each
written several times, or as one very long function, now have one
implementation. Changes to what a command does are marked.

## Pulling bundles

`knit pull`, `knit sync pull`, `knit bundle pull` and handoff compare the local
bundle ledger with the remote one in one place, under the bundle lock, and
report the result with the same words: `new`, `updated`, `up to date`, `local
ahead of remote`, `merged ledgers`.

**Changed:** handoff no longer overwrites a local artifact whose ledger equals
the remote one, and refuses to recreate a bundle this workspace deleted, as
`knit bundle pull` already did. The message says how to bring the bundle back.

`knit bundle pull --json` has a new `artifact` field: `created`, `updated`,
`upToDate`, `localAhead` or `diverged`.

## Pushing

`knit push` reads the remotes, configuration and branch of each checkout once.
A first push of a bundle starts 17 git processes per repository instead of 45,
and a push with nothing new starts 11 instead of 43. The author checks of all
repositories run in parallel.

**Changed:** a plain `knit push` does not run `git push` for a repository whose
commit is already on the remote and already recorded as pushed. Its `pre-push`
hook does not run in that case.

## Credentials

The default token of a forge host is always written in the credential store.
Before, a host with a single token used it without saying so, which needed
special handling in several places. Now reading the store fills in that
default, so the same token is chosen for every repository as before, and the
next change to the store writes it; `knit migrate --check` reports a store
whose file still lacks it and `knit migrate` writes it.

**Changed:** output no longer distinguishes an "inherited" default; `knit auth
status --json` keeps `defaultSource` with the value `chosen`. `knit auth
remove` of a host's default says which token is the default afterwards when
one token is left; with two or more left, choose one with `knit auth default`.

## Landing

The landing run is four stages (prepare, acquire, run, finish) instead of one
500-line function, with one request value in place of thirteen positional
arguments. Behaviour is unchanged. Landing owner records are written
atomically and are readable only by their owner.
