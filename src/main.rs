//! Binary entrypoint: loads `magnetize.toml`, builds the concrete
//! dependency graph (state store, downloader, torrent builder, Transmission
//! client, Telegram bot), recovers persisted jobs, and runs the dispatcher
//! until Ctrl-C.

use std::{net::IpAddr, process::ExitCode, sync::Arc, time::Duration};

use clap::Parser;
use teloxide::{Bot, types::ChatId};
use tracing_subscriber::EnvFilter;

use magnetize::{
    bot::{BotCore, TelegramNotifier, run_dispatcher},
    config::Config,
    downloader::HttpDownloader,
    error::{MagnetizeError, Result},
    manager::{JobManager, ManagerConfig},
    state::JsonStateStore,
    torrent::V1TorrentBuilder,
    traits::{Downloader, Notifier, StateStore, TorrentBuilder, TorrentEngine},
    transmission::TransmissionClient,
};

/// Endpoints tried in order for public-IP auto-detection.
const IP_ENDPOINTS: [&str; 2] = ["https://ifconfig.me", "https://api.ipify.org"];

/// Public-IP probe timeout.
const IP_TIMEOUT: Duration = Duration::from_secs(5);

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
    config: std::path::PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match run(&cli.config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "magnetize exited with an error");
            ExitCode::FAILURE
        }
    }
}

async fn run(config_path: &std::path::Path) -> Result<()> {
    let config = Config::load(config_path)?;
    tracing::info!(config = %config_path.display(), "loaded configuration");

    let public_ip = match &config.transmission.public_ip {
        Some(ip) => Some(ip.clone()),
        None => match detect_public_ip().await {
            Some(ip) => {
                tracing::info!(%ip, "auto-detected public IP");
                Some(ip.to_string())
            }
            None => {
                tracing::warn!("public-IP auto-detection failed; announcing no address");
                None
            }
        },
    };

    let bot = Bot::new(config.telegram.bot_token.clone());
    // Private-chat convention: each whitelisted user id doubles as a chat id.
    let owner_id = *config
        .telegram
        .allowed_user_ids
        .first()
        .ok_or_else(|| MagnetizeError::Config("allowed_user_ids is empty".into()))?;
    let chat_id = ChatId(owner_id);
    let notifier: Arc<dyn Notifier> = Arc::new(TelegramNotifier::new(
        bot.clone(),
        &config.telegram.allowed_user_ids,
    ));

    let manager = build_manager(&config, public_ip, notifier)?;
    manager.recover().await?;
    tracing::info!(
        jobs = manager.list_jobs().await.len(),
        "recovered job state"
    );

    let core = Arc::new(BotCore::new(
        manager.clone(),
        config.telegram.allowed_user_ids.clone(),
    ));
    run_dispatcher(bot, core, chat_id).await;
    manager.shutdown().await;
    tracing::info!("dispatcher stopped; shutdown complete");
    Ok(())
}

/// Assembles the concrete dependency graph around the [`JobManager`].
fn build_manager(
    config: &Config,
    public_ip: Option<String>,
    notifier: Arc<dyn Notifier>,
) -> Result<JobManager> {
    let store: Arc<dyn StateStore> = Arc::new(JsonStateStore::new(config.paths.state_file.clone()));
    let downloader: Arc<dyn Downloader> = Arc::new(HttpDownloader::new(
        config.download.min_free_space_mb,
        config.download.retry_attempts,
    )?);
    let builder: Arc<dyn TorrentBuilder> = Arc::new(V1TorrentBuilder::new());
    let engine: Arc<dyn TorrentEngine> =
        Arc::new(TransmissionClient::from_config(&config.transmission)?);
    let manager_config = ManagerConfig {
        paths: config.paths.clone(),
        download: config.download.clone(),
        peer_port: config.transmission.peer_port,
        public_ip,
    };
    Ok(JobManager::new(
        store,
        downloader,
        builder,
        engine,
        notifier,
        manager_config,
    ))
}

/// Queries the IP endpoints in order; returns the first response that parses
/// as an [`IpAddr`]. Never fatal — absence just means no announced address.
async fn detect_public_ip() -> Option<IpAddr> {
    let client = reqwest::Client::builder()
        .timeout(IP_TIMEOUT)
        .build()
        .ok()?;
    for url in IP_ENDPOINTS {
        let Ok(response) = client.get(url).send().await else {
            continue;
        };
        let Ok(body) = response.text().await else {
            continue;
        };
        if let Ok(ip) = body.trim().parse::<IpAddr>() {
            return Some(ip);
        }
    }
    None
}
