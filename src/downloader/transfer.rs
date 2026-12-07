//! Transfer primitives shared by the fetch engine: response-header access,
//! `Content-Range` parsing, `Range`-aware request dispatch, the
//! exponential-backoff retry gate, and `.part` file lifecycle helpers.

use std::path::Path;

use reqwest::header::{HeaderMap, HeaderName, RANGE};
use reqwest::{Client, Response};
use tokio::sync::mpsc;

use super::fetch::FetchParams;
use crate::domain::DownloadProgress;
use crate::error::{MagnetizeError, Result};

/// Reads a header as an owned string, ignoring non-ASCII values.
pub(super) fn header_value(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// A parsed `Content-Range: bytes <start>-<end>/<total>` header. The start
/// is `None` for the `bytes */<total>` form returned with `416`.
#[derive(Clone, Copy)]
pub(super) struct ContentRange {
    /// First byte of the returned slice, if the form carried one.
    pub start: Option<u64>,
    /// Full resource size, `None` for the `*` wildcard form.
    pub total: Option<u64>,
}

pub(super) fn parse_content_range(value: &str) -> Option<ContentRange> {
    let (unit, spec) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = spec.split_once('/')?;
    let start = range
        .split_once('-')
        .and_then(|(start, _)| start.parse().ok());
    let total = if total == "*" {
        None
    } else {
        total.parse().ok()
    };
    Some(ContentRange { start, total })
}

/// Sends the GET for the original URL, adding `Range: bytes=<offset>-` only
/// when resuming. `Ok(None)` signals cooperative cancellation.
pub(super) async fn send_request(
    client: &Client,
    params: &FetchParams<'_>,
    offset: u64,
) -> Result<Option<Response>> {
    let mut builder = client.get(params.url.clone());
    if offset > 0 {
        builder = builder.header(RANGE, format!("bytes={offset}-"));
    }
    tokio::select! {
        biased;
        _ = params.cancel.cancelled() => return Ok(None),
        sent = builder.send() => sent,
    }
    .map(Some)
    .map_err(|err| MagnetizeError::Http(format!("request to '{}' failed: {err}", params.url)))
}

/// Current byte length of the `.part` file (zero when absent).
pub(super) async fn current_len(path: &Path) -> Result<u64> {
    match tokio::fs::metadata(path).await {
        Ok(meta) => Ok(meta.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(MagnetizeError::io(path, err)),
    }
}

/// Truncates (or creates) the `.part` file at zero length.
pub(super) async fn truncate_partial(path: &Path) -> Result<()> {
    tokio::fs::File::create(path)
        .await
        .map_err(|err| MagnetizeError::io(path, err))?;
    Ok(())
}

/// Opens the `.part` file for writing: appending when resuming, truncating
/// otherwise.
pub(super) async fn open_partial(path: &Path, append: bool) -> Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true);
    if append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    options
        .open(path)
        .await
        .map_err(|err| MagnetizeError::io(path, err))
}

/// Exponential-backoff retry gate: sleeps `retry_base_delay * 2^(attempt-1)`
/// (cancellable) or surfaces the error once the budget is exhausted.
pub(super) async fn retry_or_fail(
    params: &FetchParams<'_>,
    attempt: &mut u32,
    err: MagnetizeError,
) -> Result<()> {
    if *attempt >= params.retry_attempts {
        return Err(err);
    }
    *attempt += 1;
    let delay = params.retry_base_delay * 2_u32.saturating_pow(*attempt - 1);
    tracing::warn!(
        attempt = *attempt,
        delay_ms = delay.as_millis(),
        error = %err,
        "transient download failure; retrying after backoff"
    );
    tokio::select! {
        biased;
        _ = params.cancel.cancelled() => Err(MagnetizeError::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

/// Progress reporter used by the stream loop; a full receiver is ignored so
/// progress can never block or fail a download.
pub(super) fn report_progress(tx: &mpsc::Sender<DownloadProgress>, progress: DownloadProgress) {
    let _ = tx.try_send(progress);
}
