//! Per-URL fetch engine: `Range` resume against `.part` files, status
//! classification (`206`/`200`/`416`/retryable/4xx), exponential-backoff
//! retries, pre-flight disk guarding, cooperative cancellation, and progress
//! reporting while streaming the response body to disk.

use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, HeaderMap};
use reqwest::{Client, Response, StatusCode};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::names::{content_disposition_filename, sanitize_component, url_basename};
use super::progress::ProgressContext;
use super::staging;
use super::transfer;
use super::transfer::{
    ContentRange, current_len, header_value, open_partial, parse_content_range, retry_or_fail,
    send_request, truncate_partial,
};
use crate::domain::{DiskSpace, DownloadProgress};
use crate::error::{MagnetizeError, Result};

/// Result of successfully fetching (or resuming) a single URL.
pub(super) struct FetchOutcome {
    /// Resolved final filename for this URL.
    pub filename: String,
    /// Exact byte length of this member, for the bundle's cumulative progress.
    pub bytes: u64,
}

/// All knobs and context for one [`download_one`] invocation.
pub(super) struct FetchParams<'a> {
    pub url: &'a Url,
    pub part_path: &'a Path,
    pub downloads_dir: &'a Path,
    pub explicit_name: Option<&'a str>,
    pub fallback_name: &'a str,
    pub min_free_space_bytes: u64,
    pub retry_attempts: u32,
    pub retry_base_delay: Duration,
    pub cancel: &'a CancellationToken,
    pub progress_tx: &'a mpsc::Sender<DownloadProgress>,
    /// Cumulative bundle telemetry folded across completed members.
    pub progress: &'a ProgressContext,
}

/// Fetches (or resumes) one URL into its `.part` file and returns the
/// resolved filename.
pub(super) async fn download_one(client: &Client, params: FetchParams<'_>) -> Result<FetchOutcome> {
    let started = Instant::now();
    let mut attempt = 0_u32;
    let mut restart_allowed = true;
    loop {
        let offset = current_len(params.part_path).await?;
        let response = match send_request(client, &params, offset).await {
            Ok(Some(response)) => response,
            Ok(None) => return Err(MagnetizeError::Cancelled),
            Err(err) => {
                retry_or_fail(&params, &mut attempt, err).await?;
                continue;
            }
        };
        let status = response.status();
        let headers = response.headers().clone();
        let content_range =
            header_value(&headers, CONTENT_RANGE).and_then(|raw| parse_content_range(&raw));
        let content_length =
            header_value(&headers, CONTENT_LENGTH).and_then(|raw| raw.parse::<u64>().ok());
        let step = classify_response(
            status,
            content_range,
            content_length,
            offset,
            restart_allowed,
            &params,
        );
        match step {
            FetchStep::Stream { offset, total } => {
                ensure_disk_space(&params, content_length, total, offset).await?;
                let filename = resolve_filename(&headers, &params);
                match stream_body(response, &params, offset, total, filename, started).await {
                    Ok(StreamOutcome::Done(outcome)) => return Ok(outcome),
                    Ok(StreamOutcome::Retry(err)) => {
                        retry_or_fail(&params, &mut attempt, err).await?;
                    }
                    Err(err) => return Err(err),
                }
            }
            FetchStep::Complete(offset) => {
                // The `.part` already holds the whole member: emit the file
                // boundary tick so the finished file is reflected immediately.
                boundary_tick(&params, offset);
                return Ok(FetchOutcome {
                    filename: resolve_filename(&headers, &params),
                    bytes: offset,
                });
            }
            FetchStep::Retryable(err) => retry_or_fail(&params, &mut attempt, err).await?,
            FetchStep::Restart => {
                restart_allowed = false;
                truncate_partial(params.part_path).await?;
            }
            FetchStep::Fatal(err) => return Err(err),
        }
    }
}

/// The loop-control decision for one response status, as classified by
/// [`classify_response`].
enum FetchStep {
    /// Stream the response body from the (possibly reset) offset.
    Stream { offset: u64, total: Option<u64> },
    /// The `.part` already holds the whole member, at this byte length.
    Complete(u64),
    /// A retryable status: back off and repeat the request.
    Retryable(MagnetizeError),
    /// Consume the one-shot restart budget: truncate and retry from zero.
    Restart,
    /// A non-retryable status (or an exhausted restart budget).
    Fatal(MagnetizeError),
}

