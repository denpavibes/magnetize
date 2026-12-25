//! Line-level renderers shared by [`super::job_card`] and [`super::status_text`]:
//! the `Phase:`/`Progress:`/`Size:` segments and the per-job `/status` line.

use super::{
    BAR_WIDTH, NAME_LIMIT, bundle_fraction, file_fraction, human_bytes, percentage, progress_bar,
    truncate_escaped,
};
use crate::domain::{DownloadProgress, JobPhase, JobRecord, TorrentStatus};

/// The payload size shown for a job whose torrent exists: the live
/// Transmission total when known, else the job's recorded total, else its
/// downloaded bytes.
fn bundle_size(job: &JobRecord, torrent: Option<&TorrentStatus>) -> u64 {
    torrent
        .filter(|torrent| torrent.total_size > 0)
        .map_or_else(
            || job.total_bytes.unwrap_or(job.downloaded_bytes),
            |torrent| torrent.total_size,
        )
}

/// The `<done> / <total> (<pct>%)` segment for pre-seeding jobs. The caller
/// only invokes this with a positive total.
pub(super) fn progress_segment(downloaded: u64, total: u64) -> String {
    format!(
        "{} / {} ({}%)",
        human_bytes(downloaded),
        human_bytes(total),
        percentage((downloaded as f64 / total as f64).clamp(0.0, 1.0))
    )
}

/// The card's second line: the phase plus the multi-file active-file
/// indicator — `File 2/5 (60%)` while downloading (the percent omitted when
/// the active file's total is unknown), or `2/5 files` once paused.
pub(super) fn phase_line(job: &JobRecord, progress: Option<&DownloadProgress>) -> String {
    let mut line = format!("Phase: <code>{}</code>", job.phase);
    let live = progress.filter(|progress| {
        progress.total_files > 1 && matches!(job.phase, JobPhase::Downloading | JobPhase::Paused)
    });
    if let Some(progress) = live {
        match job.phase {
            JobPhase::Downloading => {
                let pct = progress
                    .current_file_total
                    .filter(|total| *total > 0)
                    .map_or_else(String::new, |total| {
                        format!(
                            " ({}%)",
                            percentage(
                                (progress.current_file_bytes as f64 / total as f64).clamp(0.0, 1.0)
                            )
                        )
                    });
                line.push_str(&format!(
                    " · File {}/{}{}",
                    (progress.completed_files + 1).min(progress.total_files),
                    progress.total_files,
                    pct
                ));
            }
            JobPhase::Paused if progress.completed_files > 0 => line.push_str(&format!(
                " · {}/{} files",
                progress.completed_files, progress.total_files
            )),
            _ => {}
        }
    }
    line
}

/// The live speed for a job that is actively downloading with a positive
/// reported rate — zero once a job settles into `Paused`, and absent for
/// non-download phases.
fn downloading_speed(job: &JobRecord, progress: Option<&DownloadProgress>) -> Option<u64> {
    match progress {
        Some(progress) if job.phase == JobPhase::Downloading && progress.speed_bps > 0 => {
            Some(progress.speed_bps)
        }
        _ => None,
    }
}

/// The formatted `/s` speed segment for a job that is actively downloading
/// with a positive reported rate — absent for paused and other non-download
/// phases, so a paused card never shows a stale rate readout.
fn speed_segment(job: &JobRecord, progress: Option<&DownloadProgress>) -> Option<String> {
    downloading_speed(job, progress).map(|speed| format!("{}/s", human_bytes(speed)))
}

/// The Unicode block bar and the percentage share a single space (never a
/// ` · ` separator); the byte counts and live speed follow as ` · ` segments.
fn bar_line(fraction: f64, bytes: Option<String>, speed: Option<String>) -> String {
    let mut segments = vec![format!(
        "{} {}%",
        progress_bar(fraction, BAR_WIDTH),
        percentage(fraction)
    )];
    segments.extend(bytes);
    segments.extend(speed);
    segments.join(" · ")
}

/// The no-bar fallback `Progress:` line: the plain byte count, plus the
/// live speed when the job is downloading with a positive rate.
fn byte_line(bytes: u64, speed: Option<String>) -> String {
    match speed {
        Some(speed) => format!("Progress: {} · {speed}", human_bytes(bytes)),
        None => format!("Progress: {}", human_bytes(bytes)),
    }
}

/// The complete pre-seeding card line: the Unicode block bar and the
/// percentage when a fraction is known (a single-file total, or the
/// multi-file bundle interpolation), the byte counts, and the live speed —
/// e.g. `▰▰▰▱▱▱▱▱▱▱ 30% · 3.0 GB / 10.0 GB · 84.0 MB/s`. Without live
/// telemetry a single-file job with a known total still renders the bar
/// from the persisted counters; a chunked transfer degrades to the plain
/// `Progress: <bytes>` line; a queued `0 B` job renders nothing at all.
pub(super) fn pre_seeding_line(
    job: &JobRecord,
    progress: Option<&DownloadProgress>,
) -> Option<String> {
    if let Some(progress) = progress {
        let speed = speed_segment(job, Some(progress));
        if progress.total_files > 1 {
            return bundle_fraction(progress).map(|fraction| {
                bar_line(
                    fraction,
                    Some(human_bytes(progress.downloaded_bytes)),
                    speed,
                )
            });
        }
        if let Some(fraction) = file_fraction(progress) {
            let bytes = format!(
                "{} / {}",
                human_bytes(progress.downloaded_bytes),
                human_bytes(progress.total_bytes.unwrap_or_default())
            );
            return Some(bar_line(fraction, Some(bytes), speed));
        }
        // A chunked transfer without a known total: bytes and speed, no bar.
        return (progress.downloaded_bytes > 0)
            .then(|| byte_line(progress.downloaded_bytes, speed));
    }
    // No live telemetry: a single-file job with a known total still renders
    // the bar from the persisted byte counters; otherwise the bytes alone.
    if let Some(total) = job.total_bytes.filter(|total| *total > 0) {
        if job.urls.len() <= 1 {
            let fraction = (job.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0);
            let bytes = format!(
                "{} / {}",
                human_bytes(job.downloaded_bytes),
                human_bytes(total)
            );
            return Some(bar_line(fraction, Some(bytes), None));
        }
    }
    (job.downloaded_bytes > 0).then(|| byte_line(job.downloaded_bytes, None))
}

