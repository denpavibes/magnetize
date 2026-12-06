// src/main.rs
use std::path::PathBuf;

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "magnetize", about = "VPS-to-BitTorrent Telegram bot")]
struct Cli {
    /// Path to magnetize TOML configuration file.
    #[arg(
        short,
        long,
        env = "MAGNETIZE_CONFIG",
        default_value = "/etc/magnetize/magnetize.toml"
    )]
    config: PathBuf,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    tracing::info!(config = %cli.config.display(), "magnetize skeleton initialized");
}
