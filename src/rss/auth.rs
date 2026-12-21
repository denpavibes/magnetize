//! Domain-separated HMAC-SHA256 feed-token derivation and verification.
//!
//! Each allowed Telegram user gets a deterministic 64-char lowercase hex
//! token: `HMAC-SHA256(key = secret, msg = "magnetize:rss:v1:{user_id}")`.
//! Verification decodes the candidate strictly, then checks *every* allowed
//! user ID without short-circuiting so neither the MAC bytes nor the
//! matching list position leak through timing. Tokens are secret-bearing:
//! they must never be logged.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::{
    config::RssConfig,
    error::{MagnetizeError, Result},
};

/// Length (in characters) of the hex-encoded SHA-256 digest.
const TOKEN_HEX_LEN: usize = 64;

/// Prefix separating feed tokens from any other HMAC usage of the secret.
const DOMAIN_PREFIX: &str = "magnetize:rss:v1:";

/// Raw entropy bytes per generated `[rss]` secret (256 bits).
const SECRET_BYTES: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// Derives the feed token for `user_id` under `secret`, returned as 64-char
/// lowercase hex.
pub fn derive_token(secret: &str, user_id: i64) -> Result<String> {
    let message = format!("{DOMAIN_PREFIX}{user_id}");
    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(secret.as_bytes())
        .map_err(|err| MagnetizeError::Http(format!("HMAC-SHA256 init failed: {err}")))?;
    mac.update(message.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Generates a fresh `[rss]` secret for `magnetize --generate-secret`:
/// 32 bytes from the OS CSPRNG, hex-encoded as 64 lowercase characters —
/// always satisfying [`RssConfig::validate`]'s length rule.
pub fn generate_secret() -> Result<String> {
    let mut bytes = [0_u8; SECRET_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|err| {
        MagnetizeError::Config(format!("OS CSPRNG failed to fill the secret: {err}"))
    })?;
    Ok(hex::encode(bytes))
}

/// Builds the personal feed URL for `user_id`, preserving any reverse-proxy
/// subpath carried by `public_url`.
pub fn feed_url(cfg: &RssConfig, user_id: i64) -> Result<String> {
    let token = derive_token(&cfg.secret, user_id)?;
    Ok(format!(
        "{}/feed/{token}",
        cfg.public_url.trim_end_matches('/')
    ))
}

/// Returns `true` when `candidate` (strictly 64 lowercase hex chars) matches
/// the token of *any* user in `allowed_user_ids`. Every entry is verified —
/// no early return — and no secret or candidate is ever logged.
pub fn verify_token(secret: &str, allowed_user_ids: &[i64], candidate: &str) -> bool {
    let Ok(bytes) = decode_token(candidate) else {
        return false;
    };
    let mut matched = false;
    for user_id in allowed_user_ids {
        let Ok(mut mac) = <HmacSha256 as KeyInit>::new_from_slice(secret.as_bytes()) else {
            continue;
        };
        let message = format!("{DOMAIN_PREFIX}{user_id}");
        mac.update(message.as_bytes());
        matched |= mac.verify_slice(&bytes).is_ok();
    }
    matched
}

/// Strictly decodes a 64-char lowercase hex token into 32 raw bytes.
///
/// Uppercase hex, wrong lengths, and any non-hex character all fail (the
/// derivation always emits lowercase, so candidates are compared case
/// sensitively).
fn decode_token(candidate: &str) -> std::result::Result<[u8; TOKEN_HEX_LEN / 2], ()> {
    if candidate.len() != TOKEN_HEX_LEN {
        return Err(());
    }
    let mut out = [0_u8; TOKEN_HEX_LEN / 2];
    // Byte-slice iteration (never `&str` indexing): untrusted candidates may
    // be 64 *bytes* of multi-byte UTF-8 whose char boundaries cross even
    // offsets, which would panic a `&str` slice. Non-ASCII bytes fail the
    // hex check below.
    for (pair, slot) in candidate.as_bytes().chunks_exact(2).zip(out.iter_mut()) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        *slot = high << 4 | low;
    }
    Ok(out)
}

/// One nibble of a lowercase hex digit; anything else (including uppercase)
/// is rejected.
fn hex_value(byte: u8) -> std::result::Result<u8, ()> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(()),
    }
}