/// Classifies one response status into the [`FetchStep`] the fetch loop must
/// take, resolving the stream offset and total along the way. Pure decision
/// logic: every side effect (streaming, progress ticks, truncation) happens
/// in [`download_one`].
fn classify_response(
    status: StatusCode,
    content_range: Option<ContentRange>,
    content_length: Option<u64>,
    offset: u64,
    restart_allowed: bool,
    params: &FetchParams<'_>,
) -> FetchStep {
    let range_start = content_range.and_then(|range| range.start);
    let range_total = content_range.and_then(|range| range.total);
    if status == StatusCode::PARTIAL_CONTENT {
        // A 206 must start exactly where the `.part` ends; a missing,
        // malformed, or mismatched Content-Range consumes the one-shot
        // restart budget rather than silently appending.
        if range_start == Some(offset) {
            return FetchStep::Stream {
                offset,
                total: range_total.or_else(|| content_length.map(|len| offset.saturating_add(len))),
            };
        }
        return restart_step(
            restart_allowed,
            format!(
                "Content-Range for '{}' is missing or does not start at offset {offset}",
                params.url
            ),
        );
    }
    if status == StatusCode::OK {
        // Defer the truncation to `open_partial` (which truncates when
        // the offset is zero) so a stale `.part` survives until the disk
        // guard has passed.
        return FetchStep::Stream {
            offset: 0,
            total: content_length,
        };
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        if offset > 0 && range_total == Some(offset) {
            // The `.part` already holds the whole member; the loop emits the
            // file boundary tick when it settles the outcome.
            return FetchStep::Complete(offset);
        }
        return restart_step(
            restart_allowed,
            format!(
                "416 Range Not Satisfiable for '{}' with no restart budget",
                params.url
            ),
        );
    }
    if matches!(
        status,
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
    ) || status.is_server_error()
    {
        return FetchStep::Retryable(MagnetizeError::Http(format!(
            "'{}' for '{}'",
            status.as_u16(),
            params.url
        )));
    }
    if status.is_client_error() || !status.is_success() {
        return FetchStep::Fatal(MagnetizeError::Http(format!(
            "'{}' for '{}' is not retryable",
            status.as_u16(),
            params.url
        )));
    }
    // Unexpected 2xx (e.g. 204): restart from zero so the stream can never
    // append past a stale offset.
    FetchStep::Stream {
        offset: 0,
        total: content_length,
    }
}

/// Consumes the one-shot restart budget: [`FetchStep::Restart`] while a
/// truncate-and-retry from zero is still allowed, `Fatal` with `reason` once
/// it is exhausted.
fn restart_step(restart_allowed: bool, reason: String) -> FetchStep {
    if restart_allowed {
        FetchStep::Restart
    } else {
        FetchStep::Fatal(MagnetizeError::Http(reason))
    }
}

/// Pre-flight disk guard, always enforced — even for chunked responses with
/// no declared size — so the min-free-space floor cannot be bypassed. The
/// blocking fs4 probe runs off the async executor.
async fn ensure_disk_space(
    params: &FetchParams<'_>,
    content_length: Option<u64>,
    total: Option<u64>,
    offset: u64,
) -> Result<()> {
    let remaining = content_length
        .or_else(|| total.map(|total| total.saturating_sub(offset)))
        .unwrap_or(0);
    let required = remaining.saturating_add(params.min_free_space_bytes);
    let space = available_space(params.downloads_dir).await?;
    if required > space.available_bytes {
        return Err(MagnetizeError::InsufficientDiskSpace {
            required_bytes: required,
            available_bytes: space.available_bytes,
        });
    }
    Ok(())
}

/// Outcome of streaming a response body into the `.part` file.
enum StreamOutcome {
    /// The resource was fully streamed (and synced) to disk.
    Done(FetchOutcome),
    /// The stream broke mid-flight; retry from the flushed `.part` offset.
    Retry(MagnetizeError),
}

