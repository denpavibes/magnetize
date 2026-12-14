//! Cumulative per-job progress context: folds each finished bundle member
//! into running totals and renders the [`DownloadProgress`] ticks emitted
//! while streaming a member and at every file boundary.

use crate::domain::DownloadProgress;

/// Cumulative progress context threaded through the per-file fetch loop.
pub(super) struct ProgressContext {
    /// Bytes of bundle members fully completed before the current file.
    completed_bytes: u64,
    /// Members fully completed so far — equals the 0-based index of the
    /// file currently streaming.
    completed_files: usize,
    /// Total number of URLs in the job.
    total_files: usize,
}

impl ProgressContext {
    pub(super) fn new(total_files: usize) -> Self {
        Self {
            completed_bytes: 0,
            completed_files: 0,
            total_files,
        }
    }

    /// Folds a just-completed member (its exact byte length) into the context.
    pub(super) fn complete_file(&mut self, bytes: u64) {
        self.completed_bytes = self.completed_bytes.saturating_add(bytes);
        self.completed_files += 1;
    }

    /// Tick emitted while streaming one member. A single-URL job reports the
    /// member's own total; bundle members have no meaningful combined total,
    /// so the bar interpolates across files instead.
    pub(super) fn stream_tick(
        &self,
        written: u64,
        file_total: Option<u64>,
        speed_bps: u64,
    ) -> DownloadProgress {
        let multi_file = self.total_files > 1;
        DownloadProgress {
            downloaded_bytes: self.completed_bytes.saturating_add(written),
            total_bytes: if multi_file { None } else { file_total },
            speed_bps,
            completed_files: self.completed_files,
            total_files: self.total_files,
            current_file_bytes: written,
            current_file_total: file_total,
        }
    }

    /// File-boundary tick emitted right after one member completes (also for
    /// a `416` already-complete member), so a Refresh mid-bundle still shows
    /// the finished files. Speed is pinned to zero — the member just ended,
    /// so any rate would describe the gap between files.
    pub(super) fn boundary_tick(&self, file_bytes: u64) -> DownloadProgress {
        let multi_file = self.total_files > 1;
        DownloadProgress {
            downloaded_bytes: self.completed_bytes.saturating_add(file_bytes),
            total_bytes: if multi_file { None } else { Some(file_bytes) },
            speed_bps: 0,
            completed_files: self.completed_files + 1,
            total_files: self.total_files,
            current_file_bytes: if multi_file { 0 } else { file_bytes },
            current_file_total: if multi_file { None } else { Some(file_bytes) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ProgressContext;

    #[test]
    fn single_url_ticks_carry_the_file_total() {
        let ctx = ProgressContext::new(1);
        let tick = ctx.stream_tick(512, Some(1024), 2048);
        assert_eq!(tick.downloaded_bytes, 512);
        assert_eq!(tick.total_bytes, Some(1024));
        assert_eq!(tick.speed_bps, 2048);
        assert_eq!(tick.completed_files, 0);
        assert_eq!(tick.total_files, 1);
        assert_eq!(tick.current_file_bytes, 512);
        assert_eq!(tick.current_file_total, Some(1024));

        let boundary = ctx.boundary_tick(1024);
        assert_eq!(boundary.downloaded_bytes, 1024);
        assert_eq!(boundary.total_bytes, Some(1024));
        assert_eq!(boundary.speed_bps, 0);
        assert_eq!(boundary.completed_files, 1);
        assert_eq!(boundary.current_file_bytes, 1024);
        assert_eq!(boundary.current_file_total, Some(1024));
    }

    #[test]
    fn multi_url_ticks_drop_the_total_and_track_members() {
        let mut ctx = ProgressContext::new(3);
        ctx.complete_file(100);
        let tick = ctx.stream_tick(60, Some(100), 2048);
        assert_eq!(tick.downloaded_bytes, 160);
        assert_eq!(tick.total_bytes, None);
        assert_eq!(tick.completed_files, 1);
        assert_eq!(tick.current_file_bytes, 60);
        assert_eq!(tick.current_file_total, Some(100));

        let boundary = ctx.boundary_tick(100);
        assert_eq!(boundary.downloaded_bytes, 200);
        assert_eq!(boundary.total_bytes, None);
        assert_eq!(boundary.completed_files, 2);
        assert_eq!(boundary.current_file_bytes, 0);
        assert_eq!(boundary.current_file_total, None);
    }
}
