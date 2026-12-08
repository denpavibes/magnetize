//! Thin teloxide wiring: dispatcher handlers, [`BotResponse`] rendering, and
//! the [`Notifier`] bridge that pushes lifecycle events into the chat. Pure
//! decision logic lives in [`super::BotCore`]; this module is excluded from
//! coverage by the justfile.

use std::sync::Arc;

use async_trait::async_trait;
use teloxide::{
    Bot, RequestError,
    dispatching::{Dispatcher, UpdateFilterExt},
    dptree::{deps, entry},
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

use super::{BotCore, BotResponse, InlineKeyboard, ui};

/// Pushes job lifecycle notifications into every allowed owner's chat.
#[derive(Clone)]
pub struct TelegramNotifier {
    bot: Bot,
    chat_ids: Vec<ChatId>,
}

impl TelegramNotifier {
    /// One `ChatId` per whitelisted user id (private-chat convention).
    pub fn new(bot: Bot, allowed_user_ids: &[i64]) -> Self {
        Self {
            bot,
            chat_ids: allowed_user_ids.iter().copied().map(ChatId).collect(),
        }
    }

    fn delivery_error(err: RequestError) -> MagnetizeError {
        MagnetizeError::Notification(err.to_string())
    }
}

#[async_trait]
impl Notifier for TelegramNotifier {
    async fn notify(&self, notification: Notification) -> Result<()> {
        let (text, document) = match notification {
            Notification::DownloadStarted { name, urls, .. } => (
                format!(
                    "⬇️ <b>{}</b>\n{}",
                    ui::escape_html(&name),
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
                    ui::escape_html(&name),
                    ui::escape_html(&reason)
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
                    ui::escape_html(&name),
                    ui::escape_html(&magnet_link)
                ),
                Some(torrent_path),
            ),
        };
        let text = ui::truncate(&text, ui::MESSAGE_LIMIT);
        for chat_id in &self.chat_ids {
            if let Some(path) = &document {
                if path.exists() {
                    self.bot
                        .send_document(*chat_id, InputFile::file(path))
                        .await
                        .map_err(Self::delivery_error)?;
                }
            }
            self.bot
                .send_message(*chat_id, text.clone())
                .parse_mode(ParseMode::Html)
                .await
                .map_err(Self::delivery_error)?;
        }
        Ok(())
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
            let text = ui::truncate(&text, ui::MESSAGE_LIMIT);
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
                .caption(ui::truncate(&caption, ui::CAPTION_LIMIT))
                .parse_mode(ParseMode::Html)
                .await?;
        }
        // Unauthorized sender: silent drop, no reply at all.
        BotResponse::Ignore => {}
    }
    Ok(())
}

async fn handle_message(
    bot: Bot,
    core: Arc<BotCore>,
    _chat_id: ChatId,
    msg: Message,
) -> ResponseResult<()> {
    let Some(text) = msg.text() else {
        return Ok(());
    };
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let response = core.on_message(user.id.0 as i64, text).await;
    render(&bot, msg.chat.id, response, None).await
}

async fn handle_callback(
    bot: Bot,
    core: Arc<BotCore>,
    chat_id: ChatId,
    query: CallbackQuery,
) -> ResponseResult<()> {
    let Some(data) = query.data.as_deref() else {
        return bot.answer_callback_query(query.id).await.map(|_| ());
    };
    let response = core.on_callback(query.from.id.0 as i64, data).await;
    // Answer first so the client-side spinner stops; a toast rides along.
    match &response {
        BotResponse::Toast(text) => {
            bot.answer_callback_query(query.id.clone())
                .text(text.clone())
                .show_alert(true)
                .await?;
        }
        // `Ignore` (unauthorized) is still answered — just without a toast.
        _ => {
            bot.answer_callback_query(query.id.clone()).await?;
        }
    }
    match response {
        BotResponse::Toast(_) | BotResponse::Ignore => {}
        other => render(&bot, chat_id, other, query.message.as_ref()).await?,
    }
    Ok(())
}

/// Builds, wires, and dispatches the update stream until Ctrl-C.
pub async fn run_dispatcher(bot: Bot, core: Arc<BotCore>, chat_id: ChatId) {
    Dispatcher::builder(
        bot.clone(),
        entry()
            .branch(Update::filter_message().endpoint(handle_message))
            .branch(Update::filter_callback_query().endpoint(handle_callback)),
    )
    .dependencies(deps![Arc::clone(&core), chat_id])
    .enable_ctrlc_handler()
    .build()
    .dispatch()
    .await;
}