/// Streams the response body into the `.part` file, reporting progress and
/// honouring cooperative cancellation. On cancellation the file is flushed
/// and synced and the `.part` is left intact for a future resume.
async fn stream_body(
    response: Response,
    params: &FetchParams<'_>,
    offset: u64,
    total: Option<u64>,
    filename: String,
    started: Instant,
) -> Result<StreamOutcome> {
    let mut file = open_partial(params.part_path, offset > 0).await?;
    let mut stream = response.bytes_stream();
    let mut written = offset;
    // Bytes written during *this* stream session only; the speed report
    // must not count pre-existing `.part` bytes from earlier resumes.
    let mut session_written = 0_u64;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = params.cancel.cancelled() => {
                file.flush().await.map_err(|err| MagnetizeError::io(params.part_path, err))?;
                file.sync_all().await.map_err(|err| MagnetizeError::io(params.part_path, err))?;
                return Err(MagnetizeError::Cancelled);
            }
            next = stream.next() => match next {
                Some(Ok(chunk)) => chunk,
                Some(Err(err)) => {
                    let _ = file.flush().await;
                    return Ok(StreamOutcome::Retry(MagnetizeError::Http(format!(
                        "stream read failed after {written} bytes: {err}"
                    ))));
                }
                None => break,
            },
        };
        file.write_all(&chunk)
            .await
            .map_err(|err| MagnetizeError::io(params.part_path, err))?;
        file.flush()
            .await
            .map_err(|err| MagnetizeError::io(params.part_path, err))?;
        written += chunk.len() as u64;
        session_written += chunk.len() as u64;
        let elapsed = started.elapsed().as_secs_f64();
        let speed_bps = if elapsed > 0.0 {
            (session_written as f64 / elapsed) as u64
        } else {
            0
        };
        transfer::report_progress(
            params.progress_tx,
            params.progress.stream_tick(written, total, speed_bps),
        );
    }
    file.flush()
        .await
        .map_err(|err| MagnetizeError::io(params.part_path, err))?;
    file.sync_all()
        .await
        .map_err(|err| MagnetizeError::io(params.part_path, err))?;
    // A clean EOF before the declared total means the response ended early —
    // a bounded 206 window or a silently truncated upstream stream. Retry
    // from the flushed `.part` offset instead of finalizing a short file;
    // `None` totals (chunked responses) and exact-length streams finish as-is.
    if let Some(expected) = total.filter(|expected| written < *expected) {
        return Ok(StreamOutcome::Retry(MagnetizeError::Http(format!(
            "short read: received {written} of {expected} bytes"
        ))));
    }
    // File-boundary tick: the member is complete, so a Refresh landing while
    // the next URL is still connecting already counts this file.
    boundary_tick(params, written);
    Ok(StreamOutcome::Done(FetchOutcome {
        filename,
        bytes: written,
    }))
}

/// Resolves the final filename: explicit output name, `Content-Disposition`
/// (directory-stripped + sanitized), original URL basename, or fallback.
fn resolve_filename(headers: &HeaderMap, params: &FetchParams<'_>) -> String {
    if let Some(name) = params.explicit_name {
        return name.to_owned();
    }
    if let Some(raw) = header_value(headers, CONTENT_DISPOSITION) {
        if let Some(candidate) = content_disposition_filename(&raw) {
            if let Some(name) = sanitize_component(&candidate) {
                return name;
            }
        }
    }
    if let Some(name) = url_basename(params.url) {
        return name;
    }
    params.fallback_name.to_owned()
}

/// Offloads the blocking `statvfs` disk probe from the Tokio worker threads
/// onto the blocking pool.
async fn available_space(path: &Path) -> Result<DiskSpace> {
    let target = path.to_path_buf();
    let probe = target.clone();
    tokio::task::spawn_blocking(move || staging::available_space(&probe))
        .await
        .map_err(|err| {
            MagnetizeError::io(
                target,
                std::io::Error::other(format!("disk-space probe task failed: {err}")),
            )
        })?
}

/// Emits the file-boundary tick for a just-completed member, so a Refresh
/// landing mid-bundle already counts the finished file.
fn boundary_tick(params: &FetchParams<'_>, file_bytes: u64) {
    transfer::report_progress(
        params.progress_tx,
        params.progress.boundary_tick(file_bytes),
    );
}