/// The `Size: <human>` segment for jobs whose torrent already exists.
pub(super) fn size_segment(job: &JobRecord, torrent: Option<&TorrentStatus>) -> String {
    format!("Size: {}", human_bytes(bundle_size(job, torrent)))
}

/// The live share ratio of a torrent; zero-safe against an unknown total.
pub(super) fn share_ratio(torrent: &TorrentStatus) -> f64 {
    if torrent.total_size == 0 {
        0.0
    } else {
        torrent.uploaded_ever as f64 / torrent.total_size as f64
    }
}

/// One `/status` line for a single job, with optional live-torrent
/// enrichment: the `Size:` segment once a torrent exists, else the compact
/// live-progress segment while pre-seeding.
pub(super) fn status_job_line(
    job: &JobRecord,
    torrents: &[TorrentStatus],
    progress: Option<&DownloadProgress>,
) -> String {
    let mut line = format!(
        "📦 <b>{}</b> — <code>{}</code>",
        truncate_escaped(&job.name, NAME_LIMIT),
        job.phase
    );
    let torrent = torrents.iter().find(|torrent| {
        job.info_hash
            .as_deref()
            .is_some_and(|hash| torrent.hash.eq_ignore_ascii_case(hash))
    });
    if job.info_hash.is_some() {
        line.push_str(&format!(" — {}", size_segment(job, torrent)));
    } else if let Some(segment) = status_progress_segment(job, progress) {
        line.push_str(&format!(" — {segment}"));
    }
    if let Some(torrent) = torrent {
        line.push_str(&format!(
            " — {} peers · Up {} · Speed {}/s · Ratio {:.2}",
            torrent.peers_connected,
            human_bytes(torrent.uploaded_ever),
            human_bytes(torrent.rate_upload),
            share_ratio(torrent),
        ));
    }
    line
}

/// The compact `/status` progress segment for a pre-seeding job, from live
/// telemetry when present:
///
/// - Single-file with a total: `30% (3.0 GB / 10.0 GB · 84.2 MB/s)`.
/// - Multi-file: `32% (4.5 GB · file 2/5 · 78.5 MB/s)`.
/// - Unknown totals fall back to the plain byte count; the speed renders
///   only while downloading with a positive rate. Without telemetry a
///   single-file job with a known total renders the same percent format
///   from the persisted counters (`50% (512 B / 1.0 KB)`).
fn status_progress_segment(job: &JobRecord, progress: Option<&DownloadProgress>) -> Option<String> {
    if let Some(progress) = progress {
        let speed = downloading_speed(job, Some(progress));
        if progress.total_files > 1 {
            if let Some(fraction) = bundle_fraction(progress) {
                let mut parts = vec![
                    human_bytes(progress.downloaded_bytes),
                    format!(
                        "file {}/{}",
                        (progress.completed_files + 1).min(progress.total_files),
                        progress.total_files
                    ),
                ];
                if let Some(speed) = speed {
                    parts.push(format!("{}/s", human_bytes(speed)));
                }
                return Some(format!("{}% ({})", percentage(fraction), parts.join(" · ")));
            }
        } else if let Some(fraction) = file_fraction(progress) {
            let totals = match speed {
                Some(speed) => format!(
                    "{} / {} · {}/s",
                    human_bytes(progress.downloaded_bytes),
                    human_bytes(progress.total_bytes.unwrap_or_default()),
                    human_bytes(speed)
                ),
                None => format!(
                    "{} / {}",
                    human_bytes(progress.downloaded_bytes),
                    human_bytes(progress.total_bytes.unwrap_or_default())
                ),
            };
            return Some(format!("{}% ({})", percentage(fraction), totals));
        } else if progress.downloaded_bytes > 0 {
            // Chunked transfer with an unknown total: bytes, plus speed.
            return Some(match speed {
                Some(speed) => format!(
                    "{} · {}/s",
                    human_bytes(progress.downloaded_bytes),
                    human_bytes(speed)
                ),
                None => human_bytes(progress.downloaded_bytes),
            });
        }
    }
    if let Some(total) = job.total_bytes.filter(|total| *total > 0) {
        if job.urls.len() <= 1 {
            // Single-file post-restart: the same compact percent format the
            // live-telemetry line renders.
            let fraction = (job.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0);
            return Some(format!(
                "{}% ({} / {})",
                percentage(fraction),
                human_bytes(job.downloaded_bytes),
                human_bytes(total)
            ));
        }
        return Some(progress_segment(job.downloaded_bytes, total));
    }
    if job.downloaded_bytes > 0 {
        // No total yet (multi-URL bundle): show the downloaded bytes alone.
        return Some(human_bytes(job.downloaded_bytes));
    }
    None
}
