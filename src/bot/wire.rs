//! Thin teloxide wiring: dispatcher handlers, [`BotResponse`] rendering, and
//! the [`Notifier`] bridge that pushes lifecycle events into the chat. Pure
//! decision logic lives in [`super::BotCore`]; this module is excluded from
//! coverage by the justfile.

use std::sync::Arc;

use async_trait::async_trait;
use teloxide::{
    Bot, RequestError,
    dispatching::{Dispatcher, UpdateFilterExt},
    dptree,
    dptree::entry,
    payloads::{
        AnswerCallbackQuerySetters, EditMessageTextSetters, SendDocumentSetters, SendMessageSetters,
    },
    requests::{Requester, ResponseResult},
    types::{
        CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile,
        MaybeInaccessibleMessage, Message, ParseMode, Update,
    },
};

use crate::{
    domain::Notification,
    error::{MagnetizeError, Result},
    traits::Notifier,
};

use super::{
    BotCore, BotResponse, CAPTION_MAGNET_LIMIT, ERROR_SENTENCE_LIMIT, InlineKeyboard,
    errors::{TolerantErrorHandler, redact_token},
    ui,
};

/// Escaped-width budget for a job name inside a notification text, so the
/// rendered message stays within [`ui::MESSAGE_LIMIT`] even before escaping.
const NOTIFY_NAME_LIMIT: usize = 200;

/// Pushes job lifecycle notifications into every allowed owner's chat.
#[derive(Clone)]
pub struct TelegramNotifier {
    bot: Bot,
    chat_ids: Vec<ChatId>,
    /// The bot token, kept for redacting it out of delivery-error text.
    token: String,
}

impl TelegramNotifier {
    /// One `ChatId` per whitelisted user id (private-chat convention).
    pub fn new(bot: Bot, allowed_user_ids: &[i64]) -> Self {
        Self {
            token: bot.token().to_owned(),
            bot,
            chat_ids: allowed_user_ids.iter().copied().map(ChatId).collect(),
        }
    }

    /// Maps a delivery failure to a typed error. `RequestError`'s `Display`
    /// can embed the request URL — bot token and all — so the token is
    /// redacted before it becomes error text.
    fn delivery_error(&self, err: RequestError) -> MagnetizeError {
        MagnetizeError::Notification(redact_token(&err.to_string(), &self.token))
    }
}

