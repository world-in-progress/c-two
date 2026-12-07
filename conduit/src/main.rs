mod bridge;
mod relay;
mod version;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "c4",
    version = version::VERSION,
    about = "C-Two Compact Conduit — relay and private iroh bridge daemon",
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start a private bridge for iroh relay peers.
    Bridge(bridge::BridgeArgs),
    /// Start the C-Two HTTP relay server.
    Relay(relay::RelayArgs),
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Commands::Bridge(args) => bridge::run(args),
        Commands::Relay(args) => relay::run(args),
    }
}
