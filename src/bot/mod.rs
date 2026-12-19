//! Telegram bot controller: [`BotCore`] is the pure decision layer (user
//! input in, [`BotResponse`] out) so routing and rendering are testable
//! without a network; `wire.rs` supplies the thin teloxide plumbing.

mod callback;
mod cancel;
mod errors;
mod keyboard;
mod parser;
pub mod ui;
mod wire;

pub use callback::CallbackAction;
pub use keyboard::{InlineButton, InlineKeyboard, job_keyboard};
pub use parser::{AddRequest, parse_add};
pub use wire::{TelegramNotifier, run_dispatcher};

use keyboard::delete_keyboard;

use std::{collections::HashSet, path::PathBuf};

use crate::{
    config::RssConfig,
    domain::{JobId, JobRecord},
    manager::JobManager,
};

/// Telegram's alert-toast character limit.
const TOAST_LIMIT: usize = 200;
/// Escaped-width budget for the magnet URI inside a document caption, so
/// `🧲 <b>{name}</b>\n\n<code>{magnet}</code>` stays under Telegram's
/// 1024-character caption limit (name bounded by [`ui::NAME_LIMIT`]).
const CAPTION_MAGNET_LIMIT: usize = 800;
/// Escaped-width budget for rendered error sentences shown to the user.
const ERROR_SENTENCE_LIMIT: usize = 600;

/// What the bot wants Telegram to do with a reply; rendered by `wire`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotResponse {
    /// Send (or, in callback context, edit the source message) an HTML text.
    Send {
        text: String,
        keyboard: Option<InlineKeyboard>,
    },
    /// Like [`Send`](BotResponse::Send), but also answers the callback with a toast.
    SendWithToast {
        text: String,
        keyboard: Option<InlineKeyboard>,
        toast: String,
    },
    /// Answer a callback query with a short toast; sent as a message when
    /// produced outside callback context.
    Toast(String),
    /// Upload the generated `.torrent` file with an HTML caption.
    Document { path: PathBuf, caption: String },
    /// Do nothing: produced for unauthorized senders so the bot never leaks
    /// its presence — messages and callbacks are dropped silently before any
    /// command dispatch or Telegram API call.
    Ignore,
}

/// Pure controller: whitelists users and turns input into [`BotResponse`]s.
#[derive(Clone)]
pub struct BotCore {
    manager: JobManager,
    allowed_user_ids: HashSet<i64>,
    /// Optional `[rss]` settings; `None` disables the `/feed` reply.
    rss: Option<RssConfig>,
}

impl BotCore {
    pub fn new(manager: JobManager, allowed_user_ids: Vec<i64>, rss: Option<RssConfig>) -> Self {
        Self {
            manager,
            allowed_user_ids: allowed_user_ids.into_iter().collect(),
            rss,
        }
    }

    pub fn is_allowed(&self, user_id: i64) -> bool {
        self.allowed_user_ids.contains(&user_id)
    }

    /// Routes a plain-text message: `/add`, `/feed`, `/status`, `/start`, or
    /// a bare URL.
    pub async fn on_message(&self, user_id: i64, text: &str) -> BotResponse {
        if !self.is_allowed(user_id) {
            return BotResponse::Ignore;
        }
        let text = text.trim();
        if text.is_empty() {
            return help();
        }
        let (head, args) = match text.split_once(char::is_whitespace) {
            Some((head, args)) => (head, args),
            None => (text, ""),
        };
        let command = head
            .split_once('@')
            .map_or(head, |(base, _)| base)
            .trim_start_matches('/')
            .to_ascii_lowercase();
        match command.as_str() {
            "start" | "help" => help(),
            "add" | "download" => self.add(args).await,
            "status" | "list" => self.status().await,
            "feed" => self.feed(user_id).await,
            _ if head.starts_with('/') => BotResponse::Send {
                text: format!(
                    "🤷 Unknown command <code>{}</code> — try /help.",
                    ui::truncate_escaped(&command, TOAST_LIMIT)
                ),
                keyboard: None,
            },
            // Bare (possibly multi-line) URL input.
            _ => self.add(text).await,
        }
    }

    /// Routes an inline-keyboard callback payload.
    pub async fn on_callback(&self, user_id: i64, data: &str) -> BotResponse {
        if !self.is_allowed(user_id) {
            return BotResponse::Ignore;
        }
        match CallbackAction::decode(data) {
            None => BotResponse::Toast("🤷 Unknown action".to_owned()),
            Some(action) => match action {
                CallbackAction::Pause(id) => self.toggle(id, true).await,
                CallbackAction::Resume(id) => self.toggle(id, false).await,
                CallbackAction::Refresh(id)
                | CallbackAction::DeleteCancel(id)
                | CallbackAction::CancelAbort(id) => self.card(id).await,
                CallbackAction::Magnet(id) => self.magnet(id).await,
                CallbackAction::DeletePrompt(id) => self.prompt_delete(id).await,
                CallbackAction::DeleteTorrent(id) => self.delete(id, false).await,
                CallbackAction::DeleteAll(id) => self.delete(id, true).await,
                CallbackAction::CancelPrompt(id) => cancel::prompt(&self.manager, id).await,
                CallbackAction::CancelConfirm(id) => cancel::confirm(&self.manager, id).await,
            },
        }
    }
}

