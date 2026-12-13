use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::commands::cached::{self, Change, Options};
use crate::commands::{attach, daemon, doctor, session, setup, setup::SetupCommand, status, sync};

#[derive(Debug, Parser)]
#[command(name = "eternalMac")]
#[command(about = "Turn a Mac Mini into a personal devserver")]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Configure the server or client")]
    Setup {
        #[command(subcommand)]
        target: SetupCommand,
    },
    #[command(about = "Attach to a session")]
    Attach {
        session: Option<String>,
        #[arg(short = 'n', long = "new", value_name = "SESSION")]
        new_session: Option<String>,
    },
    #[command(about = "Show the current server status")]
    Status,
    #[command(about = "Run health checks on the local machine")]
    Doctor,
    #[command(about = "Manage sessions")]
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    #[command(about = "Manage sync pairs")]
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
    #[command(about = "Run daemon commands")]
    #[command(hide = true)]
    Daemon {
        #[command(subcommand)]
        target: DaemonAction,
    },
}

#[derive(Debug, Subcommand)]
enum SessionAction {
    #[command(about = "List sessions")]
    List,
    #[command(about = "Create a new session")]
    New { name: String },
    #[command(about = "Pin a session")]
    Pin { name: String },
    #[command(about = "Unpin a session")]
    Unpin { name: String },
}

#[derive(Debug, Subcommand)]
enum SyncAction {
    #[command(about = "Add a sync pair")]
    Add {
        name: String,
        #[arg(long)]
        local: String,
        #[arg(long)]
        remote: String,
        #[arg(long = "ignore", value_name = "PATTERN")]
        ignore_paths: Vec<String>,
        /// Use on-demand rclone access on a trusted single-user Mac
        #[arg(long)]
        cached: bool,
        #[command(flatten)]
        options: Options,
    },
    /// Edit a cached folder and remount it if active
    Configure {
        name: String,
        #[command(flatten)]
        options: Options,
        /// Replace the rclone exclusions (repeat for multiple patterns)
        #[arg(
            long = "ignore",
            value_name = "PATTERN",
            conflicts_with = "clear_ignores"
        )]
        ignore: Vec<String>,
        #[arg(long)]
        clear_ignores: bool,
    },
    /// Start or retry a cached folder
    Mount {
        name: String,
        #[arg(long, hide = true)]
        restore: bool,
    },
    /// Stop a cached folder after uploads finish
    Unmount {
        name: String,
        /// Reclaim verified clean disk cache after uploads finish
        #[arg(long)]
        clear_cache: bool,
    },
    /// Forget an ordinary replica after its Mutagen session is gone
    Forget { name: String },
    /// Unmount and forget a cached folder, preserving remote files
    Remove {
        name: String,
        /// Reclaim verified clean disk cache after uploads finish
        #[arg(long)]
        clear_cache: bool,
    },
    #[command(about = "List sync pairs")]
    List,
    #[command(about = "Show sync status")]
    Status,
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    #[command(about = "Start the daemon server")]
    Server,
    #[command(about = "Start the daemon client")]
    Client,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Setup {
            target: SetupCommand::Server,
        }) => setup::run_server(),
        Some(Command::Setup {
            target: SetupCommand::Client { server },
        }) => setup::run_client(server),
        Some(Command::Attach {
            session,
            new_session,
        }) => attach::run(session.as_deref(), new_session.as_deref()),
        Some(Command::Status) => status::run(),
        Some(Command::Doctor) => doctor::run(),
        Some(Command::Session {
            action: SessionAction::List,
        }) => session::list(),
        Some(Command::Session {
            action: SessionAction::New { name },
        }) => session::create(&name),
        Some(Command::Session {
            action: SessionAction::Pin { name },
        }) => session::pin_session(&name),
        Some(Command::Session {
            action: SessionAction::Unpin { name },
        }) => session::unpin_session(&name),
        Some(Command::Sync {
            action:
                SyncAction::Add {
                    name,
                    local,
                    remote,
                    ignore_paths,
                    cached,
                    options,
                },
        }) => {
            if cached {
                cached::change(
                    &name,
                    Change::Add {
                        local,
                        remote,
                        options,
                        ignore: ignore_paths,
                    },
                )
            } else {
                anyhow::ensure!(
                    options == Options::default(),
                    "cache options require --cached"
                );
                sync::add(&name, &local, &remote, &ignore_paths)
            }
        }
        Some(Command::Sync {
            action:
                SyncAction::Configure {
                    name,
                    options,
                    ignore,
                    clear_ignores,
                },
        }) => {
            let ignore = (clear_ignores || !ignore.is_empty()).then_some(ignore);
            cached::change(&name, Change::Configure { options, ignore })
        }
        Some(Command::Sync {
            action: SyncAction::Mount { name, restore },
        }) => cached::change(&name, Change::Mount { restore }),
        Some(Command::Sync {
            action: SyncAction::Unmount { name, clear_cache },
        }) => cached::change(
            &name,
            Change::Stop {
                remove: false,
                clear_cache,
            },
        ),
        Some(Command::Sync {
            action: SyncAction::Forget { name },
        }) => sync::forget(&name),
        Some(Command::Sync {
            action: SyncAction::Remove { name, clear_cache },
        }) => cached::change(
            &name,
            Change::Stop {
                remove: true,
                clear_cache,
            },
        ),
        Some(Command::Sync {
            action: SyncAction::List,
        }) => sync::list(),
        Some(Command::Sync {
            action: SyncAction::Status,
        }) => sync::status(),
        Some(Command::Daemon {
            target: DaemonAction::Server,
        }) => daemon::run_server(),
        Some(Command::Daemon {
            target: DaemonAction::Client,
        }) => daemon::run_client(),
        None => {
            use clap::CommandFactory;
            Cli::command().print_help()?;
            println!();
            Ok(())
        }
    }
}
