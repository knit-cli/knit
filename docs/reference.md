# Knit Reference

This is the full command and behavior reference for Knit. For a guided introduction, see the [quickstart](quickstart.md).

## Storage

Knit stores local state under the directory where `knit init`, or `knit bundle` first creates a workspace:

```txt
.knit/
  config.json
  bundles/
    <slug>.bundle.json
  projects/
    <project>.project.json
  history/
    <project>.history.jsonl
  cache/history/
    <project-hash>.sqlite
  locks/
    <bundle>.lock
  rebase/
    <bundle-id>.json
  merge-runs/
    <run-id>.json
  merge-worktrees/
    <target-branch>/
      <repo-name>/
  land-plans/
    <slug>.land.json
  land-runs/
    <plan-id>-<timestamp>.run.json
    <plan-id>-<timestamp>.run.checkouts/
      <hash>/
  land-worktrees/
    <slug>/
      <repo-name>/
        <branch>/
  revert-plans/
    <node-id>.json
  worktrees/
    <slug>/
      <repo-name>/
```

The bundle file is the source of truth for a feature. `config.json` tracks workspace fallback state, while generated worktree paths let multiple agents work in parallel bundles without fighting over one global active bundle.

User-global Knit config lives outside the workspace at `$KNIT_HOME/config.json`, `$XDG_CONFIG_HOME/knit/config.json`, or `~/.config/knit/config.json`. Workspace `.knit/config.json` overrides global values of the same name.

## Commands

```sh
knit clone https://<host>/<owner>/<project> [target] [--token <token>] [--active-bundle <bundle>] [--view <name>|--repo <id>...] [--no-worktree] [--fork | --no-fork] [--owner <org>] [--json]
knit clone <owner>/<project> [target] [--remote <name>] [--url <url>] [--token <token>] [--active-bundle <bundle>] [--view <name>|--repo <id>...] [--no-worktree] [--fork | --no-fork] [--owner <org>] [--json]
knit init <name> [<repo>...] [--fork | --no-fork] [--owner <org>] [--agents]
knit agents [project]                         # refresh workspace + project AGENTS.md sections
knit project add <repo-id> <path-or-url> [--base <branch>] [--observe] [--agents] [--fork | --no-fork] [--owner <org>]
knit fork [<repo-id>...] [--owner <org>] [--force] [--dry-run] [--json]
knit project set-base <repo-id> <branch> [--project <name>]
knit project set-draft <repo-id> [true|false] [--project <name>]
knit project push [name] [--remote <name>] [--prune]
knit project pull [name] --repo <repo-id> [--agents]
knit project agents [name]
knit project command set <name> [--repo <repo>]... [--cwd <path>] [--env KEY=VALUE]... -- <command> [args...]
knit project command list
knit project command remove <name>
knit project list
knit project show [name]
knit project remove <name> [--repo <repo-id>]... [--force]
knit remote add <name> <url> [--token <token>|--token-stdin] [--global]
knit remote views <owner>/<project> [--remote <name>] [--url <url>] [--json]
knit remote list [--global]
knit remote show <name> [--global]
knit remote remove <name> [--global]
knit remote projects [--remote <name>] [--json]
knit remote auth-status <name> [--json]
knit remote sync-helpers <name>
knit remote token <name> [token] [--token-stdin] [--clear] [--global]
knit auth remote [name] [--url <url>] [--token-stdin] [--offline]
knit git-credential --remote <name> get|store|erase
knit view list [--project <name>]
knit view show [name] [--project <name>] [--repos]
knit view save <name> [--base default|none] [--from <view>] [--include <repo>]... [--exclude <repo>]... [--from-bundle] [--project <name>]
knit view freeze <name> [--project <name>]
knit view include <name> <repo>... [--project <name>]
knit view exclude <name> <repo>... [--project <name>]
knit view unset <name> <repo>... [--project <name>]
knit view default [name] [--clear] [--project <name>]
knit view rm <name> [--project <name>]
knit view edit [--project <name>]
knit bundle                          # show the resolved bundle
knit bundle --cd [<repo>]            # start a shell in the resolved existing bundle's worktree
knit bundle "<title>"                # create a bundle (git-branch-style shorthand)
knit bundle "<title>" [--project <name>] [--repo <repo-id>]... [--all-repos] [--view <name>] [--include <repo>]... [--exclude <repo>]... [--offline|--from-local-base] [--no-worktree] [--in-place] [--force] [--agents] [--cd [<repo>]]
knit bundle add <repo-path-or-project-repo-id>... [--base <branch>] [--offline|--from-local-base] [--in-place] [--no-worktree]
knit bundle remove <repo-id>... [--keep-worktree|--delete-branch] [--force]
knit bundle worktree
knit bundle pull <slug> [--fork | --no-fork] [--owner <org>] [--json]
knit bundle apply-view <name> [--keep-worktree|--delete-branch] [--force]
knit bundle list [--all] [--archived] [--deleted] [--json]
knit bundle archive <bundle> [--reason <reason>] [--keep-worktrees] [--force]
knit bundle restore <bundle>
knit bundle delete <bundle> --force [--worktrees] [--branches] [--force-branches] [--remote-branches]
knit bundle prune [--no-refresh] [--report] [--untracked] [--apply] [--delete] [--all] [--worktrees] [--force] [--branches] [--force-branches] [--remote-branches] [--remote-bundles] [--archived]
knit bundle path
knit bundle print
knit bundle validate
knit switch <bundle> --workspace
knit add [-r <repo>] [-N] [-u] [repo-or-pathspec...]
knit sign [--all] [--force] [--no-push] [repo-id-or-path...]
knit squash [-m <message>|<repo>=<message>]...
knit rebase [repo-id-or-path...] [--squash] [-m <message>|<repo>=<message>]... [--offline] [--continue|--abort]
knit clean [--plans] [--worktrees] [--archived] [--merge-worktrees] [--land-runs] [--all] [--force] [--leftovers]
knit status [--json]
knit workspace status
knit diff [--published] [--stat] [repo-id-or-path...]
knit fetch [--mode all|git|knit] [--remote <name>] [repo-id-or-path...]
knit pull [--base] [--current] [--bundles] [--all] [--rebase] [--force] [--feature] [--remote <name>] [--no-remote] [--merge] [--fork | --no-fork] [--owner <org>] [repo-id-or-path...]
knit push [--all] [--set-upstream] [--remote <name>]... [--no-remote] [--no-history] [repo-id-or-path...]
knit sync [--repair-groups [--apply]]
knit run <project-command> [--repo <repo>]... [--all]
knit run [--repo <repo>] [--all] -- <command> [args...]
knit run up|status [--json]                    # bundle runtime stack
knit run down [--purge]
knit run eject [--force]
knit run --list
knit check run <project-command> [--repo <repo>]... [--all]
knit check record <name> --pass|--fail [--detail <text>]
knit check status
knit publish create [--from-artifact <path>] [--out <path>] [--no-push] [--provider <id>|--github] [--source-remote <git-remote>] [--target-remote <git-remote>] [--target <branch>|--lane <name>] [--draft] [--ready <repo>]... [--draft-repo <repo>]... [--title <repo=title>]... [--body-file <repo=path>]... [--dry-run] [--allow-foreign-author] [--renew] [--sync|--no-sync] [--remote <name>]... [--no-remote] [repo-id-or-path...]
knit publish sync [--from-artifact <path>] [--out <path>] [--provider <id>|--github] [repo-id-or-path...]
knit publish status [--live] [--provider <id>|--github] [repo-id-or-path...]
knit request ...                               # alias for `knit publish`
knit land
knit land --lane <name>
knit land --target <branch>
knit land plan [--provider github|gitlab|forgejo|bitbucket] [--out <path>] [--force]
knit land check
knit land update [--push] [--continue-merge] [repo-id-or-path...]
knit land apply [--plan <path>] [--from-artifact <path>] [--out <path>] [--skip-checks] [--skip-requirements] [--wait [--timeout <duration>]] [--no-cache] [--keep-worktrees] [--remote <remote>]... [--no-remote] [--tag [<name>]] [--no-tag]
knit land remove <step>... [--plan <path>]
knit land resume [--run <path>] [--mark <step>=applied|absent]... [--remote <remote>]... [--no-remote]
knit land unlock [--confirm-quiescent]
knit land rollback [--run <path>] [--apply]
knit land status [--run <path>]
knit land source --plan <path> --repo <repo-id> --branch <branch> [--sha <sha>] [--repo-root <path>] --out <new-plan>
knit land validate [--plan <path>] [--from-artifact <path>] [--project-file <path>] [--json]
knit land preflight --plan <path> [--from-artifact <path>] [--project-file <path>] [--repo-roots <path>] [--json]
knit merge <source-bundle-or-ref> --into <target-branch-or-bundle> [--fetch] [--push] [--set-upstream] [--manual]
knit merge status [--run <id-or-path>]
knit merge show [--run <id-or-path>]
knit merge push [--run <id-or-path>] [--repo <repo-id>]... [--set-upstream]
knit merge --continue
knit merge --abort
knit tag <name> [-r <repo>]... [--no-push|--no-git]
knit tag [list]
knit tag show <name>
knit cherrypick --from <bundle> [-r <repo>]... [--dry-run] <selector>...
knit config set advice true|false
knit config set stealth true|false
knit config set auto-tag true|false
knit config set push-sync true|false
knit config set sync-remote <name>
knit config set sync-remotes <name>[,<name>...]
knit schema print <bundle|project|merge-run|land-plan|land-run|config>
knit doctor
knit migrate [--check]
knit sync                                      # record git commits made outside Knit (local reconcile)
knit sync push [--bundles] [--history] [--views] [--architecture] [--kg] [--all] [--remote <name>]...
knit sync pull [--bundles] [--history] [--views] [--architecture] [--kg] [--all] [--repos] [--fork | --no-fork] [--owner <org>] [--remote <name>]...
knit history [list] [-n <count>] [--repo <repo>] [--bundle <bundle>] [--kind <kind>]... [--project <project>]
knit history refresh [--rebuild] [--project <project>]
knit related [--repo <repo>] [--project <project>] [--pull] [--remote <name>] [--limit <count>] [--commit-limit <count>] <path>...
knit commit -m "<message>" [-a|--all] [-r <repo>]... [<repo>...]
knit commit [-a|--all] --dry-run [-r <repo>]... [<repo>...]
knit log [-<count>]
knit log [-n [count]]
knit log --all [--project <project>] [--repo <repo>]... [--view <view>]
knit log [--group <event|commit|bundle>] [--repo-match <any|all>] [--full-context]
knit log [--since <date>] [--until <date>] [--grep <pattern>]... [--kind <kind>]...
knit log [--all-match] [-i] [-F|-E]
knit log [--oneline|--json] [--reverse] [--skip <count>] [--max-count <count>]
knit revert <sha|node|HEAD|HEAD~N|landed> [--plan]
knit revert <sha|node|HEAD|HEAD~N|landed> --apply
knit revert landed --apply --land
knit git [--repo <repo>] [--all] <git-args...> [repo-selector...]
knit show <sha|node|HEAD|HEAD~N>
knit show <entry> --all [--project <project>] [--json]
```

A bundle is the cross-repo analogue of a git branch: `knit bundle "<title>"` creates one (like `git branch <name>`), `knit bundle` shows the current one (or enters it with `--cd [<repo>]`), and creation flags go straight on it, e.g. `knit bundle "<title>" --project <name> --repo <repo>`. A project is initialized once with `knit init <name>` (like `git init`). Everyday VCS verbs (`add`, `commit`, `push`, `pull`, `switch`, `status`, `diff`, `log`, `revert`, …) live at the top level; bundle/repo management lives under `knit bundle`.

## Projects And Bundles

Projects are optional repo templates. They remove the repetitive step of adding the same repo set for every bundle:

```sh
knit init venues
knit project add backend ../backend
knit project add frontend ../frontend
knit project add docs ../docs --observe
```

Projects can also define commands that run inside bundle checkouts:

```sh
knit project command set dev --repo frontend -- docker compose up
knit project command set api-test --repo backend -- cargo test
knit run dev
knit run api-test
```

`knit run <name>` resolves the active bundle, enters the configured repo worktree, sets `KNIT_ROOT`, `KNIT_BUNDLE`, `KNIT_REPO`, and `KNIT_CHECKOUT`, then executes the command without a shell. For one-off commands, pass the command after `--`:

```sh
knit run --repo backend -- docker compose ps
```

### Bundle runtimes

For the step-by-step "prepare a new project" walkthrough, see [runtime-setup.md](runtime-setup.md); this section is the behavior reference.

Three more `knit run` verbs start a disposable stack instance per bundle — the same composed shape the repos already run, with different ports and the bundle's code substituted in:

```sh
knit run up        # build and start the bundle stack
knit run status    # live service states, ports, and URLs
knit run down      # stop the stack; preserve restart data
knit run down --purge  # also remove bundle-owned volumes and local images
```

`knit run up` lifts every bundle repo with a compose file — the runtime is "docker compose up in each repo, with the bundle's code" — with zero configuration. `runtime.stacks` narrows the set to explicit repo ids, and the legacy `runtime.stackRepo` forces a single stack. Each stack's compose file is `runtime.composeFile` when set (applying to the configured stack repo), else `docker-compose.knit.yml` when present, else the repo's own `docker-compose.yml`/`compose.yaml`. A single stack runs as compose project `knit-run-<bundle>`; several stacks run as `knit-run-<bundle>--<repo>` each, so networks and named volumes stay isolated per stack. References from one stack's environment to a sibling stack's published host port are rewritten to the sibling's bundle port, so stacks find each other's bundle instances; ports of repos outside the bundle are left alone and keep pointing at the dev instances. A repeated `up` reuses that bundle's recorded service and bundle-database ports, including while its compose projects already own the listeners; it reallocates only when the recorded shape no longer matches or a stopped runtime's old port has been claimed. Plain `down` preserves named volumes and local images for a fast restart, but removes anonymous volumes because Compose cannot reattach them on the next `up`; `down --purge` additionally removes named volumes and locally tagged images owned by the bundle's Compose projects. External volumes and explicitly tagged images remain outside Knit's lifecycle. Landing, archiving, deleting with worktree cleanup, or explicitly cleaning a bundle's worktrees automatically performs the same scoped purge. `down`/`status` resolve containers by project label, so they keep working even after the worktree is gone. Run state lands in `.knit/runtime-runs/<bundle>/state.json`, recorded only after every stack starts; if `up` fails partway, `knit run down` still cleans up by derived project names. A project command configured with one of these runtime names takes precedence over the built-in verb.

**Transform mode (default).** A plain compose file — the one developers already use on `main` — is lifted automatically. Knit resolves it with `docker compose config` against the source repo location, then rewrites the resolved shape:

- every path that resolves inside a tracked repo's source checkout (build contexts, additional contexts, dockerfiles, build args, bind-mount sources) is remapped to that repo's bundle worktree — "main everywhere, except the repos this bundle changes"
- every published host port is allocated per bundle (stepping by `ports.step` from the original and reusing recorded allocations on later runs), container-side ports untouched
- textual references to remapped host ports inside environment values and build args are rewritten (`http://localhost:5173` -> `http://localhost:5183`) — heuristic by design, since shifted host ports are otherwise invisible to app config
- `container_name` and the top-level `name` are stripped so instances cannot collide

**Contract mode.** A compose file named `docker-compose.knit.yml` or containing `${KNIT_*}` variable references opts out of transformation and is run as-is with the contract injected — full control for stacks with unusual builds. `runtime.mode` (`transform`/`contract`) forces a mode when detection is wrong:

| Variable | Value |
| --- | --- |
| `KNIT_ROOT` / `KNIT_BUNDLE` | workspace root and bundle id |
| `COMPOSE_PROJECT_NAME` | `knit-run-<bundle>` |
| `KNIT_CHECKOUT_<REPO>` | absolute checkout path (bundle worktree when tracked, source path otherwise) |
| `KNIT_SRC_<REPO>` | the same path relative to `KNIT_ROOT` |
| `KNIT_REV_<REPO>` | HEAD revision of that checkout |
| `KNIT_PORT_<SERVICE>` | one stable bundle host port per pool in `ports.services` (service name -> base port), stepping all pools together by `ports.step`; with no `services` map, a backend/frontend pair from `ports.backendBase`/`frontendBase` |
| `KNIT_DB_MODE`, `KNIT_DB_HOST`, `KNIT_DB_PORT`, `KNIT_DB_NAME`, `KNIT_DB_HOST_PORT` | resolved database identity |

Repo and service ids are uppercased with non-alphanumerics mapped to `_` (`gloss-web-ui` -> `KNIT_CHECKOUT_GLOSS_WEB_UI`).

In contract mode the `database` block picks between two modes. `shared` attaches the stack to an existing dev database on `host`/`port` and fails fast when it is unreachable (an optional `startCommand`, run in the stack checkout, can boot it). `bundle` gives each runtime its own database: Knit names it from `nameTemplate` (`{bundleId}` substituted), publishes it on `portBase`, and activates the compose file's `bundle-db` profile so a profile-gated database service starts.

In transform mode the lifted shape brings its own database service by default, with a fresh project-scoped volume per bundle — isolated and empty. To test bundles against real dev data instead, set `database.mode: "shared"` and name the compose service that IS the database in `database.service`: the service is stripped from every lifted stack that has it, and references to it in environments and build args are rewired to `host`/`port` — connection URLs (`@db:5432` → `@host:port`), values exactly equal to the service name (split HOST vars), and values equal to `containerPort` (default 5432) whose key mentions PORT. Reachability is checked before anything starts. Note the tradeoff: bundle code, including its migrations, then runs against the shared dev database.

**Managed Docker runtime.** In a managed workspace, `knit run up|down|status` forwards to the provider broker before looking up project command aliases. Archive and purge use the same broker. A workspace is managed when `SVARTAL_RUNTIME_TOKEN` is set; the broker socket is `T3_PROVIDER_BROKER_SOCKET` (default `/run/svartal/provider-broker.sock`). The environment ID comes from `KNIT_ENVIRONMENT_ID`, or `T3CODE_HOME/userdata/environment-id` (default home `/var/lib/svartal/.t3code`).

The broker invokes the internal `knit --bundle ID runtime-worker up|down|status [--purge] [--json]` command with all four trusted settings:

| Variable | Meaning |
| --- | --- |
| `KNIT_RUNTIME_ENGINE_VOLUME` | Workspace named volume. |
| `KNIT_RUNTIME_ENGINE_VOLUME_MOUNT` | Absolute path where the worker mounts that volume. |
| `KNIT_RUNTIME_OWNER` | Required workspace owner identity. |
| `KNIT_RUNTIME_NETWORK` | Broker-owned bridge network for private previews. |

The worker resolves enabled profiles, validates the complete Compose document, and executes a private immutable snapshot under `/tmp`. It never executes configured project commands or database start hooks. Docker uses a clean environment and private HOME/config; workspace `.env` files cannot select Docker settings. Application `env_file` values are resolved into the private snapshot. Outside binds, host namespaces, privileged settings, external resources, custom drivers, lifecycle hooks and unsafe build options are rejected with an option-specific error. Workspace binds become named-volume subpaths; builds use namespaced tags; services receive fixed capability and resource bounds.

Managed images must be readable from a registry using the worker's empty credential configuration. Every image-only service and external Dockerfile `FROM`/`COPY --from` source is pulled and pinned; host-local IDs and the reserved `knit-` output namespace cannot be requested as inputs. Pull failures never fall back to cached images. The validated Dockerfile is frozen inline, ordinary named/numeric multi-stage copies remain supported, and builds force fresh base resolution and disable layer-cache reuse. The familiar `# syntax=docker/dockerfile:1` directive is normalized to the engine's built-in frontend. Custom frontends, frontend control arguments, `ONBUILD` instructions/base triggers, `RUN` options (including cache mounts), heredocs, remote or variable-based `ADD` sources, and non-native platform overrides are currently rejected. Build contexts remain mutable application data, but cannot change the frozen build policy.

Before creating containers, the worker inspects the authorized images and explicitly maps any image-declared volume paths to stable, labelled project volumes. These survive ordinary down/recreation and are discoverable by purge and owner deprovisioning. Already-orphaned anonymous volumes from older launches have no trustworthy ownership metadata and are not swept automatically. Transform mode remaps source build contexts, Dockerfiles, absolute source-path build arguments, and binds to bundle checkouts, preferring the most specific matching repository.

Managed services publish no host ports. Each project gets its own default network. The worker explicitly attaches containers to the owner preview network using unique aliases, avoiding Compose's automatic service aliases on that shared network. Owner, root, bundle and repository determine project identity. Cleanup and status discover and inspect Docker resources rather than trusting editable runtime state. Only running, ownership-verified containers on the preview network expose `targetHost`, `targetPort` and `protocol` fields on their status ports. Local runtime behavior is unchanged.

`knit run status --json` prints one JSON object on stdout and nothing else — `bundleId`, `recorded`, `running`, `profilePath`, `frontendPort`, `startedAt`, and a `stacks` array of `{repo, projectName, mode, composeFile, services, ports, database}` — the same facts as the human report, with the camelCase field names of `state.json` and optional fields omitted when absent. Without recorded run state, `recorded` is false and `stacks` lists the compose projects that still own containers, with `repo: null`. It is the surface a remote caller parses; `--json` is rejected for the other `knit run` verbs.

### Checks

A **check** is a named verdict recorded on the bundle ledger — the bundle-level analogue of a commit status. Each verdict is pinned to the exact per-repo head SHAs it was computed against, so it can never silently claim more than it saw:

```sh
knit check run ci          # run the project command `ci`, record pass/fail
knit check record functional --pass --detail "manual QA on staging"
knit check status          # latest verdict per check, with freshness
```

