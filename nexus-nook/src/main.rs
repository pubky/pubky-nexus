use std::path::PathBuf;

use clap::{Parser, Subcommand};
use nexus_nook::{Config, Nook};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "nexus-nook",
    about = "An indexer with no database that writes each user's index into their homeserver"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the Nook and run until Ctrl-C.
    Run {
        /// The config file (see nexus-nook/nook.example.toml).
        #[arg(long)]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    match Cli::parse().command {
        Command::Run { config } => Nook::new(Config::from_file(&config)?)?.run().await,
    }
}