impl BotCore {
    async fn add(&self, args: &str) -> BotResponse {
        match parser::parse_add(args) {
            Err(err) => BotResponse::Send {
                text: format!("⚠️ {}", ui::truncate_escaped(&err, ERROR_SENTENCE_LIMIT)),
                keyboard: None,
            },
            Ok(request) => match self
                .manager
                .enqueue(request.urls, request.output_name)
                .await
            {
                Ok(job) => BotResponse::Send {
                    text: ui::queued_text(&job),
                    keyboard: Some(job_keyboard(&job)),
                },
                Err(err) => BotResponse::Send {
                    text: format!(
                        "⚠️ {}",
                        ui::truncate_escaped(&err.to_string(), ERROR_SENTENCE_LIMIT)
                    ),
                    keyboard: None,
                },
            },
        }
    }

    async fn status(&self) -> BotResponse {
        let snapshot = self.manager.status_snapshot().await;
        BotResponse::Send {
            text: ui::status_text(&snapshot),
            keyboard: None,
        }
    }

    /// The `/feed` reply: the caller's personal RSS URL (or the disabled notice).
    async fn feed(&self, user_id: i64) -> BotResponse {
        let text = match self.rss.as_ref() {
            None => ui::FEED_DISABLED.to_owned(),
            Some(cfg) => match crate::rss::auth::feed_url(cfg, user_id) {
                Ok(url) => ui::feed_text(&url),
                Err(err) => format!(
                    "⚠️ {}",
                    ui::truncate_escaped(&err.to_string(), ERROR_SENTENCE_LIMIT)
                ),
            },
        };
        BotResponse::Send {
            text,
            keyboard: None,
        }
    }

    async fn toggle(&self, job_id: JobId, pause: bool) -> BotResponse {
        let result = if pause {
            self.manager.pause(job_id).await
        } else {
            self.manager.resume(job_id).await
        };
        match result {
            Ok(job) => self.card_for(&job).await,
            Err(err) => toast(&err.to_string()),
        }
    }

    async fn card(&self, job_id: JobId) -> BotResponse {
        match self.manager.get_job(job_id).await {
            Some(job) => self.card_for(&job).await,
            None => toast("🤷 Job not found"),
        }
    }

    /// The job card, enriched with a best-effort live Transmission status
    /// when the job's torrent exists.
    async fn card_for(&self, job: &JobRecord) -> BotResponse {
        let torrent = match job.info_hash.as_deref() {
            Some(hash) => self.manager.get_torrent(hash).await,
            None => None,
        };
        let progress = self.manager.get_progress(job.id).await;
        BotResponse::Send {
            text: ui::job_card(job, torrent.as_ref(), progress.as_ref()),
            keyboard: Some(job_keyboard(job)),
        }
    }

    async fn magnet(&self, job_id: JobId) -> BotResponse {
        match self.manager.get_job(job_id).await {
            Some(job) => match (&job.torrent_path, &job.magnet_link) {
                // Async existence probe: never block the runtime on a stat.
                (Some(path), Some(magnet))
                    if tokio::fs::try_exists(path).await.unwrap_or(false) =>
                {
                    BotResponse::Document {
                        path: path.clone(),
                        caption: format!(
                            "🧲 <b>{}</b>\n\n<code>{}</code>",
                            ui::truncate_escaped(&job.name, ui::NAME_LIMIT),
                            ui::truncate_escaped(magnet, CAPTION_MAGNET_LIMIT)
                        ),
                    }
                }
                _ => toast("🧲 No torrent file yet"),
            },
            None => toast("🤷 Job not found"),
        }
    }

    async fn prompt_delete(&self, job_id: JobId) -> BotResponse {
        match self.manager.get_job(job_id).await {
            Some(job) => BotResponse::Send {
                text: format!(
                    "🗑 Delete <b>{}</b>?",
                    ui::truncate_escaped(&job.name, ui::NAME_LIMIT)
                ),
                keyboard: Some(delete_keyboard(job_id)),
            },
            None => toast("🤷 Job not found"),
        }
    }

    async fn delete(&self, job_id: JobId, delete_local_data: bool) -> BotResponse {
        let name = self.manager.get_job(job_id).await.map(|job| job.name);
        let scope = if delete_local_data {
            " (torrent + files)"
        } else {
            " (torrent only)"
        };
        match self.manager.delete(job_id, delete_local_data).await {
            Ok(()) => BotResponse::Send {
                text: match name {
                    Some(name) => format!(
                        "🗑 Deleted <b>{}</b>{scope}",
                        ui::truncate_escaped(&name, ui::NAME_LIMIT)
                    ),
                    None => format!("🗑 Deleted job <code>{job_id}</code>{scope}"),
                },
                keyboard: None,
            },
            Err(err) => toast(&err.to_string()),
        }
    }
}

fn help() -> BotResponse {
    BotResponse::Send {
        text: ui::HELP.to_owned(),
        keyboard: None,
    }
}

fn toast(text: &str) -> BotResponse {
    BotResponse::Toast(ui::truncate(text, TOAST_LIMIT))
}
