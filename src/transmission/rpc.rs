//! Low-level JSON-RPC transport for the legacy Transmission RPC protocol.
//!
//! Builds `{"method": ..., "arguments": {...}}` envelopes, attaches HTTP
//! Basic auth and the cached `X-Transmission-Session-Id`, performs the
//! transparent single-retry `409 Conflict` handshake (compatible with
//! Transmission 3.x, 4.0.x, and 4.1.x), and maps every transport, HTTP,
//! JSON, and protocol failure to [`MagnetizeError::Transmission`].

use reqwest::Response;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::error::{MagnetizeError, Result};

/// Header carrying the daemon session token on requests and `409` handshakes.
pub(crate) const SESSION_HEADER: &str = "x-transmission-session-id";

/// A parsed JSON-RPC reply: the protocol `result` string plus `arguments`.
pub(crate) struct RpcReply {
    pub(crate) result: String,
    pub(crate) arguments: Value,
}

/// POSTs one JSON-RPC envelope, refreshing the cached session ID on `409`
/// and retrying the exact same request exactly once.
pub(crate) async fn call(
    http: &reqwest::Client,
    rpc_url: &str,
    auth: Option<&HeaderValue>,
    session: &RwLock<Option<String>>,
    method: &str,
    arguments: &Value,
) -> Result<RpcReply> {
    let body = json!({ "method": method, "arguments": arguments });
    let mut response = post(http, rpc_url, auth, session, &body).await?;
    if response.status() == reqwest::StatusCode::CONFLICT {
        let session_id = extract_session_id(&response)?;
        *session.write().await = Some(session_id);
        response = post(http, rpc_url, auth, session, &body).await?;
        if response.status() == reqwest::StatusCode::CONFLICT {
            return Err(MagnetizeError::Transmission(
                "Transmission daemon answered 409 Conflict twice; the refreshed session \
                 did not take effect"
                    .into(),
            ));
        }
    }
    parse_reply(response).await
}

/// Builds and sends one POST envelope, attaching Basic auth and the cached
/// session header when available. The session cache is only held for the
/// brief read to build the header value, never across network I/O.
async fn post(
    http: &reqwest::Client,
    rpc_url: &str,
    auth: Option<&HeaderValue>,
    session: &RwLock<Option<String>>,
    body: &Value,
) -> Result<Response> {
    let mut builder = http.post(rpc_url).json(body);
    if let Some(auth) = auth {
        builder = builder.header(AUTHORIZATION, auth.clone());
    }
    let session_header = session
        .read()
        .await
        .as_deref()
        .and_then(|session_id| HeaderValue::from_str(session_id).ok())
        .map(|mut value| {
            value.set_sensitive(true);
            value
        });
    if let Some(value) = session_header {
        builder = builder.header(SESSION_HEADER, value);
    }
    builder.send().await.map_err(|err| {
        MagnetizeError::Transmission(format!(
            "Transmission RPC request to '{rpc_url}' failed: {err}"
        ))
    })
}

/// Pulls a usable, non-empty, UTF-8 session ID out of a `409` response.
fn extract_session_id(response: &Response) -> Result<String> {
    response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            MagnetizeError::Transmission(
                "409 Conflict response carried no usable X-Transmission-Session-Id \
                 header (missing, empty, or non-UTF-8)"
                    .into(),
            )
        })
}

/// Validates the HTTP status and parses the JSON-RPC reply envelope.
async fn parse_reply(response: Response) -> Result<RpcReply> {
    if !response.status().is_success() {
        let status = response.status();
        return Err(MagnetizeError::Transmission(format!(
            "Transmission RPC returned HTTP status {status}"
        )));
    }
    let payload: Value = response.json().await.map_err(|err| {
        MagnetizeError::Transmission(format!("Transmission RPC returned malformed JSON: {err}"))
    })?;
    let result = payload
        .get("result")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MagnetizeError::Transmission(
                "Transmission RPC reply had no string 'result' field".into(),
            )
        })?;
    let arguments = payload.get("arguments").cloned().unwrap_or(Value::Null);
    Ok(RpcReply {
        result: result.to_owned(),
        arguments,
    })
}

#[cfg(test)]
mod tests {
    use super::RpcReply;
    use serde_json::json;

    #[test]
    fn reply_holds_result_and_arguments() {
        let reply = RpcReply {
            result: "success".to_owned(),
            arguments: json!({ "torrents": [] }),
        };
        assert_eq!(reply.result, "success");
        assert_eq!(reply.arguments["torrents"], json!([]));
    }
}
