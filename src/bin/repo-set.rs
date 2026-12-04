#[path = "../hooks.rs"]
mod hooks;
#[path = "../local.rs"]
mod local;
#[path = "../pool.rs"]
mod pool;
#[path = "../progress.rs"]
mod progress;
#[path = "../status.rs"]
mod status;

#[path = "repo-set/collection_config.rs"]
mod collection_config;
#[path = "repo-set/config.rs"]
mod repo_set_config;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use crossbeam_channel::unbounded;
use repo_set::config;
use repo_set::remote;
use std::path::PathBuf;
use std::process::ExitCode;

/// Manage a set of git repositories
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Specify the repo set root directory
    #[clap(short, long, num_args(1), value_name("DIR"), default_value = ".", value_hint = clap::ValueHint::DirPath)]
    root: PathBuf,

    /// Print debug information to debug.log in the root directory; repeat to increase detail
    #[arg(short, long, action = clap::ArgAction::Count)]
    debug: u8,

    /// Number of worker threads to use, defaults to an I/O-friendly count if not specified.
    #[arg(short, long, default_value_t = 0)]
    threads: usize,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum ListType {
    /// List remote repositories
    #[command(name = "--remote", visible_alias = "-r")]
    Remote,
    /// List local repositories
    #[command(name = "--local", visible_alias = "-l")]
    Local,
    /// List difference between local and remote repositories
    #[command(name = "--diff", visible_alias = "-d")]
    Diff,
    /// List local repositories that should be removed
    #[command(name = "--prune", visible_alias = "-p")]
    Superfluous,
}

