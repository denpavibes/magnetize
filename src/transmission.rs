//! Legacy Transmission JSON-RPC client implementing [`TorrentEngine`].
//!
//! [`TransmissionClient`] speaks the `{"method", "arguments"}` RPC dialect
//! shared by Transmission 3.x, 4.0.x, and 4.1.x over `reqwest` (rustls):
//! HTTP Basic auth, an `RwLock`-cached `X-Transmission-Session-Id` with a
//! transparent single-retry `409` handshake, base64 metainfo `torrent-add`
//! tolerating duplicate torrents, defensive `torrent-get` field mapping, and
//! typed [`MagnetizeError::Transmission`] errors for every transport, HTTP,
//! JSON, and protocol failure.
//!
//! [`TorrentEngine`]: crate::traits::TorrentEngine

mod rpc;
mod status;

use std::fmt;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use reqwest::header::HeaderValue;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use url::Url;

use crate::config::TransmissionConfig;
use crate::domain::TorrentStatus;
use crate::error::{MagnetizeError, Result};
use crate::traits::TorrentEngine;

/// Redaction placeholder for secret `Debug` output.
const REDACTED: &str = "[REDACTED]";

/// Overall per-request timeout applied to every RPC call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Controls a Transmission daemon over its legacy JSON-RPC endpoint.
pub struct TransmissionClient {
    http: reqwest::Client,
    rpc_url: String,
    username: String,
    auth: Option<HeaderValue>,
    session_id: RwLock<Option<String>>,
}

impl TransmissionClient {
    /// Validates `rpc_url` (http/https scheme required), builds the `reqwest`
    /// client with a 30 s timeout, and precomputes the Basic auth header
    /// (attached only when at least one credential is non-empty).
    ///
    /// # Errors
    ///
    /// Returns [`MagnetizeError::Config`] for an unparseable or non-http(s)
    /// `rpc_url`, or [`MagnetizeError::Transmission`] if the HTTP client
    /// cannot be initialized.
    pub fn new(
        rpc_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self> {
        let rpc_url = rpc_url.into();
        validate_rpc_url(&rpc_url)?;
        let username = username.into();
        let password = password.into();
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|err| {
                MagnetizeError::Transmission(format!("failed to initialize HTTP client: {err}"))
            })?;
        let auth = basic_auth_header(&username, &password);
        Ok(Self {
            http,
            rpc_url,
            username,
            auth,
            session_id: RwLock::new(None),
        })
    }

    /// Convenience constructor from the `[transmission]` config section.
    ///
    /// # Errors
    ///
    /// Same as [`TransmissionClient::new`].
    pub fn from_config(cfg: &TransmissionConfig) -> Result<Self> {
        Self::new(&cfg.rpc_url, &cfg.username, &cfg.password)
    }
}

impl TransmissionClient {
    /// Sends one raw RPC envelope and returns the parsed reply.
    async fn call(&self, method: &str, arguments: Value) -> Result<rpc::RpcReply> {
        rpc::call(
            &self.http,
            &self.rpc_url,
            self.auth.as_ref(),
            &self.session_id,
            method,
            &arguments,
        )
        .await
    }

    /// Sends one RPC envelope and requires the protocol `result` to be
    /// `"success"`, returning the reply `arguments`.
    async fn call_ok(&self, method: &str, arguments: Value) -> Result<Value> {
        let reply = self.call(method, arguments).await?;
        if reply.result != "success" {
            return Err(MagnetizeError::Transmission(format!(
                "Transmission RPC '{method}' returned result '{}'",
                reply.result
            )));
        }
        Ok(reply.arguments)
    }

    /// Sends an `ids`-only RPC method (`torrent-start`/`-stop`/`-verify`)
    /// for a trimmed, non-empty hash.
    async fn ids_call(&self, method: &str, hash: &str) -> Result<()> {
        let hash = trim_hash(hash)?;
        self.call_ok(method, json!({ "ids": [hash] })).await?;
        Ok(())
    }
}

impl fmt::Debug for TransmissionClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let session = match self.session_id.try_read() {
            Ok(guard) if guard.is_some() => Some(REDACTED),
            _ => None,
        };
        f.debug_struct("TransmissionClient")
            .field("rpc_url", &self.rpc_url)
            .field("username", &self.username)
            .field("password", &REDACTED)
            .field("session_id", &session)
            .finish()
    }
}