`knit check run <name>` executes the configured project command of that name (the same definition `knit run <name>` uses — define it with `knit project command set ci -- cargo test`) and records a `check.recorded` node: pass if every targeted repo exited 0, fail otherwise. A failing run is still recorded before the command errors, so the red verdict is on the ledger. `knit check record` is the door for verdicts computed elsewhere — another tool, a host CI run, a human — without making that tool a second source of truth: the record always lives in the bundle artifact and syncs to the remote with it.

**Freshness.** A verdict is *fresh* while every repo currently tracked in the bundle still sits on the head SHA the verdict was pinned to. Any new commit, any repo added later, and the verdict reads *stale*. There is no way to assert "merge ready" directly — readiness is always derived: required checks green **and** fresh at the current heads. `knit check status` shows both dimensions:

```txt
check       status  state   recorded
ci          green   fresh   2026-06-12T09:14:03.118Z knit@b245236
functional  green   stale   2026-06-11T22:40:11.402Z knit@9020475
```

**Gating landing.** Checks are purely informational by default: recording them never blocks anything, and projects that configure nothing are completely unaffected. Gating is opt-in — a project that wants it requires named checks in its landing template:

```json
{ "landing": { "requireChecks": ["ci"] } }
```

`knit land plan` copies `requireChecks` into the editable per-bundle plan, `knit land check` reports each required check (green/red/stale/missing) and counts anything non-green as blocked, and `knit land apply`/`resume` refuse to execute until every required check is green and fresh — `--skip-checks` is the explicit escape hatch. Re-record after the last commit, land while it is still fresh.

Checks are attestations, not hosted CI: Knit runs one command per check, the exit code is the verdict, and whoever can write the bundle can record one — the same trust model as committing. Knit never schedules, watches, or retries checks.

### Tags

A **tag** is a cross-repo known-good marker: the state of the configured project bases, recorded as one named set. Per repo it pins the commit `origin/<base_branch>` points at after a fresh fetch — the answer a monorepo gets for free from a single SHA. The `tag.created` ledger node is the source of truth; annotated git tags `knit/<name>` in each repo are a default-on export of it, so hosts, CI, deploy scripts, and humans can consume the marker with zero Knit knowledge, and the pinned commits stay protected from garbage collection:

```sh
knit tag v1-launch --bundle checkout-flow   # tag the configured project bases
knit tag                                    # list knit/* tags across repos, marking partial sets
knit tag show v1-launch                     # per-repo local/remote SHAs, subject, ledger provenance
```

The intended workflow is land → verify → tag: `knit land apply` merges and deploys, you verify the configured project bases by whatever you trust (the deploy, CI, QA), and then `knit tag` records that combination as good. Not every land gets tagged — tagging is a deliberate act, which is why it stays a manual verb. Landing into a terminal destination archives the bundle and clears the workspace pointer, so tag it explicitly with `--bundle <slug>` (bundle resolution accepts archived bundles). A review landed into an alternate publication base does not change tag semantics: `knit tag` still pins the project's configured bases.

**Tagging on landing.** When you want the tag every time, let landing do it: `knit land apply --tag [name]` records the tag as part of a successful land (an omitted name defaults to the bundle slug), and `knit config set auto-tag true` makes that the default for every land (`--no-tag` opts out of the default for one run). Landing has already merged and archived by the time the tag runs, so a tag failure is a warning with a retry hint, never a failed land. A landing into an intermediate destination has not reached the configured bases at all, so it refuses `--tag` and skips the `auto-tag` default. Tagging on land only works with local checkouts, not `knit land apply --from-artifact`.

**Honesty model.** The tag records exactly what Knit can prove, never more. The annotation and node message carry the bundle id, the land run when one exists, recorded check verdicts explicitly labeled as computed on the feature branches (not the tagged commits), and best-effort **configured-base CI** verdicts — provider check runs and commit statuses queried for each pinned SHA itself. Red or pending evidence, and a landed feature head that is not an ancestor of the tagged commit (normal after squash or rebase merges), are printed as warnings and recorded, never errors: the human decides whether the state deserves the tag. Per-repo green CI still does not prove the cross-repo *combination* works — that claim is yours, and the tag records that you made it, when, and on what evidence.

The read verbs (`knit tag`, `knit tag list`, `knit tag show`) are project-wide: they scan the active project's full repo set regardless of which bundle context they run from, since tags are facts about the whole project, not one bundle. Deliberate targeting with `--bundle`/`KNIT_BUNDLE` scopes them to that bundle's repos, and ad-hoc workspaces without a project use the resolved bundle.

**Immutability and resume.** A tag name can never be reused or moved: creation refuses when `knit/<name>` exists locally or on origin in any targeted repo, and there is no `--force`. Re-running `knit tag <name>` on the bundle that recorded it resumes instead — missing local tags are recreated at the ledger-pinned SHAs, existing ones are verified against the pins (a mismatch is an error naming the repo), and only repos whose origin lacks the tag are pushed. A partially pushed set therefore converges by re-running the same command. `--no-push` stops after local tags and the ledger node; for a repo without `origin`, this mode pins its local configured base and labels that source explicitly in the annotation. `--no-git` records the ledger node only; `-r/--repo` tags a subset (with a notice, since a partial set weakens the claim).

### Views

A project's repo list is shared by everyone, with `--observe` marking repos kept out of default bundle starts. A **view** is per-user config layered on top of that shared project: a named "bundle shape" expressed as include/exclude deltas over the project's default repo set. Views are stored per user at `.knit/views/<project-id>.views.json` and never touch the shared project artifact, so a junior member can work against two repos while a staff member keeps several shapes for the same project.

```sh
knit view save backend --exclude frontend,docs
knit view save frontend --include design-system --exclude backend
knit view default backend            # bare `knit bundle` now uses this shape
knit view list                       # `*` marks the default
knit view show frontend --repos      # print the repos this view resolves to
```

A view's `base` chooses its seed set. The default, `base: default`, seeds from the project's `includeByDefault` repos, so the view tracks later changes to the default set — right for team shapes layered on a small, stable default set. `--base none` seeds empty: the include list **is** the complete shape, and the view never absorbs default-set changes — right for pinned selections in large projects where most repos are observed. `--from <view>` seeds a new view from an existing one before the flags apply, and `knit view freeze <name>` converts a delta view in place into the absolute repo list it currently resolves to:

```sh
knit view save platform --include api,worker,queue        # delta: default set + three repos
knit view save legacy --base none --include api,worker    # absolute: exactly these repos
knit view save platform-plus --from platform --include docs   # seeded copy, then deltas
knit view freeze legacy                                   # pin a delta view as absolute
```

`--base none` rejects `--exclude` (there is no seed set to remove from), and `knit view exclude` refuses absolute views — use `knit view unset` to drop repos from them.

#### Shared view templates

Next to personal views, a project can carry **shared view templates**: common shapes an admin publishes once for everyone (through the hosted web UI — the CLI has no template-editing commands). Templates use the exact `ProjectView` shape personal views do. Every member sees them wherever a personal view works: `knit bundle --view <name>`, the saved default, `knit bundle apply-view`, `knit view show <name> --repos`, and `knit clone --view <name>`.

Resolution overlays the two maps: **a personal view always wins over a template of the same name**. `knit view save backend ...` therefore creates your own editable override when a template `backend` exists, and `knit view rm backend` removes only the personal override (the template shows through again). `knit view list` marks template entries `(shared template)`; `knit view show` prints the whole artifact with templates under their own `templates` key. Template-only names are admin-managed: `knit view rm` and `knit view freeze` refuse them, while `knit view save <new> --from <template>` copies one into a personal view — the supported way to branch off. Editing a template-only view with `knit view include`/`exclude`/`unset` first creates the personal override (seeded from the template) and says so.

Templates are a local read-only cache inside `.knit/views/<project-id>.views.json`, next to — never merged into — the personal `views` map. `knit sync pull --views` (and `knit clone`) replace the cache wholesale, so admin updates become visible on the next refresh; a refresh never touches personal views or the personal default. Sync push stays personal-only: `knit sync push --views` and the upload beside `knit project push` send the personal document (`defaultView` + `views`) and never upload templates.

`knit bundle "title"` applies the default view (if set); `--view <name>` selects another. `--repo`/`--all-repos` ignore views and select an explicit set. Ad-hoc `--include <repo>` / `--exclude <repo>` adjust the resolved set in any mode, so `knit bundle "x" --view backend --include docs` and `knit bundle "y" --all-repos --exclude sej` both work.

A live bundle can be reshaped at any time, with the worktree consequences:

```sh
knit bundle add docs                 # materialize the repo's branch + worktree
knit bundle remove frontend          # tear down its worktree
knit bundle remove frontend --delete-branch    # also delete the local feature branch
knit bundle apply-view backend       # reshape the bundle to match a saved view
```

`knit bundle remove` refuses to discard uncommitted or unpushed work unless `--force`; pass `--keep-worktree` to remove only the tracking entry and leave the worktree on disk. Personal views sync to the remote as the user's own config with `knit sync push --views` / `knit sync pull --views` (the push carries the personal document only — shared templates are never uploaded), are uploaded alongside `knit project push`, and are restored by `knit clone` together with the shared template cache.

#### Scoped clones

A view can also decide what a machine clones in the first place. `knit clone owner/project --view backend` fetches your views and the project's shared templates before touching git (so it needs a remote token), clones only the repos that view resolves to, and records the view as the workspace's **scope** (`scopeView` in `.knit/config.json`) — the view may be a personal view or a shared template. `knit clone owner/project --repo api,worker` does the same from an explicit list, saving it as the absolute view `scope`. With a token, that view is pushed to the remote right away so a later `knit sync pull --views` keeps it — but only after your remote views were read, so the upload can never replace them; without a token the clone says the view exists only locally until `knit sync push --views`. A remote view already named `scope` is reused when it has the same repos and refused otherwise, so two `--repo` clones cannot silently rescope each other. `knit remote views owner/project` lists the usable views for a project before you clone it — personal ones plus shared templates, each tagged with its source; a teammate without saved views can still use a shared template or `--repo`. An `owner/project` reference is pinned to the server's immutable project id before the views call, so same-named projects under different owners cannot cross.

A scoped workspace stays compatible with the whole project. Bundle artifacts, history and views are identical to a full clone's; only the local project's repo list is shorter, and the parts of Knit that would otherwise assume every repo is present respect the scope instead:

- Pushes never shrink the shared project. The remote treats the pushed project's repo list as the membership every collaborator reconciles against, so a scoped workspace merges its entries over the remote's current membership before any push (`knit push`, `knit project push`, `knit sync push --history`), and publishes no project shape at all when that membership cannot be read. `knit project push --prune` is refused outright, because it would delete the other repos' records.
- `knit pull` and `knit sync pull --repos` reconcile project membership only inside the scope: a repo added to the project on the remote is cloned here only when the scope view resolves to it. Repos outside the scope are named, never cloned, and never treated as removals.
- `knit sync pull --bundles` skips a remote bundle that touches a repo not cloned here (printed as `skipped: repo <id> not cloned here`) and keeps syncing the rest, so a teammate working elsewhere in the project cannot break your sync. Skipped artifacts are remembered in `.knit/sync-skipped.json` and not downloaded again until they change. Each skipped bundle is named with `knit bundle pull <slug>` to fetch it explicitly. Such bundles still show up on the remote.
- `knit bundle pull <slug>` and `knit handoff in` name a bundle explicitly, so they do clone its missing repos — and record them in the scope view, printing `scope view <name> extended with <repo>`.
- `knit bundle` refuses a repo selection that includes a repo with no checkout here, naming the fix. `knit land plan` accepts landing lanes and deployments that name repos absent from a scoped workspace.

Growing the scope is editing the view and pulling. In a scoped workspace `knit view include`/`save` accept a repo id that is not cloned here yet (with a note), because that is how the scope grows; the next `knit pull` clones it if the remote project has it:

```sh
knit view include scope docs        # or: knit view include backend docs
knit pull                           # clones docs, adds it to the local project
knit bundle "docs work" --view scope --include docs
```

The scope view is ordinary view data — personal, or a shared template: renaming or deleting a personal scope view leaves the workspace scoped with nothing addable until it is restored (`knit sync pull --views`) or recreated with `knit view save`. A template-scoped workspace is extended by forking the template into a personal override (`knit view include <scope> <repo>` does this automatically), so a later admin change to the template never silently resizes the scope.

### Saved landing and recovery plans (v0.2)

New plans use schema `0.2`; `knit land --schema-version 0.1 plan` explicitly generates the legacy format. Existing v0.1 files keep their dependency-wave execution and source-revert-only rollback behavior. A legacy project `onFailure: rollback` is not permission to execute deployment compensation in v0.2; new plans use `stop` unless the recipe explicitly selects `recover`.

Generate, inspect and execute the same document locally or on a runner:

```sh
knit land plan --out reviewed.land.json
knit land show --plan reviewed.land.json
knit land validate --plan reviewed.land.json --json
knit land validate --json            # the bundle's own plan for this destination
knit land apply --plan reviewed.land.json --expected-plan-hash <reviewed-sha256>

knit land plan --from-artifact bundle.json --project-file project.json --out reviewed.land.json --json
knit land validate --plan reviewed.land.json --from-artifact bundle.json --project-file project.json --json
knit land apply --plan reviewed.land.json --from-artifact bundle.json --project-file project.json --repo-roots roots.json --run-out execution.run.json --out result.bundle.json --json
knit land recover --plan reviewed.land.json --run execution.run.json --from-artifact result.bundle.json --repo-roots roots.json --run-out recovery.run.json --out recovered.bundle.json --apply --json
```

`roots.json` maps repository IDs to absolute runner-owned checkouts. Missing commands, bindings, required named checks, unsupported operations and stale source fingerprints refuse execution before effects. A synchronized plan also requires its hosted execution authority; network failure cannot fall back to offline deployment. Artifact apply with `--plan` never falls back to the old merge-only path. `--resume` on artifact apply resumes `--run-out`; local `knit land resume --run FILE` uses the original plan. The complete plan hash, including commands and recovery, must remain unchanged.

A plan's `workflow` is either `{ "step": "id" }`, `{ "sequence": [...] }` or `{ "parallel": [...] }`. When supplied it determines execution edges; otherwise `steps[].needs` remains authoritative. Every step must occur exactly once in a workflow. Explicit group barriers and dependency waves are retained. `maxParallel` defaults to four; checkout and resource locks may further serialize a wave. `requires` records input-producing prerequisites that workflow edits cannot remove. Builds and deployments must follow their repository's merge and consume its recorded revision. Commands use detached pinned checkouts; source checkouts are not switched. `KNIT_LAND_INPUTS` contains prerequisite receipts, and `KNIT_CHECKOUT_<repo>` names their bound checkouts.

Project `landing.deployments[]` supports `build`, `verify`, `label`, `recovery` and `requirements`; `landing.steps[]` adds explicit command operations. Target and lane overrides support the same recipes. `whenChanged` selects a recipe, while `needs` declares execution dependencies. A consumer repository can have a deployment triggered by another repository even when the consumer is absent from the bundle; it still needs a runner binding. Generation freezes the recipe and its source fingerprint. Target/lane plans have separate `<bundle>--<destination-hash>.land.json` files; the default destination retains `<bundle>.land.json`.

#### Steps this machine cannot run

Knit cannot tell what an arbitrary command needs, so a deployment, a `build` or `verify` command, or a `landing.steps[]` run step can declare it under `requirements`:

```json
{
  "id": "deploy-svartal",
  "repoId": "svartal",
  "command": ["sh", "-c", "cd $KNIT_ROOT/svartal && deploy/hetzner/deploy.sh"],
  "requirements": {
    "programs": ["docker", "ssh"],
    "files": ["~/.ssh/hetzner_deploy", "$KNIT_ROOT/svartal/deploy/hetzner/deploy.sh"],
    "env": ["HCLOUD_TOKEN"]
  }
}
```

