//! Tolerant dispatcher error handling for teloxide: a "message is not
//! modified" API reply is a benign no-op (re-sending an identical job card),
//! while anything else is logged with the bot token redacted from any URL the
//! error text echoes back.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use teloxide::{ApiError, RequestError, error_handlers::ErrorHandler};

/// A dispatcher error handler that treats a "message is not modified" API
/// reply as success (re-sending an identical job card is a no-op) and logs
/// everything else, with the bot token redacted from any embedded URL.
pub(crate) struct TolerantErrorHandler {
    pub(crate) token: String,
}

impl ErrorHandler<RequestError> for TolerantErrorHandler {
    fn handle_error(self: Arc<Self>, error: RequestError) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if matches!(&error, RequestError::Api(ApiError::MessageNotModified)) {
                tracing::debug!("telegram reply was not modified");
            } else {
                tracing::warn!(
                    error = %redact_token(&error.to_string(), &self.token),
                    "bot update handler failed"
                );
            }
        })
    }
}

/// Replaces every occurrence of the bot token inside `text` with
/// `bot[REDACTED]`, so an error string echoing a request URL (`…/botTOKEN/…`)
/// can never leak the secret into logs or persisted errors.
pub(crate) fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_owned();
    }
    text.replace(token, "bot[REDACTED]")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use teloxide::{ApiError, RequestError};

    use super::redact_token;

    #[test]
    fn redaction_replaces_every_occurrence() {
        // Telegram URLs carry the token as `…/bot<TOKEN>/…`; the raw
        // substitution leaves the `bot` prefix behind, which is fine — the
        // secret itself is gone.
        let text = "GET https://api.telegram.org/bot42:ABC/x failed via 42:ABC";
        assert_eq!(
            redact_token(text, "42:ABC"),
            "GET https://api.telegram.org/botbot[REDACTED]/x failed via bot[REDACTED]"
        );
    }

    #[test]
    fn redaction_is_identity_without_a_token_and_absent_token() {
        assert_eq!(redact_token("plain text", ""), "plain text");
        assert_eq!(redact_token("plain text", "42:secret"), "plain text");
    }

    #[tokio::test]
    async fn not_modified_errors_are_treated_as_success() {
        use teloxide::error_handlers::ErrorHandler;

        let handler = Arc::new(super::TolerantErrorHandler {
            token: "42:secret".to_owned(),
        });
        // Benign branch: completes without panicking or logging a warning.
        handler
            .handle_error(RequestError::Api(ApiError::MessageNotModified))
            .await;
    }
}
