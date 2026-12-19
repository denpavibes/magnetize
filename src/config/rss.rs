//! Optional `[rss]` section: loopback-bound RSS 2.0 feed settings.
//!
//! The entire section is optional — omitting it disables the HTTP feed
//! server. `secret` is a long-lived HMAC key, so it is redacted in every
//! `Debug` rendering. Structural validation lives in [`RssConfig::validate`],
//! invoked from [`crate::config::Config::validate`].

use std::{fmt, net::SocketAddr};

use serde::Deserialize;
use url::Url;

use crate::error::{MagnetizeError, Result};

const REDACTED: &str = "[REDACTED]";

/// Shortest accepted HMAC secret (bytes); anything shorter is brute-forced
/// too cheaply to protect the token in the feed URL.
const MIN_SECRET_LEN: usize = 32;

fn default_rss_bind_addr() -> String {
    "127.0.0.1:8080".to_owned()
}

fn default_rss_max_items() -> usize {
    50
}

/// Settings for the optional authenticated RSS 2.0 magnet feed server.
#[derive(Clone, Deserialize)]
pub struct RssConfig {
    /// Local `SocketAddr` the HTTP server binds. Keep it loopback-facing
    /// unless a TLS-terminating reverse proxy sits in front.
    #[serde(default = "default_rss_bind_addr")]
    pub bind_addr: String,
    /// External base URL advertised in the feed and used to build per-user
    /// feed URLs (e.g. `https://rss.example.com`, optionally with a
    /// reverse-proxy subpath).
    pub public_url: String,
    /// HMAC-SHA256 key for per-user feed tokens. Redacted in `Debug`.
    pub secret: String,
    /// Maximum `<item>` count rendered into the feed.
    #[serde(default = "default_rss_max_items")]
    pub max_items: usize,
}

impl fmt::Debug for RssConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RssConfig")
            .field("bind_addr", &self.bind_addr)
            .field("public_url", &self.public_url)
            .field("secret", &REDACTED)
            .field("max_items", &self.max_items)
            .finish()
    }
}

impl RssConfig {
    /// Structural validation shared by `Config::validate` and direct callers:
    /// `bind_addr` parses as a `SocketAddr`, `public_url` is an `http`/`https`
    /// URL with a host and no query/fragment, `secret` is untrimmed-free and
    /// at least 32 bytes, and `max_items` fits `1..=500`.
    pub fn validate(&self) -> Result<()> {
        self.bind_addr.parse::<SocketAddr>().map_err(|err| {
            MagnetizeError::Config(format!(
                "rss.bind_addr '{}' is not a valid SocketAddr: {err}",
                self.bind_addr
            ))
        })?;
        let public_url = Url::parse(&self.public_url).map_err(|err| {
            MagnetizeError::Config(format!(
                "rss.public_url '{}' is not a valid URL: {err}",
                self.public_url
            ))
        })?;
        if !matches!(public_url.scheme(), "http" | "https") {
            return Err(MagnetizeError::Config(format!(
                "rss.public_url '{}' must use the http or https scheme",
                self.public_url
            )));
        }
        if public_url.host_str().is_none() {
            return Err(MagnetizeError::Config(format!(
                "rss.public_url '{}' must include a host",
                self.public_url
            )));
        }
        if public_url.query().is_some() || public_url.fragment().is_some() {
            return Err(MagnetizeError::Config(format!(
                "rss.public_url '{}' must not carry a query string or fragment",
                self.public_url
            )));
        }
        if self.secret.len() != self.secret.trim().len() {
            return Err(MagnetizeError::Config(
                "rss.secret must not have leading or trailing whitespace".into(),
            ));
        }
        if self.secret.len() < MIN_SECRET_LEN {
            return Err(MagnetizeError::Config(format!(
                "rss.secret must be at least {MIN_SECRET_LEN} bytes, got {}",
                self.secret.len()
            )));
        }
        if !(1..=500).contains(&self.max_items) {
            return Err(MagnetizeError::Config(format!(
                "rss.max_items must be in 1..=500, got {}",
                self.max_items
            )));
        }
        Ok(())
    }
}
