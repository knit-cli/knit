// First, so its print macros replace the standard ones in every module below.
#[macro_use]
pub mod output;

pub mod advice;
pub mod auth;
pub mod auth_git;
pub mod author;
mod bounded_http;
pub mod checkout;
pub mod cli;
pub mod commands;
pub mod contribution;
pub mod git;
mod git_fallback;
pub mod history;
pub mod history_query;
pub mod ids;
pub mod model;
pub mod parallel;
pub mod paths;
pub mod pending;
pub mod providers;
pub mod repo_selectors;
pub mod retry;
pub mod review_base;
pub mod rewrite;
pub mod selectors;
pub mod status;
pub mod store;
pub mod time;
pub mod token_entry;
pub mod tracking;

use anyhow::Result;
use commands::PushForce;

pub use cli::{
    BundleCommand, CheckCommand, Cli, Commands, ConfigCommand, HistoryCommand, LandCommand,
    LogArgs, ProjectCommand, ProjectRunCommandCli, PublishCommand, RemoteCommand, SchemaCommand,
    SyncCommand, TagCommand, ViewCommand, WorkspaceCommand,
};

pub fn run(cli: Cli) -> Result<()> {
    auth::set_project_override(None);
    let bundle_context = cli.bundle.clone();
    store::set_bundle_override(cli.bundle);
    match cli.command {
        Commands::Auth { command, project } => {
            commands::auth::dispatch(command, project.as_deref())
        }
        Commands::Handoff { command } => match command {
            cli::HandoffCommand::Out {
                to,
                message,
                force,
                json,
            } => commands::handoff::handoff_out(to.as_deref(), message.as_deref(), force, json),
            cli::HandoffCommand::Probe {
                project,
                slug,
                workspace,
                json,
            } => commands::handoff::handoff_probe(
                project.as_deref(),
                slug.as_deref(),
                workspace.as_deref(),
                json,
            ),
            cli::HandoffCommand::In {
                project,
                slug,
                workspace,
                force,
                json,
                forks,
            } => {
                install_checkout_forks(forks);
                commands::handoff::handoff_in(&project, &slug, workspace.as_deref(), force, json)
            }
            cli::HandoffCommand::Status { json } => commands::handoff::handoff_status(json),
        },
        Commands::Fork {
            repo_ids,
            owner,
            dry_run,
            json,
            force,
        } => commands::fork::fork_repos(&repo_ids, owner.as_deref(), dry_run, json, force),
        Commands::Init {
            name,
            repos,
            agents,
            fork,
            no_fork,
            owner,
        } => commands::project::init_project_with_repos(
            &name,
            &repos,
            agents,
            commands::fork::ForkMode::from_flags(fork, no_fork),
            owner.as_deref(),
        ),
        Commands::Agents { project } => commands::refresh_agents(project.as_deref()),
        Commands::Project { command } => match command {
            ProjectCommand::Auth { project, repos } => {
                commands::auth::setup(project.as_deref(), &repos)
            }
            ProjectCommand::Add {
                repo_id,
                repo_path,
                base,
                observe,
                agents,
                fork,
                no_fork,
                owner,
            } => commands::project::add_project_repo_with_mode(
                &repo_id,
                &repo_path,
                base.as_deref(),
                observe,
                agents,
                (fork
                    || no_fork
                    || (commands::project::is_clone_url(&repo_path.to_string_lossy())
                        && !repo_path.exists()))
                .then(|| commands::fork::ForkMode::from_flags(fork, no_fork)),
                owner.as_deref(),
            ),
            ProjectCommand::SetBase {
                repo_id,
                branch,
                project,
            } => commands::set_project_repo_base(project.as_deref(), &repo_id, &branch),
            ProjectCommand::SetDraft {
                repo_id,
                draft,
                project,
            } => commands::set_project_repo_draft(
                project.as_deref(),
                &repo_id,
                draft.unwrap_or(true),
            ),
            ProjectCommand::SetPublish {
                repo_id,
                title,
                body_file,
                body_fallback,
                clear,
                project,
            } => commands::set_project_publish(
                project.as_deref(),
                repo_id.as_deref(),
                title.as_deref(),
                body_file.as_deref(),
                body_fallback.as_deref(),
                clear,
            ),
            ProjectCommand::List => commands::list_projects(),
            ProjectCommand::Show { name } => commands::show_project(name.as_deref()),
            ProjectCommand::Remove { name, repos, force } => {
                if repos.is_empty() {
                    commands::remove_project(&name, force)
                } else {
                    commands::remove_project_repos(&name, &repos)
                }
            }
            ProjectCommand::Push {
                name,
                remote,
                prune,
            } => commands::push_project_to_remote(name.as_deref(), remote.as_deref(), prune),
            ProjectCommand::Agents { name } => commands::refresh_project_agents(name.as_deref()),
            ProjectCommand::Pull { name, repo, agents } => {
                commands::pull_project_config(name.as_deref(), &repo, agents)
            }
            ProjectCommand::Command { command } => match command {
                ProjectRunCommandCli::Set {
                    name,
                    repos,
                    cwd,
                    env,
                    command,
                } => {
                    commands::set_project_run_command(&name, &repos, cwd.as_deref(), &env, &command)
                }
                ProjectRunCommandCli::List => commands::list_project_run_commands(),
                ProjectRunCommandCli::Remove { name } => {
                    commands::remove_project_run_command(&name)
                }
            },
        },
        Commands::Workspace { command } => match command {
            WorkspaceCommand::Status => commands::show_workspace_status(),
        },
        Commands::View { command } => match command {
            ViewCommand::List { project } => commands::list_views(project.as_deref()),
            ViewCommand::Show {
                name,
                project,
                repos,
            } => commands::show_view(name.as_deref(), project.as_deref(), repos),
            ViewCommand::Save {
                name,
                base,
                from,
                include,
                exclude,
                from_bundle,
                project,
            } => commands::save_view(
                &name,
                base.as_deref(),
                from.as_deref(),
                &include,
                &exclude,
                from_bundle,
                project.as_deref(),
            ),
            ViewCommand::Freeze { name, project } => {
                commands::freeze_view(&name, project.as_deref())
            }
            ViewCommand::Include {
                name,
                repos,
                project,
            } => commands::view_include(&name, &repos, project.as_deref()),
            ViewCommand::Exclude {
                name,
                repos,
                project,
            } => commands::view_exclude(&name, &repos, project.as_deref()),
            ViewCommand::Unset {
                name,
                repos,
                project,
            } => commands::view_unset(&name, &repos, project.as_deref()),
            ViewCommand::Default {
                name,
                clear,
                project,
            } => commands::set_default_view(name.as_deref(), clear, project.as_deref()),
            ViewCommand::Rm { name, project } => commands::remove_view(&name, project.as_deref()),
            ViewCommand::Edit { project } => commands::edit_views(project.as_deref()),
        },
        Commands::Remote { command } => match command {
            RemoteCommand::Add {
                name,
                url,
                token,
                token_stdin,
                global,
            } => commands::add_remote(&name, &url, token.as_deref(), token_stdin, global),
            RemoteCommand::List { global } => commands::list_remotes(global),
            RemoteCommand::Projects { remote, json } => {
                commands::list_remote_projects(remote.as_deref(), json)
            }
            RemoteCommand::Views {
                project,
                remote,
                url,
                json,
            } => commands::list_remote_views(&project, remote.as_deref(), url.as_deref(), json),
            RemoteCommand::AuthStatus { name, json } => commands::remote_auth_status(&name, json),
            RemoteCommand::SyncHelpers { name } => commands::sync_remote_helpers_command(&name),
            RemoteCommand::Show { name, global } => commands::show_remote(&name, global),
            RemoteCommand::Remove {
                name,
                global,
                revoke,
            } => commands::remove_remote(&name, global, revoke),
            RemoteCommand::Token {
                name,
                token,
                clear,
                token_stdin,
                global,
            } => commands::set_remote_token(&name, token.as_deref(), clear, token_stdin, global),
        },
        Commands::GitCredential { remote, operation } => {
            commands::run_git_credential_helper(&remote, operation)
        }
        Commands::Clone {
            project,
            target,
            remote,
            url,
            token,
            active_bundle,
            no_worktree,
            prefer_https,
            view,
            repos,
            credentials,
            json,
            forks,
        } => {
            install_checkout_forks(forks);
            commands::clone_project_from_remote(
                &project,
                target.as_deref(),
                remote.as_deref(),
                url.as_deref(),
                token.as_deref(),
                active_bundle.as_deref(),
                !no_worktree,
                prefer_https,
                commands::CloneScopeRequest {
                    view: view.as_deref(),
                    repos: &repos,
                },
                &credentials,
                json,
            )
        }
        Commands::Add {
            repos,
            intent_to_add,
            update,
            args,
        } => commands::stage_paths(&repos, &args, intent_to_add, update),
        Commands::Bundle {
            title,
            project,
            repos,
            all_repos,
            view,
            include,
            exclude,
            no_worktree,
            in_place,
            offline,
            from_local_base,
            force,
            agents,
            cd,
            command,
        } => match command {
            None => match title {
                Some(title) => commands::start_bundle(
                    &title,
                    project.as_deref(),
                    &repos,
                    all_repos,
                    view.as_deref(),
                    &include,
                    &exclude,
                    !no_worktree,
                    in_place,
                    bundle_base_mode(offline, from_local_base),
                    force,
                    agents,
                    cd.as_deref(),
                ),
                None => match cd.as_deref() {
                    Some(selector) => commands::enter_bundle_shell(selector),
                    None => commands::show_current_bundle(),
                },
            },
            Some(BundleCommand::Worktree) => commands::create_worktrees(),
            Some(BundleCommand::Pull { slug, json, forks }) => {
                install_checkout_forks(forks);
                commands::pull_bundle_by_slug(&slug, json)
            }
            Some(BundleCommand::Add {
                repos,
                base,
                in_place,
                offline,
                from_local_base,
                no_worktree,
            }) => commands::track_repo_selectors(
                &repos,
                base.as_deref(),
                !no_worktree,
                in_place,
                bundle_base_mode(offline, from_local_base),
            ),
            Some(BundleCommand::Remove {
                repos,
                keep_worktree,
                delete_branch,
                force,
            }) => commands::bundle_exclude(&repos, keep_worktree, delete_branch, force),
            Some(BundleCommand::ApplyView {
                name,
                keep_worktree,
                delete_branch,
                force,
            }) => commands::bundle_apply_view(&name, keep_worktree, delete_branch, force),
            Some(BundleCommand::List {
                all,
                archived,
                deleted,
                json,
            }) => commands::list_bundles(all, archived, deleted, json),
            Some(BundleCommand::Prune {
                apply,
                delete,
                force,
                refresh,
                no_refresh,
                untracked,
                report,
                all,
                worktrees,
                branches,
                force_branches,
                remote_branches,
                remote_bundles,
                archived,
            }) => {
                let refresh = refresh || !no_refresh;
                let worktrees = all || worktrees;
                let force = all || force;
                let branches = all || branches;
                let force_branches = all || force_branches;
                let remote_branches = all || remote_branches;
                let remote_bundles = all || remote_bundles;
                commands::prune_merged_bundles(
                    apply,
                    delete,
                    refresh,
                    untracked,
                    report,
                    worktrees,
                    force,
                    branches,
                    force_branches,
                    remote_branches,
                    remote_bundles,
                    archived,
                )
            }
            Some(BundleCommand::Archive {
                bundle,
                reason,
                keep_worktrees,
                force,
            }) => commands::archive_bundle(&bundle, reason.as_deref(), keep_worktrees, force),
            Some(BundleCommand::Restore { bundle }) => commands::restore_bundle(&bundle),
            Some(BundleCommand::Delete {
                bundle,
                force,
                worktrees,
                branches,
                force_branches,
                remote_branches,
            }) => commands::delete_bundle(
                &bundle,
                force,
                worktrees,
                branches,
                force_branches,
                remote_branches,
                false,
                None,
            ),
            Some(BundleCommand::Path) => commands::bundle_path(),
            Some(BundleCommand::Print) => commands::print_bundle(),
            Some(BundleCommand::Validate) => commands::validate_bundle(),
        },
        Commands::Switch { bundle, workspace } => commands::switch_bundle(&bundle, workspace),
        Commands::Clean {
            plans,
            worktrees,
            archived,
            merge_worktrees,
            land_runs,
            all,
            force,
            leftovers,
        } => commands::clean_generated(
            plans,
            worktrees,
            archived,
            merge_worktrees,
            land_runs,
            all,
            force,
            leftovers,
        ),
        Commands::Status { json } => commands::show_status(json),
        Commands::Diff {
            stat,
            published,
            repos,
        } => commands::show_diff(&repos, stat, published),
        Commands::Fetch {
            repos,
            mode,
            remote,
            no_remote,
        } => commands::fetch_repos(&repos, mode, remote.as_deref(), no_remote),
        Commands::Pull {
            repos,
            all,
            rebase,
            force,
            feature,
            main,
            base,
            current,
            bundles,
            remote,
            no_remote,
            merge,
            forks,
        } => {
            install_checkout_forks(forks);
            commands::pull(
                &repos,
                all,
                rebase,
                force,
                feature,
                main,
                base,
                current,
                bundles,
                remote.as_deref(),
                no_remote,
                merge,
            )
        }
        Commands::Push {
            allow_foreign_author,
            repos,
            all,
            set_upstream,
            force_with_lease,
            force,
            remote,
            no_remote,
            no_history,
        } => commands::push_repos(
            &repos,
            all,
            set_upstream,
            PushForce::from_flags(force_with_lease, force),
            allow_foreign_author,
            &remote,
            no_remote,
            no_history,
        ),
        Commands::Check { command } => match command {
            CheckCommand::Run { name, repos, all } => commands::run_check(&name, &repos, all),
            CheckCommand::Record {
                name,
                pass,
                fail,
                detail,
            } => {
                if pass == fail {
                    anyhow::bail!("Pass exactly one of --pass or --fail.");
                }
                commands::record_check(&name, pass, detail.as_deref())
            }
            CheckCommand::Status => commands::show_check_status(),
        },
        Commands::Tag {
            name,
            message,
            repos,
            no_push,
            no_git,
            command,
        } => match command {
            Some(TagCommand::List) => commands::list_tags(),
            Some(TagCommand::Show { name }) => commands::show_tag(&name),
            None => match name {
                Some(name) => {
                    commands::create_tag(&name, &repos, message.as_deref(), no_push, no_git)
                }
                None => {
                    if message.is_some() || !repos.is_empty() || no_push || no_git {
                        anyhow::bail!("Pass a tag name, for example `knit tag v1-launch`.");
                    }
                    commands::list_tags()
                }
            },
        },
        Commands::RuntimeWorker {
            action,
            purge,
            json,
        } => commands::runtime::worker(&action, purge, json),
        Commands::Run {
            name,
            repos,
            all,
            list,
            force,
            purge,
            json,
            args,
        } => commands::run_project_command(
            name.as_deref(),
            &repos,
            all,
            list,
            force,
            purge,
            json,
            &args,
        ),
        Commands::Publish { target } => match target {
            PublishCommand::Create {
                allow_foreign_author,
                source_remote,
                target_remote,
                repos,
                from_artifact,
                out,
                no_push,
                target,
                lane,
                all,
                draft,
                ready,
                draft_repo,
                title,
                body_file,
                dry_run,
                renew,
                sync,
                no_sync,
                set_upstream: _,
                remote,
                no_remote,
                provider,
                github,
            } => {
                let provider = effective_publish_provider(provider, github);
                let options = commands::publish::PublishOptions {
                    allow_foreign_author,
                    ready,
                    draft_repo,
                    title,
                    body_file,
                    dry_run,
                };
                match from_artifact {
                    Some(path) => {
                        commands::publish::create_publications_from_artifact_with_options(
                            &path,
                            out.as_deref(),
                            &repos,
                            all,
                            draft,
                            renew,
                            target.as_deref(),
                            lane.as_deref(),
                            sync || !no_sync,
                            !no_push,
                            provider.as_deref(),
                            &options,
                        )
                    }
                    None => commands::publish::create_publications_with_options(
                        source_remote.as_deref(),
                        target_remote.as_deref(),
                        &repos,
                        all,
                        draft,
                        renew,
                        target.as_deref(),
                        lane.as_deref(),
                        sync || !no_sync,
                        &remote,
                        no_remote,
                        provider.as_deref(),
                        &options,
                    ),
                }
            }
            PublishCommand::Sync {
                repos,
                from_artifact,
                out,
                plan,
                project_file,
                all,
                provider,
                github,
            } => {
                let provider = effective_publish_provider(provider, github);
                match from_artifact {
                    Some(path) => commands::sync_publications_from_artifact(
                        &path,
                        out.as_deref(),
                        plan.as_deref(),
                        project_file.as_deref(),
                        &repos,
                        all,
                        provider.as_deref(),
                    ),
                    None => commands::sync_publications(&repos, all, provider.as_deref()),
                }
            }
            PublishCommand::Status {
                repos,
                all,
                live,
                provider,
                github,
            } => {
                let provider = effective_publish_provider(provider, github);
                commands::show_publication_status(&repos, all, live, provider.as_deref())
            }
        },
        Commands::Land {
            schema_version,
            target,
            lane,
            repo_targets,
            repo_absent,
            command,
        } => {
            match command {
                None => {
                    if !repo_targets.is_empty() || !repo_absent.is_empty() {
                        anyhow::bail!(
                    "--repo-target/--repo-absent are only used with `knit land apply --from-artifact`"
                );
                    }
                    commands::land::land_default_version(
                        target.as_deref(),
                        lane.as_deref(),
                        &schema_version,
                    )
                }
                Some(LandCommand::Show { plan }) => {
                    commands::land::v2::show(&plan, target.as_deref(), lane.as_deref())
                }
                Some(LandCommand::Destinations { json }) => commands::land::v2::destinations(json),
                Some(LandCommand::Unlock { confirm_quiescent }) => {
                    commands::land::v2::unlock(confirm_quiescent)
                }
                Some(LandCommand::Remove { steps, plan }) => commands::land::v2::remove(
                    plan.as_deref(),
                    &steps,
                    target.as_deref(),
                    lane.as_deref(),
                ),
                Some(LandCommand::Validate {
                    plan,
                    from_artifact,
                    project_file,
                    json,
                }) => commands::land::v2::validate(
                    plan.as_deref(),
                    from_artifact.as_deref(),
                    project_file.as_deref(),
                    json,
                    target.as_deref(),
                    lane.as_deref(),
                ),
                Some(LandCommand::Source {
                    plan,
                    repo,
                    branch,
                    sha,
                    repo_root,
                    out,
                }) => commands::land::v2::source(
                    &plan,
                    &repo,
                    &branch,
                    sha.as_deref(),
                    repo_root.as_deref(),
                    &out,
                ),
                Some(LandCommand::Preflight {
                    plan,
                    from_artifact,
                    project_file,
                    repo_roots,
                    json,
                }) => commands::land::v2::preflight(
                    &plan,
                    from_artifact.as_deref(),
                    project_file.as_deref(),
                    repo_roots.as_deref(),
                    json,
                ),
                Some(LandCommand::Recover {
                    plan,
                    run,
                    from_artifact,
                    repo_roots,
                    run_out,
                    out,
                    apply,
                    json,
                }) => commands::land::v2::recover(
                    plan.as_deref(),
                    &run,
                    from_artifact.as_deref(),
                    repo_roots.as_deref(),
                    run_out.as_deref(),
                    out.as_deref(),
                    apply,
                    json,
                ),
                Some(LandCommand::Plan {
                    from_artifact,
                    project_file,
                    json,
                    provider,
                    out,
                    force,
                }) => {
                    if !repo_targets.is_empty() || !repo_absent.is_empty() {
                        anyhow::bail!(
                    "--repo-target/--repo-absent are only used with `knit land apply --from-artifact`"
                );
                    }
                    if schema_version == "0.1" {
                        if from_artifact.is_some() {
                            anyhow::bail!("artifact generation requires schema 0.2");
                        }
                        commands::generate_land_plan(
                            provider.as_deref(),
                            out.as_deref(),
                            force,
                            target.as_deref(),
                            lane.as_deref(),
                        )
                    } else {
                        commands::land::v2::generate(
                            from_artifact.as_deref(),
                            project_file.as_deref(),
                            out.as_deref(),
                            provider.as_deref(),
                            target.as_deref(),
                            lane.as_deref(),
                            force,
                            json,
                        )
                    }
                }
                Some(LandCommand::Apply {
                    expected_plan_hash,
                    project_file,
                    repo_roots,
                    run_out,
                    resume,
                    no_cache,
                    json,
                    plan,
                    from_artifact,
                    out,
                    remote,
                    no_remote,
                    skip_checks,
                    skip_requirements,
                    wait,
                    timeout,
                    keep_worktrees,
                    tag,
                    no_tag,
                    terminal,
                    intermediate,
                }) => match from_artifact {
                    Some(path) => {
                        if let Some(plan) = &plan {
                            if tag.is_some()
                                || no_tag
                                || terminal
                                || intermediate
                                || !repo_targets.is_empty()
                                || !repo_absent.is_empty()
                            {
                                anyhow::bail!("artifact exact-plan execution cannot override saved destinations/lifecycle or tag local bases");
                            }
                            let saved: serde_json::Value = crate::store::read_json(plan)?;
                            if target
                                .as_deref()
                                .is_some_and(|t| saved["targetBranch"] != t)
                                || lane.as_deref().is_some_and(|l| saved["lane"] != l)
                            {
                                anyhow::bail!(
                                    "requested destination differs from the exact saved plan"
                                );
                            }
                            if !resume && !skip_requirements {
                                commands::land::v2::refuse_artifact(plan, repo_roots.as_deref())?;
                            }
                            return commands::land::v2::apply(commands::land::v2::ArtifactApply {
                                plan,
                                artifact: &path,
                                project_file: project_file.as_deref(),
                                roots_file: repo_roots.as_deref(),
                                run_out: run_out.as_deref().ok_or_else(|| {
                                    anyhow::anyhow!("--run-out required for exact-plan execution")
                                })?,
                                out: out.as_deref().ok_or_else(|| {
                                    anyhow::anyhow!("--out required for exact-plan execution")
                                })?,
                                resume,
                                expected_plan_hash: expected_plan_hash.as_deref(),
                                flags: commands::land::v2::RunFlags {
                                    json_output: json,
                                    skip_checks,
                                    no_cache,
                                },
                            });
                        }
                        if expected_plan_hash.is_some() {
                            anyhow::bail!("--expected-plan-hash requires an exact --plan for artifact execution");
                        }
                        if tag.is_some() || no_tag {
                            anyhow::bail!(
                        "--tag/--no-tag need local checkouts and cannot be used with --from-artifact; tag afterwards with `knit tag <name> --bundle <slug>`."
                    );
                        }
                        let declared_terminal = match (terminal, intermediate) {
                            (true, _) => Some(true),
                            (_, true) => Some(false),
                            _ => None,
                        };
                        commands::apply_land_from_artifact(
                            &path,
                            out.as_deref(),
                            target.as_deref(),
                            lane.as_deref(),
                            &repo_targets,
                            &repo_absent,
                            declared_terminal,
                        )
                    }
                    None => {
                        if project_file.is_some()
                            || repo_roots.is_some()
                            || run_out.is_some()
                            || out.is_some()
                            || resume
                        {
                            anyhow::bail!("--project-file/--repo-roots/--run-out/--out/--resume are artifact execution flags; pass --from-artifact, or use local `knit land resume --run FILE`.");
                        }
                        if !repo_targets.is_empty() || !repo_absent.is_empty() {
                            anyhow::bail!(
                        "--repo-target/--repo-absent are only used with `knit land apply --from-artifact`"
                    );
                        }
                        commands::apply_land_plan(
                            plan.as_deref(),
                            &remote,
                            no_remote,
                            skip_checks,
                            skip_requirements,
                            keep_worktrees,
                            tag,
                            no_tag,
                            target.as_deref(),
                            lane.as_deref(),
                            expected_plan_hash.as_deref(),
                            json,
                            no_cache,
                            wait.then(|| {
                                timeout.unwrap_or(commands::land::DEFAULT_WAIT_TIMEOUT)
                            }),
                        )
                    }
                },
                Some(LandCommand::Rollback { run, apply }) => {
                    if target.is_some()
                        || lane.is_some()
                        || !repo_targets.is_empty()
                        || !repo_absent.is_empty()
                    {
                        anyhow::bail!("--target/--lane cannot be changed during rollback; the selection is stored in the landing plan.");
                    }
                    commands::rollback_land_run(run.as_deref(), apply)
                }
                Some(LandCommand::Resume {
                    acknowledge,
                    note,
                    mark,
                    json,
                    run,
                    remote,
                    no_remote,
                    skip_checks,
                    keep_worktrees,
                    tag,
                    no_tag,
                }) => {
                    if target.is_some()
                        || lane.is_some()
                        || !repo_targets.is_empty()
                        || !repo_absent.is_empty()
                    {
                        anyhow::bail!("--target/--lane cannot be changed during resume; the selection is stored in the landing plan.");
                    }
                    commands::resume_land_run(
                        run.as_deref(),
                        &remote,
                        no_remote,
                        skip_checks,
                        keep_worktrees,
                        tag,
                        no_tag,
                        &acknowledge,
                        note.as_deref(),
                        &mark,
                        json,
                    )
                }
                Some(LandCommand::Status { run }) => {
                    if target.is_some()
                        || lane.is_some()
                        || !repo_targets.is_empty()
                        || !repo_absent.is_empty()
                    {
                        anyhow::bail!("--target/--lane are not used by land status; inspect the stored plan instead.");
                    }
                    commands::show_land_status(run.as_deref())
                }
                Some(LandCommand::Check) => {
                    if target.is_some()
                        || lane.is_some()
                        || !repo_targets.is_empty()
                        || !repo_absent.is_empty()
                    {
                        anyhow::bail!("--target/--lane are applied during land apply; `knit land check` reports current review bases.");
                    }
                    commands::check_landing()
                }
                Some(LandCommand::Update {
                    repos,
                    all,
                    push,
                    set_upstream,
                    continue_merge,
                }) => {
                    if target.is_some()
                        || lane.is_some()
                        || !repo_targets.is_empty()
                        || !repo_absent.is_empty()
                    {
                        anyhow::bail!("--target/--lane are not used by land update; apply the plan once to retarget reviews, then run update.");
                    }
                    commands::update_land_branches(&repos, all, push, set_upstream, continue_merge)
                }
            }
        }
        Commands::Merge {
            source,
            into,
            manual,
            fetch,
            push,
            set_upstream,
            run,
            repos,
            continue_run,
            abort,
        } => commands::merge_command(
            source.as_deref(),
            into.as_deref(),
            manual,
            fetch,
            push,
            set_upstream,
            run.as_deref(),
            &repos,
            continue_run,
            abort,
        ),
        Commands::CherryPick {
            from_bundle,
            targets,
            repos,
            dry_run,
        } => commands::cherrypick_from_bundle(&from_bundle, &targets, &repos, dry_run),
        Commands::Sync {
            command,
            repair_groups,
            apply,
        } => match command {
            Some(_) if repair_groups => anyhow::bail!(
                "--repair-groups is part of the local reconcile; run `knit sync --repair-groups` without a subcommand."
            ),
            None if repair_groups => commands::sync::repair_commit_groups(apply),
            None => commands::sync_bundle(),
            Some(SyncCommand::Push {
                targets,
                remote,
                force_with_lease,
                force,
            }) => {
                let targets = commands::remote::SyncTargets::resolve(
                    targets.bundles,
                    targets.history,
                    targets.views,
                    targets.architecture,
                    targets.kg,
                    targets.all,
                )
                .with_plans(
                    targets.plans,
                    targets.bundles
                        || targets.history
                        || targets.views
                        || targets.architecture
                        || targets.kg
                        || targets.all,
                );
                commands::remote::sync_push(
                    targets,
                    &remote,
                    PushForce::from_flags(force_with_lease, force),
                )
            }
            Some(SyncCommand::Pull {
                targets,
                remote,
                artifacts_only: _,
                repos,
                forks,
            }) => {
                install_checkout_forks(forks);
                let targets = commands::remote::SyncTargets::resolve(
                    targets.bundles,
                    targets.history,
                    targets.views,
                    targets.architecture,
                    targets.kg,
                    targets.all,
                )
                .with_plans(
                    targets.plans,
                    targets.bundles
                        || targets.history
                        || targets.views
                        || targets.architecture
                        || targets.kg
                        || targets.all,
                );
                commands::remote::sync_pull(targets, &remote, repos)
            }
        },
        Commands::History { command } => match command {
            // `knit history --bundle x` reads as a filter, so the global bundle
            // flag stands in for the list filter when the subcommand omits it.
            None => commands::show_history(None, 20, None, bundle_context.as_deref(), &[], None),
            Some(HistoryCommand::List {
                query,
                limit,
                repo,
                bundle,
                kinds,
                project,
            }) => commands::show_history(
                project.as_deref(),
                limit,
                repo.as_deref(),
                bundle.or(bundle_context).as_deref(),
                &kinds,
                query.as_deref(),
            ),
            Some(HistoryCommand::Refresh { rebuild, project }) => {
                commands::refresh_history(project.as_deref(), rebuild)
            }
        },
        Commands::Related {
            paths,
            repo,
            project,
            limit,
            commit_limit,
            pull,
            remote,
        } => commands::show_related_history(
            project.as_deref(),
            repo.as_deref(),
            &paths,
            limit,
            commit_limit,
            pull,
            remote.as_deref(),
        ),
        Commands::Commit {
            message,
            all,
            repo_flags,
            dry_run,
            repos,
        } => commands::commit_staged(
            message.as_deref().unwrap_or_default(),
            all,
            &[repo_flags, repos].concat(),
            dry_run,
        ),
        Commands::Sign {
            repos,
            all,
            force,
            no_push,
        } => commands::sign::sign_bundle_commits(&repos, all, force, no_push),
        Commands::Squash { message } => commands::rewrite::squash(&message),
        Commands::Rebase {
            repos,
            squash,
            message,
            offline,
            continue_rebase,
            abort,
        } => commands::rewrite::rebase(
            &repos,
            squash,
            &message,
            offline,
            continue_rebase,
            abort,
        ),
        Commands::Log { args } => commands::show_log(&args, bundle_context.as_deref()),
        Commands::Revert {
            target,
            plan: _,
            apply,
            land,
        } => commands::revert_target(&target, apply, land),
        Commands::Git { repos, all, args } => commands::run_git(&args, &repos, all),
        Commands::Show {
            target,
            all,
            project,
            json,
        } => commands::show_target(
            &target,
            all,
            project.as_deref(),
            json,
            bundle_context.as_deref(),
        ),
        Commands::Config { command } => match command {
            ConfigCommand::Show { global } => commands::show_config(global),
            ConfigCommand::Set { key, value, global } => {
                commands::set_config_value(&key, &value, global)
            }
        },
        Commands::Schema { command } => match command {
            SchemaCommand::Print { name } => commands::print_schema(&name),
        },
        Commands::Doctor => commands::doctor_workspace(),
        Commands::Migrate { check } => commands::migrate_workspace(check),
    }
}

fn bundle_base_mode(offline: bool, from_local_base: bool) -> commands::BundleBaseMode {
    if from_local_base {
        commands::BundleBaseMode::Local
    } else if offline {
        commands::BundleBaseMode::CachedRemote
    } else {
        commands::BundleBaseMode::FreshRemote
    }
}

/// Resolve the effective publish provider filter: `--github` is sugar for
/// `--provider github`. `clap` already rejects passing both at once.
fn effective_publish_provider(provider: Option<String>, github: bool) -> Option<String> {
    if github {
        Some("github".to_string())
    } else {
        provider
    }
}

fn install_checkout_forks(forks: cli::CheckoutForkArgs) {
    commands::fork::set_checkout_forks(
        commands::fork::ForkMode::from_flags(forks.fork, forks.no_fork),
        forks.owner,
    );
}
