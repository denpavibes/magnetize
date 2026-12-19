use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::Deserialize;
use url::Url;

use crate::error::{MagnetizeError, Result};

pub mod rss;

pub use rss::RssConfig;

const REDACTED: &str = "[REDACTED]";

fn default_torrents_dir() -> PathBuf {
    PathBuf::from("/var/magnetize/torrents")
}
fn default_downloads_dir() -> PathBuf {
    PathBuf::from("/var/magnetize/downloads")
}
fn default_staging_dir() -> PathBuf {
    PathBuf::from("/var/magnetize/staging")
}
fn default_state_file() -> PathBuf {
    PathBuf::from("/var/magnetize/state.json")
}
fn default_peer_port() -> u16 {
    51413
}
fn default_piece_size_kib() -> u32 {
    2048
}
fn default_max_concurrent() -> usize {
    2
}
fn default_min_free_space_mb() -> u64 {
    2048
}
fn default_retry_attempts() -> u32 {
    3
}

fn default_telegram() -> TelegramConfig {
    TelegramConfig {
        bot_token: String::new(),
        allowed_user_ids: Vec::new(),
    }
}

fn default_paths() -> PathsConfig {
    PathsConfig {
        torrents_dir: default_torrents_dir(),
        downloads_dir: default_downloads_dir(),
        staging_dir: default_staging_dir(),
        state_file: default_state_file(),
    }
}

fn default_transmission() -> TransmissionConfig {
    TransmissionConfig {
        rpc_url: String::new(),
        username: String::new(),
        password: String::new(),
        peer_port: default_peer_port(),
        public_ip: None,
    }
}

fn default_download() -> DownloadConfig {
    DownloadConfig {
        piece_size_kib: default_piece_size_kib(),
        max_concurrent: default_max_concurrent(),
        min_free_space_mb: default_min_free_space_mb(),
        retry_attempts: default_retry_attempts(),
    }
}

/// Root of `magnetize.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_telegram")]
    pub telegram: TelegramConfig,
    #[serde(default = "default_paths")]
    pub paths: PathsConfig,
    #[serde(default = "default_transmission")]
    pub transmission: TransmissionConfig,
    #[serde(default = "default_download")]
    pub download: DownloadConfig,
    /// Optional RSS 2.0 feed server settings; `None` disables the server.
    #[serde(default)]
    pub rss: Option<RssConfig>,
}

/// Telegram bot credentials and the zero-trust user whitelist.
#[derive(Clone, Deserialize)]
pub struct TelegramConfig {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("bot_token", &REDACTED)
            .field("allowed_user_ids", &self.allowed_user_ids)
            .finish()
    }
}

/// Filesystem layout shared by the systemd and Docker deployments.
#[derive(Debug, Clone, Deserialize)]
pub struct PathsConfig {
    #[serde(default = "default_torrents_dir")]
    pub torrents_dir: PathBuf,
    #[serde(default = "default_downloads_dir")]
    pub downloads_dir: PathBuf,
    #[serde(default = "default_staging_dir")]
    pub staging_dir: PathBuf,
    #[serde(default = "default_state_file")]
    pub state_file: PathBuf,
}

/// Transmission JSON-RPC endpoint and peer advertisement settings.
#[derive(Clone, Deserialize)]
pub struct TransmissionConfig {
    #[serde(default)]
    pub rpc_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_peer_port")]
    pub peer_port: u16,
    #[serde(default)]
    pub public_ip: Option<String>,
}

impl fmt::Debug for TransmissionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransmissionConfig")
            .field("rpc_url", &self.rpc_url)
            .field("username", &self.username)
            .field("password", &REDACTED)
            .field("peer_port", &self.peer_port)
            .field("public_ip", &self.public_ip)
            .finish()
    }
}

/// Download pipeline tuning knobs.
#[derive(Debug, Clone, Deserialize)]
pub struct DownloadConfig {
    #[serde(default = "default_piece_size_kib")]
    pub piece_size_kib: u32,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(default = "default_min_free_space_mb")]
    pub min_free_space_mb: u64,
    #[serde(default = "default_retry_attempts")]
    pub retry_attempts: u32,
}

impl Config {
    /// Reads and validates `magnetize.toml` from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|err| MagnetizeError::io(path, err))?;
        Self::from_str(&raw)
    }

    /// Enforces every schema constraint from the implementation plan.
    pub fn validate(&self) -> Result<()> {
        if self.telegram.bot_token.trim().is_empty() {
            return Err(MagnetizeError::Config(
                "telegram.bot_token must not be empty".into(),
            ));
        }
        if self.telegram.allowed_user_ids.is_empty() {
            return Err(MagnetizeError::Config(
                "telegram.allowed_user_ids must list at least one user".into(),
            ));
        }
        let rpc_url = Url::parse(&self.transmission.rpc_url).map_err(|err| {
            MagnetizeError::Config(format!(
                "transmission.rpc_url '{}' is not a valid URL: {err}",
                self.transmission.rpc_url
            ))
        })?;
        if !matches!(rpc_url.scheme(), "http" | "https") {
            return Err(MagnetizeError::Config(format!(
                "transmission.rpc_url '{}' must use the http or https scheme",
                self.transmission.rpc_url
            )));
        }
        if self.transmission.peer_port == 0 {
            return Err(MagnetizeError::Config(
                "transmission.peer_port must not be 0".into(),
            ));
        }
        if let Some(raw_ip) = &self.transmission.public_ip {
            raw_ip.parse::<IpAddr>().map_err(|_| {
                MagnetizeError::Config(format!(
                    "transmission.public_ip '{raw_ip}' is not a valid IP address"
                ))
            })?;
        }
        let piece = self.download.piece_size_kib;
        if !(16..=65536).contains(&piece) || !piece.is_power_of_two() {
            return Err(MagnetizeError::Config(format!(
                "download.piece_size_kib must be a power of two in 16..=65536, got {piece}"
            )));
        }
        if self.download.max_concurrent == 0 {
            return Err(MagnetizeError::Config(
                "download.max_concurrent must be at least 1".into(),
            ));
        }
        let path_fields = [
            ("paths.torrents_dir", &self.paths.torrents_dir),
            ("paths.downloads_dir", &self.paths.downloads_dir),
            ("paths.staging_dir", &self.paths.staging_dir),
            ("paths.state_file", &self.paths.state_file),
        ];
        for (name, value) in path_fields {
            if value.as_os_str().is_empty() {
                return Err(MagnetizeError::Config(format!("{name} must not be empty")));
            }
        }
        if let Some(rss) = &self.rss {
            rss.validate()?;
        }
        Ok(())
    }
}

impl FromStr for Config {
    type Err = MagnetizeError;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        let config: Self = toml::from_str(raw)
            .map_err(|err| MagnetizeError::Config(format!("invalid magnetize.toml: {err}")))?;
        config.validate()?;
        Ok(config)
    }
}