#[async_trait]
impl Notifier for TelegramNotifier {
    async fn notify(&self, notification: Notification) -> Result<()> {
        // Raw fields are bounded *before* escaping, so the rendered HTML never
        // needs post-hoc truncation (which would slice tags/entities).
        let (text, document) = match notification {
            Notification::DownloadStarted { name, urls, .. } => (
                format!(
                    "⬇️ <b>{}</b>\n{}",
                    ui::truncate_escaped(&name, NOTIFY_NAME_LIMIT),
                    urls.iter()
                        .map(|u| ui::escape_html(u))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                None,
            ),
            Notification::DownloadFailed { name, reason, .. } => (
                format!(
                    "❌ <b>{}</b> failed:\n{}",
                    ui::truncate_escaped(&name, NOTIFY_NAME_LIMIT),
                    ui::truncate_escaped(&reason, ERROR_SENTENCE_LIMIT)
                ),
                None,
            ),
            Notification::TorrentReady {
                name,
                magnet_link,
                torrent_path,
                ..
            } => (
                format!(
                    "🧲 <b>{}</b> is ready to seed!\n\n<code>{}</code>",
                    ui::truncate_escaped(&name, NOTIFY_NAME_LIMIT),
                    ui::truncate_escaped(&magnet_link, CAPTION_MAGNET_LIMIT)
                ),
                Some(torrent_path),
            ),
        };
        // Every allowed chat is attempted; one dead recipient must not
        // suppress the others. The last delivery error (if any) is returned.
        let mut last_error = None;
        for chat_id in &self.chat_ids {
            if let Some(path) = &document {
                if tokio::fs::try_exists(path).await.unwrap_or(false) {
                    if let Err(err) = self
                        .bot
                        .send_document(*chat_id, InputFile::file(path))
                        .await
                    {
                        last_error = Some(Self::delivery_error(&self, err));
                        continue;
                    }
                }
            }
            if let Err(err) = self
                .bot
                .send_message(*chat_id, text.clone())
                .parse_mode(ParseMode::Html)
                .await
            {
                last_error = Some(Self::delivery_error(&self, err));
            }
        }
        match last_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Builds the teloxide inline keyboard from the pure row matrix.
fn inline_markup(keyboard: &InlineKeyboard) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(
        keyboard
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|button| {
                        InlineKeyboardButton::callback(button.text.clone(), button.data.clone())
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
    )
}

/// Renders a [`BotResponse`]: `Send` edits the source message in callback
/// context (sending a fresh one otherwise), `Document` uploads the `.torrent`.
async fn render(
    bot: &Bot,
    chat_id: ChatId,
    response: BotResponse,
    source: Option<&MaybeInaccessibleMessage>,
) -> ResponseResult<()> {
    match response {
        BotResponse::Send { text, keyboard } => {
            let markup = keyboard.as_ref().map(inline_markup);
            match source.and_then(MaybeInaccessibleMessage::regular_message) {
                Some(message) => {
                    let mut request = bot
                        .edit_message_text(message.chat.id, message.id, text)
                        .parse_mode(ParseMode::Html);
                    if let Some(markup) = markup {
                        request = request.reply_markup(markup);
                    }
                    request.await?;
                }
                None => {
                    let mut request = bot.send_message(chat_id, text).parse_mode(ParseMode::Html);
                    if let Some(markup) = markup {
                        request = request.reply_markup(markup);
                    }
                    request.await?;
                }
            }
        }
        BotResponse::Toast(text) => {
            // Only reachable when a toast is produced outside callback context.
            bot.send_message(chat_id, text).await?;
        }
        BotResponse::Document { path, caption } => {
            bot.send_document(chat_id, InputFile::file(path))
                .caption(caption)
                .parse_mode(ParseMode::Html)
                .await?;
        }
        // Unauthorized sender: silent drop, no reply at all.
        BotResponse::Ignore => {}
    }
    Ok(())
}

async fn handle_message(bot: Bot, core: Arc<BotCore>, msg: Message) -> ResponseResult<()> {
    let Some(text) = msg.text() else {
        return Ok(());
    };
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let response = core.on_message(user.id.0 as i64, text).await;
    render(&bot, msg.chat.id, response, None).await
}

async fn handle_callback(bot: Bot, core: Arc<BotCore>, query: CallbackQuery) -> ResponseResult<()> {
    // Zero-trust: authorization runs BEFORE inspecting the payload or calling
    // any Telegram API (not even the callback answer), so an intruder never
    // gets the bot to confirm its presence.
    let Ok(user_id) = i64::try_from(query.from.id.0) else {
        return Ok(());
    };
    if !core.is_allowed(user_id) {
        return Ok(());
    }
    let Some(data) = query.data.as_deref() else {
        return bot.answer_callback_query(query.id).await.map(|_| ());
    };
    let response = core.on_callback(user_id, data).await;
    if matches!(response, BotResponse::Ignore) {
        // Silent drop: no answer, no toast, no API call at all.
        return Ok(());
    }
    // Answer first so the client-side spinner stops; a toast rides along.
    match &response {
        BotResponse::Toast(text) => {
            bot.answer_callback_query(query.id.clone())
                .text(text.clone())
                .show_alert(true)
                .await?;
        }
        _ => {
            bot.answer_callback_query(query.id.clone()).await?;
        }
    }
    // The reply targets the message the callback came from when accessible;
    // otherwise it falls back to the sender's private-chat id.
    let chat_id = query
        .message
        .as_ref()
        .map(|message| message.chat().id)
        .unwrap_or_else(|| ChatId(user_id));
    match response {
        BotResponse::Toast(_) | BotResponse::Ignore => {}
        other => render(&bot, chat_id, other, query.message.as_ref()).await?,
    }
    Ok(())
}

/// Builds, wires, and dispatches the update stream until Ctrl-C.
pub async fn run_dispatcher(bot: Bot, core: Arc<BotCore>) {
    Dispatcher::builder(
        bot.clone(),
        entry()
            .branch(Update::filter_message().endpoint(handle_message))
            .branch(Update::filter_callback_query().endpoint(handle_callback)),
    )
    .error_handler(Arc::new(TolerantErrorHandler {
        token: bot.token().to_owned(),
    }))
    .dependencies(dptree::deps![Arc::clone(&core)])
    .enable_ctrlc_handler()
    .build()
    .dispatch()
    .await;
}