#[derive(Subcommand)]
enum Commands {
    /// Create an initial configuration file
    Init,
    /// Clone all repositories in the set
    #[clap(alias = "c")]
    Clone {
        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// List repositories
    #[clap(alias = "ls")]
    List {
        #[command(subcommand)]
        mode: Option<ListType>,
    },
    /// Pull all local repositories
    #[clap(alias = "p")]
    Pull {
        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Fetch all local repositories without updating the working tree
    #[clap(alias = "f")]
    Fetch {
        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Push local repositories that are ahead of their tracking branch
    Push {
        /// Remote repository name, for example origin
        #[arg(value_name = "REPOSITORY")]
        repository: String,

        /// Refspec to push, for example HEAD:refs/heads/master
        #[arg(value_name = "REFSPEC")]
        refspec: String,

        /// Push option sent to the remote, may be specified multiple times;
        /// merged with the options from the configuration
        #[arg(long = "push-option", num_args(1), value_name = "OPTION")]
        push_option_cmd: Vec<String>,

        /// Delay between push attempts, for example 10s or 1m
        #[arg(long, value_name = "DURATION", default_value = "0s", value_parser = humantime::parse_duration)]
        sleep: std::time::Duration,

        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// List local repositories with an unclean working tree (git status --short)
    #[clap(alias = "s")]
    Status,
    /// List branches for each local repository
    #[clap(alias = "b")]
    Branch {
        /// Show only the current branch
        #[arg(long, default_value_t = false)]
        show_current: bool,
    },
    /// Switch to a branch in all local repositories that have it
    Switch {
        /// Branch name to switch to
        #[arg(value_name = "BRANCH")]
        branch: String,

        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Reset all local repositories, discarding local changes
    #[clap(alias = "r")]
    Reset {
        /// Reset the working tree to HEAD, discarding all local changes
        #[arg(long, required = true)]
        hard: bool,

        /// Commit or revspec to reset to (for example origin/master); defaults to HEAD
        #[arg(value_name = "COMMIT")]
        commit: Option<String>,

        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Remove untracked files and directories from all local repositories
    Clean {
        /// Force removal; without it, list what would be removed
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Stage changes in all local repositories
    #[clap(aliases = ["add", "a"])]
    Stage {
        /// Stage modifications and deletions of tracked files
        #[arg(short, long, required = true)]
        update: bool,

        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Commit staged changes in all local repositories
    Commit {
        /// Commit message
        #[arg(short, long, required = true, value_name = "MESSAGE")]
        message: String,

        /// Suppress progress output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Generate shell completion script
    #[clap(alias = "comp")]
    Completion {
        /// Shell to generate the completion script for
        #[arg(value_name = "SHELL")]
        shell: Shell,
    },
}

fn main() -> Result<ExitCode> {
    let mut cli = Cli::parse();

    if let Commands::Init = &cli.command {
        let path = repo_set_config::init(&cli.root)?;
        println!(
            "Created {}. Edit the remote settings before use.",
            path.display()
        );
        return Ok(ExitCode::SUCCESS);
    }

    if let Commands::Completion { shell } = &cli.command {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        generate(*shell, &mut cmd, name, &mut std::io::stdout());
        return Ok(ExitCode::SUCCESS);
    }

    let mut failed = 0;
    if let Some(roots) = collection_config::roots(&cli.root)? {
        for root in roots {
            cli.root = root;
            failed += run(&cli)?;
        }
    } else {
        failed += run(&cli)?;
    }

    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Run the command for one repo set; returns the number of repositories that failed.
fn run(cli: &Cli) -> Result<usize> {
    let repo_set_config = repo_set_config::RepoSetConfig::new(&cli.root)?;
    let config = &repo_set_config.common;
    let remote_list_cmd = config.remote_list_cmd()?;
    let base_url = config.remote_url()?;

    let repository_filter =
        config::RepositoryFilter::new(&config.repositories.include, &config.repositories.exclude)?;

    let push_options = repo_set_config.push_options();

    let remote = remote::Remote::new(
        &remote_list_cmd,
        &config.clone.post.cmd,
        &cli.root,
        &repository_filter,
        cli.debug,
    );
    let local = local::Local::new(&repository_filter, &cli.root, cli.debug > 0);

    if cli.debug > 0 {
        repo_set::debug::log(
            &cli.root,
            &format!(
                "[debug] using {} worker threads",
                pool::worker_count(cli.threads, usize::MAX)
            ),
        )?;
    }

    let mut failed = 0;
    match &cli.command {
        Commands::Clone { quiet } => {
            let repos = remote.repo_list()?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, repos.len());
            let consumer = progress::create_writer(
                receiver,
                repos.len(),
                workers,
                "Cloning",
                progress::Options {
                    term_progress: true,
                    quiet: *quiet,
                },
            );

            pool::for_each_io(&repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                let skip = local.repo_exist(&cli.root, r);
                let label = if skip { "Skipping" } else { "Cloning" };

                sender
                    .send(progress::Update::Start {
                        slot,
                        label,
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = if skip {
                    None
                } else {
                    let repo_url = format!("{}/{}", base_url, r);
                    remote
                        .clone(repo_url.as_ref(), dest.as_path())
                        .err()
                        .map(|e| format!("{e:#}"))
                };

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::List { mode } => match mode {
            Some(ListType::Remote) => status::remote(&remote)?,
            Some(ListType::Local) => status::local(&local, &cli.root)?,
            Some(ListType::Diff) => status::diff(&remote, &local, &cli.root)?,
            Some(ListType::Superfluous) => status::superfluous(&remote, &local, &cli.root)?,
            None => status::status(&remote, &local, &cli.root)?,
        },
        Commands::Pull { quiet } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Pulling",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                sender
                    .send(progress::Update::Start {
                        slot,
                        label: "Pulling",
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = remote.pull(dest.as_path()).err().map(|e| format!("{e:#}"));

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Fetch { quiet } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Fetching",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                sender
                    .send(progress::Update::Start {
                        slot,
                        label: "Fetching",
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = remote.fetch(dest.as_path()).err().map(|e| format!("{e:#}"));

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Push {
            repository,
            refspec,
            push_option_cmd,
            sleep,
            quiet,
        } => {
            let local_repos = local.repos(&cli.root)?;

            // Merge configured push options with those given on the command line.
            let mut options = push_options.clone();
            options.extend(push_option_cmd.iter().cloned());

            let (sender, receiver) = unbounded::<progress::Update>();

            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                1,
                "Pushing",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            let mut pushed = false;
            for r in &local_repos {
                let slot = 0;
                let mut dest = cli.root.clone();
                dest.push(r);

                let unpushed = remote.has_unpushed(dest.as_path());
                let skip = matches!(unpushed, Ok(false));
                let label = if skip { "Skipping" } else { "Pushing" };

                sender
                    .send(progress::Update::Start {
                        slot,
                        label,
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = match unpushed {
                    Ok(false) => None,
                    Ok(true) => {
                        if pushed && !sleep.is_zero() {
                            std::thread::sleep(*sleep);
                        }
                        pushed = true;
                        remote
                            .push(dest.as_path(), repository, refspec, &options)
                            .err()
                            .map(|e| format!("{e:#}"))
                    }
                    Err(e) => Some(format!("{e:#}")),
                };

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            }

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Status => status::dirty(&local, &cli.root)?,
        Commands::Branch { show_current: true } => status::current_branches(&local, &cli.root)?,
        Commands::Branch {
            show_current: false,
        } => status::branches(&local, &cli.root)?,
        Commands::Switch { branch, quiet } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Switching",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                let switchable = local.should_switch(dest.as_path(), branch);
                let skip = matches!(switchable, Ok(false));
                let label = if skip { "Skipping" } else { "Switching" };

                sender
                    .send(progress::Update::Start {
                        slot,
                        label,
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = match switchable {
                    Ok(false) => None,
                    Ok(true) => {
                        let previous = local.current_branch(dest.as_path()).ok().flatten();
                        match local.switch(dest.as_path(), branch) {
                            Ok(true) => {
                                let from = previous.as_deref().unwrap_or("(detached HEAD)");
                                sender
                                    .send(progress::Update::Note {
                                        slot,
                                        label: "Switched",
                                        message: format!("{from} -> {branch}"),
                                    })
                                    .unwrap();
                                None
                            }
                            Ok(false) => None,
                            Err(e) => Some(format!("{e:#}")),
                        }
                    }
                    Err(e) => Some(format!("{e:#}")),
                };

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Reset {
            hard: _,
            commit,
            quiet,
        } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Resetting",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                sender
                    .send(progress::Update::Start {
                        slot,
                        label: "Resetting",
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = local
                    .reset_hard(dest.as_path(), commit.as_deref())
                    .err()
                    .map(|e| format!("{e:#}"));

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Clean { force } if !*force => status::clean_preview(&local, &cli.root)?,
        Commands::Clean { .. } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Cleaning",
                progress::Options::default(),
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                sender
                    .send(progress::Update::Start {
                        slot,
                        label: "Cleaning",
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = local.clean(dest.as_path()).err().map(|e| format!("{e:#}"));

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Stage { update: _, quiet } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Staging",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                let stageable = local.has_stageable(dest.as_path());
                let skip = matches!(stageable, Ok(false));
                let label = if skip { "Skipping" } else { "Staging" };

                sender
                    .send(progress::Update::Start {
                        slot,
                        label,
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = match stageable {
                    Ok(false) => None,
                    Ok(true) => local
                        .stage_update(dest.as_path())
                        .err()
                        .map(|e| format!("{e:#}")),
                    Err(e) => Some(format!("{e:#}")),
                };

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Commit { message, quiet } => {
            let local_repos = local.repos(&cli.root)?;

            let (sender, receiver) = unbounded::<progress::Update>();

            let workers = pool::worker_count(cli.threads, local_repos.len());
            let consumer = progress::create_writer(
                receiver,
                local_repos.len(),
                workers,
                "Committing",
                progress::Options {
                    quiet: *quiet,
                    ..Default::default()
                },
            );

            pool::for_each_io(&local_repos, cli.threads, |slot, r| {
                let mut dest = cli.root.clone();
                dest.push(r);

                let staged = local.has_staged(dest.as_path());
                let skip = matches!(staged, Ok(false));
                let label = if skip { "Skipping" } else { "Committing" };

                sender
                    .send(progress::Update::Start {
                        slot,
                        label,
                        repo: r.to_string(),
                    })
                    .unwrap();

                let error = match staged {
                    Ok(false) => None,
                    Ok(true) => local
                        .commit(dest.as_path(), message)
                        .err()
                        .map(|e| format!("{e:#}")),
                    Err(e) => Some(format!("{e:#}")),
                };

                sender
                    .send(progress::Update::Finish { slot, error })
                    .unwrap();
            });

            drop(sender); // close the channel so the progress writer finishes
            failed += consumer.join().unwrap()?;
        }
        Commands::Init | Commands::Completion { .. } => {
            unreachable!("handled before loading config")
        }
    }

    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands, ListType};
    use clap::Parser;

    #[test]
    fn clone_command_accepts_no_repository_arguments() {
        let cli = Cli::try_parse_from(["repo-set", "clone"]).unwrap();
        assert!(matches!(cli.command, Commands::Clone { quiet: false }));
    }

    #[test]
    fn clone_command_rejects_repository_arguments_and_all_flag() {
        assert!(Cli::try_parse_from(["repo-set", "clone", "repo-a"]).is_err());
        assert!(Cli::try_parse_from(["repo-set", "clone", "--all"]).is_err());
        assert!(Cli::try_parse_from(["repo-set", "--host", "ssh://host", "clone"]).is_err());
    }

    #[test]
    fn push_requires_repository_and_refspec() {
        for args in [
            vec!["repo-set", "push"],
            vec!["repo-set", "push", "HEAD:refs/for/master"],
            vec!["repo-set", "push", "origin"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        let cli = Cli::try_parse_from([
            "repo-set",
            "push",
            "--push-option=m=#AS",
            "origin",
            "HEAD:refs/for/master",
        ])
        .unwrap();
        match cli.command {
            Commands::Push {
                repository,
                refspec,
                push_option_cmd,
                sleep,
                quiet,
            } => {
                assert_eq!(repository, "origin");
                assert_eq!(refspec, "HEAD:refs/for/master");
                assert_eq!(push_option_cmd, ["m=#AS"]);
                assert!(sleep.is_zero());
                assert!(!quiet);
            }
            _ => panic!("expected push command"),
        }
    }

    #[test]
    fn push_sleep_parses_durations_and_rejects_invalid_values() {
        for (value, expected) in [
            ("1s", std::time::Duration::from_secs(1)),
            ("250ms", std::time::Duration::from_millis(250)),
            ("0s", std::time::Duration::ZERO),
        ] {
            let cli = Cli::try_parse_from([
                "repo-set",
                "push",
                "--sleep",
                value,
                "origin",
                "HEAD:refs/for/master",
            ])
            .unwrap();
            match cli.command {
                Commands::Push { sleep, .. } => assert_eq!(sleep, expected),
                _ => panic!("expected push command"),
            }
        }
        for value in ["invalid", "-1s", "1"] {
            assert!(
                Cli::try_parse_from([
                    "repo-set",
                    "push",
                    "--sleep",
                    value,
                    "origin",
                    "HEAD:refs/for/master",
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn list_prune_option_uses_new_name() {
        let cli = Cli::try_parse_from(["repo-set", "list", "--prune"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::List {
                mode: Some(ListType::Superfluous)
            }
        ));
    }

    #[test]
    fn branch_command_parses_with_alias() {
        for arg in ["branch", "b"] {
            let cli = Cli::try_parse_from(["repo-set", arg]).unwrap();
            assert!(matches!(
                cli.command,
                Commands::Branch {
                    show_current: false
                }
            ));
            let cli = Cli::try_parse_from(["repo-set", arg, "--show-current"]).unwrap();
            assert!(matches!(
                cli.command,
                Commands::Branch { show_current: true }
            ));
        }
    }

    #[test]
    fn switch_requires_branch_argument() {
        assert!(Cli::try_parse_from(["repo-set", "switch"]).is_err());
        let cli = Cli::try_parse_from(["repo-set", "switch", "feature/demo"]).unwrap();
        match cli.command {
            Commands::Switch { branch, quiet } => {
                assert_eq!(branch, "feature/demo");
                assert!(!quiet);
            }
            _ => panic!("expected switch command"),
        }
    }

    #[test]
    fn quiet_option_parses_for_supported_subcommands() {
        for flag in ["--quiet", "-q"] {
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "clone", flag])
                    .unwrap()
                    .command,
                Commands::Clone { quiet: true }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "pull", flag])
                    .unwrap()
                    .command,
                Commands::Pull { quiet: true }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "fetch", flag])
                    .unwrap()
                    .command,
                Commands::Fetch { quiet: true }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "push", flag, "origin", "HEAD:refs/heads/main"])
                    .unwrap()
                    .command,
                Commands::Push { quiet: true, .. }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "switch", flag, "main"])
                    .unwrap()
                    .command,
                Commands::Switch { quiet: true, .. }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "reset", "--hard", flag])
                    .unwrap()
                    .command,
                Commands::Reset { quiet: true, .. }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "stage", "-u", flag])
                    .unwrap()
                    .command,
                Commands::Stage { quiet: true, .. }
            ));
            assert!(matches!(
                Cli::try_parse_from(["repo-set", "commit", "-m", "msg", flag])
                    .unwrap()
                    .command,
                Commands::Commit { quiet: true, .. }
            ));
            assert!(Cli::try_parse_from(["repo-set", "status", flag]).is_err());
            assert!(Cli::try_parse_from(["repo-set", "branch", flag]).is_err());
            assert!(Cli::try_parse_from(["repo-set", "list", flag]).is_err());
            assert!(Cli::try_parse_from(["repo-set", "clean", flag]).is_err());
        }
    }
}