`programs` are names searched on `PATH` (the step's own `env.PATH` when it sets one), exactly as the run looks up a command; list paths under `files` instead. `files` must exist; each entry is absolute or starts with `~/` or a variable, and `$NAME`/`${NAME}` expand to what the step's command would see: `KNIT_ROOT`, `KNIT_BUNDLE`, `KNIT_REPO`, `KNIT_CHECKOUT_<repo>` for checkouts on this machine, the step's `env`, then the environment. `env` names variables that must be set and nonempty. Generation copies the declaration into the plan step; a deployment's `build` and `verify` steps inherit it unless they declare their own. Only `run` and `deploy` steps take it, and only in schema 0.2 plans.

The check only looks: it never runs the step or any other program and never contacts a network. Its result is computed whenever it is shown and is never written to the plan or the run, which may be uploaded; the plan keeps the declaration as written. `knit land`, `knit land plan` and `knit land show` print `<step>: cannot run on this machine: ...` with everything missing, in the declared spelling, followed by the steps to take out. `knit land preflight` lists the same as errors, fails, and adds `machine: {valid, unrunnable: [{step, missing: {programs?, files?, env?}}]}` to its JSON. `knit land apply`, including `--from-artifact --plan` on a runner (whose `--repo-roots` bind `KNIT_CHECKOUT_<repo>`), refuses to start such a plan before any merge, naming the steps and the two ways out: `knit land remove <step>...` takes them out of the saved plan, or `--skip-requirements` starts anyway. `knit land resume` does not check again. A step without `requirements` is never marked and behaves as before.

Library release order and conditional gates use one immutable plan and run:

```json
"landing": {
  "dependencies": [{
    "library": "core-lib",
    "consumers": "*",
    "release": { "instructions": "Publish the library release." },
    "bump": {
      "instructions": "Update the dependency, commit and push.",
      "paths": ["Cargo.toml", "Cargo.lock", "**/Cargo.toml"]
    }
  }]
}
```

When the library changed and the plan merges its review, generation adds
`merge-core-lib → release-core-lib → bump-<consumer> → merge-<consumer>`.
`release` and `bump` are optional; omitting them keeps the corresponding ordering
edge. `consumers` is `"*"` for every other repository this plan merges, including
bundle-only repositories, or a nonempty list of project repository IDs. Dependency
cycles are refused, including cycles implied by wildcards. Multiple libraries
feeding one consumer share a bump gate after all relevant releases; their allowed
paths are combined (a dependency without a path restriction leaves that combined
gate unrestricted). Intermediate branch-only integration generates no release gates.

Custom `landing.steps[]`, target steps and lane steps accept `whenChanged`.
A nonempty list selects the step when any named repository changed; `["*"]`
always selects it. Generation drops `needs`/`requires` that refer to configured
steps absent from this bundle, including unselected merges and release gates.
An unknown step ID remains an error. Names in project recipes must identify
project members, even in inactive scopes. To name a bundle-only repository,
register it with `knit project add <id> <path> --observe`. Wildcards include it
without registration. `merge.repoOrder` leaves unlisted repositories after listed
ones; strict `execution.repoOrder` requires every participating repository to be
listed and registered.

Generated release steps are `manual` with `acknowledge: "resume"`; generated bump
steps are `await_update` with `repoId`, `instructions`, and optional `paths`.
Both observe completion (`effect: "read_only"`) and pause instead of occupying a
terminal. A plain manual step still uses its terminal prompt. Gates require a
local runner, executor `0.6`, and the `landing-gates` capability. Artifact runners
refuse gate plans before executing effects. Update gates require an atomic
head-conditional forge merge: GitHub or GitLab API merge/squash. Other adapter
routes (including GitLab CLI/rebase, Forgejo and Bitbucket) refuse the plan in
preflight rather than relying on a racy head read.

```sh
knit land apply --plan reviewed.land.json
knit land resume --acknowledge release-core-lib --note "Release published"
# Commit and push consumer dependency updates, then:
knit land resume
```

With push-sync on (or `--remote`), `knit land apply` uploads a plan the sync
remote has not seen before it runs, so even the first run of a new plan holds
hosted ownership and a failed run can be resumed with `knit land resume`. If the
remote refuses the plan, nothing runs; `--no-remote` lands without hosted
ownership.

Apply/resume exit successfully when paused. The run has `status: "paused"` and
`pause: {step, instructions, since}`; `--json` emits that receipt. Receipts persist,
parallel work settles, and local locks and hosted ownership are released. Resume
claims ownership again and continues the same immutable plan hash, retaining
completed steps. A concurrent failure outranks a pause and follows normal recovery
policy. A pause alone never triggers recovery or bundle finalization. If another
landing supersedes this run, resume refuses; generate and review a fresh plan.

A review opened from a fork into a repository this account cannot push to (GitHub
reports `permissions.push: false`) is landed by that repository's maintainers.
Generation marks its `merge_pr` step `mergedBy: "upstream"` with `effect: "read_only"`
and `recovery: {"mode": "none"}`: the run never merges or reverts it. A merged review
is recorded as landed with its merged revision, an open one pauses the run, and one
closed without merging fails it. `knit land check` lists these reviews as awaiting
maintainers; run `knit land resume` after they merge. When the last one merges the
landing finalizes like any terminal landing. Delete `mergedBy` from a step to merge
it yourself.

`--acknowledge <step>` is repeatable and `--note` records up to 4096 bytes with the
acknowledgements. An unchanged `await_update` head pauses unless explicitly
acknowledged as already containing the bump. A changed head must append to the
reviewed history, regardless of acknowledgement. Every path touched by every
added commit must match an allowed glob, including reverted changes and both
sides of renames. `*`/`?` match within a path component, `**` crosses components,
and a pattern without `/` matches that filename anywhere. Verification requires
complete, ungrafted history and UTF-8 paths; replacement refs cannot manufacture
ancestry. A rejected update never becomes an accepted pin.

The accepted SHA and commits are saved in the gate receipt and `git.observed`
ledger. Later operations use the accepted SHA, named checks must be fresh for it,
and the forge merge is conditional on that exact head. Resume permits head changes
only while an update gate has not yet accepted its head; the accepted head is
immutable thereafter. Local checkout commits must be contained in that accepted
history, so unpushed work is never silently discarded. Base, branch, review
identity and scope remain pinned. Resume and the final pre-merge read revalidate
live review identity, including its source repository. Only an explicitly planned
retarget is authorized; a confirmed retarget remains pinned on retry. New commands
use the accepted head rather than another step's older source receipt; replaying
a command keeps its own receipt, and explicit checkout/merge sources retain their
precedence. Editing the plan is never a way to continue its existing run.

Discover destinations without generating or executing a plan:

```sh
knit land destinations --json
knit land --lane preview plan
knit land --lane preview apply
```

`knit land show --plan PATH` displays exactly that authored file and its canonical `Hash:` without regeneration; missing files fail. `apply --expected-plan-hash HASH` checks the exact document loaded for execution before effects or ownership, and rejects a file edited after review.

Discovery returns `{ "destinations": [...] }`. Every entry has `key` (`default`, `lane:<name>`, or `target:<branch>`), `kind`, `name`, `label`, `terminal` (boolean or null when unresolved), `branches` (repository IDs to branches or null), and `hasPlan`. `planPath` identifies the destination's local file and `planHash` identifies saved content. `mergeEnabled` reports whether Knit owns source integration. Saved ad-hoc targets appear alongside configured destinations. An intermediate destination leaves the bundle and reviews open; a final destination archives only after all steps succeed.

An explicit lane or target owns its `steps` and `deployments`: missing or empty arrays mean no commands in that scope. They never append default commands. With no explicit destination, recorded branch-target recipes replace configured-base recipes when such targets exist; non-base reviews do not inherit default commands. `onFailure`, `maxParallel`, and `merge.enabled` use defaults unless overridden in the selected scope. Saved plans retain their exact reviewed content until explicitly regenerated.

Set `merge: {"enabled": false}` in `landing` or the selected lane/target when the release procedure owns integration. Knit then generates only the declared operations unless a repository explicitly enables its own merges; publications are required only for review merge operations. Dependencies must reference those declared operations. Terminal success can archive the bundle but does not claim that its reviews were merged. If recorded review bases name a target with disabled merges, a bare generation refuses and asks for that explicit target, so its integration policy cannot be bypassed.

For a merge-only repository alongside externally integrated applications, use `merge: {"enabled": false, "repositories": {"tools": {"enabled": true, "mode": "review"}}}`. Repository `enabled` takes precedence over the scope default. `mode: "review"` generates `merge_pr` even in an intermediate staging lane; it requires a recorded review and uses that repository's configured landing destination. Map the repository to its review base (for example `"tools": "main"`) in the lane. It must not be lane-absent. This deliberately consumes that review while leaving an intermediate bundle open; a later landing can recognize it as already merged when the destination is the same. No deployment is implied.

Repository policies inherit field by field from `landing.merge.repositories` into the selected lane or target's `merge.repositories`. `mode: "destination"` restores normal behavior (branch merges in intermediate destinations, review merges at terminal destinations). Setting a repository's `enabled: false` delegates its integration even when the scope enables merges. These policies never add unchanged context repositories to the merge scope or override `repoOrder`/`includeUnlisted`. Unknown repository IDs, fields, and modes are rejected. Saved plans retain the resolved policies, and terminal coverage still requires review merges for every changed repository whose effective policy enables merging, including exceptions under `merge.enabled: false`.

A `run` or command `deploy` step may set `interactive: true`. Local apply/resume requires stdin, stdout and stderr attached to a TTY before any effects or execution receipts. Interactive steps run alone, receive real terminal input, respect command timeouts, and retain exit status without capturing terminal output. Artifact/hosted execution refuses these steps. Commands used for capture, probes and recovery remain noninteractive machine adapters.

A manual checkpoint is an explicit operation, for example:

```json
{"id":"inspect","type":"manual","instructions":"Check the synthetic service status","effect":"read_only","recovery":{"mode":"none"}}
```

The local operator must type `acknowledge`, optionally followed by a space and notes (at most 4096 bytes total). Empty input, EOF, rejection, and cancellation cannot succeed. Receipts record acknowledgement/notes or failure; uncertain external effects require reconciliation before retry. Manual external effects need recovery declarations just like commands. Command recovery also requires a repository binding.

#### Opt-in repository release policies (executor 0.4)

Three optional keys — `execution`, `preflight`, and `integrationSources` — extend schema 0.2 landing plans. A plan carrying any of them must declare `requiredExecutorVersion: "0.4"`, and generation, validation, and the executor all refuse the combination anywhere else: a legacy 0.1 plan that names one of these keys is rejected by name instead of silently discarding it, because legacy execution would drop the unknown field and run without it. Projects declare `execution` and `preflight` under `landing`, and a lane or target scope may override them: an absent key inherits the project root, and an explicit `null` disables the root policy for that scope. Generation copies the resolved policy into the plan. The matching `requiredCapabilities` markers are `repository-sequence` for `execution`, `mergeability-preflight` for `preflight`, and `integration-sources` for `integrationSources`. Plans without these keys generate exactly as before; saved revisions stay immutable, so adopting or changing a policy means generating and reviewing a new plan.

`landing.execution = {"mode": "repository_sequence", "repoOrder": ["api", "web"]}` compiles every repository's merge, build, deploy, and verify into one explicit workflow sequence: all of `api`'s steps, then all of `web`'s, with the steps inside a repository ordered by their declared needs. Every step's repository must be declared in `repoOrder` (nonempty names, no repeats), and the declared order must satisfy every declared dependency: a step needing a later repository, an undeclared repository, a dependency cycle, or a parallel cross-repository workflow posing as a sequence is a named error at generation or validation, never a silent reorder. The declaration is enforced, not decorative — the plan's workflow must really serialize the repositories it names.

`landing.preflight = {"mergeability": "all"}` turns on the mergeability preflight. `knit land apply` — and `resume`, which revalidates the still-pending work while succeeded steps keep their receipts — then simulates every pending `merge_branch` against a freshly resolved `origin/<target>` tip with `git merge-tree`, which adds objects to the repository but moves no ref and touches no checked-out file (with Git older than 2.42, inside a temporary clone that shares the repository's objects), before any remote ref moves, any hosted execution ownership is claimed, or any effectful command runs. One conflict anywhere fails the whole preflight, so a later repository's conflict can never leave an earlier repository already merged. Repositories are simulated in parallel, at most `KNIT_GIT_JOBS` at a time, and reported in plan order. The ordering — with both policies enabled, all preflight first, then each repository's merge, build, deploy, and configured verify — is what this plan opted into, not universal deployment behavior. Without the policy there is no global mergeability scan or added deployment check; explicit integration sources still require provenance verification.

Each simulation records the target tip it planned against on the run receipt as `expectedTarget`. The real merge re-fetches the target, requires it to still be exactly that SHA (a missing or unreachable branch refuses before any effect, and the step is recorded as safely retryable), asserts the merge result descends from it, and publishes as a conditional `--force-with-lease=<branch>:<expected>` update — an atomic compare-and-swap that can extend the branch but never rewrite it. A target that moved or was rewound since the preflight is refused instead of overwritten; reconcile the branch, then resume the existing run so completed merges and deployments keep their receipts. Resume rechecks pending merges against fresh target tips. If the selected source pin must change, author a new plan and start a new run instead. Plans without the policy keep the historical best-effort merge behavior unchanged.

`integrationSources` names, per repository, an explicit `{branch, sha}` pair merged instead of that repository's reviewed bundle head. Source selection is independent of the destination. It applies only to `merge_branch` steps — a repository whose plan merges its recorded review refuses an integration source by name — and it never touches the bundle fingerprint, the recorded pins, or the review objects. Provenance is verified independently of review state at authoring, at preflight, and again at execution: the branch's live tip must equal the pinned full lowercase SHA (40 or 64 hex digits), and the pin must contain the reviewed bundle head as an ancestor. A drifted source refuses the run before any effect. Required checks speak for the source actually being integrated: with a pin, freshness is evaluated against the pinned SHA, so a verdict recorded at the reviewed feature head reads as stale, never as green for code that will not run.

Author a pin with `knit land source`; the original plan is never modified and a new file is always written:

```sh
knit land source --plan reviewed.land.json --repo api --branch compatibility --repo-root /generic/path --out selected.land.json
```

The command resolves `origin/compatibility` to its exact current SHA (`--sha` refuses authoring when it moved), verifies the branch contains the reviewed bundle head, and writes a new plan carrying `integrationSources.api = {branch, sha}` plus `requiredExecutorVersion: "0.4"`. `--out` must not already exist, must differ from the input plan, and must not be a plan revision; saved revisions and run snapshots stay immutable, so selecting a different source authors another new plan. An existing run keeps its original plan hash and source pin. Conflicts between the integration branch and its target are not Knit's to merge away: the operator resolves them in their own compatibility flow — merging the destination into the compatibility branch or rebuilding it — re-authors the pin, and lands again. Landing never merges anything into a repository's feature branch to clear the way.

`knit land preflight --plan selected.land.json --json` reports both halves of readiness without mutating anything: `structural` is the shared graph validation, deliberately distinct from the `live` half — fresh target tips, integration-source provenance, and, only when the plan opted into `preflight.mergeability: "all"`, the full conflict simulation. Without the policy every pending branch merge is still listed informationally; explicit integration sources still require provenance verification. The JSON report is `{valid, planHash, bundleId, structural, live, machine, checks[], errors[], handoff}`, each check shaped `{repoId, sourceBranch, sourceSha, targetBranch, targetSha, status, conflicts[]}`; the exit status follows `valid`.

Executor 0.4 plans give commands an authoritative environment contract: `KNIT_LAND_ENVIRONMENT` names the environment being landed into (the lane name or the target branch), `KNIT_SOURCE_SHA` is the selected integration input — the pinned integration SHA, or the reviewed bundle head when no pin exists; distinct from the merge output — `KNIT_TARGET_BRANCH` is the repository's resolved merge destination for this plan, and `KNIT_REV` is the exact merged revision the step's checkout runs from. Recipe-provided values are applied first, so a recipe can supplement the environment but never rewrite the landing's own pins. The contract is authoritative for executor-0.4 plans only: older plans retain their previous handling of these four variables. `KNIT_DEPLOY_CHECKOUT` remains the actual command working directory resolved from the pinned checkout and recipe `cwd`; it already applies to older plans as well.

Normal `knit push --remote hosted` sends the selected bundle's authored destination plans and receipts; `knit pull` and `knit bundle pull <bundle>` import that bundle's destinations and receipts. Bundle transport also synchronizes project landing recipes through their existing shared ancestry and compare-and-swap rules, so a web recipe edit and its plan arrive together. Divergent or untracked local recipes are preserved with a remote candidate for reconciliation; they are never overwritten. Ordinary push uses the existing identity of a recipe-capable project and leaves project-shape replacement to explicit `knit project push`, preventing a metadata update from bypassing recipe CAS. The remote validates landing plans against its own copy of the project's repositories, so ordinary push and every landing plan upload first add the local project's repositories that copy lacks, keeping its recipes and every entry it already has; nothing is removed or rewritten. Only a project owner can do this; for others the remote's copy stays as it is until an owner pushes. Explicit `knit sync push --plans` / `knit sync pull --plans` remains project-wide. Sync never generates, overwrites divergent edits, or executes a plan; conflicts keep both the authored document and a separate remote candidate.

Command specifications contain exact `command` argv, repo-relative `cwd`, nonsecret `env` values and positive `timeoutSeconds`. Secret values come from runner bindings. A deployment can declare:

```json
{
  "effect": "deployment",
  "recovery": {
    "mode": "command",
    "idempotent": true,
    "capture": {"command": ["./release", "inspect", "--json"]},
    "command": ["./release", "restore"],
    "verify": {"command": ["./release", "verify-restored"]}
  }
}
```

Capture stdout must be a JSON object. It is persisted before the effect and passed unchanged to restoration and verification as `KNIT_LAND_CAPTURE` and `KNIT_LAND_CAPTURE_FILE`. Every command receives a stable `KNIT_LAND_OPERATION_ID`, a fresh `KNIT_LAND_ATTEMPT_ID`, `KNIT_LAND_RUN_FILE` and `KNIT_LAND_OUTPUT_FILE`. A structured output receipt can declare `attribution: already_satisfied`; such a pre-existing effect is not compensated. Optional `recovery.probe` returns JSON with `status: absent|applied|partial|unknown`; every uncertain-effect probe also requires `quiesced: true`. For an interrupted inverse, the probe receives `KNIT_LAND_PHASE=probe-restore` and `KNIT_LAND_RECONCILE_ATTEMPT_ID`; it must return `quiesced: true`, the matching `attemptId`, and the original `phase` (`restore` or `verify-restored`) before idempotent restoration can retry. An uncertain command without authoritative reconciliation cannot be blindly retried.

Use `onFailure: recover` only when every deployment/external effect has executable capture, idempotent restoration and verification. Other effects require an honest `manual` declaration with a reason, or `none` for read-only operations. Source PR merges default to proposing revert PRs and do not imply restored services. Cancellation stops new work and waits for process-tree quiescence; recovery then requires an explicit invocation. Recovery proceeds in reverse dependency order, blocks prerequisite restoration when a dependent restoration fails, preserves completed receipts across retries, and permanently prevents forward resume of that run. A newer environment generation prevents an old run from restoring over it.

On resume and recovery, Knit decides each unfinished step the same way. A step that succeeded is done. A command that finished with a known exit status, success or not, runs again; only a command that was still running when Knit stopped is uncertain, and then its `recovery.probe` decides, or an operator does. A merge is recorded as uncertain immediately before Knit asks the host or Git to merge, and settled when that call returns; a failure before the call means nothing happened, and the step simply runs again. An uncertain review merge is decided by reading the review: merged at the pinned head into the planned base means the merge happened and is recorded, still open means it did not and the merge is retried, and closed without merging or merged at another head needs an operator. An uncertain branch merge is decided from the target branch's tip: it already contains the source when the merge happened. A resumed landing therefore never merges a review twice.

When Knit cannot decide a step, it changes nothing and prints the exact command that records the answer: `knit --bundle <b> land resume --run <run-file> --mark <step>=applied` after checking that the step took effect, or `--mark <step>=absent` if it did not. `--mark` repeats for several steps, records the answer with its time on the step (`operatorMark`), and then continues the run: an `applied` step is treated as done and not run again, an `absent` one runs again. A merge Knit never started cannot be marked applied. When Knit continues a run forward it holds the run's landing locks, which proves the process that ran it and every step process it started are gone, so an attempt still recorded as `running` is recorded as `interrupted`; the step itself stays undecided if its command was still running. `knit land recover` first checks that it can decide every step it would undo; if one is undecidable it records nothing, starts nothing, and lists those steps with the same command, and the preview without `--apply` lists them under `needsDecision`. Every failed `apply` and `resume` ends with one `Next:` line: the command that continues the run, the `--mark` command for an undecidable step, the recovery retry when recovery has started, or, when no run was started, that nothing needs continuing.

A local `knit land apply`, `knit land resume` or recovery records in the project history the base commits each succeeded `merge_pr` or `merge_branch` step created on its repository's configured base branch, walking from the step's merged revision, which the run already fetched to pin the step; nothing more is fetched, a failure to record is only a warning, and saved v0.1 plans and artifact runs leave this to `knit history refresh`.

Run files retain partial outputs on execution failure and distinguish forward outcome, service restoration, source revert proposals, and finalization. Ledger persistence, cleanup and synchronization are journaled separately so completed commands are not rerun after finalization failure. Capture files and run receipts use private permissions. Local project ownership is conservative across destination aliases; locks survive a crash. A lock and the latest-run generation are scoped to one workspace and project (or one workspace and bundle when the plan has no project), so an unresolved run in one workspace never blocks another workspace landing the same project. The generation records the run's id, plan hash, run file, workspace and whether the run is quiescent; a refusal names that run file and prints the command that continues it. Each lock names its owner process, which holds an operating-system lock on a small file next to its owner record for as long as it runs, and every step process group that owner started; when that file lock is free and none of those groups is still running, the next `knit land apply` or `knit land resume` takes the lock over and says so. A reused process id therefore never keeps a dead owner's lock. A lock Knit cannot verify (one taken by an earlier release, or by a process that died while starting a step) blocks until `knit land unlock --confirm-quiescent` releases it after the operator has checked that nothing it started is still running; `knit land unlock` alone lists every lock with its state and releases only the verified ones. A lock held by a running process is never released. `knit land unlock` also lists unresolved generations: for a run whose file it can read it prints the command that continues that run, and a record written by an earlier release, or one whose run file is gone, is removed only with `--confirm-quiescent`. Local locks and generations live in `landing-ownership/` next to the user-level config (`$KNIT_HOME`, `$XDG_CONFIG_HOME/knit`, or `~/.config/knit`), never in the OS temp directory, so temp cleanup cannot drop them and each user on a shared machine has their own. Records left by earlier releases, in that directory under the project-wide name or in the temp directory, still block until reconciled, and are cleared when the run they name finishes. `knit land recover` without `--apply` previews the saved recovery coverage.

Bundle and project fingerprints use portable semantic projections: repo IDs, remotes, base/feature branches, pinned heads, publications, changed scope and landing recipes. The plan keeps the project projection itself as `projectShape`, so a plan the project has moved past is refused with what differs — repositories added or removed, base branches, remotes, landing keys — and the commands that resolve it. Local checkout paths, timestamps and sync receipts do not make a plan stale. Missing and null optional entry fields normalize identically. The plan hash still covers the entire saved plan.

The following template illustrates legacy source rollback; generate it with `--schema-version 0.1` to retain that policy. Projects can define a default landing template. `knit land plan` expands it into the bundle-specific `.knit/land-plans/<bundle-id>.land.json`, where it can still be edited for that one bundle before `knit land apply`:

```json
{
  "landing": {
    "provider": "github",
    "onFailure": "rollback",
    "merge": {
      "repoOrder": ["schema-store", "scrapers", "backend", "engine", "frontend"],
      "method": "merge",
      "requiredChecksOnly": true
    },
    "deployments": [
      {
        "id": "deploy-backend",
        "repoId": "backend",
        "checkout": { "branch": "main", "remote": "origin", "update": "pull" },
        "timeoutSeconds": 1800,
        "command": ["fly", "deploy"]
      },
      {
        "id": "deploy-frontend",
        "repoId": "frontend",
        "mode": "push"
      }
    ],
    "targets": {
      "staging": {
        "deployments": [
          {
            "id": "deploy-staging",
            "repoId": "backend",
            "mode": "push"
          }
        ]
      },
      "preproduction": {
        "deployments": [
          {
            "id": "deploy-preproduction",
            "repoId": "backend",
            "checkout": { "branch": "preproduction", "remote": "origin", "update": "pull" },
            "command": ["sh", "deploy-preproduction.sh"]
          }
        ]
      }
    },
    "lanes": {
      "staging": {
        "defaultBranch": "staging"
      },
      "production": {
        "terminal": true,
        "branches": {
          "backend": "stable",
          "frontend": "master",
          "scripts": "master"
        },
        "deployments": [
          {
            "id": "deploy-production-backend",
            "repoId": "backend",
            "command": ["bj", "deploy", "production"]
          }
        ]
      }
    }
  }
}
```

Deployment entries are first-class landing steps. `landing.lanes` declares named, project-level destinations whose `branches` map may differ by repository; `defaultBranch` (or `branches["*"]`) supplies a fallback. `knit land --lane production` resolves and stores the complete per-repo map in `targetBranches`, retargets each review independently, and includes only that lane's deployments. Lane deployments receive `KNIT_LAND_LANE`; repo-scoped deployments also receive their resolved `KNIT_LAND_TARGET_BRANCH`.

A destination is either terminal or intermediate, and that is what decides the bundle's fate. Landing into a terminal destination is the bundle's last stop: it archives the bundle and removes its generated worktrees. Landing into an intermediate destination — a staging lane, a preview branch — merges, deploys, and records the landing, but leaves the bundle open with its worktrees intact, because the work has not reached its final home yet. Knit's default answer is the configured base branches: a lane or target is terminal when it maps every repository onto that repository's configured `baseBranch`, and intermediate otherwise. Declare `"terminal": true` on `landing.lanes.<name>` or `landing.targets.<branch>` when a destination finishes the bundle without being the configured base — a release branch, say — and `"terminal": false` to keep a bundle open even after it reaches the configured bases. The generated plan records the resolved answer in its `terminal` field, `knit land` prints it before you apply, and the plan file remains editable if one bundle needs a different answer. Because `knit tag` pins the configured project bases, `knit land apply --tag` is refused for an intermediate destination and automatic tagging is skipped there.

A lane is an environment, and a bundle passes through several of them: staging, preproduction, then production. An intermediate lane landing merges each repository's feature branch into that lane's branch and pushes it, then runs the lane's deployments. It does not touch the bundle's review objects: they stay open against the destination that ends the bundle's life, so the same bundle can land into the next environment afterwards, and the shared staging branch is never promoted wholesale into production. Those merge steps appear in the plan as `merge_branch` with their own `targetBranch`, they use a managed `.knit/merge-worktrees/<branch>/<repo>/` checkout that is detached (the merge is pushed as `HEAD:refs/heads/<branch>`, so your source checkout is never touched, whatever branch it sits on), and a destination branch that exists neither locally nor on `origin` is an error naming the repository. An intermediate lane must also send each repository somewhere other than that repository's own review base: merging the feature branch into the branch the review is already pointed at puts the review's commits into its base, and the forge closes it as merged. Knit refuses that landing by name when it plans it and again when it applies it, because it cannot both merge there and leave the review open. A conflict against the environment branch stops the run with the merge undone; merge the destination into the feature branch and land again. `knit land rollback` compensates by opening revert PRs, which only exists for review merges, so it reports branch merges it cannot undo instead of claiming there was nothing to roll back.

Not every repository has every environment. A library, a command-line tool or a bag of one-off scripts is released rather than deployed, so it has no staging branch and never will. Give such a repository a `null` branch in the lane — `"branches": { "api-client": null }` — and the lane skips it: no merge step, no error, and no invented branch to maintain. The repository keeps its work for the terminal landing, where its review merges into its own base as usual. A `null` entry beats `branches["*"]` and `defaultBranch`, so a lane can send everything to one branch and name its exceptions; a `null` under `"*"` inverts that into an allow-list, and combining a `null` `"*"` with a `defaultBranch` is refused because they contradict each other. Absence is always written per repository: a missing entry still errors, because a missing entry is also what a typo looks like. The repositories a lane skips are listed in the plan's `laneAbsent` and printed under `Not in this lane:` by `knit land` and `knit land status`, so a repository skipped on purpose never reads like one dropped by a bug. A lane that declares a repository absent while also deploying it is refused. If every repository a bundle changed is absent from the lane, the landing is refused too: there is no environment for that work to reach. A lane that skips anything is never terminal — declaring `"terminal": true` alongside a `null` branch is refused, and an otherwise terminal-looking lane becomes intermediate — because a bundle's last stop has to carry every repository or the skipped ones keep an open review after the bundle is archived. The hosted path enforces all of this too: Svartal resolves the lane and passes `--repo-absent` and an explicit `--terminal`/`--intermediate` to artifact landing.

A terminal landing merges the recorded review objects, exactly as a plain `knit land` does, and then archives the bundle. `knit land --target <branch>` follows the same rule as a lane: it is an ad-hoc lane that sends every changed repository to the one branch. When that branch is intermediate, each repository's feature branch is merged into it and pushed while the reviews stay open; when it is terminal — every repository's configured base, or declared with `landing.targets.<branch>.terminal: true` — the recorded reviews are retargeted to it, merged there, and the bundle is archived. Once a landing run finishes, asking for a different destination — `knit land --lane <next>`, or a bare `knit land` for the recorded review bases — plans that destination instead of reporting the finished run; a failed or rolled-back run still has to be resumed or rolled back first. A bare request never applies a lane or target plan: pass the same `--lane`/`--target` to apply it, or regenerate with `knit land plan --force`. If pushing a lane branch fails, the local merge is undone so `knit land resume` fetches the branch's new tip, merges again and pushes.

A deployment runs when something it deploys changed. A bundle carries a project's whole default repository set, but a given landing usually touches a few of those repositories, and redeploying the rest is at best wasted time and at worst an unannounced restart of an application nobody changed. So a deployment watches a set of repositories and is planned only when the bundle recorded work in one of them — the same "did this bundle change it" answer the merge steps already use, so deploy scope and merge scope cannot drift apart.

By default a deployment watches the repository it deploys. `whenChanged` widens that, because a deployment does not always depend only on its own repository: an image that builds another repository's binary into itself has to redeploy when *that* repository changes, or it quietly ships a stale one. Write `"whenChanged": ["api", "api-client", "shared-tools"]` on the deployment and it runs when any of them changed. A literal `"*"` runs it on every landing, as in `landing.lanes.<name>.branches`. `whenChanged` is held to a shape that cannot silently mean nothing: the list must be non-empty and free of repeats, every id must name a repository of this project, and `"*"` must stand alone rather than sit beside named repositories. Ids are checked even when `"*"` is present, so a typo cannot ride along unvalidated. All of this is refused rather than ignored, because watching a repository that does not exist means never deploying, and a typo is exactly what that looks like. A push deployment reports only that its own repository's merge triggered it, so watching another repository is refused there outright — use `mode: "command"` for a deployment something else triggers. The deployments a plan leaves out are recorded in its `deploymentsSkipped`, with what each one watches, and printed under `Deployments not run:` — for the same reason lane absences are printed, so a step missing on purpose never reads like one lost to a bug. Skipping resolves against `needs`: a deployment nothing triggers is still planned when a deployment that *is* running depends on it, transitively, because `B needs A` means A has to run.

A planned deployment can also decline to re-run. `"cache": "unchanged"` on a command deployment — or any command step with a repository — makes apply compare the latest record of that step across the run files in `.knit/land-runs`, whatever the status of the run it sits in, choosing by start time among runs of the same project and environment. Reuse happens only when that latest record succeeded and its fingerprint matches: the fingerprint covers the step's id, repo, type, deployment mode, argv, environment values, working directory, checkout, `sourceRepos`, and the pinned source revisions it runs from — change any of them and the command runs again. A matching older record does not help once a newer one exists: a failed, recovered, or divergent latest record blocks reuse, so the most recent attempt is always the one that decides. On reuse the command does not run; downstream commands still receive the earlier command result. The run journal records the step's fingerprint and environment key, and the step's output carries `reused` provenance — the run, step, finish time and fingerprint it was taken from. Reuses can chain: a step that reused a result can itself be the latest record reused next time. The plan listing marks the step `cache=unchanged` so the reuse is visible before anything executes, and apply prints `unchanged since run ...; reused` when it hits; the opt-in requires a schema `0.2` plan. `knit land apply --no-cache` bypasses the lookup and executes every cached command fresh. Reuse needs only the run files: the pinned checkouts Knit removes when a run finishes, or that `knit clean --land-runs` removes, are not part of it. `whenChanged` decides whether a deployment is planned at all; `cache: "unchanged"` decides whether a planned one must run again.

A terminal landing has to carry everything the bundle changed. It archives the bundle and removes its worktrees, so a changed repository left out of it is work stranded on a branch nobody will land — while the forge says the feature shipped. Knit refuses to plan one that does not cover every changed repository, naming them and which fix applies: a missing review means `knit publish create`, and a repository the project's `merge.repoOrder` excludes under `includeUnlisted: false` means adding it to the order. Intermediate destinations are deliberately allowed to carry a subset; that is what `laneAbsent` records. The hosted path holds the same line: `knit land apply --from-artifact` refuses a terminal landing, declared or inferred, when a changed repository has no recorded review, naming it, exactly as the local plan does.

A plan describes the bundle as it was when the plan was generated, so it records `changedRepos` and each repository's `bundleHeads`. Committing more work makes that plan a description of the past: the new repository would never merge, and deployments would be scoped to a change set that no longer exists. A schema 0.2 plan also records the bundle and project it was made from (`bundleFingerprint`, `projectFingerprint`, `projectShape`). When the bundle has later commits or the project's landing configuration or repositories changed, `knit land` and `knit land apply` replace the destination's saved plan with a current one if nobody edited it — it still equals what `knit land` makes from the project it was made from, apart from its commit pins — and say so, naming the file. `knit land apply` refuses, before waiting, an edited plan and any stale plan named with `--plan` or checked with `--expected-plan-hash`; the refusal names the exact command that writes a current plan, `knit --bundle <bundle> land plan --force` with the plan's `--lane`, `--target` or `--out`, and edits made to the old plan must be made again. Legacy 0.1 plans, and `knit land resume`, refuse a plan whose pin no longer matches and tell you to regenerate it with `knit land plan --force`. `knit land update` moves feature heads on purpose, so it re-pins the plan it just prepared rather than invalidating it — update-then-land keeps working. Plans written before pinning existed carry no pin and are accepted unpinned. The same pins decide what a finished run means: asking for the destination that last succeeded — `knit land --lane staging` again after committing more work — plans the new work instead of reporting the old run, because a run whose plan no longer describes the bundle is history rather than an answer.

`knit land resume` finishes a landing exactly as `knit land apply` does. A resumed terminal run records the landed node, archives the bundle, removes generated worktrees, clears the workspace's active bundle and honours `--tag`/`auto-tag`; it takes the same `--keep-worktrees`, `--tag` and `--no-tag` flags for that reason. A run records the steps of the plan it started from, so `knit land resume` refuses a run whose plan was regenerated in between, naming the steps that were added or removed, and points at a fresh `knit land apply` instead. When a failed run still holds the bundle's hosted landing ownership for that destination, a fresh `knit land apply` after `knit land plan --force` continues that run with the plan it started from, and says so, instead of starting a run the execution authority would refuse. `knit land` and `knit land resume` skip a run file they cannot read, with a warning that names it.

`landing.targets` remains the branch-keyed deployment mechanism for raw/common targets. `knit land --target staging` selects `landing.targets.staging.deployments` for the whole landing; without `--target` or `--lane`, recorded per-repo review bases select matching targets and mixed bases can select more than one. A target can declare multiple repo deployments; repo-scoped entries are included only for reviews landing into that target. Target deployment ids must be unique across targets that can be selected together.

The top-level `landing.deployments` list remains the backward-compatible configured-base lane. It runs for deploy-only plans and when every review targets its repo's configured project base and no matching branch-keyed target overrides it. An undeclared alternate branch receives no automatic deployment steps; the generated plan calls that out so the operator can declare `landing.targets.<branch>` or add an explicit step to that bundle's editable plan. Command deployments run without a shell unless the command explicitly invokes one, stream their output live while retaining only a bounded tail in the run artifact, and time out after `timeoutSeconds` (30 minutes by default). A deployment checkout uses a managed `.knit/land-worktrees/<bundle>/<repo>/<branch>/` checkout so the feature worktree is not switched away from its Knit branch. `update: "pull"` and `update: "fetch"` both refresh the managed checkout from the configured remote branch before running the command.

Artifact-mode branch merging is implemented for GitHub only today; GitLab, Forgejo and Bitbucket refuse it by name and point at landing the lane from a workspace, which merges in a local checkout instead. Everything else about artifact landing is provider-neutral. Compatible remotes can use either the raw `knit land --target <branch> apply --from-artifact ...` contract or a named lane. For artifact landing, the trusted host resolves the lane from its project metadata and supplies one `--repo-target <repo>=<branch>` per publication alongside `--lane`; Knit rejects incomplete maps. The host also owns the lane's lifecycle answer: `--terminal` or `--intermediate` states whether the landing finishes the bundle, and without either flag Knit falls back to the same configured-base rule using the artifact's recorded bases. The Knit artifact command itself remains command-deployment-free because it has no trusted project checkout. A host such as Svartal may preflight and execute the selected lane's commands after the merge when its landing machine has explicitly configured trusted repository roots.

Default project repos are included by `knit bundle`; observed repos are available by id but are not branched or tracked until added explicitly. Before recording any selected repo, Knit fetches its configured `origin/<baseBranch>`, snapshots the exact fetched commit in `baseSha`, and creates the feature branch from that commit. Source checkouts are not switched or moved, and dirty source files do not affect the snapshot. Base fetches are an all-or-nothing preflight: if any selected remote base cannot be fetched, no repos or feature branches are recorded.

```sh
knit bundle "venue capacity"
knit bundle add docs
```

Bundles are the branch-like feature units. The same source repo can appear in many bundles at once. Knit creates separate feature branches and generated worktrees, for example `.knit/worktrees/fix-a/backend` and `.knit/worktrees/fix-b/backend`.

Use `knit bundle "<title>" --cd` to create the bundle from the current workspace project's default repos and immediately start your shell in `.knit/worktrees/<bundle>`. That bundle worktree root gets its own `AGENTS.md` with bundle-wide guidance. Pass `--project` when you want a project other than the current one, pass `--repo` only when you want to limit which repos are included, and pass a `--cd` value such as `--cd backend` only when you want a specific repo checkout instead.

Without a title, `knit bundle --cd [<repo>]` enters the resolved existing bundle instead of creating one: the same shell starts in `.knit/worktrees/<bundle>` (or the named repo checkout), using the normal bundle context resolution — explicit `--bundle`, `KNIT_BUNDLE`, worktree cwd, then the workspace fallback — without switching anything. A missing or unmaterialized worktree is an error pointing at `knit bundle worktree` (or `knit bundle restore` for archived bundles); no branches or worktrees are created.

For parallel agent work, move each agent into the generated checkout it owns, such as `.knit/worktrees/fix-a/backend`. Commands run from inside a generated checkout resolve that checkout's bundle from the path, independent of the shared workspace fallback.

For coding agents in the source workspace, "move into the checkout" means each shell/tool call must actually run with that checkout as its cwd/workdir. A narrated `cd`, or a `cd` from a previous non-persistent shell command, is not enough. If this agent is working on one feature, open the generated worktree folder and keep tool calls rooted there. If several agents or features are active, open a separate folder or agent rooted at each new worktree. From the source workspace, use explicit `--bundle <bundle>` on bundle-scoped Knit commands for the feature being changed:

```sh
knit --bundle fix-a status
knit --bundle fix-a add
knit --bundle fix-a commit --all -m "Describe the feature change"
knit --bundle fix-a push --set-upstream
```

`commit --all` stages and commits every changed checkout of the bundle. When several agents share one bundle, name the repos you worked in (`knit --bundle fix-a commit --all -m "…" backend`), or run `--dry-run` first to see what it would take.

Do not use bare `knit switch <bundle>` from the workspace root to recover context. Root-level switching requires `--workspace` so changing the shared fallback is always deliberate.

Creating a bundle makes it the shared fallback only when it is the only open bundle in the workspace, so a single user can run `knit bundle "<title>"` and then `knit status` or `knit bundle add <repo>` from the root. When other bundles are open, another session may be relying on the fallback, so creation leaves it as it was: it prints `Bundle: <path>` instead of `Active bundle: <path>`, followed by a `Workspace fallback:` line naming the open bundles. Reach the new bundle from `.knit/worktrees/<bundle>/`, with `knit --bundle <bundle> ...`, or make it the fallback with `knit switch <bundle> --workspace`.

When more than one open bundle exists, Knit refuses source-root status and mutating commands that would use the shared workspace fallback. Use `knit --bundle <bundle> ...` from the source workspace or run the command from the intended worktree.

When two feature bundles need to be made compatible before either one lands, start an ordinary bundle with the union of their repos and merge both in:

```sh
knit bundle "x y compat" --repo backend --repo frontend
knit merge feature-x --into x-y-compat
knit merge feature-y --into x-y-compat --manual
```

To select only part of an existing bundle for a separate publishing unit, start a fresh bundle and cherry-pick the commits worth keeping:

```sh
knit bundle "feature x clean follow-up" --repo backend
knit cherrypick --from feature-x HEAD~1
```

`knit cherrypick` records the resulting destination commits as observed git movement.

`knit bundle add` accepts one or more repo paths or project repo ids. It resolves and fetches all inputs before writing the bundle, then stores each absolute git repo path, repo id, origin remote when available, inferred base branch, exact base SHA, and checkout mode. By default it creates the `knit/<bundle-id>` branch and a generated worktree for each tracked repo. Use `--no-worktree` for metadata-only registration. It refuses repos already tracked in the bundle so an add cannot silently rewrite a live baseline.

Generated worktrees get local `AGENTS.md` guidance by default: one bundle-wide guide at `.knit/worktrees/<bundle>/AGENTS.md`, the parent directory of every repo checkout. Knit never writes `AGENTS.md` inside a repo checkout — a repo that tracks its own `AGENTS.md` would commit the bundle-specific section and conflict on every publish. The bundle guide assumes the agent opened the generated worktree folder directly, so its examples rely on cwd and do not include `--bundle`.

Use `knit agents [project]` to refresh both generated sections in the workspace root `AGENTS.md`: the workspace tutorial plus project-specific guidance from the selected or active project JSON. This direct refresh avoids creating or overwriting a bundle merely to update documentation. `knit bundle "<title>" --agents`, `knit project agents [name]`, and `knit init <name> --agents` remain narrower workflow-integrated doors. If `AGENTS.md` already exists, Knit preserves the rest of the file and appends or refreshes only its managed sections.

Use `knit bundle "<title>" --in-place` or `knit bundle add <repo> --in-place` to make Knit operate directly in the original repo checkout instead of creating `.knit/worktrees/<bundle>/<repo>`. Knit will create or check out the `knit/<bundle-id>` branch in that repo. The original checkout must be clean before Knit switches branches. Later mutating commands refuse to operate if the in-place repo is no longer on the expected feature branch.

Base inference first uses cached `origin/HEAD`, then best-effort live remote default metadata. Without either, a clean current branch that tracks its same-named origin branch is preferred; Knit uses `main` or `master` only when the choice is unambiguous, and otherwise requires `--base`. This supports repositories whose real base is named `stable` without relying on a host-specific CLI.

Use `knit project set-base <repo-id> <branch>` to change only a project repo's configured base. Knit validates the branch from a fresh origin ref when available, then cached origin or local refs; it preserves the repo's path, checkout mode, and default/observed status. Existing bundles remain pinned to their recorded `baseBranch` and `baseSha` because rewriting those values would change their diff and review target. The command lists affected open bundles and the safe remove-with-`--delete-branch`/add workflow for untouched feature checkouts.

Fresh remote bases are the default. `--offline` skips network access and prefers a cached `origin/<base>` before falling back to the local base; `--from-local-base` deliberately snapshots the local base branch.

`knit bundle worktree` is still available as an idempotent repair/rerun command. It creates missing `knit/<bundle-id>` branches and worktrees under `.knit/worktrees/<bundle-id>/<repo-id>`. Existing branches or worktrees are reported and reused where possible.

`knit bundle` shows the resolved bundle. `knit bundle path`, `print`, and `validate` inspect the existing `.bundle.json` / `ChangeGroup` artifact. They do not produce a separate review object:

```sh
knit bundle
knit bundle path
knit bundle print
knit bundle validate
```

Gloss should read this bundle and inspect the referenced repos, branches, and SHAs directly.

`knit bundle archive <bundle>` marks a bundle done. It appends a `feature.archived` node (with an optional `--reason`), removes the bundle's generated worktrees, and preserves local feature branches and the JSON artifact:

```sh
knit bundle archive feature-x --reason "merged"
knit bundle archive feature-x --keep-worktrees   # ledger/state change only
knit bundle restore feature-x                    # reopen; `knit bundle worktree` rematerializes checkouts
```

Archiving refuses to discard dirty generated worktrees unless `--force` is passed.

`knit bundle delete <bundle> --force` moves the bundle JSON artifact to `.knit/deleted/bundles/` and clears the active bundle if needed. By default it preserves git state. With push-sync remotes configured, it also archives the bundle's record on each sync remote so hosted dashboards stop counting the deleted work as open; that mirror is best-effort (offline deletes warn and continue) and a later `knit bundle prune --apply --remote-bundles` catches anything it missed. Add `--worktrees` to remove Knit-generated worktrees for that bundle before moving the artifact. Add `--branches` to delete the local `knit/<bundle>` feature branches after those generated worktrees are removed:

```sh
knit bundle delete documentation-quick-wins --force
knit bundle delete documentation-quick-wins --force --worktrees
knit bundle delete documentation-quick-wins --force --worktrees --branches
knit bundle delete documentation-quick-wins --force --worktrees --branches --force-branches
knit bundle delete documentation-quick-wins --force --worktrees --branches --force-branches --remote-branches
```

`--branches` uses `git branch -d`, so it refuses to delete branches with unmerged commits. `--force-branches` uses `git branch -D`. Knit only deletes local feature branches recorded by the bundle unless `--remote-branches` is also passed, which deletes the matching recorded feature branches from `origin` and removes local `origin/<branch>` tracking refs when present.

`knit bundle prune` scans workspace bundles and lists dead-work candidates: clean bundles with no recorded open PRs. Existing PR records are refreshed from GitHub before deciding, missing PR records are allowed, and dirty generated checkouts keep the bundle alive. Add `--no-refresh` for a cached/offline scan. Every scan also reports orphaned `.knit/worktrees/<bundle>` directories that no longer have bundle artifacts, and finished (landed/archived) bundles whose generated checkouts are still on disk — archived with `--keep-worktrees`, or left behind by an interrupted cleanup; add `--worktrees` to make clean orphan directories removable and those finished bundles' checkouts cleanable on `--apply` (their artifacts stay as history). Pass `--force` (included in `--all`) to discard uncommitted work and remove dirty orphan worktree dirs too. `--all` is a cleanup preset for generated worktrees, local feature branches, forced local branch deletion, matching `origin` branches, and matching remote bundle records:

```sh
knit bundle prune
knit bundle prune --no-refresh
knit bundle prune --apply
knit bundle prune --apply --all
knit bundle prune --apply --delete --worktrees --branches
```

On `--apply`, dead bundles are **archived, not deleted**: finished work — a bundle whose PRs all merged, even outside `knit land` — becomes history, exactly like `knit bundle archive`. The archive node records why the bundle was dead (for example "recorded PRs are merged"), generated worktrees are removed, local feature branches are preserved, and with push-sync remotes configured the terminal state is pushed so hosted dashboards flip together with the local ledger. This is what keeps the remote from accumulating bundles that read "open" after their work merged. The explicit `--branches`/`--remote-branches` cleanups still apply in either mode. Pass `--delete` to discard the artifacts to `.knit/deleted/bundles/` instead of archiving them.

Landed and archived bundles are finished work, not dead work: their artifacts are the audit record of what shipped, so prune keeps them (and says how many it kept) unless `--archived` opts them into the scan. `--archived` requires `--delete` because pruning finished bundles discards history artifacts. `--all` deliberately implies neither.

A bundle whose only uncommitted work is untracked files is otherwise dead work, so prune does not touch it by default; instead it lists it under "Blocked by untracked files". Pass `--untracked` to treat those bundles as dead-work candidates — the untracked files are discarded with the generated checkout on `--apply`. Bundles with tracked, uncommitted changes are still preserved even with `--untracked`.

`--report` prints every scanned bundle and why it is prunable or kept (open PRs, merged PRs, tracked changes, or untracked-only files), not just the deletable candidates:

```sh
knit bundle prune --report
knit bundle prune --untracked
knit bundle prune --apply --untracked --worktrees
```

Remote bundle cleanup archives matching remote bundle records — it never deletes them, because a record whose local artifact is gone is often the last remaining trace of shipped work. Archiving rides the everyday `bundle:push` scope. True remote deletion stays an explicit decision via `knit bundle prune --apply --delete --remote-bundles`, which requires a `bundle:delete` token.

With `--remote-bundles`, prune also detects **remote orphans**: bundle records that exist on the sync remote but have no local artifact and are dead work — their artifact sits in the local `.knit/deleted/bundles/` quarantine (a locally deleted bundle is dead even with no recorded PRs), or every recorded PR is merged or closed. Without this, a delete that could not reach the remote (offline, or made before delete-time archiving existed) would leave its record behind forever, and no later prune could reach it through the local bundle scan. These are listed under "Remote orphan bundle candidates" and archived on `--apply`; records already archived on the remote are skipped. Live PR state is refreshed from the host by URL during detection (the synced artifact can be stale), falling back to the recorded state when the lookup fails. Prune is also best-effort: an unreadable bundle file, a failed PR lookup, or an unverifiable checkout is reported as a warning and skipped (the bundle is kept to be safe) instead of aborting the whole scan.

So the common cleanup distinction is:

```sh
knit bundle archive documentation-quick-wins --reason "merged"              # remove worktrees, keep branches
knit bundle delete documentation-quick-wins --force --worktrees --branches  # discard everything local
```

`knit clean` removes only Knit-generated local state after an explicit target flag. It never deletes source repos or git branches:

```sh
knit clean --plans
knit clean --worktrees
knit clean --archived --worktrees
knit clean --archived --worktrees --leftovers
knit clean --merge-worktrees
knit clean --land-runs
knit clean --all
```

`--plans` removes `.knit/revert-plans`. `--worktrees` removes generated worktrees for the resolved bundle with `git worktree remove` and clears their recorded `worktreePath`; in-place checkouts are preserved. `--archived --worktrees` sweeps finished bundles, including archived bundles kept with `--keep-worktrees` and landed bundles whose cleanup was interrupted; one bundle's dirty checkout is reported without stopping the others. `--merge-worktrees` removes clean branch-target merge worktrees for succeeded or aborted merge runs. `--land-runs` removes the pinned checkouts of finished landing runs (see below). `--all` covers every target except `--archived`. Use `--force` to pass `--force` to `git worktree remove` for dirty generated worktrees.

Every worktree removal also prunes the source repo's worktree list (`git worktree prune`), including when the checkout was already deleted by hand, so stale registrations never pile up or keep a feature branch "checked out". After the tracked repos are handled, anything else left under `.knit/worktrees/<bundle>/` is swept too: a leftover checkout for a repo the bundle no longer tracks is removed like any generated worktree, while stray files (notes, screenshots, a bundle created with `--no-worktree` that was written into by hand) are preserved with a warning unless `--force` discards them. This applies to every path that removes a bundle's worktrees: `knit clean`, `knit bundle archive`, `knit bundle prune --apply`, and a terminal `knit land apply`.

`knit clean --archived --worktrees` treats directories that are not git checkouts separately, under every bundle that is no longer open (finished, or whose artifact was deleted): a recorded checkout that lost its `.git`, stray files, the output a dev server left. Git cannot say whether their files are still needed, so each is listed with its file count and size, and only empty ones are removed; `--force` does not discard them. `knit clean --archived --worktrees --leftovers` removes them. It removes only directories that are not git checkouts and belong to finished or deleted bundles; real checkouts, clean or dirty, are never touched. Bundle folders under `.knit/worktrees/` left empty are removed too.

A process still writing into a checkout while it is removed — a dev server, a file watcher — can recreate files after `git worktree remove` has checked the checkout is clean and started deleting it. Git then drops the `.git` link and its own record of the worktree but reports `Directory not empty` and leaves part of the tree behind. Knit finishes that removal: when git no longer lists the path as a worktree and it holds no repository of its own, Knit deletes the rest, retrying briefly while the writer settles. If the writer keeps going, the landing or archive reports it; stop the process and run `knit clean --archived --worktrees --leftovers`. A later run cannot tell such a directory from one that lost its `.git` some other way, so it is kept and listed as above until `--leftovers` removes it.

Landing command steps run in detached checkouts pinned to immutable revisions under `.knit/land-runs/<run>.run.checkouts/<hash>/`, each registered as a worktree of its source repository. The run receipt records every pinned revision, and resume or recovery recreates a missing checkout from it, so the checkouts are disposable. When a run ends, Knit removes its checkouts with `git worktree remove` (never `--force`) if it succeeded or its recovery restored everything. A failed run keeps its checkouts so the failure can be debugged and resumed as it was, until a newer run of the same bundle replaces it, its bundle is archived or closed, or three days pass without activity; each landing run also removes those leftovers for its own project. Paused runs and runs left `running` by an interruption keep theirs until they are replaced. `knit clean --land-runs` removes the leftovers of every project and keeps checkouts of runs that can still resume; a checkout holding untracked build output is kept and named, and `--force` discards it. `knit doctor` lists leftover checkouts.

`knit add` stages file changes inside tracked checkouts, like `git add`. With no arguments, it runs `git add -A` in every tracked checkout, including untracked files. You can limit it by repo or path:

```sh
knit add
knit add backend
knit add backend app.txt
knit add --repo frontend src/App.tsx
knit add --intent-to-add frontend new-file.ts
```

`knit add` is the staging command (the standalone `knit stage` alias was removed in the CLI cleanup).

`knit status` shows the resolved bundle source, ordinary git status, checkout mode, wrong-branch warnings for in-place repos, and unrecorded commits when a tracked branch moved outside Knit. `knit status --json` prints the same facts as one document — bundle, resolution source, state, one entry per repo, and the recorded review count — for a program that drives Knit. `knit status` stays offline: once reviews are recorded it shows each one's last recorded mergeability and verdict with the age of that record, and its `Next:` line sends you to `knit land update --push <repo>` for a recorded conflict and to `knit publish status --live` when a review's state is unknown or more than an hour old, instead of suggesting `knit land`. `knit bundle list --json` does the same for the bundle list, and gives each bundle's artifact path so a host can read the full record itself. Both are contracts: they change only deliberately. See [docs/harness.md](harness.md).

Run at the workspace base — the workspace root or a source checkout, anywhere outside `.knit/` — `knit status` ends with `Source checkouts behind their base:` when an active-project source checkout lacks commits that its cached `origin/<base>` has. Landing merges through reviews and managed checkouts and never moves these checkouts — Knit does not change a working copy it does not own, the same rule `knit merge` follows when it leaves a checked-out branch alone — so they fall behind as work lands, and code read there is old. Each line names the repository, the branch the checkout is on, how many commits it is behind "as of the last fetch", and what brings it up to date: `knit pull --current` for a clean checkout on its base, commit or stash first when it has uncommitted changes, `knit pull --current --rebase` when it has commits of its own, and switching it to the base first when it is on another branch or a detached HEAD, which Knit never does for you. The lines are printed after the bundle status, or before the error when no single bundle resolves (for example with several open bundles), and go to stderr with `--json`, which leaves the JSON document unchanged. Nothing is fetched: the count is only as fresh as the last fetch of `origin/<base>`, and `knit pull --current` fetches it. Checkouts with every commit of `origin/<base>`, and in-place checkouts on their bundle branch, are not listed.

`knit diff` prints the resolved bundle and source, then shows cross-repo diffs against each repo's recorded `baseSha`. It follows `git diff`: committed, staged, and unstaged tracked-file changes are shown, while untracked files are not shown until they are added to the index. Use `knit status` or `knit git status --short` to see untracked files. Use `--stat` for a compact summary, or pass repo ids/paths to limit the output:

```sh
knit diff
knit diff --stat
knit diff backend
knit diff --stat ../backend
```

`knit --bundle <bundle> diff` is also the one command for what a past bundle changed. For an archived bundle, and for any repository whose bundle checkout is gone (for example after a landing removed the worktrees), Knit reads the committed change from the source repository's object store instead of a checkout: it diffs the recorded `baseSha` against the bundle's last commit (`git diff <baseSha>...<head>`), where the head is the local feature branch while it exists, and otherwise the last commit the bundle recorded, so a squash-landed bundle whose branch was deleted still shows its change while its commits remain in the local object store. The `checkout:` line says which commit was read and from where. It reads only local Git objects and never fetches; when a commit is missing, it says so for that repository and prints the `git fetch` command that would bring it back. `--stat` and repo selectors work the same way:

```sh
knit --bundle feature-a diff --stat
knit --bundle feature-a diff backend
```

Use `knit --bundle <bundle> show <group>` for one commit group, and `knit log --all --scope activity --grep <text>` to find the bundle.

Use `--published` to compare each selected repository's current published PR/MR head with its local bundle checkout:

```sh
knit diff --published
knit diff --published --stat
knit diff --published backend
knit diff --published --stat ../backend
knit --bundle feature-a diff --published backend
```

The direction is **published → local**: deletions (`-`) belong to the published version; additions (`+`) belong to the local version. This compares the two endpoint trees, not their merge base, so it also works after squashing, rebasing, or cleaning up local Knit history. The local side includes committed, staged, and unstaged tracked-file changes, with the same untracked-file behavior as ordinary `knit diff`.

For each selected repository, Knit resolves the recorded review's live head through its forge, fetches that exact commit, and prints the repository, review URL, full published SHA, and local HEAD. Fork contributions can have an upstream fetch URL and a contributor fork push URL. A missing publication, unavailable published head, or missing checkout is an error; Knit never substitutes the bundle base. This is inspection only: it does not push, publish, edit reviews, switch branches, change the index or working tree, or rewrite bundle/history metadata. Without `--published`, the existing bundle-base comparison is unchanged.

`knit fetch` updates remote refs and local object availability without merging, rebasing, moving checkouts, or changing bundle state. It is the safer way to give Knit and Gloss fresher git history:

```sh
knit fetch
knit fetch backend
knit fetch --mode all
knit fetch --mode git
knit fetch --mode knit
```

`knit pull` is context-aware. With no target flags:

- **At the workspace base** (the shared workspace fallback, e.g. several open bundles and no specific one resolved) it updates *everything*: every active-project repo's source checkout plus every open bundle, and prints a per-target report instead of refusing.
- **For a specific resolved bundle** (inside a worktree, `--bundle <id>`, `KNIT_BUNDLE`, or a single-bundle workspace) it pulls that bundle's tracked repos and then its remote artifact, as before.

Target flags drive the aggregate, best-effort report directly and may be combined:

- `--base` fetches each configured `origin/<baseBranch>` and safely fast-forwards the matching local base branch without switching the source checkout. A checked-out dirty base, local-only commits, or divergence is reported as a failure and makes the command exit nonzero.
- `--current` updates each active-project repo's *source checkout* on its current branch with `git pull --ff-only`. The old hidden `--main` spelling remains as a compatibility alias. It is the command `knit status` and `knit workspace status` name for a source checkout that is behind its base: `knit workspace status` adds a `stale:` line under each such repository, worded as in `knit status` at the workspace base.
- `--bundles` updates every open bundle's feature checkouts from its remote artifact.

Aggregate pulls run in parallel — git work on the same source repo is serialized, distinct repos run concurrently — and report every target instead of stopping at the first problem. Current-checkout and bundle targets remain best-effort. Explicit `--base` is a preparation gate, so any failed base update makes the command exit nonzero after printing the full report. The remote artifact side is tolerant: Knit walks the configured sync remotes in order and uses the first one that responds, reporting and skipping each unreachable remote. When no remote answers, the pull says so and the git work still runs — an offline sync remote never blocks updating checkouts. An explicit `--remote <name>` still fails hard, because you named the remote you wanted.

```sh
knit workspace status     # show current checkout, configured base, cached origin divergence, dirt, stale source checkouts, open bundles, and reviews whose base is not origin/<base>
knit pull                 # at the base: current source checkouts + every open bundle, reported
knit pull --base          # fetch and fast-forward configured stable/base branches
knit pull --current       # update source checkouts' current branches (fast-forward only)
knit pull --bundles       # fast-forward every open bundle's checkouts from the sync remote
knit pull --base --current --bundles
knit pull backend         # single-bundle: pull a specific tracked repo's base checkout
knit pull --rebase frontend
```

The aggregate pulls (`--base`, `--current`, `--bundles` and a bare `knit pull` at the base) print each repository or bundle as it finishes, finish every other one when one fails, and then exit non-zero with a last line saying how many could not be updated. Single-bundle pulls still default to the original repo path on the recorded base branch with `git pull --ff-only`, leaving the recorded `baseSha` on the base the feature branch contains (`knit rebase` or `knit land update` brings the new base in), and refuse on uncommitted changes unless `--force` (use `--rebase` for `git pull --rebase`). Use `knit pull --feature` to pull the tracked Knit feature checkout instead. It fetches the feature branch from the remote `knit push` sends it to (the fork in a fork setup, otherwise `origin`) and fast-forwards onto it, or rebases with `--rebase`, so it does not depend on the branch's upstream configuration; when the branch is not on that remote yet it says so and exits 0. Feature pulls are recorded as `git.observed` nodes when the feature branch head moves.

`knit push` is the branch-only path: it pushes tracked feature branches to `origin` and nothing else — no PRs, no GitHub metadata, no bundle state change. For the review path, go straight from `knit commit` to `knit publish create`, which pushes the branches itself. Selected repo pushes run in parallel, at most `KNIT_GIT_JOBS` (default 8) at a time; bundle artifact and history sync wait until every Git push succeeds. By default it pushes the current feature branch to `origin/<branch>` without setting upstream; use `--set-upstream` when you want git's upstream tracking configured:

```sh
knit push
knit push backend
knit push --all
knit push --set-upstream frontend
```

Each `git push` is bounded: it is killed after `KNIT_GIT_NETWORK_TIMEOUT` seconds (default 300), so a stalled connection cannot hold the command open, and a push that lost its connection is retried up to three times. A push the remote answered — rejected, non-fast-forward, stale lease, refused credentials — fails immediately, because repeating it only earns the same answer. Repos that fail are listed at the end and the command exits non-zero; the run keeps going for the other repos, and re-running pushes only what is still missing.

Fan-out limits and retries are tunable through the environment: `KNIT_GIT_JOBS` (concurrent git commands that talk to a remote — push, fetch, pull, ls-remote — default 8), `KNIT_FORGE_JOBS` (concurrent forge calls, default 4), `KNIT_LOCAL_JOBS` (concurrent local git work per repository — status reads, staging, commits and their hooks, worktree checkouts — default the machine's available parallelism, at most 8), `KNIT_GIT_NETWORK_TIMEOUT` (seconds per git command that talks to a remote — fetch, pull, push, ls-remote, remote update — default 300; clones get twelve times as long; the older name `KNIT_GIT_PUSH_TIMEOUT` still works; these commands never prompt for credentials), `KNIT_FORGE_CLI_TIMEOUT` (seconds per `gh`, `glab` or `tea` call, default 120, 600 for merges; a call past it is stopped, and when it was a write, running the same knit command again picks up what the host made instead of repeating it), and `KNIT_RETRY_BASE_MS` (backoff step, default 1000). Each must be a positive whole number; a value that is not is an error rather than a silently ignored setting.

`knit publish` publishes tracked feature branches to a code host. Knit is host-independent: it detects each repo's host from its git remote. GitHub uses `gh`, GitLab uses `glab`, Codeberg/Forgejo uses `tea` plus REST for richer metadata, and Bitbucket Cloud uses its REST API. Unrecognized remotes retain the historical GitHub fallback.

```sh
knit publish create
knit publish create --draft
knit publish create backend
knit publish create --target release
knit publish create --lane staging
knit publish create --no-sync
knit publish create --no-remote
knit publish sync
knit publish status
```

`knit publish create` auto-detects each repo's host (GitHub, GitLab, Forgejo/Codeberg, or Bitbucket) and publishes to all of them. Pass `--provider <id>` (or the `--github` shorthand) to restrict a run to repos on a single host. `knit request` is an alias for `knit publish`.

`--draft` creates every selected repo's review object as a draft. To draft only some repos, set `publish.draft` on those repos in the project JSON — `knit project set-draft <repo-id>` writes it, and `knit project set-draft <repo-id> false` removes it:

```json
"repos": [
  { "id": "frontend", "path": "../frontend", "baseBranch": "main", "publish": { "draft": true } }
]
```

With no other publishing policy, `knit publish create` opens `frontend` as a draft and other repos ready for review, in the same run. A project without publishing settings keeps the previous title, body, and ready-for-review defaults. Creation settings do not silently retitle or change the draft state of an existing review.

A project can also define a top-level publishing policy. The same optional `publish` object on a bundle overrides the project:

```json
"publish": {
  "draft": "dependents",
  "title": "commit-group",
  "body": {
    "file": "PR-{repo}.md",
    "fallback": "upstream-template"
  },
  "repos": {
    "library": { "draft": false, "title": "Add the shared API" },
    "consumer": { "bodyFile": "consumer-review.md" }
  }
}
```

`draft` accepts `"none"`, `"all"`, `"dependents"`, or an array of repository IDs. Dependency-based drafts use declared library/consumer relationships in `landing.dependencies` and Cargo git dependencies or patches targeting another bundle repository's feature branch, including its fork URL. A consumer blocked by an unmerged dependency, or a configured release awaiting acknowledgement, opens as a draft with a `Blocked on` review link. Independent repositories and libraries remain ready unless another setting overrides them.

`title` selects `"commit-group"` (the head commit group's message), `"bundle-title"`, or `"file"` (a leading `Title: ...` line in the body file). A per-repository title is literal text and takes precedence over the selected strategy. Body paths are relative to `.knit/worktrees/<bundle>/`; `{repo}` expands to the repository ID. The `Title:` line is removed from the description. A missing body file falls back to the target repository's pull-request template when requested, then to Knit's normal body. Without a flag or policy body, `PR-<repo>.md` in the bundle worktree root is that repository's body, else `PR.md` is every repository's body, and its leading `Title:` line is the title.

`knit publish sync` resolves titles and bodies the same way and applies them to open reviews when their source changed since Knit last applied it, keeping the managed block. Each publication records what Knit applied under `applied` (`title`, `bodySha256`), so editing `PR-<repo>.md` and running `knit publish sync` updates the review, while a title or description edited on the host stays until its source changes. Generated default titles are never re-applied. `--from-artifact` sync refreshes only the managed block.

Precedence is CLI overrides, bundle policy, project per-repository policy, project-wide policy, then built-in defaults. The existing project repo's `publish.draft` remains a per-repository default, below an explicit `publish.repos.<id>.draft` value. Project push/pull carries the policy and its removal. Push from a scoped clone preserves the remote's whole-project policy; change shared publishing defaults from a whole-project clone.

```sh
knit publish create --dry-run
knit publish create --ready library --draft-repo consumer
knit publish create --title 'library=Add the shared API' --body-file consumer=consumer-review.md
```

`--ready`, `--draft-repo`, `--title`, and `--body-file` accept repeated per-repository overrides. `--draft` still drafts every selected repository. `--dry-run` shows the target repository/base, source branch, draft decision and reason, title, and body source without pushing branches, creating reviews, or syncing bundle artifacts. Review the preview before publishing with the same options and without `--dry-run`.

Before a branch push, including branch uploads required by artifact sync, Knit checks outgoing feature commits against the checkout's `user.name` and `user.email`. Before creating reviews it also checks the feature commits already present on the remote branch. Commits outside the feature's base are considered; unrelated upstream history is excluded. A mismatch lists the offending commits and stops before any selected branch is pushed. Use `--allow-foreign-author` only when publishing those authors is deliberate. When `commit.gpgsign` is true, unsigned commits are refused even with that author override.

Commits Knit creates (`commit` and `squash`) use the Git-config identity. Injected `GIT_AUTHOR_NAME` and `GIT_AUTHOR_EMAIL` are ignored for these commits, with one warning per process. Rebase and cherry-pick preserve each commit's original author.

Commands that author new commits require `user.name` and `user.email` in git config for every repository they will commit in, and check this before they create the first commit: `knit commit` (and the checkpoint commit of `knit handoff out`), `knit squash`, the merge commits of `knit merge` and `knit land update`, the `merge_branch` steps of `knit land apply`, and the revert commits of `knit revert --apply`. Without both keys git would make up an identity from the operating-system user and the computer's host name, so these commands stop instead and name each repository that lacks them. A missing key in `knit push` and `knit publish create` reads `Configure user.name and user.email in git config before creating or pushing commits`, naming whichever keys are missing.

`knit publish create` pushes the selected feature branches and sets each one's upstream to the remote it pushed to (so plain `git pull` in the checkout works afterwards), creates or adopts their review objects, records publication metadata, and updates the managed cross-repo links. Publishing runs at most `KNIT_FORGE_JOBS` (default 4) repositories at a time. Transient forge failures are retried; a repository's failure does not stop the others, and the command reports failures with a nonzero exit status. With `--from-artifact`, the output artifact (`--out`, or stdout) is written with every review that was created before the command fails, so re-running the same command with `--from-artifact` set to that output retries only the repositories that failed.

When the configured sync remote reports a canonical web URL for the bundle, the managed section starts with `## Knit Bundle`, followed immediately by a generic `[View bundle](URL)` link. This section moves to the top of the PR description, ahead of any author prose. The CLI never derives that URL itself: it records the server-reported value under `syncTargets[].webUrl` (retained across pushes to a server that stops reporting it, dropped when the hosted identity changes) and omits the link entirely when no usable URL is known. Authors' text outside the managed block is preserved until its body file changes; repeated syncs replace the link cleanly without duplicates.

### Create contribution forks

```sh
knit init contributions upstream-org/library web=https://github.com/upstream-org/website.git
knit project add tools https://github.com/upstream-org/tools
knit project add website https://github.com/upstream-org/website --fork --owner contributor-org --observe
knit fork library                  # an already registered source checkout
knit fork --dry-run                # preview every project repository
knit fork --json                   # machine-readable per-repository results
```

`knit init <name> [<repo>...]` creates a project and clones its repositories into
the workspace. Each reference is `owner/name` (expanded to
`https://github.com/owner/name.git`), a clone URL, or `id=<owner/name or URL>`.
Without `id=`, the repository name becomes its ID; IDs are slugified just like
other project repository IDs. All references and duplicate IDs are checked
before creating anything. Clones run in parallel, then repositories are added
and their permissions checked in argument order. A failure does not stop the
remaining repositories; the command exits nonzero. Without repository arguments,
`knit init <name>` creates the same empty project as before.

`knit project add <repo-id> <path-or-url>` accepts a local checkout or a remote
URL. A URL is cloned into `<workspace-root>/<repo-id>` with `--filter=blob:none`;
an existing directory there is reused only when it is a clone of the same
repository. `init` uses the same clone behavior.

Both commands accept these contribution modes:

- Automatic (the default for URL inputs): Knit asks GitHub whether you can push
  to the upstream repository. If you can, it keeps the direct clone and prints
  `<id>: direct (you can push)`. Otherwise it creates or reuses your fork and
  prints `<id>: via fork <owner>/<name>`.
- `--fork`: create or reuse a fork even when you can push upstream.
- `--no-fork`: keep the direct clone without making forge API calls. Local paths
  passed to `project add` use this mode by default; `--fork` also works on them.

`--fork` and `--no-fork` conflict. `--owner <org>` selects the fork owner in
automatic or forced fork mode and cannot be combined with `--no-fork`.
Automatic permission checks currently support `github.com` only. If credentials
or permission information are unavailable, or the forge is unsupported, that
repository fails with guidance to sign in using `knit auth` or pass `--fork` or
`--no-fork`. Its clone remains registered in the project.

`knit fork` works on the active project's source checkouts, every repository
when no IDs are given. It creates your GitHub fork, or reuses the one you
already have (renamed forks included), waits until GitHub has created it, and
checks that its parent is the upstream repository. It then sets origin's push
URL to the fork, over the same transport (HTTPS or SSH) as origin's fetch URL.
The fetch URL stays upstream, so bases and updates keep coming from upstream,
while `knit push` and `knit publish create` send branches to the fork and open
reviews upstream. Linked bundle worktrees share this configuration.

Forks are public, so Knit names the owner before creating the first one.
`--owner <org>` forks into an organization. An existing push URL for the same
fork is kept; a different one is replaced only with `--force`, and only when
it is set in the repository's own Git config. Several push URLs are refused.
`--dry-run` reads from GitHub but creates nothing and changes no Git config.
A repository that fails does not stop the others; the exit status is then
nonzero. Fork creation supports `github.com` only for now. Knit never pushes
branches or opens pull requests as part of forking.

The project records only upstream URLs; a fork lives in one person's checkout
as origin's push URL. So the same choice is made again whenever Knit clones a
project repository for you: `knit clone`, `knit sync pull --repos`, `knit pull`,
`knit bundle pull`, and `knit handoff in`. Each accepts `--fork`, `--no-fork`,
and `--owner <org>` with the meanings above. Automatic mode forks a fresh
GitHub checkout you cannot push to and prints `<id>: via fork <owner>/<name>`.
When Knit cannot tell, the clone still succeeds and Knit says so, naming
`knit fork <id>` for the case where you cannot push. Checkouts that already
exist are never changed, and other forges keep pushing upstream.
`knit clone --json` reports the outcome per repository as
`"push": "direct" | "fork" | "unknown"`, with `"fork"` naming the fork.

Because nothing in the project points at a fork, a project a contributor set up
can be handed over as it is: the new owner's members clone it and push
directly, while the contributor's checkouts keep pushing to their forks.

For an existing GitHub fork, select the Git remotes for one repository:

```sh
knit publish create backend --source-remote origin --target-remote upstream
```

The source uses the remote's push URL; the target uses its fetch URL. A split
`origin` push URL, `branch.<branch>.pushRemote`, or `remote.pushDefault` is also
discovered automatically against origin's fetch URL. Knit records portable
`sourceRemote`/`targetRemote` URLs and reuses them on subsequent commands; it
never rewrites origin's fetch URL; `knit fork` sets only its push URL. `--source-remote` and
`--target-remote` require one selected repository and are unavailable in artifact
mode, where the URLs must already be recorded. `--remote` still selects hosted
bundle sync destinations, and `--target` still selects a base **branch**.

Feature pushes, pulls, localization, and remote branch cleanup use the source;
base fetching uses the target. Publication create, adoption, retargeting, renewal,
and body sync address the target PR repository. Before changing a review, Knit
checks its full head repository, branch, recorded SHA, base repository, and base
branch. A pre-push inspection permits the old remote SHA; after pushing, the new
SHA must match. A stale recorded base may reconcile to the explicitly requested
base, but an unrelated live base is refused. Native merge cleanup deletes the
source branch using independently resolved source credentials; an already absent
source branch is successful cleanup.

Cross-repository publication currently supports verified direct forks on
`github.com`, including renamed forks and forks owned by the target organization.
Other forges, cross-host pairs, unrelated repositories, ambiguous push URLs, and
unconditional `knit push --force` of cross-repository contributions fail explicitly.
Same-repository artifacts and explicit same-repository fields retain ordinary
forge behavior.

After rewriting commits, use `knit push --force-with-lease`. Knit reads the
feature branch's current tip from the push URL and always sends an explicit Git
lease, including when `origin` fetches upstream and pushes to a fork or has no
feature-branch tracking ref. Git's `pushInsteadOf` URL rewrites are honored.
It first compares that tip with its recorded push receipt (or native tracking
ref for a non-split remote). Receipts are bound to Git's resolved destination;
portable HTTPS/SSH identities alone never authorize borrowing a fetch receipt.
Older unbound role receipts require the bundle/reflog check below. Without a
matching receipt, Knit accepts the tip only if this bundle's ledger recorded it
or this checkout's feature-branch reflog contains it, and prints a note. Otherwise it
refuses before pushing: fetch the branch from the push URL, inspect it, and
integrate the unexpected commits before forcing. Upstream tracking refs never
supply a fork lease. An absent remote branch uses a must-not-exist lease, and a
remote change after inspection is rejected by Git. A successful push refreshes
the receipt, records the contribution identity and any commits authored or
rewritten outside Knit, then carries the same lease mode into configured hosted
bundle syncs.

`knit --bundle <bundle> sync push --bundles --force-with-lease` publishes a rewritten bundle ledger using the
artifact hash recorded by this workspace's last successful push or pull to that
sync destination. Each successful upload refreshes that receipt, including an
implicit sync from `knit push`. An unseen hosted update refuses the overwrite;
inspect and reconcile it before retrying. Without a recorded receipt, Knit uses
the ordinary fast-forward gate rather than an unguarded overwrite. For intentional
rewrites, use the lease path instead of merging removed ledger nodes back in.

Choose the PR destination with the same flags used for landing:

- No destination flag: each repository's recorded bundle `baseBranch`.
- `--target release`: the branch `release` in every selected repository.
- `--lane staging`: the project's `landing.lanes.staging` mapping, including per-repo branches, a default or wildcard, and `null` exclusions.

`--target` and `--lane` are mutually exclusive. Invalid or missing lane mappings fail before any branch push or PR change. Publishing leaves the bundle's starting base unchanged. An existing open PR is retargeted when its destination differs; publishing again without a destination selects the bundle base again. If a landing plan already exists, regenerate and inspect it with `knit land plan --force` after retargeting. `--base` is no longer a publishing option.

Bare `knit land` follows the recorded PR targets. An explicit `knit land --target` or `knit land --lane` chooses a different landing destination. For an intermediate lane, landing merges feature branches into the mapped branches and keeps the bundle and its reviews open; a terminal lane merges the reviews and closes the bundle. Inspect the generated plan before applying.

Artifact publishing uses the bundle policy and body files relative to the artifact directory. It reports that project configuration is unavailable. Without worktrees, `draft: dependents` requires explicit per-repository draft/ready overrides or `--draft`.

`--lane` requires a project-backed workspace and is unavailable with `--from-artifact`; artifact publishing accepts `--target`. Body sync is on by default (`--no-sync` skips it). If body sync fails after reviews were created, use `knit publish sync` to retry the links without choosing PR destinations again.

When a bundle continues after its recorded reviews were merged or closed, pass `--renew` to start a fresh review round without replacing the bundle. Knit verifies that each recorded review is terminal, refuses open or unverifiable reviews, and refuses renewal when the feature branch still points at the recorded review head. The new review replaces the current per-repo publication projection; the terminal review remains unchanged on its host. Open renewed publications make a previously landed bundle effectively open again. Because an existing landing plan may predate the new repo set, regenerate it with `knit land plan --force` and inspect it before applying.

Hosted services that run Knit from bundle artifacts can set `KNIT_GITHUB_API_TRANSPORT=ipv4` (the historical `curl`/`curl-ipv4` values still work, as do `native`/`api`) to make GitHub artifact-mode publish and landing use Knit's built-in GitHub REST client instead of `gh pr ...` commands. The client resolves hostnames IPv4-first and requires `GH_TOKEN` or `GITHUB_TOKEN` in the environment; no external `curl` is needed. It is intended for non-interactive runtimes where provider CLI prompts, host credential stores, or default IPv6 routing can hang simple GitHub I/O. Local workspace commands keep using the normal provider CLIs unless this environment variable is set. `KNIT_GITHUB_API_BASE` overrides the API base URL (defaults to `https://api.github.com`), mainly for tests.

When a bundle's repositories belong to several GitHub accounts, such a service can set `KNIT_GITHUB_TOKENS` to a JSON object that maps an account (`acme`) or a repository (`acme/widget`) to the token for it, for example `{"acme": "ghs_…", "other/widget": "ghs_…"}`. Knit reads each repository with the most specific match and falls back to `GH_TOKEN`/`GITHUB_TOKEN` for repositories the map does not name.

Bitbucket is always native REST. Authentication is resolved in this order:
`KNIT_BITBUCKET_ACCESS_TOKEN` as a bearer token, or
`KNIT_BITBUCKET_EMAIL` together with `KNIT_BITBUCKET_API_TOKEN` as HTTP Basic
credentials. The latter also accepts the legacy Bitbucket username/app-password
pair. `KNIT_BITBUCKET_API_BASE` overrides the default
`https://api.bitbucket.org/2.0`.

GitLab's richer REST surfaces use `KNIT_GITLAB_TOKEN` then `GITLAB_TOKEN`;
ordinary workspace operations can continue to use `glab auth login`.
`KNIT_GITLAB_API_BASE` defaults to `https://gitlab.com/api/v4`. Forgejo REST
uses `KNIT_FORGEJO_TOKEN`, then `CODEBERG_TOKEN`, then `GITEA_TOKEN`.
`KNIT_FORGEJO_API_BASE` overrides the API base; otherwise Knit derives a
self-hosted base from the remote or defaults artifact operations to
`https://codeberg.org/api/v1`. Derived bases keep the remote's scheme and
non-default port (`https://gitlab.company.test:8443/api/v4`,
`http://forgejo.example.internal:3000/api/v1`); an SSH remote's port is not
part of the API origin. A token is sent over plain HTTP only to a loopback host
or an origin allowed with `knit auth allow-http <host[:port]>`; see
[Custom ports and plain HTTP](forge-auth.md#custom-ports-and-plain-http).

When sync remotes are configured, `knit publish create` also pushes the bundle artifact to those remotes so the host and sync remotes stay in sync; this implicit sync is on by default, disabled globally with `knit config set push-sync false`, skipped for one command with `--no-remote`, or forced onto one or more remotes with repeated `--remote <name>`. `knit push` makes the same artifact-and-history sync part of every push — the `push-sync` setting never turns it off, so a hosted copy cannot trail the branches. `knit push --no-history` skips only the history upload while still pushing branches and the bundle artifact. History uploads print the pending event count before sending; the final count includes only events sent by this invocation. A missing implicit sync remote is skipped after the git branch push; explicitly requested remotes still have to exist.

### Rewriting a bundle

Run rewrites from the bundle worktree, with clean tracked files and each repo on
its recorded feature branch:

```sh
knit squash -m "Add widget support" -m "sdk=Expose widget support"
knit rebase
knit rebase --squash -m "Add widget support"
```

`knit squash` combines the bundle's work into one commit per repository and one
commit group. Repeat `-m '<repo>=<message>'` to choose each repository's message;
one plain `-m '<message>'` supplies the default for the rest. An assignment is
recognized only when the prefix before the first `=` exactly matches a tracked
repo id; otherwise the whole value is a plain message. Duplicate assignments,
multiple plain messages, and empty messages are errors. Repos without an override
or plain default use the only existing group's message, or the bundle title.
The ledger group uses the plain default if given, otherwise the bundle title.
These message options also work with `knit rebase --squash`.

`knit rebase` fetches each repository's base and replays the bundle
commits on it, preserving group messages where possible. A repository with a
recorded review uses that review's base branch, the same base `knit land update`
merges; otherwise it uses the configured base branch. Contribution repos fetch
that branch from the upstream destination, not from the fork. When a review
lives in another repository than `origin` but the bundle records no contribution
target, `knit rebase` and `knit land update` refuse and print the `git remote add`
and `knit publish create --source-remote origin --target-remote upstream` commands
that record it; `knit workspace status` lists such reviews too. `--offline` uses
cached base refs, falling back to the local base branch when the base lives in
`origin`. `--squash` combines the work before rebasing. Name repositories
(`knit rebase api web`) to rebase only those; a selection is refused when a
repository left out pins a selected one's feature branch in `Cargo.lock`, and
it cannot be combined with `--squash`.

On a conflict, resolve files in the printed checkout and stage the resolution:

```sh
git add <resolved-files>
knit rebase --continue
# Or restore every participating repo to its original head:
knit rebase --abort
```

Knit records the completed rewrite once all repositories finish. Pending state
lives in `.knit/rebase/<bundle-id>.json`; abort leaves the ledger unchanged.

Manual rebases are also supported: run `git rebase origin/main` in the feature
checkout, then `knit sync`. Reconciliation recognizes the newer upstream base,
updates `baseSha`, and maps bundle groups by patch ID without treating upstream
commits as bundle work. A soft reset followed by `knit commit` retires the dropped
groups. Historical nodes remain available with their superseded commit records.

Publish rewritten branches with the lease-protected push:

```sh
knit push --force-with-lease
```

### Signing a bundle's commits

Knit creates and rewrites commits through the git CLI with the repository's own
configuration, so they carry signatures exactly when plain git would sign them:
`commit.gpgsign`, `user.signingkey`, `gpg.format` and the rest of the usual git
signing config decide, for `knit commit`, `knit squash`, `knit rebase`,
`knit cherrypick`, merges, and every other path that writes a commit. Knit adds
no signing policy of its own and never inspects a forge's signature rules.

Commits that were made unsigned — by an older run, or before the signing config
existed — are re-signed in place:

```sh
knit sign                      # every tracked repo with unsigned bundle commits
knit sign backend              # one repo
knit sign --force              # re-sign signed commits too
knit sign --no-push            # record the rewrite locally, publish later
```

`knit sign` replays each repo's `base..HEAD` onto the same base with
`git rebase --gpg-sign`. Trees, messages, authors and order are unchanged; only
the signature header and the resulting SHAs move, and signing uses this repo's
git configuration as-is — with no usable signing key configured, git's own
error is the answer. Each named commit group maps 1:1 onto the new SHAs keeping
its message and author, and the rewrite is recorded under its own ledger kind,
`rewrite.kind: "resign"` (shown as such by `knit log`, with the old SHAs kept
traceable in the superseded observation). Unless `--no-push` is given, the same
command then pushes the rewritten branches with `--force-with-lease` and syncs
the bundle artifact and project history to the sync remotes, so the hosted copy
never trails the re-sign.

### Syncing artifacts with sync remotes

`knit sync` with no subcommand is a local-only reconcile: it records git commits made outside Knit as `git.observed` nodes and never touches the network. A rewrite that replaced every commit with a content-identical copy on the same base — re-signing or re-dating the bundle's commits outside Knit — is recognized as such: the commits map one to one with identical trees, authors and subjects, so each commit group is carried forward onto the new SHAs instead of being superseded as anonymous observed work. Any other divergence (a changed tree, a reworded subject, a different count, a reorder) keeps the existing observation semantics.

Bundles that were hit by the older behavior can be repaired: the superseding node still records the names under `rewrite.supersededGroups`.

```sh
knit --bundle <slug> sync --repair-groups           # preview
knit --bundle <slug> sync --repair-groups --apply   # write the restored groups
```

A group is restored only when every one of its recorded commits maps to exactly one current commit with the same tree, author and subject (or, when the superseded object is no longer in the repository, the same subject the observation recorded alongside it). Restored groups get fresh ids — the superseded ids already belong to recorded nodes — and keep the original message, author and creation time. Publish the repaired ledger with `knit --bundle <bundle> sync push --bundles --force-with-lease`. Its `push`/`pull` subcommands are the one verb family for moving Knit artifacts (bundles, project history, saved views, project architecture, and the explicit knowledge-graph slice) between the workspace and sync remotes:

```sh
knit sync push                 # push bundle + history + views + architecture for the resolved project/bundle
knit sync push --bundles       # push bundle artifacts (open bundles push their feature branches first)
knit sync push --history       # push only project history events
knit sync push --history --bundle feature-a  # only this bundle; preserve project cursor
knit sync push --views         # push only your saved views
knit sync push --kg            # push the knowledge-graph viz slice (explicit only)
knit sync pull                 # pull bundle + history + views + architecture
knit sync pull --repos         # also reconcile project repos and clone missing members
knit sync pull --history       # pull only project history events
knit sync pull --architecture  # pull only the architecture artifact
knit sync pull --kg            # pull the explicit knowledge-graph viz slice
knit sync push --remote hosted    # use an explicit remote
```

`knit sync pull` moves artifacts only by default, for every target selection. It does not clone repositories, change project repo membership, or prune saved views for removed members. When membership metadata is available, it summarizes membership changes and missing checkouts, excluding repositories intentionally omitted by the workspace scope. For narrow artifact selections without `--repos`, an unavailable membership export only skips this diagnostic; it does not fail an otherwise successful artifact pull. Pass `--repos` to apply membership changes and clone missing members within the workspace scope. `--artifacts-only` remains accepted as a compatibility alias for the default. The git-style `knit pull` and `knit pull --bundles` keep their existing reconciliation behavior.

With no target flag (`--bundles`/`--history`/`--views`/`--architecture`/`--all`), `knit sync push`/`pull` move every routine artifact family. The knowledge-graph viz slice (produced by `urdir kg viz`, often several MB) is deliberately excluded from `--all` and bare invocations — push it with an explicit `knit sync push --kg` after regenerating it. By default every configured remote is a sync remote — the remotes list itself is the sync set, and names carry no special meaning. `knit config set sync-remotes ...` (or the legacy `sync-remote`) narrows that set when some remotes should stay out of routine sync; override per invocation with one or more `--remote <name>`. Push-style syncs fan out to every sync remote and keep going past a failing one, reporting each failure at the end. Pull-style syncs walk the sync remotes in priority order and use the first one that responds. A pull first reads the project's bundle list, which carries each bundle's artifact metadata but no payloads, and then downloads the payloads it actually needs — one bundle at a time, only where the remote's artifact hash differs from the one the local artifact was last reconciled with (recorded per remote under `syncTargets`). Bundle payloads are never requested in one bulk response.

`knit push` and `knit sync push` are two planes, and `knit push` moves both in one command: the feature branches to git `origin`, then the bundle artifact and project history to the configured sync remotes, always — the `push-sync` setting (default on) governs only the syncs Knit starts on its own, such as after landing, and switching it off never leaves a hosted copy stale behind a push. `--no-remote` is the explicit skip for one invocation: branches only, nothing hosted. For open bundles, `knit sync push --bundles` also verifies and pushes any missing feature branches. The generated workspace and bundle `AGENTS.md` name the sync remotes each command reaches in that workspace.

The git-shaped verbs keep their git semantics but route through the same internal sync module: `knit push --remote <name>` still pushes branches and then the bundle artifact, while `knit fetch --mode knit` and `knit pull --bundles` pull recorded bundle state. Landing's automatic artifact sync (when `push-sync` is enabled) goes through the same module too. There is one implementation behind several differently shaped doors.

When a reader closes stdout early (for example `knit land | head -20`), Knit stops writing to that pipe and finishes with the command’s own exit status. Closing a pipe does not cancel an operation.

Use `knit --bundle feature-a sync push --bundles --history` for one bundle. Only its branches, artifact, lease, plans, runs and history events are pushed, even with `--force` or `--force-with-lease`. Base events and the project history cursor stay untouched. An unknown selector stops the push. `KNIT_BUNDLE` also scopes bundle and plan pushes. Omit both selectors to sync project-wide, even from a bundle worktree. Views, architecture, the knowledge graph and landing recipes remain project data.

Pushing a bundle always means branches + artifact: an open bundle's artifact is never uploaded to a sync remote unless its feature branches are on git `origin`. Bundle pushes (including the project-wide `knit sync push --bundles` sweep) first push any missing or stale feature branch — plain, never forced — from the bundle's checkout; if a branch cannot be pushed or verified, that bundle's artifact upload is skipped with a warning while the rest of the sweep continues. Terminal-state bundles (closed, archived, deleted) sweep artifact-only — their branches were published before landing or archiving.


Remotes can be workspace-local or user-global. Workspace `.knit/config.json` remotes override global remotes of the same name; otherwise commands fall back to the user-level config at `$KNIT_HOME/config.json`, `$XDG_CONFIG_HOME/knit/config.json`, or `~/.config/knit/config.json`. This lets every workspace share the same hosted remote unless a workspace deliberately points that name somewhere else:

```sh
knit remote add --global hosted https://<your-knit-api-url>
export KNIT_REMOTE_HOSTED_TOKEN="<remote API token>"
knit config set --global sync-remotes hosted
knit config show
knit remote show hosted
```

Token entry is terminal-friendly on both token commands (`remote add` and `remote token`). With `--token-stdin`, a terminal shows a hidden prompt — type or paste the token and press Enter; no Ctrl-D is needed. Piped or redirected stdin keeps the scriptable contract instead: the token is read up to EOF, so `printf '%s\n' "$TOKEN" | knit remote add hosted <url> --global --token-stdin` works from secret managers and CI. `knit remote token <name> --global` with no token value shows the same hidden prompt at a terminal and replaces the stored token — the clean rotation path for a remote that already exists; without a terminal it fails immediately with that guidance instead of hanging. Hidden entry (prompt or stdin) requires `--global` — which `knit remote add` already implies outside a workspace — so per-user credentials never land in shared workspace config, and an empty submission never overwrites the stored token. Saving reports the config file path and the `knit remote auth-status <name>` check command; the token itself is never printed, and storing it does not verify it against the remote.

`knit auth remote <name> [--url <url>] [--token-stdin] [--offline]` is the verifying variant for the user-level sync config. It validates name and URL (HTTP(S) host, no embedded credentials, query, or fragment) before reading any secret, always collects a fresh candidate — the stored token is never re-sent, and an environment override never stands in for it — and verifies the candidate with one bounded, redirect-free `GET <base>/api/v1/me/access-token` request before saving the token and endpoint. Only a well-formed success response counts as verified. A rejected token (401/403) is re-prompted at a terminal — Ctrl-C cancels with the old configuration untouched — and fails nonzero when piped. Transport failures, 5xx responses, and malformed bodies never claim the token invalid and mutate nothing; the guidance is to retry or pass `--offline`, which saves the token without contacting the service. There is no separate unverified state: an offline-saved token is stored exactly like a verified one.

A successful run prints the user-level config file it wrote — `$KNIT_HOME/config.json`, `$XDG_CONFIG_HOME/knit/config.json`, or `~/.config/knit/config.json`, in that order — and creates that folder on the first successful save, so its absence beforehand is expected. It also prints the `knit remote auth-status <name>` check command and the rotation command `knit auth remote <name>`. Unrelated remotes edited while the token was being entered survive the save; a same-remote concurrent change is refused.

Noninteractive use requires a name plus either an existing user-level remote or `--url`, and `--token-stdin`. Bare `knit auth` exposes the same flow as its `r` option; the sync service token and forge tokens are separate credentials and are not interchangeable. `knit remote auth-status <name>` introspects the resolved token; a failed optional forge-credential probe is reported inline (as `forgeProbeError` in JSON) without failing the validated sync login, and 401/403 answers include the exact rotation command.

Workspace-only overrides stay local:

```sh
knit remote add staging http://localhost:4000
knit config set sync-remotes staging
knit push
```

Knit preserves user-written PR text and only replaces the managed Knit bundle block: the text between `<!-- BEGIN KNIT BUNDLE -->` and `<!-- END KNIT BUNDLE -->` on GitHub, GitLab, and Forgejo, and between the invisible Markdown reference definitions `[knit-bundle-begin]: #` and `[knit-bundle-end]: #` on Bitbucket, which renders HTML comments as visible text. Sync recognizes both delimiter styles, so a body written by an older Knit is migrated to the provider's current style on the next sync.

When PRs are approved and the user says to land, merge, release, ship, or continue after review, keep the workflow on the Knit bundle:

```sh
knit publish status
knit land
knit land apply
```

Do not merge the host review objects directly (for example `gh pr merge`) for Knit-owned bundles, and do not use `knit merge --into main` as a substitute for PR landing unless you explicitly want direct branch integration instead of PR landing.

`knit land` coordinates landing the recorded cross-repo review set. It resolves each repo's host adapter from its remote (GitHub, GitLab, Codeberg/Forgejo, or Bitbucket):

```sh
knit land plan
knit land check
knit land update --push
knit land preflight --plan <path>
knit land apply
knit land status
knit land resume
knit land rollback
knit land source --plan <path> --repo <repo-id> --branch <branch> --out <new-plan>
```

`knit land check` is a read-only preflight: it fetches each recorded PR once and prints a readiness table (state, mergeable, checks, review decision, and a verdict) so you can see whether `knit land apply` will succeed and why not. A `conflict` verdict points you at `knit land update`; an already-merged PR shows `already landed`. `knit publish status --live` shows the same live columns alongside the recorded review objects. Both are non-mutating.

Both list each review's open landing gates under its row: what still stands between the review and its merge, and who has to act (`you`, `maintainers`, or `host`). A review is `ready` only when no gate is open. On GitHub the gates come from the review, the base branch's rulesets and public branch protection, the head commit's checks, workflow runs waiting for a maintainer to approve them, and commit signatures, all readable without admin rights on the repository:

| Gate | Opens when |
|---|---|
| `draft` | the review is marked ready |
| `conflict`, `behind` | the branch merges cleanly and is as current as the base requires (`knit land update`) |
| `review` | the required approvals are given; changes requested makes it yours |
| `ci_approval` | a maintainer approves the workflow runs of an outside contribution |
| `checks` | the required checks passed; a required check that never reported is pending, not passed |
| `signatures` | every commit is signed, when the base requires it |
| `merge_permission` | a maintainer merges the review, when this account cannot |
| `host` | GitHub stops reporting the merge as blocked by a rule Knit cannot read |

Other hosts report the gates their review objects expose (GitLab's detailed merge status, review decisions, checks, merge permission). `knit publish sync` records the gates in each publication under `gates` (`updatedAt`, `items[]` with `kind`, `state`, `actor`, `summary`, `url`), so the landing plan and hosted dashboards show them without asking the host; `updatedAt` changes only when the gates do. It also records each review's CI runs on its head commit under `checks` (`updatedAt`, `items[]` with `name`, `state` — `success`, `failure`, `pending`, `skipped`, `cancelled` — and `url`), which hosted dashboards list per review.

`knit land plan` writes an editable JSON plan to `.knit/land-plans/<bundle-id>.land.json`. `--lane staging` resolves project-declared per-repo branches; `--target staging` stores one common raw target. Either way the plan records `terminal`: whether landing it finishes the bundle. The options are mutually exclusive. Without either, each review keeps its recorded base. Without a project landing template, the default plan is linear in bundle repo order, uses `merge`, waits for required checks, and does not delete feature branches. With a project landing template, Knit uses the configured merge priority, merge defaults, and selected deployment list. In Knit, a PR with no required checks has passed the required-check gate. You can edit the generated bundle plan to change merge order, use `squash` or `rebase`, insert `wait_checks` steps, insert local `run` steps, or tune typed `deploy` steps before applying.

Bare `knit land` is safe: it creates or shows the default plan and stops. It never merges PRs, deploys, waits, or runs plan commands. Execute the plan explicitly with `knit land apply` after inspection.

`knit land update` prepares published PR branches for landing by fetching each PR's base branch, merging that base into the feature checkout, and recording the movement as a first-class `land.update` bundle node. This is the preferred way to resolve routine "base moved" landing conflicts because the integration merge is attributed to landing prep instead of appearing later as an incidental `git.observed` movement. Pass `--push` to push the updated feature branches after recording the node. Base fetches and pushes run at most `KNIT_GIT_JOBS` repositories at a time and the refreshed reviews are read at most `KNIT_FORGE_JOBS` at a time; the merges themselves run one repository after another, and results print in repository order. If a merge conflicts, resolve and commit it in the feature checkout, then run `knit land update --continue-merge` to record the already-resolved movement as `land.update`.

`knit land apply` validates the inspected plan, refuses draft/closed/missing reviews, writes a durable run file under `.knit/land-runs/`, then executes the plan step by step. When a terminal plan has `targetBranch` or lane `targetBranches`, Knit first retargets each open review through its forge adapter, records the new base in the bundle, and only then evaluates mergeability and checks against that branch; an intermediate plan merges feature branches and leaves the reviews where they are. Passing a different `--target` or `--lane` to apply is refused so an inspected plan cannot silently change destination. Before any step runs, apply reads every review the plan merges, at most `KNIT_FORGE_JOBS` at a time, and reports the first problem in plan order. Already-merged reviews are accepted only when they landed into the requested target; an open review that conflicts with its new base is rejected with guidance to run `knit land update` first. `deploy` steps support `deploymentMode: "command"` for real deployment commands and `deploymentMode: "push"` for deployments that are triggered by the review merge itself. A command deployment can specify a `checkout` branch; Knit creates or refreshes a managed detached checkout under `.knit/land-worktrees/` before running the command. Run and command-deploy output is streamed live, capture is bounded to protect the caller from unbounded memory growth, and `timeoutSeconds` terminates the command tree when it exceeds its limit (default 1800 seconds). Each command runs in its own process group, which is terminated once the command exits, so a background child it leaves behind (`server &`) cannot keep the landing waiting past the command or its timeout. A step that declares `cache: "unchanged"` reuses the latest record of that step when it succeeded with a matching fingerprint, instead of running (see deployment recipes above); pass `--no-cache` to execute such steps anyway. If a step fails, the run stops and records the exact step status, bounded stdout/stderr tails, and failure detail; a step keeps the last 64 KiB of its output, and each command attempt writes all of it to `<run>.run.outputs/<attempt>.stdout.log` and `.stderr.log`, whose paths, relative to the run file's directory, the attempt records under `logs`; generated bundle worktrees are left intact so `knit land resume` and `knit land rollback` can continue from the recorded run. `knit land resume` continues that run from pending or failed steps only; succeeded steps are not repeated.

`knit land apply --wait` lands in one command once the reviews are ready, instead of watching CI elsewhere and coming back. Before anything is locked, written or merged, it re-reads the live readiness `knit land check` shows for every review the plan merges (review merges its maintainers make are not waited on) and keeps waiting while each review that is not ready is held only by the host: checks still running, required checks not reported yet, mergeability still being computed. It prints one line per review when its state changes, not one per reading, then `Every review is ready; applying the inspected plan.` and applies exactly as `knit land apply` does, with every gate apply always checks. Waiting only delays that decision; it never makes it. It stops at once, landing nothing, on anything waiting cannot clear: a failed check, a closed review, changes requested, an approval still missing, a conflict or a branch behind its base, a required check recorded red or never recorded (`--skip-checks` skips that last one, as it does for apply, and nothing else). `--timeout` bounds the wait (seconds, or `90s`, `45m`, `2h`, `1h30m`; default `1h`, since multi-platform CI often runs past half an hour); readings are a minute apart to stay gentle with forge APIs, and the reviews of one reading are read at most `KNIT_FORGE_JOBS` at a time. A reading that fails (the host unreachable, a 5xx after the forge call's own retries) counts as still waiting; three failed readings of one review in a row end the wait with the last error. The same holds for the checks a merge step waits on before merging: a failed reading is read again at the step's interval, three in a row fail the step with the last error, and `timeoutSeconds` still bounds the whole wait. A timeout, a blocker or an interrupt (Ctrl-C) exits non-zero with a message that says which and that nothing was landed; run the same command again to keep waiting. The bundle is not locked while waiting, and the plan document read before the wait is the one executed: if the plan file changes while waiting, apply refuses it. With `--json`, progress lines go to stderr and stdout carries only the receipt. A plan that merges no reviews, such as an intermediate lane's, has nothing to wait for and applies at once. `--wait` needs a saved schema 0.2 plan and a local workspace (not `--from-artifact`); `knit land resume` does not wait, because a run's merge steps already wait for their checks.

A failed run can leave some PRs merged and others not — merged PRs cannot be un-merged, so Knit offers compensation instead of reset. `knit land rollback` previews the merge steps the failed run completed (verifying each PR is live-MERGED), and `knit land rollback --apply` opens a provider-side revert PR for each of them, records a `pr.revert` node targeting the run, and marks the run rolled back so `knit land resume` refuses to continue it. Setting `onFailure: "rollback"` in the land plan (or in the project landing template, which `knit land plan` copies into generated plans) makes `knit land apply` perform this rollback automatically when a step fails; the default `onFailure: "resume"` keeps today's stop-and-resume behavior. A fully successful `knit land apply` appends a `feature.landed` node recording the destination it landed into. When that destination is terminal it then archives the bundle with a `feature.archived` node, removes generated worktrees under `.knit/worktrees/<bundle>/`, and preserves local feature branches plus the bundle artifact; pass `--keep-worktrees` to archive without removing those checkouts. When the destination is intermediate, the run stops after the landed node: the bundle stays open with its worktrees, and `knit bundle archive <bundle>` closes it by hand if it turns out to go no further. It then syncs the updated bundle artifact to configured sync remotes when push-sync is enabled. Use repeated `--remote <name>` to force remotes, `--no-remote` to skip this sync, or `knit --bundle <bundle> sync push --bundles` to push the landed artifact later.

`knit merge` is for local branch integration that is not a PR landing. It can merge a bundle or git ref into a target branch, or into another bundle's feature branches:

```sh
knit merge feature-x --into staging
knit merge feature-y --into staging --manual
knit merge x-y-compat --into feature-y
```

For branch targets, Knit creates or reuses managed checkouts under `.knit/merge-worktrees/<target>/<repo>/`. Those checkouts are detached: Knit merges there and pushes `HEAD:refs/heads/<target>`, so it never runs inside your source checkout and never mutates it, even when that checkout sits on the target branch. After a merge, the local `<target>` branch is moved to the merge only when no checkout holds it (and the move is a fast-forward); a branch that is checked out somewhere is left alone and Knit prints where the merge is, and, once the merge is pushed, that `knit pull --current` fast-forwards that checkout if it is a clean project source checkout. A merge run is recorded under `.knit/merge-runs/`. By default, if any repo conflicts, Knit aborts the failed merge and resets every repo touched by that run back to its pre-run SHA, so the run behaves all-or-none from Knit’s point of view. Pass `--manual` when you want to resolve the conflicted repo yourself; after resolving and committing in the printed checkout, run `knit merge --continue`, or use `knit merge --abort` to roll back the run.

Use `--fetch` to refresh branch targets from `origin/<target>` before merging. Use `--push` to push branch targets only after every local merge step succeeds, or push later with `knit merge push`. `knit merge status` and `knit merge show` inspect recorded merge runs and their per-repo push state. When a branch target is a project repository's configured base, the run records the base commits it created in the project history once they are on that base (after the push for a repository with a remote, or once the local base branch moved for one without), so `knit log --all` lists the merge without `knit history refresh`; a failure to record is a warning, never a failed merge.

When the target is another bundle, successful merges update that bundle's feature branches and append a `git.observed` node to the target bundle. This makes compatibility workflows explicit without inventing project-level branch targets:

```sh
knit bundle "x y compat" --repo backend --repo frontend
knit merge feature-x --into x-y-compat
knit merge feature-y --into x-y-compat --manual
knit merge x-y-compat --into staging
knit merge x-y-compat --into feature-y
```

`knit sync` records commits that happened outside Knit as `git.observed` nodes and advances each affected repo's remembered `headSha`. `knit log` shows both Knit commit groups and observed git movement from the node ledger. Use `knit log -2` for the latest two log entries. `knit log -n 3` also works, and `knit log -n` defaults to the latest ten.

Knit also keeps a project-wide history ledger under `.knit/history/<project>.history.jsonl` and syncs it with sync remotes when history APIs are available. This ledger is metadata only: it records bundle ids, repo ids, branch names, Knit node ids, timestamps, and Git commit SHAs. Git remains the source of truth for file contents, diffs, and file-level history.

Use `knit log --all` to inspect local project history without selecting a bundle. Combine repeatable `--repo`, `--view`, `--kind`, `--since`/`--until`, and `--grep` filters; use `--repo-match all` to require every selected repository. `--group event|commit|bundle` chooses the unit of selection and counting (default `commit`). Repository filters normally narrow displayed details; `--full-context` includes companion events in matching entries. Results are newest first; `--reverse` reverses the selected page after `-n` and `--skip`. `--oneline` is compact terminal output and `--json` is structured output. See [local history queries](history-queries.md) for examples and view resolution rules.

`knit history list` remains the compatible flat project event listing, using the same query engine. Neither inspection command implicitly refreshes history or contacts a remote. `knit merge` into a configured base and a local `knit land apply` or `knit land resume` record the base commits they create as they land (see [base ledger](history-queries.md#base-ledger-and-open-bundles)); run `knit history refresh` to record new events from local bundle artifacts and base commits that arrived any other way. When a repository's configured base has commits the ledger has not recorded, `knit log --all` adds a note on stderr that names the repository and that command (never with `--json`). Events cover both commits (`commit.recorded`, `commit.observed`, `commit.dropped`, ...) and bundle lifecycle (`bundle.created`, `bundle.landed`, `bundle.archived`, `repo.added`, `repo.removed`); narrow a legacy listing with `--kind` (repeatable), `--repo`, and `--bundle`. Each commit event is named by that commit's subject line and timed by its author date, so a sync sweep that records days of work does not collapse into one timestamp. Exchange history events with a sync remote through the shared sync verbs: `knit sync push --history` and `knit sync pull --history`.

`knit history refresh --rebuild` regenerates the whole ledger from the bundle artifacts on disk, replacing recorded events with their current form — this is how events recorded before their commit detail existed gain messages and real times. Events whose bundle artifact is gone are preserved, and the file is replaced atomically.

Use `knit related` before editing a file or area with possible cross-repo coupling. The command asks Git which commits touched the path, joins those SHAs to Knit history, then expands matching events to their bundle, commit group, and companion repo commits:

```sh
knit related --repo frontend src/routes/billing.tsx
knit related frontend/src/routes/billing.tsx
knit related --repo frontend src/routes/billing.tsx --pull
```

Paths name one repository, in one of three forms:

- `--repo <repo> <path>`: the path is inside that repository, from its root, exactly as given. A leading folder named like the repository is a folder: in repository `catalog`, `knit related --repo catalog catalog/schema.py` queries `catalog/schema.py`. A path starting with `./` or `../` is read from the current directory when that directory is inside the repository's checkout.
- `<repo>/<path>` without `--repo`: repository `<repo>`, `<path>` from its root.
- `<path>` from inside a checkout: relative to the current directory, in that checkout's repository. When such a path also starts with a project repo id, Knit takes the reading that names a file or directory (in the working tree or in that checkout's Git history). When both readings do, it stops and prints the two commands that pick one (`--repo <repo> <path>`, or `./<path>`) instead of guessing; when neither does, the repository reading is kept.

The output includes the touched-path commits, related commits in the same Knit scope, other commits from the same bundle, and `git show --stat` commands for inspection. Commits made wholly outside Knit appear in Git history but only appear in Knit-related results after they have been recorded into a bundle, for example with `knit sync`.

A project that lands by squash or rebase merge puts new commits on the base branch, so the commits a bundle recorded are not the ones the path's history shows. `knit related` still ties such a base commit to its bundle, and shows the bundle, its commit group and the companion commits in the other repositories, with a `Linked by:` line naming the evidence:

- a landing run in this workspace (`.knit/land-runs/`) recorded the commit as the merged revision of the bundle's review; otherwise
- the commit message carries the `Knit-Bundle:` trailer Knit writes on every commit (a squash keeps the trailers of each squashed commit). `Knit-Group:` trailers narrow the scope to those commit groups.

Either counts only for a bundle in this project's history that has work in that repository; a trailer naming a bundle that has none there is ignored. A trailer naming a bundle this project's history does not have is shown with that bundle id and `(not available here)`; `--pull` fetches shared history that may contain it. These links are worked out at query time and never written to the history ledger.

`knit show <target>` uses the same bundle log selectors as `knit revert`: `HEAD`, `HEAD~1`, full node ids, unique node id prefixes, commit group ids, and recorded git commit SHAs. Commit and revert group nodes show `git show --stat --oneline` for each repo commit. Observed git nodes show the branch movement and the relevant added or dropped commits when those commits are still available locally. It reads the bundle checkout, or the source repository once the checkout is gone, and never fetches; a commit missing locally is reported with the `git fetch` command that would bring it back. For the whole change of a bundle across its repositories, use `knit --bundle <bundle> diff`.

`knit revert <target>` resolves bundle log selectors like `HEAD`, `HEAD~1`, full node ids, unique node id prefixes, and git commit SHAs shown in `knit log`. A commit SHA resolves to the latest bundle node that mentions that commit, so if a commit was later observed as dropped by a reset, reverting by that SHA restores it from the latest rewind node. By default it writes a checked revert plan under `.knit/revert-plans/` and prints the per-repo operations. `knit revert <target> --apply` requires that plan to exist. For local git entries, it verifies each affected worktree is still clean and at the planned head, then creates one revert commit per affected repo and appends a `revert.group` node. For a landed PR group, it verifies the recorded PRs are merged, runs the provider-native PR revert for each repo (`gh pr revert` for GitHub; GitLab's revert API), records the newly opened revert PRs as the current publications, and appends a `pr.revert` node so the group can be landed through Knit. Forges without a native revert (Forgejo, Codeberg, Gitea, Bitbucket) get the same result from git: Knit reads the review's merge commit from the forge, clones the repository's remote into a disposable `.knit/revert-clones/` directory with the usual forge credentials, reverts the merge on a new `knit/revert-<number>-<timestamp>` branch from the base (`-m 1` for a merge commit; the squashed commit, or every rebased commit newest first, otherwise), pushes it and opens the review. A revert that conflicts with the current base pushes nothing and names the repository and review to revert by hand.

`landed` selects the bundle's most recent `feature.landed` node. A terminal landing archives the bundle and removes its worktrees, and neither is needed to undo it: `knit --bundle <bundle> revert landed` previews the provider reverts, and `knit --bundle <bundle> revert landed --apply` writes the plan when none exists yet, opens one revert PR per repo, records them as the bundle's current publications with a `pr.revert` node, and reopens the archived bundle without rematerializing worktrees. Land the reverts with `knit --bundle <bundle> land` and `knit --bundle <bundle> land apply`: while the open reviews are exactly the compensation recorded by the latest `pr.revert` node, the revert merges follow the order of the forward landing's plan, turned around: wherever that plan merged one repository before another — through `merge.repoOrder` chaining, `steps[].needs`, a workflow `sequence`, or a `repository_sequence` execution order — the reverts merge the other way round, and wherever it left merges unordered (repositories missing from `merge.repoOrder`, members of a workflow `parallel` group, a project with no merge order) the reverts run in parallel in the same wave. The order comes from the plan the forward landing actually executed, read from its run under `.knit/land-runs/`, or from the forward plan the project generates when that run is not available. The revert plan replaces the saved plan of the original landing for that destination. `knit --bundle <bundle> revert landed --apply --land` does all of it in one command: it opens the revert PRs, reopens the bundle, writes a fresh plan for the default destination and applies it, exactly as `knit land` followed by `knit land apply`. `--land` is accepted only with the `landed` target and `--apply`. Undoing a landed bundle in one command is the recommended form.

A revert landing runs the project's landing steps like any landing; only the merge order is turned around, and every step that waited for a merge — a deployment, a custom step — waits for that repository's revert merge instead.

Opening the revert reviews and proving them run across repositories in parallel, in the same bounded pool as `knit push` and `knit publish create` (`KNIT_FORGE_JOBS`, `KNIT_GIT_JOBS`); results are recorded and printed in a fixed repository order, and a repository that fails does not stop the others, whose reviews stay recorded. When `revert landed --apply --land` reverts on a forge without a native revert, the verification reuses each repository's disposable revert clone, fetching the updated base into it, instead of cloning again. Each stage reports its duration: `Opened <n> revert reviews in <t>`, `Merged <n> revert reviews in <t>` and `Verified <n> repositories in <t>`. When it finishes, Knit proves the undo for each repository before archiving: from the forge's merge commits it takes the original landing's combined change (a merge commit against its first parent, or the commits a squash or rebase put on the base) and the merged revert's combined change, compares them file by file with git's stable patch identity on zero-context diffs, and checks the merged revert is on the freshly fetched base branch. Line offsets and later work on the base, including later edits to the same files, do not affect the result; only an exact inverse passes. It prints `<repo>: revert verified on <base> — exact inverse of PR #<n> (<count> files)` per repository and ends with `Revert verified: <bundle title> is undone in all <n> repositories.` That line is the proof that the bundle's change is gone; no separate checking with git is needed. The result is recorded as `revertVerification` on the landing's `feature.landed` node, and `knit status` and `knit log` show `revert verified`. If a revert is not the exact inverse — an edited revert PR, a conflict resolved by hand — Knit lists the differing files, records `revertVerification.verified: false` with them, leaves the bundle unarchived and exits non-zero; fix the base branch by hand, then archive the bundle with `knit bundle archive <bundle>`.

A successful terminal landing of the reverts archives the bundle again. Reverting a local commit group needs the bundle's checkouts; for a landed bundle without them, Knit names the `revert landed --apply` command instead.

Revert behavior is based on the target node:

- `commit.group` and `revert.group`: revert the recorded commits.
- `git.observed` with `advanced`: revert the observed commits.
- `git.observed` with `rewound`: cherry-pick the dropped commits back.
- `git.observed` with `diverged`: revert added commits, then cherry-pick dropped commits.
- `feature.landed`: create provider-native revert PRs for the landed PR group across repos.

`knit git` passes arguments directly to git in tracked checkouts. With no repo selector it runs against every tracked repo:

```sh
knit git status
knit git status --short
knit git status --short backend
knit git status --short ../backend
knit git status --short '*'
knit git --repo backend diff --stat
```

Repo selectors can be repo ids, original repo paths, or worktree paths. Quote `'*'` when you want Knit to receive the literal all-repos selector instead of your shell expanding it. If a git argument is ambiguous with a repo id, use `--repo`.

Knit has no `reset` of its own: the bundle ledger is append-only, so undo goes through `knit revert`. To discard uncommitted changes in checkouts, run git directly through the passthrough, e.g. `knit git --all reset --hard` or `knit git --all clean -fd`.

Knit colors interactive terminal output for scanability. It disables color automatically when output is piped, when `NO_COLOR` is set, or when `TERM=dumb`. Use `KNIT_COLOR=always` or `KNIT_COLOR=never` to force a mode.

If a tracked branch is reset backward, `knit status` reports rewound commits and `knit sync` records a `git.observed` node with `movement: "rewound"` and `droppedCommits`. Existing `commit.group` nodes remain as history; current state is derived from each repo's latest `headSha`.

A checkout can also lack recorded commits without having moved away from them: the ledger was pulled from another machine (`knit sync pull` moves the artifact, not the checkouts) and the commits it names were made there. `knit status` reports that as `behind recorded head by N; run \`knit pull\``, or as `recorded head <sha> is not in this checkout` while the commits have not been fetched. A checkout that also has commits of its own, made on the older head, reads `behind recorded head by N, with M commit(s) not on it; run \`knit pull --feature --rebase\``. It cannot be fast-forwarded; that command replays its commits on the recorded head, where they are ordinary unrecorded commits. A checkout still on commits that another machine rewrote reads the same way, and the same command brings it onto the rewritten ones. Nothing is recorded in any of these states. `knit sync` and `knit commit` say so and go on; `knit push`, `knit land` and `knit handoff out` stop until the checkout is brought forward.

Knit tells a checkout that is behind from one that was reset or rewritten by two things:

- **The published feature branch**, `origin/<branch>` as last fetched. A checkout is behind only while that branch has commits it lacks. One that has everything published and still lacks the recorded head is on a branch that was rewound or rewritten on the remote without Knit; its position is recorded as a rewind or divergence, which is how the ledger learns of it.
- **The reflog** of the branch the checkout is on. A rewind or a divergence is recorded when the branch has pointed at the recorded head. Having looked at that commit (a detached checkout of it, or another branch on it) does not count. Entries for leaving a commit count as well as entries for reaching it, so a branch left alone for longer than git keeps reflog entries (90 days) is still read correctly when it is reset or rewritten. Entries for leaving are read from the reflog file; a repository on the reftable backend has none, and there only entries for reaching a commit count.

When the reflog does not name the recorded head, the two shapes are read differently. A checkout on an ancestor of the recorded head is behind. A checkout with commits of its own is behind only when the reflog shows, entry by entry without a gap, the branch coming to its head from where it was created or from the commit where the two lines part. Without that, for example after the reflog was expired, it is recorded as a divergence, as a rewrite is.

With reflogs disabled, or once every entry naming the recorded head has expired, a reset of a head that is still published reads as behind. To record it, bring the checkout forward and reset again.

Counts of unrecorded and rewound commits, and the commits a `git.observed` node lists, follow the branch's first-parent line. Merging the base branch into a feature branch counts as one commit, the merge. The same holds for any merge: a `git pull` that merges a teammate's commits records the merge commit, not each commit it brought in.

`knit commit` commits only repos with staged changes in their tracked checkouts. With `-a`/`--all` (alias `--stage`), it stages every change first, like `git add -A` in each checkout, and then commits. `knit commit` also syncs unrecorded git commits before creating a new logical commit group, so the ledger remains ordered.

Without repo selectors, `--all` covers every checkout of the bundle, including one another agent added or is still working in. Name repo ids or checkout paths, as positional arguments or with `-r`/`--repo` (the selectors `knit add` and `knit push` take), to limit the commit to those repos: other checkouts are not staged, not committed and get no entry in the commit group. A selector that matches no tracked repo stops the command before anything is staged. Before committing, `knit commit` prints one line per repo with what it is about to commit, for example `backend: will stage and commit 3 files` or `frontend: will commit 1 staged file`; a named repo with nothing to commit reads `nothing to commit`. `--dry-run` (which needs no `-m`) prints those lines and stops, exit 0, without taking the bundle lock, staging, committing or recording anything:

```sh
knit commit --all --dry-run                         # what would --all commit, repo by repo?
knit commit --all -m "Add capacity API" backend     # stage and commit backend only
knit commit -m "Add capacity API" -r backend -r web # commit what is staged in backend and web only
```

Before it commits anything, `knit commit` checks that every repository it is about to commit in has `user.name` and `user.email` in git config (any scope). Without them git would make up an identity from the operating-system user and the computer's host name, and that identity would go into the commits and the bundle's record. If any repository lacks them, nothing is committed in any repository and the error names each one with the missing keys and the `git config` commands to set them. With `--all`, the changes stay staged. This is the same identity `knit push` and `knit publish create` check outgoing commits against.

The git commits are created sequentially, one repo at a time. Knit records them as one logical commit group in the bundle. Every repo commit gets the same logical message plus trailers:

```txt
Knit-Group: <commit-group-id>
Knit-Bundle: <bundle-id>
```

The bundle records the full mapping from logical commit group to repo commit SHAs.

After committing, `knit commit` prints one result per repository, so there is no need to run `git status` or `git log --stat` in each checkout to see what happened. Under each `<repo>: committed <sha>` line it prints what the commit changed, worded as `git show --shortstat` words it (against the first parent for a merge), and whether the checkout is clean or how many tracked changes and untracked files are still uncommitted. Every repository of the bundle that got no commit gets one line saying why: nothing changed, or changes that were not staged. The `Recorded commit group <id>` line stays last. When nothing at all is staged, the command still fails with `No staged changes found in tracked checkouts.` and prints the same per-repository lines first.

```txt
shared: committed 457bbea
  2 files changed, 14 insertions(+), 3 deletions(-); checkout clean
backend: committed e459061
  1 file changed, 6 insertions(+); still uncommitted: 1 tracked change, 2 untracked files
frontend: nothing committed, not staged: 1 tracked change (stage with `knit add`)
docs: nothing to commit, checkout clean
Recorded commit group kg_20261129_ee36b2
```

Untracked files are counted one by one, including those inside new directories. The lines keep these exact forms, so a program can read them; `knit commit` has no `--json` output.

Set `knit config set stealth true` to keep Knit-created git commit messages to the logical message only. Stealth mode suppresses the `Knit-*` trailers in git commits and local revert commits; the bundle ledger still records the commit group, bundle id, revert target, author, and repo SHA mapping.

`knit bundle remove <repo-id>...` removes repos from the bundle and appends a `repo.removed` node, tearing down their worktrees by default (`--keep-worktree` to only untrack, `--delete-branch` to also drop the feature branch, `--force` to discard dirty/unpushed work).

## Bundle Nodes

The bundle is a feature ledger. It stores current state in `repos` and `commitGroups`, and an ordered node chain in `nodes`.

Typical node types:

- `feature.created`
- `feature.archived`
- `repo.added`
- `worktree.materialized`
- `commit.group`
- `git.observed`
- `revert.group`
- `feature.landed`
- `pr.revert`
- `land.update`
- `check.recorded`
- `tag.created`
- `repo.removed`

`headNodeId` points at the latest node. Gloss can inspect any node, but the most useful review usually comes from the current head or the final pre-PR bundle.

`publications` records provider metadata for the hosted review set that belongs to the bundle, but it is not the source of truth for code state; git branches, SHAs, and bundle nodes remain the source of truth.

`knit schema print <name>` prints bundled JSON Schemas. `knit doctor` validates workspace JSON and repairable local state such as stale locks, missing repo paths, and missing recorded worktrees. `knit migrate` rewrites older additive JSON files into the current shape; `knit migrate --check` reports what would change without writing.

Sparse advice is enabled by default for new workspaces. It prints a `Next:` line only when Knit detects an interrupted or incomplete state, such as a manual merge conflict. Use `knit config set advice false` or `KNIT_ADVICE=0` to suppress it.

## Current Limitations

- Knit is not a database transaction layer. If one repo commit succeeds and a later repo commit fails, Knit reports the failure but does not roll back the earlier commit.
- `knit bundle add` resolves repo inputs before writing the bundle, but branch/worktree creation can still partially succeed before a later git operation fails.
- `knit merge` emulates all-or-none behavior for local branch and bundle integration by resetting every repo touched by a failed run back to its pre-run SHA. That rollback is scoped to the current merge run.
- Knit uses named lock files under `.knit/locks/` to prevent concurrent writes to the same bundle or project. If a process crashes, a stale lock may need manual removal.
- Worktree creation relies on `git worktree add` and inherits its constraints, including branch checkout conflicts.
- `knit fetch` fetches the `origin` remote for each selected repo. Repos without `origin` are reported as failures.
- `knit pull` coordinates ordinary git pulls but does not resolve merge/rebase conflicts across repos. If git stops for a conflict, resolve that repo's git state before retrying.
- `knit push` pushes feature branches to `origin` and, when sync remotes are configured, the bundle artifact and history to those remotes in the same command (`--no-remote` skips the sync; the `push-sync` setting never does); it opens no review objects, so use `knit publish create` (which pushes the branches itself) for the PR path.
- `knit publish` detects GitHub, GitLab, Codeberg/Forgejo, and Bitbucket Cloud from each repo remote; unrecognized remotes default to GitHub for compatibility. GitLab and Forgejo keep their CLI paths for the basic workspace loop and use REST for granular CI, review state, mergeability, SHA guards, and retargeting. Without a Forgejo REST token, those richer fields degrade to empty/unknown and the basic `tea` loop remains available. Bitbucket does not expose pre-merge conflict state, so conflicts surface as merge API errors. Bitbucket and Forgejo have no provider-native revert-PR API; GitHub and GitLab do.
- `knit publish create` is not perfectly transactional. Phases run in order: selected branch pushes, a best-effort hosted bundle sync (so PR bodies can link the hosted bundle page), review creation, and body updates. A failed body update is repaired by `knit publish sync`; a failed branch push or review creation is repaired by re-running `knit publish create` (repos that already have a review object are left alone).
- `knit land` resolves the host adapter per repo from its remote. A merge lands into the recorded base branch. Remote merges cannot be automatically unmerged by Knit, so failed land runs are recorded in `.knit/land-runs/`; fix the failed step and use `knit land resume`, or use `knit land rollback` to open revert PRs for the steps that already merged.
- `knit land plan` never executes local commands. `run` steps execute only during `apply` or `resume`.
- `knit clean --worktrees` removes generated worktree directories only. It leaves source repos and feature branches in place. `knit bundle delete --worktrees --branches --force-branches` is the explicit local discard path for a bundle's generated worktrees and local feature branches.
- `knit commit` only looks for staged changes inside tracked checkouts, and only in the named repos when selectors are given.
- `knit revert --apply` preflights all affected repos before writing, but cross-repo revert commits are still created sequentially. If a conflict or commit failure happens after an earlier repo succeeds, inspect the affected repos manually before retrying.
- `knit revert` cannot restore historical `repo.removed` nodes yet because older bundle nodes did not store the full removed repo record.
- JSON Schema files are bundled for workspace artifacts; `knit doctor` uses serde-backed validation and structural checks.
- Knit does not run LLMs, MCP servers, or review agents.

## Manual Test With Toy Repos

See [manual-test.md](manual-test.md) for a small two-repo smoke test.

See [change-group-schema.md](change-group-schema.md) for the current bundle fields.

## Code Layout

See [architecture.md](architecture.md) for the module boundaries and test layout. `src/main.rs` is intentionally only the binary entry point; command logic lives in `src/commands/`, schema types in `src/model.rs`, persistence in `src/store.rs`, and git subprocess helpers in `src/git.rs`.

## Roadmap

- Standalone JSON Schema for `ChangeGroup`
- Safer partial-failure recovery for multi-repo commits
- Additional self-hosted forge variants and pagination hardening
- Better detection of existing registered worktrees
- Optional bundle export/import flows for handoff to Gloss

## Continue a bundle on another machine

`knit handoff` keeps the same feature branches and ledger while moving editing to
another workspace. Each agent continuation starts a new thread; provider session
files, credentials, ignored build outputs, and running stacks remain on their host.

```sh
knit --bundle feature-a handoff out --to vps -m "Continue the parser work"
knit handoff probe owner/project feature-a --workspace ./workspace
knit handoff in owner/project feature-a --workspace ./workspace
knit handoff status --json
```

Return with the same `out` and `in` verbs. `out` stages all nonignored files and
commits dirty repositories, records a checkpoint, pushes feature branches, then
publishes a typed `handoff.out` node. Git hooks and signing still apply. A partial
commit failure records successful repositories before returning an error. Retry
`out` to finish an interrupted publication without duplicating its checkpoint.
Once publication succeeds, a second `out` refuses unless `--force` is supplied.
This first handoff implementation targets Linux and macOS. Disk readiness uses
Unix `statvfs` and source size measurement requires `du`; Windows target disk
readiness currently reports unsupported.
`status --json` includes the current acknowledged outgoing report under `out`,
allowing clients to recover a lost response.

`in` checks readiness again, clones missing repositories, materializes the bundle,
and publishes `handoff.in`. An interrupted clone or acceptance can be retried;
existing dirty checkouts, wrong repository origins, unfinished Git operations,
and divergent ledgers block acceptance. Ledger divergence uses the existing
`knit --bundle <slug> pull --merge` recovery. Branch divergence is resolved with
Git before retrying. Location is advisory, derived from causal handoff links;
competing acceptances are shown as a conflict rather than choosing a host by clock.

Project requirements are declared in `knit.project.json` under `requirements`:
`platforms`, `tools` (`name`, `minVersion`, `optional`, `for: "runtime"`), `diskMib`,
`memoryMib`, `agents`, and `env`. Probe emits `ok`, `warn`, or `fail` per check and
returns exit 2 for a failed verdict. Optional/runtime tools and low available
memory warn. Required editing tools, unsupported platforms, missing named env
variables, disk shortage, authentication, and Git access fail. Environment values
are never printed. Agent availability is reported as unverifiable by the CLI.
Before the first publication, probe can check the exported project's requirements
and repositories and warns that the bundle-specific checkpoint is not available.

`in --force` can bypass declared tool, platform, disk, and environment readiness
failures; it cannot bypass credentials, schema compatibility, local changes, or
handoff conflicts. A valid sync remote must exist in user-global config. Tokens
remain in that config; handoff does not copy them into the new workspace. SSH
origins may use HTTPS when SSH fails and the exact forge host has a Knit credential
helper; `knit clone --prefer-https` exposes the same transport fallback.

## Forge credentials

Bare `knit auth` configures local per-forge-host defaults from any directory; `knit auth --project <name>` optionally chooses between those defaults and a project-only token. The defaults apply to clone, pull, and push and to forge API calls; the sync remote's token is separate, and `knit auth remote <name>` (or the same wizard's `r` option) sets up that sync-service token with server verification. Per-repo assignments are not required — one credential can still serve many repositories across owners, and `knit auth use shared-token --repo backend --repo frontend` remains a deliberate override. `knit auth setup` (or `knit project auth`) uses the same project wizard; `--repo` limits edits, and the final summary shows full-project coverage. `knit auth add`, `status --check`, `list`, `clear`, and `remove` support scripted setup, inspection, and rotation. Credentials are keyed by host plus any non-default port (`knit auth add internal --provider gitlab --host gitlab.company.test:8443`); `knit auth allow-http <host[:port]>` (undo with `--revoke`) lets tokens travel over plain HTTP to one non-loopback origin. `knit auth status` also activates plain-Git credential integration for existing installs (no token re-entry): ordinary `git fetch`/`pull`/`push` in tracked checkouts then use saved Knit credentials, failing closed instead of falling back to ambient helpers. Links control where Knit uses credentials, not provider permissions. See [Project-aware forge credentials](forge-auth.md) for storage, selection, and permissions. No hosted service or desktop application is required.

Deployment recipes and custom steps may declare `sourceRepos: ["library", "tools"]`. Generated build, release, and verification steps retain this list and must follow every included source merge. Unchanged dependencies use the recorded bundle head, or a run-wide pinned project base for an unbundled repository. Every declared source requires a runner root binding; commands receive its isolated `KNIT_CHECKOUT_<REPO>` path even when the source checkout is dirty or has advanced.

Generated landing plans retain `schemaVersion: "0.2"` and require executor protocol
`requiredExecutorVersion: "0.3"`. The current executor accepts protocols 0.2 and
0.3; plans containing `interactive: true` or manual checkpoints must require 0.3.
Older executors reject that requirement before effects instead of ignoring terminal
interaction. Ordinary initial project publication preserves the exact authored
landing recipe JSON so recipe fingerprints and subsequent CAS synchronization agree.
