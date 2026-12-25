//! Slash-command handlers for [`BotCore`](super::BotCore): the reply bodies
//! for `/add`, `/status`, `/feed`, `/version`, and `/help`. Extracted from
//! the module root so command logic and routing stay separate.

use super::{BotCore, BotResponse, ERROR_SENTENCE_LIMIT, job_keyboard, parse_add, ui};

impl BotCore {
    pub(super) async fn add(&self, args: &str) -> BotResponse {
        match parse_add(args) {
            Err(err) => BotResponse::Send {
                text: format!("⚠️ {}", ui::truncate_escaped(&err, ERROR_SENTENCE_LIMIT)),
                keyboard: None,
            },
            Ok(request) => {
                let result = if request.paused {
                    self.manager
                        .enqueue_paused(request.urls, request.output_name)
                        .await
                } else {
                    self.manager
                        .enqueue(request.urls, request.output_name)
                        .await
                };
                match result {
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
                }
            }
        }
    }

    pub(super) async fn status(&self) -> BotResponse {
        let snapshot = self.manager.status_snapshot().await;
        BotResponse::Send {
            text: ui::status_text(&snapshot),
            keyboard: None,
        }
    }

    /// The `/feed` reply: the caller's personal RSS URL (or the disabled notice).
    pub(super) async fn feed(&self, user_id: i64) -> BotResponse {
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

    /// The `/version` reply: version banner, build stamp, uptime, and RSS
    /// feed state — never the `[rss]` secret or a personal feed URL.
    pub(super) async fn version(&self) -> BotResponse {
        BotResponse::Send {
            text: ui::version_text(self.started_at.elapsed(), self.rss.is_some()),
            keyboard: None,
        }
    }

    /// The `/start` and `/help` overview (also bare/empty input).
    pub(super) fn help(&self) -> BotResponse {
        BotResponse::Send {
            text: ui::help_text(),
            keyboard: None,
        }
    }
}
