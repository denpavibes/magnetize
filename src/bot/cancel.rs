//! Pre-seeding cancel flow: the confirm prompt, the staged-file purge on
//! confirmation, and the stale-click guards for jobs whose torrent finished
//! while the prompt was open.

use super::keyboard::cancel_confirm_keyboard;
use super::ui;
use super::{BotResponse, job_keyboard, toast};
use crate::domain::{JobId, JobRecord};
use crate::manager::JobManager;

/// Toasts for cancel buttons landing on a job whose torrent already exists
/// (a stale card rendered before pre-seeding finished).
const CANCEL_STALE_PROMPT: &str = "🧲 Torrent is ready — use Delete to remove it.";
const CANCEL_STALE_CONFIRM: &str = "⏳ Download already finished; use Delete to remove torrent.";

/// Cancel step 1: prompt for confirmation — or, when the job finished while
/// the card was on screen, refresh it with a toast instead.
pub(super) async fn prompt(manager: &JobManager, job_id: JobId) -> BotResponse {
    match manager.get_job(job_id).await {
        Some(job) if job.info_hash.is_none() => BotResponse::Send {
            text: ui::cancel_prompt_text(&job),
            keyboard: Some(cancel_confirm_keyboard(job_id)),
        },
        Some(job) => stale_refresh(manager, &job, CANCEL_STALE_PROMPT).await,
        None => toast("🤷 Job not found"),
    }
}

/// Cancel step 2: atomically cancel a still-pre-seeding job (the manager
/// re-checks `info_hash` under its write lock, so a torrent finishing
/// mid-click can never be deleted) and purge its staged files.
pub(super) async fn confirm(manager: &JobManager, job_id: JobId) -> BotResponse {
    match manager.cancel_pre_seeding(job_id).await {
        Ok(Some(job)) => BotResponse::Send {
            text: ui::cancel_done_text(&job),
            keyboard: None,
        },
        Ok(None) => match manager.get_job(job_id).await {
            Some(job) => stale_refresh(manager, &job, CANCEL_STALE_CONFIRM).await,
            None => toast("🤷 Job not found"),
        },
        Err(err) => toast(&err.to_string()),
    }
}

/// A stale cancel button: the refreshed job card plus an explaining toast.
async fn stale_refresh(manager: &JobManager, job: &JobRecord, toast: &str) -> BotResponse {
    let torrent = match job.info_hash.as_deref() {
        Some(hash) => manager.get_torrent(hash).await,
        None => None,
    };
    let progress = manager.get_progress(job.id).await;
    BotResponse::SendWithToast {
        text: ui::job_card(job, torrent.as_ref(), progress.as_ref()),
        keyboard: Some(job_keyboard(job)),
        toast: toast.to_owned(),
    }
}
