use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use nexus_nook::{Config, Nook};
use pubky::Keypair;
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
    /// Dev helper: approves an enrollment link as a user, in place of Pubky Ring. For testnets.
    Approve {
        /// The config file, for the network to join.
        #[arg(long)]
        config: PathBuf,
        /// The user's secret key file, in pkarr's format (64 hex characters).
        #[arg(long)]
        secret_file: PathBuf,
        /// The `pubkyauth://` link `POST /enroll` answered.
        url: String,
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
        Command::Approve {
            config,
            secret_file,
            url,
        } => {
            let nook = Nook::new(Config::from_file(&config)?)?;
            let keypair = Keypair::from_secret_key_file(&secret_file)
                .with_context(|| format!("reading {}", secret_file.display()))?;
            let user = keypair.public_key().z32();
            nook.pubky()
                .signer(keypair)
                .approve_auth(&url)
                .await
                .context("approving the link")?;
            println!("Approved as {user}");
            Ok(())
        }
    }
}