#[async_trait]
impl TorrentEngine for TransmissionClient {
    /// Base64-encodes `torrent_bytes` and issues `torrent-add`, returning the
    /// lowercase info hash from either `torrent-added` or `torrent-duplicate`.
    async fn add_torrent(&self, torrent_bytes: &[u8], download_dir: &Path) -> Result<String> {
        if torrent_bytes.is_empty() {
            return Err(MagnetizeError::InvalidInput(
                "torrent_bytes must not be empty".into(),
            ));
        }
        let dir = download_dir
            .to_str()
            .filter(|dir| !dir.is_empty())
            .ok_or_else(|| {
                MagnetizeError::InvalidInput("download_dir must be a non-empty UTF-8 path".into())
            })?;
        let metainfo = base64::engine::general_purpose::STANDARD.encode(torrent_bytes);
        let reply = self
            .call(
                "torrent-add",
                json!({ "metainfo": metainfo, "download-dir": dir }),
            )
            .await?;
        added_hash(&reply)
    }

    /// Lists every torrent the daemon knows about.
    async fn list_torrents(&self) -> Result<Vec<TorrentStatus>> {
        let arguments = self
            .call_ok("torrent-get", json!({ "fields": status::FIELDS }))
            .await?;
        status::statuses(&arguments)
    }

    /// Looks up a single torrent by (trimmed) info hash, if present.
    async fn get_torrent(&self, hash: &str) -> Result<Option<TorrentStatus>> {
        let hash = trim_hash(hash)?;
        let arguments = self
            .call_ok(
                "torrent-get",
                json!({ "ids": [hash], "fields": status::FIELDS }),
            )
            .await?;
        Ok(status::statuses(&arguments)?.into_iter().next())
    }

    /// Starts the torrent with the given (trimmed) info hash.
    async fn start_torrent(&self, hash: &str) -> Result<()> {
        self.ids_call("torrent-start", hash).await
    }

    /// Stops the torrent with the given (trimmed) info hash.
    async fn stop_torrent(&self, hash: &str) -> Result<()> {
        self.ids_call("torrent-stop", hash).await
    }

    /// Re-checks the torrent with the given (trimmed) info hash.
    async fn verify_torrent(&self, hash: &str) -> Result<()> {
        self.ids_call("torrent-verify", hash).await
    }

    /// Removes the torrent with the given (trimmed) info hash, optionally
    /// deleting its local data.
    async fn remove_torrent(&self, hash: &str, delete_local_data: bool) -> Result<()> {
        let hash = trim_hash(hash)?;
        self.call_ok(
            "torrent-remove",
            json!({ "ids": [hash], "delete-local-data": delete_local_data }),
        )
        .await?;
        Ok(())
    }
}

/// Validates that `rpc_url` parses and uses the http or https scheme.
fn validate_rpc_url(rpc_url: &str) -> Result<()> {
    let url = Url::parse(rpc_url).map_err(|err| {
        MagnetizeError::Config(format!(
            "transmission rpc_url '{rpc_url}' is not a valid URL: {err}"
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(MagnetizeError::Config(format!(
            "transmission rpc_url '{rpc_url}' must use the http or https scheme"
        )));
    }
    Ok(())
}

/// Precomputes the `Authorization: Basic ...` header value, if any credential
/// is non-empty.
fn basic_auth_header(username: &str, password: &str) -> Option<HeaderValue> {
    if username.is_empty() && password.is_empty() {
        return None;
    }
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    let mut value = HeaderValue::from_str(&format!("Basic {token}")).ok()?;
    value.set_sensitive(true);
    Some(value)
}

/// Trims a caller-supplied info hash, rejecting empty/whitespace input.
fn trim_hash(hash: &str) -> Result<&str> {
    let trimmed = hash.trim();
    if trimmed.is_empty() {
        return Err(MagnetizeError::InvalidInput(
            "torrent info hash must not be empty".into(),
        ));
    }
    Ok(trimmed)
}

/// Extracts the lowercase info hash from a `torrent-add` reply, tolerating
/// both the `"success"` and `"duplicate torrent"` results.
fn added_hash(reply: &rpc::RpcReply) -> Result<String> {
    if reply.result != "success" && reply.result != "duplicate torrent" {
        return Err(MagnetizeError::Transmission(format!(
            "torrent-add returned result '{}'",
            reply.result
        )));
    }
    ["torrent-added", "torrent-duplicate"]
        .into_iter()
        .find_map(|key| {
            reply
                .arguments
                .get(key)
                .and_then(|torrent| torrent.get("hashString"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .map(str::to_lowercase)
        .ok_or_else(|| {
            MagnetizeError::Transmission(
                "torrent-add reply carried no torrent-added/torrent-duplicate hashString".into(),
            )
        })
}
