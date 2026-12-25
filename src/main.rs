//! Binary entrypoint: loads `magnetize.toml`, builds the concrete
//! dependency graph (state store, downloader, torrent builder, Transmission
//! client, Telegram bot), recovers persisted jobs, and runs the dispatcher
//! until Ctrl-C.

#![cfg_attr(not(test), warn(clippy::cognitive_complexity, clippy::too_many_lines))]

use std::{
    net::{IpAddr, SocketAddr},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use clap::Parser;
use teloxide::Bot;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use magnetize::{
    bot::{BotCore, TelegramNotifier, run_dispatcher},
    config::Config,
    downloader::HttpDownloader,
    error::Result,
    manager::{JobManager, ManagerConfig},
    rss::server,
    state::JsonStateStore,
    torrent::V1TorrentBuilder,
    traits::{Downloader, Notifier, StateStore, TorrentBuilder, TorrentEngine},
    transmission::TransmissionClient,
};

/// Endpoints tried in order for public-IP auto-detection.
const IP_ENDPOINTS: [&str; 2] = ["https://api.ipify.org", "https://ifconfig.me/ip"];

/// Public-IP probe timeout.
const IP_TIMEOUT: Duration = Duration::from_secs(5);

/// Grace period for the RSS feed server to drain after shutdown is cancelled.
const RSS_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(name = "magnetize", about = "VPS-to-BitTorrent Telegram bot", version)]
struct Cli {
    /// Path to magnetize TOML configuration file.
    #[arg(
        short,
        long,
        env = "MAGNETIZE_CONFIG",
        default_value = "/etc/magnetize/magnetize.toml"
    )]
    config: std::path::PathBuf,
    /// Generate a 256-bit hex secret for [rss] and exit.
    #[arg(long, help = "Generate a 256-bit hex secret for [rss] and exit")]
    generate_secret: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    // Parsed before tracing is initialized (and before any config file is
    // read): `--generate-secret` only needs the OS CSPRNG.
    let cli = Cli::parse();
    if cli.generate_secret {
        return match magnetize::rss::auth::generate_secret() {
            Ok(secret) => {
                println!("{secret}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("secret generation failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let started_at = std::time::Instant::now();
    match run(&cli.config, started_at).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "magnetize exited with an error");
            ExitCode::FAILURE
        }
    }
}

async fn run(config_path: &std::path::Path, started_at: std::time::Instant) -> Result<()> {
    let config = Config::load(config_path)?;
    tracing::info!(config = %config_path.display(), "loaded configuration");

    let public_ip = resolve_public_ip(&config).await;

    let bot = Bot::new(config.telegram.bot_token.clone());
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

    // Optional RSS feed server: the listener binds before the dispatcher
    // starts so a bad `bind_addr` fails fast with a clear error.
    let rss = start_rss_server(&config, manager.clone()).await?;

    let core = Arc::new(BotCore::new(
        manager.clone(),
        config.telegram.allowed_user_ids.clone(),
        config.rss.clone(),
        started_at,
    ));
    run_dispatcher(bot, core).await;
    if let Some((handle, shutdown)) = rss {
        drain_rss_server(handle, shutdown).await;
    }
    manager.shutdown().await;
    tracing::info!("dispatcher stopped; shutdown complete");
    Ok(())
}

/// The announced public IP: the configured value when present, otherwise
/// auto-detection (whose failure is only a warning — the tracker simply
/// learns no address).
async fn resolve_public_ip(config: &Config) -> Option<String> {
    if let Some(ip) = &config.transmission.public_ip {
        return Some(ip.clone());
    }
    match detect_public_ip().await {
        Some(ip) => {
            tracing::info!(%ip, "auto-detected public IP");
            Some(ip.to_string())
        }
        None => {
            tracing::warn!("public-IP auto-detection failed; announcing no address");
            None
        }
    }
}

/// Binds and spawns the optional RSS feed server, returning its task and
/// shutdown token; `None` when `[rss]` is not configured. The bind happens
/// eagerly so a bad `bind_addr` fails fast with a clear error.
async fn start_rss_server(
    config: &Config,
    manager: JobManager,
) -> Result<Option<(tokio::task::JoinHandle<Result<()>>, CancellationToken)>> {
    let Some(rss_cfg) = &config.rss else {
        return Ok(None);
    };
    let listener = server::bind(&rss_cfg.bind_addr).await?;
    if rss_cfg
        .bind_addr
        .parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_unspecified())
    {
        tracing::warn!(
            addr = %rss_cfg.bind_addr,
            "RSS feed server bound to an unspecified address: the feed is plain\n\
             HTTP with auth tokens in the URL path — terminate TLS in a reverse\n\
             proxy or publish the port on host loopback only"
        );
    }
    let app = server::router(
        Arc::new(manager.clone()),
        rss_cfg.clone(),
        config.telegram.allowed_user_ids.clone(),
    );
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(server::serve(listener, app, shutdown.clone()));
    tracing::info!(addr = %rss_cfg.bind_addr, "RSS feed server listening");
    Ok(Some((handle, shutdown)))
}

/// Cancels the RSS feed server and joins it with a grace period.
async fn drain_rss_server(
    handle: tokio::task::JoinHandle<Result<()>>,
    shutdown: CancellationToken,
) {
    shutdown.cancel();
    match tokio::time::timeout(RSS_SHUTDOWN_GRACE, handle).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => tracing::error!(%err, "RSS feed server exited with an error"),
        Ok(Err(err)) => tracing::error!(%err, "RSS feed server task failed"),
        Err(_) => tracing::error!("RSS feed server did not drain in time"),
    }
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

/// Queries the IP endpoints in order; returns the first successful response
/// that parses as an [`IpAddr`]. Never fatal — absence just means no
/// announced address.
async fn detect_public_ip() -> Option<IpAddr> {
    let client = reqwest::Client::builder()
        .timeout(IP_TIMEOUT)
        .build()
        .ok()?;
    for url in IP_ENDPOINTS {
        let Ok(response) = client.get(url).send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(body) = response.text().await else {
            continue;
        };
        if let Ok(ip) = body.trim().parse::<IpAddr>() {
            return Some(ip);
        }
    }
    None
}
