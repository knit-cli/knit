use clap::{Args, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "knit")]
#[command(version)]
#[command(about = "Git for cross-repo feature work")]
pub struct Cli {
    /// Resolve commands against this bundle instead of cwd or workspace context.
    #[arg(long, global = true, value_name = "BUNDLE")]
    pub bundle: Option<String>,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(ValueEnum, Clone, Debug)]
pub enum FetchMode {
    /// Fetch both git repos and knit bundles (default).
    All,
    /// Fetch git repos only.
    Git,
    /// Fetch knit bundles only.
    Knit,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum GitCredentialOperation {
    Get,
    Store,
    Erase,
}

#[derive(ValueEnum, Clone, Copy, Debug, Default)]
pub enum HistoryRepoMatchArg {
    #[default]
    Any,
    All,
}

#[derive(ValueEnum, Clone, Copy, Debug, Default)]
pub enum HistoryGroupArg {
    Event,
    #[default]
    Commit,
    Bundle,
}

/// How fresh checkouts of project repositories choose where to push.
#[derive(Args, Clone, Debug, Default)]
pub struct CheckoutForkArgs {
    /// Push freshly cloned repositories to your fork, even where you can push upstream.
    #[arg(long, conflicts_with = "no_fork")]
    pub fork: bool,
    /// Push freshly cloned repositories upstream without checking push access.
    #[arg(long)]
    pub no_fork: bool,
    /// Organization to fork into; defaults to your own account.
    #[arg(long, conflicts_with = "no_fork")]
    pub owner: Option<String>,
}

#[derive(Args, Clone, Debug, Default)]
pub struct LogArgs {
    /// Boolean history expression: NOT > AND > OR; adjacency means AND. Fields: repo, view, bundle, since, until.
    #[arg(long, value_name = "EXPRESSION")]
    pub query: Option<String>,
    /// History reading: base ledger (project default), base with ongoing work, ongoing, landings, or all activity.
    #[arg(long, value_parser = ["base", "base-and-ongoing", "ongoing", "landings", "activity"], value_name = "SCOPE")]
    pub scope: Option<String>,
    /// Inspect every locally recorded bundle in the selected project.
    #[arg(long)]
    pub all: bool,
    /// Project id for --all. Defaults to the worktree bundle's project, then the workspace default.
    #[arg(long, requires = "all")]
    pub project: Option<String>,
    /// Match history involving these repo ids. Repeat for multiple repos.
    #[arg(short = 'r', long = "repo", value_name = "REPO")]
    pub repos: Vec<String>,
    /// Use a locally saved personal view or shared template as a repo filter.
    #[arg(long, value_name = "NAME")]
    pub view: Option<String>,
    /// Match any selected repo, or require all selected repos in one history group.
    #[arg(long = "repo-match", value_enum, default_value_t)]
    pub repo_match: HistoryRepoMatchArg,
    /// Group matching history by event, commit/node, or bundle.
    #[arg(long, value_enum, default_value_t)]
    pub group: HistoryGroupArg,
    /// Limit to an event kind. Repeat for multiple kinds.
    #[arg(long = "kind", value_name = "KIND")]
    pub kinds: Vec<String>,
    /// Show entries at or after this ISO date or relative date (plain dates mean midnight UTC).
    #[arg(long, alias = "after", value_name = "DATE")]
    pub since: Option<String>,
    /// Show entries at or before this ISO date or relative date (plain dates include that whole UTC day).
    #[arg(long, alias = "before", value_name = "DATE")]
    pub until: Option<String>,
    /// Match an entry message. Repeat to add patterns.
    #[arg(long, value_name = "PATTERN")]
    pub grep: Vec<String>,
    /// Require every --grep pattern instead of any one pattern.
    #[arg(long, requires = "grep")]
    pub all_match: bool,
    /// Match --grep patterns without regard to case.
    #[arg(short = 'i', long = "regexp-ignore-case")]
    pub ignore_case: bool,
    /// Treat --grep patterns as literal strings.
    #[arg(short = 'F', long = "fixed-strings")]
    pub fixed_strings: bool,
    /// Use extended regular expressions for --grep (default: Git basic syntax).
    #[arg(
        short = 'E',
        long = "extended-regexp",
        conflicts_with = "fixed_strings"
    )]
    pub extended_regexp: bool,
    /// Print one line per history entry.
    #[arg(long, conflicts_with = "json")]
    pub oneline: bool,
    /// Print a standalone JSON array of history entries.
    #[arg(long, conflicts_with = "oneline")]
    pub json: bool,
    /// Reverse the selected, limited page.
    #[arg(long)]
    pub reverse: bool,
    /// Skip this many matching entries before applying the count limit.
    #[arg(long, default_value_t = 0)]
    pub skip: usize,
    /// Show at most COUNT entries.
    #[arg(
        short = 'n',
        long = "max-count",
        visible_alias = "limit",
        value_name = "COUNT",
        num_args = 0..=1,
        default_missing_value = "10"
    )]
    pub limit: Option<usize>,
    /// Keep other repos' event details in a matching multi-repo group.
    #[arg(long = "full-context")]
    pub full_context: bool,
    /// Git-style shorthand for the latest N entries, for example `knit log -2`.
    #[arg(value_name = "-COUNT", allow_negative_numbers = true)]
    pub shorthand_limit: Option<String>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Create or reuse your GitHub fork of project repos and push their branches there.
    Fork {
        /// Repos to fork; every project repo when omitted.
        repo_ids: Vec<String>,
        /// Organization to fork into; defaults to your own account.
        #[arg(long)]
        owner: Option<String>,
        /// Show what would happen without creating forks or changing Git config.
        #[arg(long)]
        dry_run: bool,
        /// Print the results as JSON.
        #[arg(long)]
        json: bool,
        /// Replace a different push URL that origin already has.
        #[arg(long)]
        force: bool,
    },
    /// Set up credentials: bare `knit auth` is a guided menu for both token kinds — personal forge tokens (GitHub/GitLab/Bitbucket/Forgejo) and the separate hosted sync-service token (`r`); `knit auth --project NAME` wires one project's forge tokens.
    Auth {
        /// Scope the wizard to one project: use the default tokens or give the project its own.
        #[arg(long)]
        project: Option<String>,
        #[command(subcommand)]
        command: Option<AuthCommand>,
    },
    /// Continue a bundle on another machine.
    Handoff {
        #[command(subcommand)]
        command: HandoffCommand,
    },
    /// Initialize a reusable project repo template (like `git init`, for a project).
    Init {
        /// Project name.
        name: String,
        /// Repository references: owner/name, clone URL, or id=reference.
        repos: Vec<String>,
        /// Always create or reuse a fork.
        #[arg(long, conflicts_with = "no_fork")]
        fork: bool,
        /// Use repositories directly without checking push access.
        #[arg(long)]
        no_fork: bool,
        /// Organization to fork into; defaults to your own account.
        #[arg(long, conflicts_with = "no_fork")]
        owner: Option<String>,
        /// Write or refresh project-specific AGENTS.md guidance.
        #[arg(long)]
        agents: bool,
    },
    /// Refresh the workspace and active-project AGENTS.md guidance.
    Agents {
        /// Project name. Defaults to the active project; omitted in an ad-hoc workspace.
        project: Option<String>,
    },
    /// Manage reusable project repo templates.
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Inspect project source checkouts, configured bases, and open bundles.
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    /// Manage your saved per-project views (named bundle shapes).
    View {
        #[command(subcommand)]
        command: ViewCommand,
    },
    /// Manage sync remotes.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Act as a provider-neutral Git credential helper backed by a named remote.
    GitCredential {
        /// Named remote whose authenticated API brokers connected forge accounts.
        #[arg(long)]
        remote: String,
        /// Git credential-helper operation. Git appends this argument automatically.
        operation: GitCredentialOperation,
    },
    /// Clone a remote project export into a local Knit workspace.
    Clone {
        /// Absolute project URL (`https://host/owner/slug`), `owner/slug`, or a
        /// project id. The absolute URL is self-contained and unambiguous.
        project: String,
        /// Directory to create. Defaults to the project slug.
        target: Option<PathBuf>,
        /// Named sync remote. Defaults to the configured sync remote.
        #[arg(long)]
        remote: Option<String>,
        /// Remote base URL for legacy selectors. Do not combine with an absolute project URL.
        #[arg(long)]
        url: Option<String>,
        /// Remote token. Prefer KNIT_REMOTE_<NAME>_TOKEN or KNIT_REMOTE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// Authenticate the clone with a saved personal credential
        /// (`knit auth add`), selected by name and matched to the export's
        /// repository hosts. Repeat to select one credential per forge:
        /// `knit auth add work-github --provider github`, then `knit clone
        /// team-project --remote hosted --credential work-github`. Applies
        /// only to this clone's repositories, never to the remote's API, and
        /// is saved as the new workspace's repository assignments.
        #[arg(long = "credential", value_name = "NAME")]
        credentials: Vec<String>,
        /// Bundle to make active after clone. Defaults to the latest open exported bundle.
        #[arg(long = "active-bundle")]
        active_bundle: Option<String>,
        /// Only write project and bundle JSON; do not create feature worktrees.
        #[arg(long)]
        no_worktree: bool,
        /// Use a connected forge's HTTPS transport when SSH authentication fails.
        #[arg(long)]
        prefer_https: bool,
        /// Clone only the repos one of your saved views resolves to, and scope
        /// the workspace to that view. Extend it later with `knit view include
        /// <view> <repo>` followed by `knit pull`.
        #[arg(long, conflicts_with = "repos")]
        view: Option<String>,
        /// Clone only these repo ids (repeatable), saved as the absolute view
        /// `scope` that the workspace is then scoped to.
        #[arg(long = "repo", value_name = "REPO", value_delimiter = ',')]
        repos: Vec<String>,
        /// Print a machine-readable clone result document to stdout. Progress
        /// lines move to stderr.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        forks: CheckoutForkArgs,
    },
    /// Stage file changes inside tracked checkouts, like git add.
    Add {
        /// Limit staging to one or more repo ids or paths. Positional pathspecs then apply inside those repos.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Record only intent to add pathspecs, like git add -N.
        #[arg(short = 'N', long = "intent-to-add")]
        intent_to_add: bool,
        /// Stage modifications/deletions to tracked files only, like git add -u.
        #[arg(short = 'u', long)]
        update: bool,
        /// Optional repo selectors or pathspecs.
        args: Vec<String>,
    },
    /// Show the resolved bundle, create one (`knit bundle "feature title"`), or manage it.
    #[command(args_conflicts_with_subcommands = true)]
    Bundle {
        /// Title of a new bundle to create. With no title and no subcommand, shows the current bundle, or enters it with --cd.
        title: Option<String>,
        /// Project template to use. Defaults to the active project when present.
        #[arg(long)]
        project: Option<String>,
        /// Project repo id to include. Repeat to include several repos.
        #[arg(long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Include every project repo, including observed repos.
        #[arg(long)]
        all_repos: bool,
        /// Apply a saved view (named bundle shape). Conflicts with --repo/--all-repos.
        #[arg(long, value_name = "NAME")]
        view: Option<String>,
        /// Add a project repo on top of the resolved set. Repeatable.
        #[arg(long = "include", value_name = "REPO")]
        include: Vec<String>,
        /// Drop a repo from the resolved set. Repeatable.
        #[arg(long = "exclude", value_name = "REPO")]
        exclude: Vec<String>,
        /// Only update the bundle; do not create branches or worktrees.
        #[arg(long)]
        no_worktree: bool,
        /// Use each original repo checkout directly instead of creating a Knit worktree.
        #[arg(long)]
        in_place: bool,
        /// Do not fetch bases; prefer cached origin/<base>, then the local base.
        #[arg(long, conflicts_with = "from_local_base")]
        offline: bool,
        /// Start from local configured base branches without fetching origin.
        #[arg(long)]
        from_local_base: bool,
        /// Replace an existing bundle with the same slug.
        #[arg(long)]
        force: bool,
        /// Write an AGENTS.md tutorial for agents working in this Knit workspace.
        #[arg(long)]
        agents: bool,
        /// Start a shell in .knit/worktrees/<bundle>: with a title the bundle is created first, without one the resolved existing bundle is entered. Pass a repo selector to cd into that repo checkout instead.
        #[arg(long, value_name = "REPO", num_args = 0..=1, default_missing_value = "", conflicts_with = "no_worktree")]
        cd: Option<String>,
        #[command(subcommand)]
        command: Option<BundleCommand>,
    },
    /// Switch the fallback bundle for this workspace.
    Switch {
        /// Bundle id to make active.
        bundle: String,
        /// Set the workspace fallback bundle.
        #[arg(long)]
        workspace: bool,
    },
    /// Remove Knit-generated local state.
    Clean {
        /// Remove stored revert plans.
        #[arg(long)]
        plans: bool,
        /// Remove generated worktrees for the resolved bundle.
        #[arg(long)]
        worktrees: bool,
        /// Clean selected generated state for archived bundles.
        #[arg(long)]
        archived: bool,
        /// Remove clean merge worktrees for completed merge runs.
        #[arg(long = "merge-worktrees")]
        merge_worktrees: bool,
        /// Remove pinned checkouts of finished landing runs (succeeded,
        /// recovered, superseded, or failed more than three days ago).
        #[arg(long = "land-runs")]
        land_runs: bool,
        /// Remove all cleanable generated state.
        #[arg(long)]
        all: bool,
        /// Pass --force to git worktree remove.
        #[arg(long)]
        force: bool,
        /// With --archived --worktrees, also remove directories under
        /// finished or deleted bundles that are not git checkouts.
        #[arg(long)]
        leftovers: bool,
    },
    /// Show status for all repos in the resolved bundle.
    Status {
        /// Print a machine-readable status document to stdout instead of the table.
        #[arg(long)]
        json: bool,
    },
    /// Show cross-repo diffs against each repo base.
    ///
    /// For an archived bundle, or a repo whose checkout is gone, shows the
    /// committed change from local Git objects, without fetching.
    Diff {
        /// Compare tracked working state with the live head of each recorded PR/MR.
        #[arg(long)]
        published: bool,
        /// Show a compact diffstat instead of full patches.
        #[arg(long)]
        stat: bool,
        /// Optional repo ids or paths to limit the diff.
        repos: Vec<String>,
    },
    /// Fetch tracked repos and/or bundles.
    Fetch {
        /// Optional repo ids or paths to limit the git fetch.
        repos: Vec<String>,
        /// Fetch mode: --all (default), --git only, --knit only.
        #[arg(long, default_value = "all", value_name = "MODE")]
        mode: FetchMode,
        /// Named sync remote for knit fetch. Defaults to the configured sync remote.
        #[arg(long, value_name = "REMOTE")]
        remote: Option<String>,
        /// (Deprecated, use --git) Skip sync remote sync.
        #[arg(long, hide = true)]
        no_remote: bool,
    },
    /// Pull tracked repos. With no flags: inside a bundle pulls that bundle's
    /// checkouts; at the workspace base pulls every project source checkout and
    /// open bundle, reporting each.
    Pull {
        /// Optional repo ids or paths to limit a single-bundle pull.
        repos: Vec<String>,
        /// Pull every tracked repo. This is the default when no repos are passed.
        #[arg(long)]
        all: bool,
        /// Use git pull --rebase instead of the default fast-forward-only pull.
        #[arg(long)]
        rebase: bool,
        /// Allow git pull to run with uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Pull the tracked feature checkouts instead of original/base repo paths.
        #[arg(long)]
        feature: bool,
        /// Deprecated alias for --current.
        #[arg(long, hide = true)]
        main: bool,
        /// Fetch and safely fast-forward the active project's configured base branches.
        #[arg(long)]
        base: bool,
        /// Update the active project's source checkouts on their current branches.
        #[arg(long)]
        current: bool,
        /// Update every open bundle's checkouts from its remote artifact.
        #[arg(long)]
        bundles: bool,
        /// Also pull the current bundle artifact from a named sync remote.
        #[arg(long, value_name = "REMOTE")]
        remote: Option<String>,
        /// Skip configured sync remote sync for this pull.
        #[arg(long)]
        no_remote: bool,
        /// Union-merge the bundle ledger when the local and remote artifacts
        /// have diverged, instead of keeping local and warning.
        #[arg(long)]
        merge: bool,
        #[command(flatten)]
        forks: CheckoutForkArgs,
    },
    /// Push tracked feature branches.
    Push {
        /// Permit outgoing commits by authors other than git-config identity.
        #[arg(long)]
        allow_foreign_author: bool,
        /// Optional repo ids or paths to limit the push.
        repos: Vec<String>,
        /// Push every tracked repo. This is the default when no repos are passed.
        #[arg(long)]
        all: bool,
        /// Set each feature branch's upstream to origin/<branch>.
        #[arg(long)]
        set_upstream: bool,
        /// Force push, refusing when the remote branch moved since the last
        /// fetch. The safe way to push rewritten feature-branch history.
        #[arg(long)]
        force_with_lease: bool,
        /// Force push unconditionally. Prefer --force-with-lease.
        #[arg(long, conflicts_with = "force_with_lease")]
        force: bool,
        /// Also push the bundle artifact to these sync remotes. Repeat to push to multiple remotes and override push-sync config.
        #[arg(long, value_name = "REMOTE")]
        remote: Vec<String>,
        /// Skip history upload, including implicit bundle history; still push branches and artifacts.
        #[arg(long)]
        no_history: bool,
        /// Skip the remote bundle sync for this push.
        #[arg(long)]
        no_remote: bool,
    },
    /// Record and inspect named check verdicts on the bundle ledger.
    Check {
        #[command(subcommand)]
        command: CheckCommand,
    },
    /// Record a cross-repo known-good marker on each repo's configured base.
    #[command(args_conflicts_with_subcommands = true)]
    Tag {
        /// Tag name (creates `knit/<name>` in every tracked repo). With no name and no subcommand, lists tags.
        name: Option<String>,
        /// Extra note stored in the tag annotation and ledger node.
        #[arg(short = 'm', long = "message", value_name = "NOTE")]
        message: Option<String>,
        /// Limit tagging to one or more repo ids or paths (weakens the cross-repo claim).
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Create local tags and the ledger node without pushing to origin.
        #[arg(long)]
        no_push: bool,
        /// Record the ledger node only; do not create git tags.
        #[arg(long, conflicts_with = "no_push")]
        no_git: bool,
        #[command(subcommand)]
        command: Option<TagCommand>,
    },
    /// Internal trusted runtime entrypoint.
    #[command(hide = true)]
    RuntimeWorker {
        #[arg(value_parser = ["up", "down", "status"])]
        action: String,
        #[arg(long)]
        purge: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run a project command inside resolved bundle checkouts.
    Run {
        /// Configured project command name. Omit when passing a raw command after --.
        name: Option<String>,
        /// Target repo id or path. Overrides configured repos for named commands.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Run against every tracked repo.
        #[arg(long)]
        all: bool,
        /// List configured commands for the active bundle's project.
        #[arg(long)]
        list: bool,
        /// Overwrite an existing docker-compose.knit.yml (`knit run eject`).
        #[arg(long)]
        force: bool,
        /// With `knit run down`, also remove bundle-owned volumes and locally
        /// built Compose images. External volumes and explicitly tagged images
        /// are preserved.
        #[arg(long)]
        purge: bool,
        /// Print runtime status as JSON (`knit run status --json`).
        #[arg(long)]
        json: bool,
        /// Raw command to execute, for example `knit run -r web -- docker compose up`.
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Publish tracked feature branches to a code hosting provider.
    #[command(visible_alias = "request")]
    Publish {
        #[command(subcommand)]
        target: PublishCommand,
    },
    /// Create or show the landing plan. Use `knit land apply` to execute it.
    Land {
        /// Authoring version for newly generated plans; existing plans keep their semantics.
        #[arg(long, global = true, value_parser = ["0.1", "0.2"], default_value = "0.2")]
        schema_version: String,
        /// Land every recorded review object into this target branch. The target is
        /// stored in the plan and applied by Knit before checks and merging.
        #[arg(long, global = true, value_name = "BRANCH", conflicts_with = "lane")]
        target: Option<String>,
        /// Land through a named project lane. The lane resolves to a branch per
        /// repository and is stored in the generated plan.
        #[arg(long, global = true, value_name = "LANE", conflicts_with = "target")]
        lane: Option<String>,
        /// Resolved repository target used with artifact landing. Repeat as
        /// REPO=BRANCH. Hosted Knit resolves these values from project metadata.
        #[arg(
            long = "repo-target",
            global = true,
            value_name = "REPO=BRANCH",
            requires = "lane",
            conflicts_with = "target"
        )]
        repo_targets: Vec<String>,
        /// Repository the lane deliberately does not carry, used with artifact
        /// landing. Repeat per repository. Hosted Knit resolves these from the
        /// project's `landing.lanes.<name>.branches` null entries.
        #[arg(
            long = "repo-absent",
            global = true,
            value_name = "REPO",
            requires = "lane",
            conflicts_with = "target"
        )]
        repo_absent: Vec<String>,
        #[command(subcommand)]
        command: Option<LandCommand>,
    },
    /// Merge a bundle or branch into another branch or bundle.
    Merge {
        /// Bundle id or git ref to merge. Omit with --continue or --abort.
        source: Option<String>,
        /// Target branch or bundle id to merge into.
        #[arg(long)]
        into: Option<String>,
        /// Leave conflicts for manual resolution instead of rolling back this merge run.
        #[arg(long)]
        manual: bool,
        /// Fetch origin/<target> before preparing branch-target merge checkouts.
        #[arg(long)]
        fetch: bool,
        /// Push branch-target merge checkouts after the full run succeeds.
        #[arg(long)]
        push: bool,
        /// Set upstream while pushing branch-target merge checkouts.
        #[arg(long)]
        set_upstream: bool,
        /// Merge run id or path for status/show/push actions.
        #[arg(long)]
        run: Option<String>,
        /// Repo ids to push when using `knit merge push`.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Continue the latest manual merge run after conflicts have been resolved and committed.
        #[arg(long = "continue")]
        continue_run: bool,
        /// Abort the latest manual merge run and roll back successful steps from that run.
        #[arg(long)]
        abort: bool,
    },
    /// Cherry-pick commits recorded in another Knit bundle into the resolved bundle.
    #[command(name = "cherrypick", alias = "cherry-pick")]
    CherryPick {
        /// Source bundle id to copy recorded commits from.
        #[arg(long = "from", value_name = "BUNDLE")]
        from_bundle: String,
        /// Source bundle selectors: node id, commit group id, git SHA, HEAD, or HEAD~N.
        #[arg(required = true)]
        targets: Vec<String>,
        /// Limit cherry-picks to one or more repo ids or paths.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Show what would be cherry-picked without changing git or bundle state.
        #[arg(long)]
        dry_run: bool,
    },
    /// Reconcile local Knit state, or sync artifacts with the configured remotes.
    ///
    /// Bare `knit sync` records git commits made outside Knit into the bundle
    /// ledger (a local-only reconcile). The `push`/`pull` subcommands are the one
    /// way to move bundle, history, and view artifacts to and from the sync remotes.
    /// `knit push` moves git branches and syncs the artifact too (`--no-remote` skips it).
    Sync {
        #[command(subcommand)]
        command: Option<SyncCommand>,
        /// Put back commit groups an earlier sync turned into anonymous observed
        /// work, mapping each recorded commit onto the commit that replaced it,
        /// and drop those commits from the observation so history lists them once.
        /// Previews without `--apply`.
        #[arg(long)]
        repair_groups: bool,
        /// Write the restored commit groups found by `--repair-groups`.
        #[arg(long, requires = "repair_groups")]
        apply: bool,
    },
    /// Show and sync project-wide commit history.
    History {
        #[command(subcommand)]
        command: Option<HistoryCommand>,
    },
    /// Find Knit bundles related to paths touched in Git history.
    Related {
        /// Paths to inspect. With --repo, paths inside that repo from its root, as given (`./` and `../` from the current directory); otherwise `<repo-id>/<path>`, or a path from the current directory inside a checkout.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Repo id. Defaults to the repo containing cwd or a repo id prefix in the path.
        #[arg(short = 'r', long = "repo")]
        repo: Option<String>,
        /// Project id. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
        /// Maximum related Knit instances to show.
        #[arg(short = 'n', long = "limit", default_value_t = 10)]
        limit: usize,
        /// Maximum Git commits to inspect for the path query.
        #[arg(long = "commit-limit", default_value_t = 200)]
        commit_limit: usize,
        /// Pull Knit history from a remote before querying.
        #[arg(long)]
        pull: bool,
        /// Named sync remote used with --pull.
        #[arg(long)]
        remote: Option<String>,
    },
    /// Commit staged changes across tracked checkouts.
    ///
    /// Prints one line per repo with what it is about to commit before
    /// committing. Name repos to limit the commit; other checkouts are not
    /// staged, committed or recorded.
    Commit {
        /// Commit message to use in every repo with staged changes.
        #[arg(short, long, required_unless_present = "dry_run")]
        message: Option<String>,
        /// Stage every change first, then commit, like `git commit -a`. Covers
        /// every checkout of the bundle unless repos are named.
        #[arg(short = 'a', long = "all", alias = "stage")]
        all: bool,
        /// Limit the commit to one or more repo ids or paths, like `knit add --repo`.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repo_flags: Vec<String>,
        /// Print what each repo would commit, then stop without staging or committing.
        #[arg(long)]
        dry_run: bool,
        /// Optional repo ids or paths to limit the commit.
        repos: Vec<String>,
    },
    /// Re-sign this bundle's commits in place, on the same base.
    ///
    /// Trees, messages, authors and order are unchanged; only the signature
    /// and the resulting SHAs move, and every commit group is carried forward
    /// 1:1 onto the new SHAs. Signing uses this repo's git configuration —
    /// `commit.gpgsign`, `user.signingkey`, `gpg.format` — exactly as
    /// `git rebase --gpg-sign` would; with no signing key configured, git's
    /// own error is the answer. The rewritten branches are pushed with
    /// `--force-with-lease` and the bundle artifact and history follow to the
    /// sync remotes in the same command.
    Sign {
        /// Repo ids or paths to sign. Defaults to every tracked repo with unsigned bundle commits.
        repos: Vec<String>,
        /// Sign every tracked repo, not only a selection.
        #[arg(short, long)]
        all: bool,
        /// Re-sign commits that already carry a signature too.
        #[arg(long)]
        force: bool,
        /// Record the rewrite locally without pushing branches or syncing artifacts.
        #[arg(long)]
        no_push: bool,
    },
    /// Squash bundle commits into one commit per repository and one ledger group.
    Squash {
        /// Commit message. Repeat as <repo>=<message> to set one repo's message.
        #[arg(short, long, value_name = "[REPO=]MESSAGE")]
        message: Vec<String>,
    },
    /// Rebase bundle branches onto their refreshed bases: each recorded
    /// review's base (repository and branch, as `knit land update` uses it),
    /// otherwise the configured base.
    Rebase {
        /// Repo ids or paths to rebase. Defaults to every tracked repo.
        #[arg(conflicts_with_all = ["squash", "continue_rebase", "abort"])]
        repos: Vec<String>,
        #[arg(long, conflicts_with_all = ["continue_rebase", "abort"])]
        squash: bool,
        /// Commit message. Repeat as <repo>=<message> to set one repo's message.
        #[arg(short, long, requires = "squash", value_name = "[REPO=]MESSAGE")]
        message: Vec<String>,
        #[arg(long, conflicts_with_all = ["continue_rebase", "abort"])]
        offline: bool,
        #[arg(long = "continue", conflicts_with = "abort")]
        continue_rebase: bool,
        #[arg(long)]
        abort: bool,
    },
    /// Show bundle ledger entries.
    Log {
        #[command(flatten)]
        args: LogArgs,
    },
    /// Revert a bundle log entry across its affected repos.
    Revert {
        /// Bundle log selector: git commit SHA, node id, commit group id, HEAD, HEAD~N, or landed.
        target: String,
        /// Write or refresh a revert plan. This is the default when --apply is not passed.
        #[arg(long, conflicts_with = "apply")]
        plan: bool,
        /// Apply a previously planned revert.
        #[arg(long)]
        apply: bool,
        /// With `landed --apply`: land the revert PRs right away, as
        /// `knit land` followed by `knit land apply` would.
        #[arg(long)]
        land: bool,
    },
    /// Run a git command in tracked checkouts.
    Git {
        /// Target repo id or path. Repeat for multiple repos.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Run against every tracked repo.
        #[arg(long)]
        all: bool,
        /// Git arguments to pass through.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Show git details for a bundle log entry.
    Show {
        /// Bundle log selector: git commit SHA, node id, commit group id, HEAD, or HEAD~N.
        target: String,
        /// Resolve the selector across all locally recorded bundles in a project.
        #[arg(long)]
        all: bool,
        /// Project id for --all.
        #[arg(long, requires = "all")]
        project: Option<String>,
        /// Print the selected history entry as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Manage Knit workspace config.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Print bundled JSON schemas.
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Validate Knit workspace state and report repairable issues.
    Doctor,
    /// Upgrade workspace JSON files to the current additive schema.
    Migrate {
        /// Report required migrations without writing files.
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
pub enum SyncCommand {
    /// Push artifacts project-wide unless --bundle selects one bundle.
    /// Selection confines branch pushes, ledger writes (including force), history,
    /// plans and runs. KNIT_BUNDLE also scopes bundle and plan pushes.
    /// With no targets, push all routine families. Views, architecture and recipes
    /// are shared project data. Only --kg includes the knowledge graph.
    Push {
        #[command(flatten)]
        targets: SyncTargetArgs,
        /// Named sync remote(s). Repeat for several. Defaults to configured sync remotes.
        #[arg(long, value_name = "REMOTE")]
        remote: Vec<String>,
        /// Force-push bundle artifacts, overwriting the remote ledger only when it
        /// still matches this workspace's last successful push or pull. Applies to bundle targets only.
        #[arg(long)]
        force_with_lease: bool,
        /// Force-push bundle artifacts unconditionally. Prefer --force-with-lease.
        #[arg(long, conflicts_with = "force_with_lease")]
        force: bool,
    },
    /// Pull artifacts from the sync remotes. With no target flags, pulls bundle, history,
    /// and views for the resolved project/bundle. Repository membership and checkouts
    /// are unchanged unless --repos is passed.
    Pull {
        /// Compatibility no-op: artifact-only pull is already the default.
        #[arg(long)]
        artifacts_only: bool,
        /// Reconcile repository membership and clone missing repositories from the remote.
        #[arg(long)]
        repos: bool,
        #[command(flatten)]
        targets: SyncTargetArgs,
        /// Named sync remote(s). Repeat for several. Defaults to configured sync remotes.
        #[arg(long, value_name = "REMOTE")]
        remote: Vec<String>,
        #[command(flatten)]
        forks: CheckoutForkArgs,
    },
}

#[derive(clap::Args, Clone, Debug)]
pub struct SyncTargetArgs {
    /// Sync project bundles. On push, --bundle selects just one.
    #[arg(long)]
    pub bundles: bool,
    /// Sync project commit history events. On push, --bundle selects only
    /// that bundle's events (no base events) without changing the project cursor.
    #[arg(long)]
    pub history: bool,
    /// Sync your saved views for the project.
    #[arg(long)]
    pub views: bool,
    /// Sync editable landing plans and their execution/recovery receipts.
    #[arg(long)]
    pub plans: bool,
    /// Sync the project architecture artifact (produced by `urdir kg architecture`).
    #[arg(long)]
    pub architecture: bool,
    /// Sync the knowledge-graph viz slice (produced by `urdir kg viz`). The
    /// slice is often several MB, so it moves only with this explicit flag —
    /// never as part of `--all` or a bare invocation.
    #[arg(long)]
    pub kg: bool,
    /// Sync every routine artifact family (bundles, history, views, plans,
    /// architecture). This is also the default with no target flags. The
    /// knowledge-graph viz slice needs an explicit `--kg`.
    #[arg(long)]
    pub all: bool,
}

#[derive(Subcommand)]
pub enum HistoryCommand {
    /// Show local project history.
    List {
        /// Boolean expression (NOT > AND > OR); fields: repo, view, bundle, since, until.
        #[arg(long, value_name = "EXPRESSION")]
        query: Option<String>,
        /// Show only the latest N events.
        #[arg(short = 'n', long = "limit", default_value_t = 20)]
        limit: usize,
        /// Limit to a repo id.
        #[arg(long)]
        repo: Option<String>,
        /// Limit to a bundle id.
        #[arg(long)]
        bundle: Option<String>,
        /// Limit to an event kind (repeatable), e.g. commit.recorded or bundle.landed.
        #[arg(long = "kind", value_name = "KIND")]
        kinds: Vec<String>,
        /// Project id. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Record new local project history events from bundle ledgers.
    Refresh {
        /// Regenerate every event from the bundle artifacts, replacing recorded
        /// events that lack commit messages and author times. Events whose
        /// bundle artifact is gone are preserved.
        #[arg(long)]
        rebuild: bool,
        /// Project id. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BundleCommand {
    /// Materialize per-repo worktrees for the resolved bundle.
    Worktree,
    /// Pull one bundle from the sync remote: refresh its artifact, fetch its
    /// feature branches, and materialize fast-forwarded worktrees.
    Pull {
        /// Remote bundle slug to pull.
        slug: String,
        /// Print a machine-readable JSON document to stdout. Progress lines
        /// move to stderr.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        forks: CheckoutForkArgs,
    },
    /// Add repos or project repo ids to the current bundle.
    Add {
        /// Paths to local git repositories or project repo ids.
        #[arg(required = true)]
        repos: Vec<String>,
        /// Override the inferred base branch for raw repo paths and project repo ids.
        #[arg(long)]
        base: Option<String>,
        /// Use each original repo checkout directly instead of creating a Knit worktree.
        #[arg(long)]
        in_place: bool,
        /// Do not fetch bases; prefer cached origin/<base>, then the local base.
        #[arg(long, conflicts_with = "from_local_base")]
        offline: bool,
        /// Start from local configured base branches without fetching origin.
        #[arg(long)]
        from_local_base: bool,
        /// Only update the bundle; do not create branches or worktrees.
        #[arg(long)]
        no_worktree: bool,
    },
    /// Remove repos from the current bundle, tearing down their worktrees.
    Remove {
        /// Repo ids to remove from the current bundle.
        #[arg(required = true)]
        repos: Vec<String>,
        /// Keep the generated worktree on disk (tracking removal only).
        #[arg(long, conflicts_with = "delete_branch")]
        keep_worktree: bool,
        /// Also delete the local feature branch after removing the worktree.
        #[arg(long)]
        delete_branch: bool,
        /// Discard uncommitted or unpushed work when tearing down.
        #[arg(long)]
        force: bool,
    },
    /// Reshape the current bundle to match a saved view.
    ApplyView {
        /// Saved view name to apply.
        name: String,
        /// Keep generated worktrees for repos the view drops (tracking removal only).
        #[arg(long, conflicts_with = "delete_branch")]
        keep_worktree: bool,
        /// Also delete local feature branches for repos the view drops.
        #[arg(long)]
        delete_branch: bool,
        /// Discard uncommitted or unpushed work when tearing down dropped repos.
        #[arg(long)]
        force: bool,
    },
    /// List bundles in the workspace.
    List {
        /// Include every bundle state.
        #[arg(long)]
        all: bool,
        /// Include archived bundles.
        #[arg(long)]
        archived: bool,
        /// Include deleted bundles.
        #[arg(long)]
        deleted: bool,
        /// Print a machine-readable bundle list to stdout instead of the table.
        #[arg(long)]
        json: bool,
    },
    /// Archive dead bundles whose PRs are merged, closed, missing, or absent (--delete discards them instead).
    Prune {
        /// Apply pruning after listing candidate bundles.
        #[arg(long)]
        apply: bool,
        /// Discard dead bundle artifacts to .knit/deleted/bundles/ instead of archiving them as finished history.
        #[arg(long)]
        delete: bool,
        /// Refresh recorded PR states from GitHub before deciding. This is the default.
        #[arg(long, conflicts_with = "no_refresh")]
        refresh: bool,
        /// Use only cached recorded PR states without querying GitHub.
        #[arg(long)]
        no_refresh: bool,
        /// Treat bundles whose only uncommitted work is untracked files as dead work (the untracked files are discarded when worktrees are removed).
        #[arg(long)]
        untracked: bool,
        /// Report every bundle's prune status, including ones that are kept.
        #[arg(long)]
        report: bool,
        /// Remove all cleanup targets: worktrees, local branches, forced local branch deletion, origin branches, and remote bundle records.
        #[arg(long)]
        all: bool,
        /// Remove generated worktrees for each pruned bundle and orphaned worktree dirs.
        #[arg(long)]
        worktrees: bool,
        /// Pass --force to git worktree remove and discard uncommitted work in orphan worktree dirs.
        #[arg(long, requires = "worktrees")]
        force: bool,
        /// Delete local feature branches for each pruned bundle after generated worktrees are removed.
        #[arg(long)]
        branches: bool,
        /// Use `git branch -D` instead of `git branch -d` for local feature branches.
        #[arg(long = "force-branches", requires = "branches")]
        force_branches: bool,
        /// Delete matching feature branches from origin.
        #[arg(long = "remote-branches", requires = "branches")]
        remote_branches: bool,
        /// Scan the sync remote and archive orphaned bundle records; with --delete, remote records matching pruned bundles are deleted.
        #[arg(long = "remote-bundles")]
        remote_bundles: bool,
        /// Also prune finished (landed/archived) bundle artifacts. Requires
        /// --delete because it discards history artifacts.
        #[arg(long, requires = "delete")]
        archived: bool,
    },
    /// Mark a bundle done: archive its artifact and remove generated worktrees, keeping branches.
    Archive {
        /// Bundle id to archive.
        bundle: String,
        /// Optional reason to record on the archive node.
        #[arg(long)]
        reason: Option<String>,
        /// Keep generated worktrees on disk.
        #[arg(long = "keep-worktrees")]
        keep_worktrees: bool,
        /// Pass --force to git worktree remove.
        #[arg(long)]
        force: bool,
    },
    /// Restore an archived bundle to the open state.
    Restore {
        /// Bundle id to restore.
        bundle: String,
    },
    /// Move a bundle JSON artifact to .knit/deleted/bundles/ and archive its record on the sync remotes.
    Delete {
        /// Bundle id to delete.
        bundle: String,
        /// Required to delete a bundle artifact.
        #[arg(long)]
        force: bool,
        /// Remove clean generated worktrees for this bundle before deleting the artifact.
        #[arg(long)]
        worktrees: bool,
        /// Delete local feature branches for this bundle after generated worktrees are removed.
        #[arg(long)]
        branches: bool,
        /// Use `git branch -D` instead of `git branch -d` for local feature branches.
        #[arg(long = "force-branches", requires = "branches")]
        force_branches: bool,
        /// Delete matching feature branches from origin.
        #[arg(long = "remote-branches", requires = "branches")]
        remote_branches: bool,
    },
    /// Print the resolved bundle file path.
    Path,
    /// Print the resolved bundle JSON.
    Print,
    /// Validate the resolved bundle structure.
    Validate,
}

#[derive(Subcommand)]
pub enum WorkspaceCommand {
    /// Show source checkout and configured-base state for the active project.
    Status,
}

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// Set up forge access for this project (same as `knit auth setup`).
    Auth {
        #[arg(long)]
        project: Option<String>,
        #[arg(short = 'r', long = "repo")]
        repos: Vec<String>,
    },
    /// Add or update a repo in the active project.
    Add {
        /// Stable repo id inside the project.
        repo_id: String,
        /// Path to a local git repository, or a remote URL to clone.
        #[arg(value_name = "PATH_OR_URL")]
        repo_path: PathBuf,
        /// Fork the repository and push its branches to the fork (`knit fork`).
        #[arg(long, conflicts_with = "no_fork")]
        fork: bool,
        /// Use the repository directly without checking push access.
        #[arg(long)]
        no_fork: bool,
        /// Organization to fork into; defaults to your own account.
        #[arg(long, conflicts_with = "no_fork")]
        owner: Option<String>,
        /// Override the inferred base branch.
        #[arg(long)]
        base: Option<String>,
        /// Keep this repo out of default bundle starts.
        #[arg(long)]
        observe: bool,
        /// Write or refresh project-specific AGENTS.md guidance.
        #[arg(long)]
        agents: bool,
    },
    /// Change only a project repo's configured base branch.
    SetBase {
        /// Stable repo id inside the project.
        repo_id: String,
        /// New configured base branch.
        branch: String,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Open one project repo's reviews as drafts in `knit publish create`.
    ///
    /// Stored as `publish.draft` on the repo in the project JSON. Other repos
    /// keep opening ready for review; `knit publish create --draft` still
    /// makes every repo a draft. `false` removes the setting.
    SetDraft {
        /// Stable repo id inside the project.
        repo_id: String,
        /// `true` (the default when omitted) or `false`.
        #[arg(value_name = "true|false")]
        draft: Option<bool>,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Choose where `knit publish create` takes review titles and bodies.
    ///
    /// Without a repo this sets the project `publish.title` mode and
    /// `publish.body`; with a repo it sets `publish.repos.<repo>.title` and
    /// `bodyFile`. Body paths are relative to the bundle worktree root and
    /// `{repo}` expands to the repo id. `--clear` removes the title and body
    /// settings for that scope; draft settings are kept.
    SetPublish {
        /// Stable repo id inside the project. Omit for project-wide policy.
        repo_id: Option<String>,
        /// Project-wide: `commit-group`, `bundle-title`, or `file` (the body
        /// file's leading `Title:` line). With a repo: the literal title.
        #[arg(long)]
        title: Option<String>,
        /// Body file, e.g. `PR-{repo}.md`.
        #[arg(long, value_name = "PATH")]
        body_file: Option<String>,
        /// Project-wide body when no body file exists: `upstream-template` or `knit`.
        #[arg(long, value_parser = ["upstream-template", "knit"])]
        body_fallback: Option<String>,
        /// Remove the title and body settings for this scope.
        #[arg(long, conflicts_with_all = ["title", "body_file", "body_fallback"])]
        clear: bool,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// List projects in this workspace.
    List,
    /// Print a project JSON artifact.
    Show {
        /// Project name. Defaults to the active project.
        name: Option<String>,
    },
    /// Remove a project template JSON artifact, or specific repos from it.
    Remove {
        /// Project name.
        name: String,
        /// Remove only these repo ids from the project, leaving the template.
        /// Repeat for several. Required unless `--force` removes the template.
        #[arg(long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Required to remove the whole project artifact (ignored with --repo).
        #[arg(long)]
        force: bool,
    },
    /// Push the project JSON shape and repositories to a sync remote.
    Push {
        /// Project name. Defaults to the active project.
        name: Option<String>,
        /// Named sync remote. Defaults to the configured sync remote.
        #[arg(long)]
        remote: Option<String>,
        /// Delete remote repository records whose id is no longer in the local
        /// project shape, so the remote converges on the local repo set.
        #[arg(long)]
        prune: bool,
    },
    /// Write or refresh project-specific AGENTS.md guidance.
    Agents {
        /// Project name. Defaults to the active project.
        name: Option<String>,
    },
    /// Pull runtime/landing/commands from a repo-local knit.project.json.
    Pull {
        /// Project name. Defaults to the active project.
        name: Option<String>,
        /// Repo id that contains knit.project.json, usually the stack repo.
        #[arg(long)]
        repo: String,
        /// Refresh project AGENTS.md after pulling.
        #[arg(long)]
        agents: bool,
    },
    /// Manage named commands that `knit run` can execute.
    Command {
        #[command(subcommand)]
        command: ProjectRunCommandCli,
    },
}

#[derive(Subcommand)]
pub enum ProjectRunCommandCli {
    /// Add or replace a named project command.
    Set {
        /// Command name used by `knit run <name>`.
        name: String,
        /// Repo id to run in. Repeat for multiple repos.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Subdirectory inside each resolved checkout.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Environment variable to set, as KEY=VALUE. Repeat for several variables.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Command and args to execute.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// List project commands.
    List,
    /// Remove a project command.
    Remove {
        /// Command name.
        name: String,
    },
}

#[derive(Subcommand)]
pub enum ViewCommand {
    /// List your saved views for a project (`*` marks the default).
    List {
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Print a view, or with --repos the repos it resolves to.
    Show {
        /// View name. Omit to print the whole views document.
        name: Option<String>,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
        /// Print the resolved repo set instead of the raw view.
        #[arg(long)]
        repos: bool,
    },
    /// Create or replace a saved view.
    Save {
        /// View name.
        name: String,
        /// Seed set: `default` (delta over the project default set) or `none`
        /// (the include list is the complete repo set).
        #[arg(long, value_parser = ["default", "none"], value_name = "BASE")]
        base: Option<String>,
        /// Seed the view from an existing saved view, then apply the flags.
        #[arg(long, value_name = "VIEW", conflicts_with = "from_bundle")]
        from: Option<String>,
        /// Repo id to add on top of the seed set. Repeatable.
        #[arg(long = "include", value_name = "REPO")]
        include: Vec<String>,
        /// Repo id to drop from the seed set. Repeatable.
        #[arg(long = "exclude", value_name = "REPO")]
        exclude: Vec<String>,
        /// Derive the view from the current bundle's repos.
        #[arg(long)]
        from_bundle: bool,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Convert a delta view into an absolute repo list (base `none`), so it
    /// no longer follows changes to the project default set.
    Freeze {
        /// View name.
        name: String,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Add repos to a view's include list.
    Include {
        /// View name.
        name: String,
        /// Repo ids to add.
        #[arg(required = true)]
        repos: Vec<String>,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Add repos to a view's exclude list.
    Exclude {
        /// View name.
        name: String,
        /// Repo ids to exclude.
        #[arg(required = true)]
        repos: Vec<String>,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Drop repos from both a view's include and exclude lists.
    Unset {
        /// View name.
        name: String,
        /// Repo ids to remove from the view.
        #[arg(required = true)]
        repos: Vec<String>,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Set or clear the default view applied by new bundles.
    Default {
        /// View name to make the default.
        name: Option<String>,
        /// Clear the default view.
        #[arg(long, conflicts_with = "name")]
        clear: bool,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Delete a saved view.
    Rm {
        /// View name.
        name: String,
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Open the views file in $EDITOR.
    Edit {
        /// Project name. Defaults to the active project.
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum RemoteCommand {
    /// Add or replace a named sync remote.
    Add {
        /// Remote name, for example `hosted`.
        name: String,
        /// Remote base URL, for example `http://localhost:4000` or `https://host.example`.
        url: String,
        /// Optional remote token. Prefer KNIT_REMOTE_<NAME>_TOKEN or KNIT_REMOTE_TOKEN for shared workspaces.
        #[arg(long)]
        token: Option<String>,
        /// Read the remote token from stdin. Piped stdin reads to EOF; at a terminal the token is typed at a hidden prompt and submitted with Enter.
        #[arg(long, conflicts_with = "token")]
        token_stdin: bool,
        /// Store this remote in the user-level Knit config instead of the workspace. This is automatic outside a workspace.
        #[arg(long)]
        global: bool,
    },
    /// List configured remotes.
    List {
        /// Show only user-level remotes.
        #[arg(long)]
        global: bool,
    },
    /// Show a configured remote.
    Show {
        /// Remote name.
        name: String,
        /// Show only the user-level remote.
        #[arg(long)]
        global: bool,
    },
    /// Remove a configured remote.
    Remove {
        /// Remote name.
        name: String,
        /// Remove the user-level remote instead of the workspace remote.
        #[arg(long)]
        global: bool,
        /// Revoke the configured bearer token on the remote before removing it locally.
        #[arg(long, requires = "global")]
        revoke: bool,
    },
    /// List the remote projects visible to the resolved remote token.
    Projects {
        /// Named sync remote. Defaults to the configured sync remote.
        #[arg(long)]
        remote: Option<String>,
        /// Print a machine-readable JSON document to stdout.
        #[arg(long)]
        json: bool,
    },
    /// List your saved views for a remote project, before cloning it.
    Views {
        /// Project reference: `owner/slug`, a project slug, or an absolute project URL.
        project: String,
        /// Named sync remote. Defaults to the configured sync remote.
        #[arg(long)]
        remote: Option<String>,
        /// Remote base URL for legacy selectors. Do not combine with an absolute project URL.
        #[arg(long)]
        url: Option<String>,
        /// Print a machine-readable JSON document to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the current remote token without exposing its secret.
    AuthStatus {
        /// Remote name.
        name: String,
        /// Print the server response as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Install exact-host Git credential helpers for the remote's connected
    /// forges into the global Git config, removing stale knit entries.
    SyncHelpers {
        /// Remote name (must be configured in the user-level Knit config).
        name: String,
    },
    /// Store or clear a token for a remote. Without a token value, a terminal
    /// (--global) shows a hidden prompt; without one, --token-stdin reads a
    /// piped token up to EOF.
    Token {
        /// Remote name.
        name: String,
        /// Token value. Omit with --clear, or to be prompted at a terminal with --global.
        token: Option<String>,
        /// Read the token from stdin. Piped stdin reads to EOF; at a terminal the token is typed at a hidden prompt and submitted with Enter.
        #[arg(long, conflicts_with_all = ["token", "clear"])]
        token_stdin: bool,
        /// Remove the stored token.
        #[arg(long)]
        clear: bool,
        /// Store or clear the token in the user-level Knit config.
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Show Knit config (global, workspace, and effective when inside a workspace).
    Show {
        /// Show only the user-level config.
        #[arg(long)]
        global: bool,
    },
    /// Set a Knit config value.
    Set {
        /// Config key: advice, stealth, auto-tag, push-sync, sync-remote, or sync-remotes.
        key: String,
        /// Config value.
        value: String,
        /// Store the value in the user-level Knit config instead of the workspace.
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand)]
pub enum SchemaCommand {
    /// Print a bundled JSON Schema.
    Print {
        /// Schema name: bundle, project, merge-run, land-plan, land-run, config.
        name: String,
    },
}

// Parsed once per process; keeping the command fields together simplifies clap.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum PublishCommand {
    /// Push feature branches and create missing review objects (auto-detects each repo's host).
    ///
    /// Without a body from `--body-file` or publish policy, `PR-<repo>.md` in
    /// the bundle worktree root becomes that repo's review body, else `PR.md`
    /// becomes every repo's body. A leading `Title: <text>` line in it becomes
    /// the title unless `--title` or policy sets one. Set policy with
    /// `knit project set-publish`.
    Create {
        /// Permit outgoing commits by authors other than git-config identity.
        #[arg(long)]
        allow_foreign_author: bool,
        /// Optional repo ids or paths to limit creation.
        repos: Vec<String>,
        /// Read a bundle JSON artifact from this path instead of the local Knit workspace.
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        /// Write the updated bundle JSON artifact to this path.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Skip pushing feature branches. Branches must already exist on the remote.
        #[arg(long)]
        no_push: bool,
        /// Publish every selected repo's review against this one target branch.
        /// Default without a destination flag: each repo's recorded bundle base branch.
        #[arg(long, value_name = "BRANCH", conflicts_with = "lane")]
        target: Option<String>,
        /// Resolve each repo's review base from this project landing lane
        /// (`landing.lanes.<name>`), including per-repo branches, a default or
        /// wildcard, and `null` exclusions. Requires a project-backed workspace.
        #[arg(long, value_name = "LANE", conflicts_with_all = ["target", "from_artifact"])]
        lane: Option<String>,
        /// Create review objects for every tracked repo instead of only repos with recorded work.
        #[arg(long)]
        all: bool,
        /// Existing Git remote whose push URL holds the contribution (one selected repo).
        #[arg(long, conflicts_with = "from_artifact")]
        source_remote: Option<String>,
        /// Existing Git remote whose fetch URL owns the review base (one selected repo).
        #[arg(long, conflicts_with = "from_artifact")]
        target_remote: Option<String>,
        /// Create every selected review as a draft, overriding project and bundle policy.
        #[arg(long, conflicts_with = "ready")]
        draft: bool,
        /// Open this repository ready for review, overriding configured draft policy. Repeatable.
        #[arg(long, value_name = "REPO")]
        ready: Vec<String>,
        /// Open this repository as a draft, overriding configured policy. Repeatable.
        #[arg(long, value_name = "REPO")]
        draft_repo: Vec<String>,
        /// Set a repository's review title, overriding bundle and project policy. Repeatable.
        #[arg(long, value_name = "REPO=TEXT")]
        title: Vec<String>,
        /// Read a repository's review body relative to the bundle worktree root,
        /// instead of `PR-<repo>.md`, `PR.md` or policy. Repeatable.
        #[arg(long, value_name = "REPO=PATH")]
        body_file: Vec<String>,
        /// Preview targets, source branches, draft reasons, titles and body sources. No writes.
        #[arg(long)]
        dry_run: bool,
        /// Replace recorded merged/closed review objects with a fresh review round.
        #[arg(long)]
        renew: bool,
        /// Explicitly sync cross-links after creation. This is the default.
        #[arg(long, conflicts_with = "no_sync")]
        sync: bool,
        /// Skip the second phase that updates every review body with cross-links.
        #[arg(long)]
        no_sync: bool,
        /// Accepted for compatibility: publishing always sets each feature branch's upstream.
        #[arg(long, hide = true)]
        set_upstream: bool,
        /// Also push the bundle artifact to these sync remotes. Repeat to push to multiple remotes and override push-sync config.
        #[arg(long, value_name = "REMOTE")]
        remote: Vec<String>,
        /// Skip the remote bundle sync for this publish.
        #[arg(long)]
        no_remote: bool,
        /// Limit publishing to repos hosted on this provider (github, gitlab, forgejo, bitbucket). Default: every repo's own host.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Shorthand for `--provider github`.
        #[arg(long, conflicts_with = "provider")]
        github: bool,
    },
    /// Refresh recorded review metadata and rewrite Knit cross-link blocks.
    Sync {
        /// Optional repo ids or paths to limit the sync.
        repos: Vec<String>,
        /// Read a bundle JSON artifact from this path instead of the local Knit workspace.
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        /// Write the updated bundle JSON artifact to this path.
        #[arg(long)]
        out: Option<PathBuf>,
        /// The bundle's saved landing plan. With every review merged, the bundle closes only when this plan has no step left besides merges.
        #[arg(long, requires = "from_artifact")]
        plan: Option<PathBuf>,
        /// The bundle's project. Without a saved plan, the project's landing recipes decide whether steps besides merges are still due.
        #[arg(long, requires = "from_artifact")]
        project_file: Option<PathBuf>,
        /// Sync every tracked repo instead of only repos with recorded work or publications.
        #[arg(long)]
        all: bool,
        /// Limit the sync to repos hosted on this provider (github, gitlab, forgejo, bitbucket). Default: every repo's own host.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Shorthand for `--provider github`.
        #[arg(long, conflicts_with = "provider")]
        github: bool,
    },
    /// Show recorded review objects for the resolved bundle.
    Status {
        /// Optional repo ids or paths to limit the status.
        repos: Vec<String>,
        /// Show every tracked repo. This is the default when no repos are passed.
        #[arg(long)]
        all: bool,
        /// Fetch live mergeability, checks, and review state from the host.
        #[arg(long)]
        live: bool,
        /// Limit the status to repos hosted on this provider (github, gitlab, forgejo, bitbucket).
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Shorthand for `--provider github`.
        #[arg(long, conflicts_with = "provider")]
        github: bool,
    },
}

#[derive(Subcommand)]
pub enum CheckCommand {
    /// Run the project command of the same name and record the verdict.
    Run {
        /// Configured project command name (e.g. `ci`).
        name: String,
        /// Target repo id or path. Overrides configured repos.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repos: Vec<String>,
        /// Run against every tracked repo.
        #[arg(long)]
        all: bool,
    },
    /// Record a verdict computed elsewhere (another tool or a human).
    Record {
        /// Check name (e.g. `ci`, `functional`).
        name: String,
        /// Record the check as green.
        #[arg(long, conflicts_with = "fail")]
        pass: bool,
        /// Record the check as red.
        #[arg(long)]
        fail: bool,
        /// Optional human-readable detail stored with the verdict.
        #[arg(long)]
        detail: Option<String>,
    },
    /// Show the latest verdict per check and whether it is still fresh.
    Status,
}

#[derive(Subcommand)]
pub enum TagCommand {
    /// List `knit/*` tags across repos, marking partial sets.
    List,
    /// Show per-repo local/remote SHAs, the annotation subject, and ledger provenance.
    Show {
        /// Tag name without the `knit/` prefix.
        name: String,
    },
}

#[derive(Subcommand)]
pub enum LandCommand {
    /// List configured and saved destinations without generating or executing plans.
    Destinations {
        #[arg(long)]
        json: bool,
    },
    /// Display an exact authored plan without generating or executing it.
    Show {
        #[arg(long)]
        plan: PathBuf,
    },
    /// Generate an editable landing plan from recorded publications.
    Plan {
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        #[arg(long)]
        project_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        /// Landing provider to target (github, gitlab, forgejo, bitbucket).
        #[arg(long)]
        provider: Option<String>,
        /// Write the generated plan to a custom path.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace an existing plan file.
        #[arg(long)]
        force: bool,
    },
    /// Take steps out of the saved plan, such as a deployment you do not want to run.
    Remove {
        /// Step ids to remove, as `knit land` lists them.
        #[arg(required = true)]
        steps: Vec<String>,
        /// Plan file to edit; defaults to the bundle's plan for this destination.
        #[arg(long)]
        plan: Option<PathBuf>,
    },
    /// Validate an exact saved plan without executing it.
    Validate {
        /// Plan file to validate; defaults to the bundle's plan for this destination.
        #[arg(long)]
        plan: Option<PathBuf>,
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        #[arg(long)]
        project_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Pin an integration source branch into a newly authored plan file.
    Source {
        /// Saved plan to derive from. Never modified; a new file is authored.
        #[arg(long)]
        plan: PathBuf,
        /// Repository whose merge_branch step integrates the source branch.
        #[arg(long)]
        repo: String,
        /// Branch to resolve to its exact SHA and pin.
        #[arg(long)]
        branch: String,
        /// Refuse the authoring unless the branch resolves to this SHA.
        #[arg(long)]
        sha: Option<String>,
        /// Repository checkout to resolve from; defaults to the workspace.
        #[arg(long)]
        repo_root: Option<PathBuf>,
        /// New plan file to write. Must not exist and must not be a plan revision.
        #[arg(long)]
        out: PathBuf,
    },
    /// Read-only structural and live readiness preflight for a saved plan.
    Preflight {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        #[arg(long)]
        project_file: Option<PathBuf>,
        #[arg(long)]
        repo_roots: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Restore captured deployment state for an immutable run.
    Recover {
        #[arg(long)]
        plan: Option<PathBuf>,
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        #[arg(long)]
        repo_roots: Option<PathBuf>,
        #[arg(long)]
        run_out: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Execute a landing plan.
    Apply {
        /// Refuse execution unless the saved plan matches this reviewed canonical hash.
        #[arg(long)]
        expected_plan_hash: Option<String>,
        #[arg(long)]
        project_file: Option<PathBuf>,
        #[arg(long)]
        repo_roots: Option<PathBuf>,
        #[arg(long)]
        run_out: Option<PathBuf>,
        #[arg(long)]
        resume: bool,
        /// Execute deployment commands even when unchanged inputs could be reused.
        #[arg(long)]
        no_cache: bool,
        #[arg(long)]
        json: bool,
        /// Plan file to execute. Defaults to .knit/land-plans/<bundle>.land.json.
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Land even when required checks are missing, red, or stale.
        #[arg(long)]
        skip_checks: bool,
        /// Start even when steps declare requirements (programs, files,
        /// environment variables) this machine does not meet.
        #[arg(long)]
        skip_requirements: bool,
        /// First wait until every review the plan merges is ready: re-read its
        /// live readiness until running checks finish and mergeability is known,
        /// then apply. Stops at once on anything waiting cannot clear, such as a
        /// failed check, a closed review, requested changes or a conflict.
        #[arg(long, conflicts_with = "from_artifact")]
        wait: bool,
        /// How long --wait waits before giving up: seconds, or a value like
        /// 90s, 45m, 2h or 1h30m. Defaults to 1h.
        #[arg(long, value_name = "DURATION", requires = "wait", value_parser = crate::commands::land::parse_wait_timeout)]
        timeout: Option<std::time::Duration>,
        /// Keep generated bundle worktrees after a successful land.
        #[arg(long = "keep-worktrees")]
        keep_worktrees: bool,
        /// Read a bundle JSON artifact from this path and land PRs without a local Knit workspace.
        #[arg(long)]
        from_artifact: Option<PathBuf>,
        /// Write the updated bundle JSON artifact to this path.
        /// When omitted, the updated artifact is printed to stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Also push the landing plan before the run, and the landed bundle artifact after it, to these sync remotes. Repeat to push to multiple remotes and override push-sync config.
        #[arg(long, value_name = "REMOTE")]
        remote: Vec<String>,
        /// Skip the sync remotes: no plan push before the run (so no hosted landing ownership) and no bundle sync after landing.
        #[arg(long, conflicts_with = "remote")]
        no_remote: bool,
        /// After a successful land, tag the configured project bases as known-good. Optionally name it; defaults to the bundle slug.
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        tag: Option<String>,
        /// Do not auto-tag even when the `auto-tag` config default is on.
        #[arg(long, conflicts_with = "tag")]
        no_tag: bool,
        /// Artifact landing only: this destination finishes the bundle. Local
        /// landings read `terminal` from the project's landing config instead.
        #[arg(long, requires = "from_artifact")]
        terminal: bool,
        /// Artifact landing only: this destination is an intermediate stop and
        /// leaves the bundle open.
        #[arg(long, requires = "from_artifact", conflicts_with = "terminal")]
        intermediate: bool,
    },
    /// Create revert PRs for the merge steps a failed landing run completed.
    Rollback {
        /// Run file to roll back. Defaults to the latest run.
        #[arg(long)]
        run: Option<PathBuf>,
        /// Create the revert PRs. Without this flag the rollback is only previewed.
        #[arg(long)]
        apply: bool,
    },
    /// Release local landing locks left by a landing process that exited.
    ///
    /// A lock is released without asking when its owner exited and no step
    /// process it started is still running. Locks Knit cannot verify, such as
    /// those taken by earlier releases, need --confirm-quiescent. Locks of a
    /// running process are never released.
    Unlock {
        /// Also release locks whose owner exited but whose step processes
        /// cannot be verified, after checking nothing it started still runs.
        #[arg(long)]
        confirm_quiescent: bool,
    },
    /// Resume a failed or incomplete landing run.
    Resume {
        /// Confirm a landing gate. Repeat for multiple gates.
        #[arg(long, value_name = "STEP")]
        acknowledge: Vec<String>,
        /// Record a note with the acknowledgements.
        #[arg(long, requires = "acknowledge")]
        note: Option<String>,
        /// Record what you found for a step Knit cannot decide, as
        /// STEP=applied or STEP=absent, then continue. Repeat for more steps.
        #[arg(long, value_name = "STEP=applied|absent")]
        mark: Vec<String>,
        /// Emit the run receipt as JSON, including paused state.
        #[arg(long)]
        json: bool,
        /// Resume even when required checks are missing, red, or stale.
        #[arg(long)]
        skip_checks: bool,
        /// Run file to resume. Defaults to the latest run.
        #[arg(long)]
        run: Option<PathBuf>,
        /// Also push the landed bundle artifact to these sync remotes. Repeat to push to multiple remotes and override push-sync config.
        #[arg(long, value_name = "REMOTE")]
        remote: Vec<String>,
        /// Skip the remote bundle sync after landing.
        #[arg(long, conflicts_with = "remote")]
        no_remote: bool,
        /// Keep generated bundle worktrees after a successful land.
        #[arg(long = "keep-worktrees")]
        keep_worktrees: bool,
        /// After a successful land, tag the configured project bases as known-good. Optionally name it; defaults to the bundle slug.
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        tag: Option<String>,
        /// Do not auto-tag even when the `auto-tag` config default is on.
        #[arg(long, conflicts_with = "tag")]
        no_tag: bool,
    },
    /// Show the latest landing run or default plan status.
    Status {
        /// Run file to inspect. Defaults to the latest run.
        #[arg(long)]
        run: Option<PathBuf>,
    },
    /// Preflight each recorded PR's live landing readiness before applying.
    Check,
    /// Merge current PR base branches into feature branches and record the integration.
    Update {
        /// Optional repo ids or paths to limit the update.
        repos: Vec<String>,
        /// Update every tracked repo with a recorded PR. This is the default when no repos are passed.
        #[arg(long)]
        all: bool,
        /// Push feature branches after successful local updates.
        #[arg(long)]
        push: bool,
        /// Set each feature branch's upstream to origin/<branch> while pushing.
        #[arg(long)]
        set_upstream: bool,
        /// Record already-resolved local branch movements as a land update without running git merge.
        #[arg(long)]
        continue_merge: bool,
    },
}

#[derive(Subcommand)]
pub enum HandoffCommand {
    /// Checkpoint and publish this bundle for continuation elsewhere.
    Out {
        #[arg(long)]
        to: Option<String>,
        #[arg(short = 'm', long)]
        message: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check whether this machine can continue a remote bundle.
    Probe {
        project: Option<String>,
        slug: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Accept a published handoff and print its worktree root.
    In {
        project: String,
        slug: String,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        forks: CheckoutForkArgs,
    },
    /// Show the bundle's advisory handoff location.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Set up or update the sync remote token (hosted Knit service), verifying it against the server before saving.
    Remote {
        /// Remote name. Required without a terminal; interactively picked or typed when omitted.
        name: Option<String>,
        /// Service base URL, for example `https://host.example` or `http://localhost:4000`. Defaults to the remote's saved URL; prompted for a new remote.
        #[arg(long)]
        url: Option<String>,
        /// Read the token from stdin. Piped stdin reads to EOF; at a terminal the token is typed at a hidden prompt and submitted with Enter.
        #[arg(long)]
        token_stdin: bool,
        /// Save without contacting the server to verify it; the token is stored unverified.
        #[arg(long)]
        offline: bool,
    },
    /// Choose host defaults or project-only tokens, with optional repository scope.
    Setup {
        #[arg(long)]
        project: Option<String>,
        /// Limit editable repositories; setup still displays full-project coverage.
        #[arg(short = 'r', long = "repo")]
        repos: Vec<String>,
    },
    /// Save a named credential. `--token-stdin` reads a piped token to EOF (at a terminal it is typed at a hidden prompt, Enter submits); otherwise a terminal prompts hidden. `--token-env` stores a variable reference instead.
    Add {
        name: String,
        #[arg(long, value_parser = ["github", "gitlab", "bitbucket", "forgejo"])]
        provider: String,
        /// Forge hostname with an optional non-default `:port`; defaults to the provider's public host.
        #[arg(long)]
        host: Option<String>,
        /// Bitbucket Atlassian account email for an API token; omit for a repository access token.
        #[arg(long)]
        username: Option<String>,
        /// Which of the provider's token kinds this is, e.g. fine_grained_pat or atlassian_api_token.
        #[arg(long)]
        token_type: Option<String>,
        /// Store an environment variable reference instead of storing the token itself.
        #[arg(long, conflicts_with = "token_stdin")]
        token_env: Option<String>,
        /// Read the token from stdin, never from a command-line argument. Piped stdin reads to EOF; at a terminal the token is typed at a hidden prompt and submitted with Enter.
        #[arg(long)]
        token_stdin: bool,
        /// Explicitly rotate an existing named credential for all its assignments.
        #[arg(long)]
        replace: bool,
    },
    /// Assign a saved credential to selected repositories in a project.
    Use {
        name: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(short = 'r', long = "repo", required = true)]
        repos: Vec<String>,
    },
    /// Choose which saved credential is a host's default. The default serves every project on that forge unless overridden.
    Default {
        /// An existing credential name.
        name: String,
    },
    /// Show per-repository assignments and refresh the plain-Git credential include in the project's checkouts. --check also probes Git read access and sets the exit code.
    Status {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        check: bool,
        #[arg(long)]
        json: bool,
    },
    /// List named credentials and assignment counts, never token values.
    List,
    /// Remove an unused named credential from this machine.
    Remove { name: String },
    /// Allow saved and environment forge tokens to travel over plain HTTP to one origin (`host[:port]`). Loopback hosts are always allowed; every other HTTP origin is refused until allowed here.
    AllowHttp {
        /// Forge host with an optional non-default port, e.g. `forgejo.example.internal:3000`.
        host: String,
        /// Withdraw a previous allowance.
        #[arg(long)]
        revoke: bool,
    },
    /// Remove personal assignments. With none left, the project resumes existing Git/forge login behavior.
    Clear {
        #[arg(long)]
        project: Option<String>,
        /// Omit to clear every assignment in the project.
        #[arg(short = 'r', long = "repo")]
        repos: Vec<String>,
    },
    #[command(hide = true)]
    GitCredential {
        /// Named credential to serve (fixed selection).
        #[arg(long, conflicts_with = "resolve")]
        credential: Option<String>,
        #[arg(long, conflicts_with = "resolve")]
        host: Option<String>,
        #[arg(long, conflicts_with = "resolve")]
        path: Option<String>,
        /// Serve the credential Git asks for by resolving the request target
        /// against the current checkout's Knit context (dynamic helper used
        /// by generated repository config).
        #[arg(long, conflicts_with = "credential")]
        resolve: bool,
        /// Workspace root the request resolves against (with `--project`,
        /// for helpers generated by an installation with explicit context).
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Project id the request resolves against (with `--workspace`).
        #[arg(long)]
        project: Option<String>,
        operation: GitCredentialOperation,
    },
}
