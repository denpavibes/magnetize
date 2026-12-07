//! Filename resolution helpers: strict single-component sanitization,
//! `Content-Disposition` parsing (RFC 5987 aware), URL basename extraction,
//! and a small percent decoder.

use url::Url;

use crate::error::{MagnetizeError, Result};

/// Fallback filename for single-URL jobs when nothing else resolves.
pub(super) const FALLBACK_FILE: &str = "download.bin";

/// Strictly validates a single path component (file or directory name).
///
/// Rejects empty/whitespace names, `.`/`..`, embedded `/`, `\`, NUL, or any
/// ASCII control character. Returns the trimmed name on success.
pub(super) fn sanitize_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(MagnetizeError::InvalidInput(
            "filename must not be empty or whitespace-only".to_owned(),
        ));
    }
    if name == "." || name == ".." {
        return Err(MagnetizeError::InvalidInput(format!(
            "filename '{name}' is a directory reference"
        )));
    }
    if name.contains(['/', '\\', '\0']) {
        return Err(MagnetizeError::InvalidInput(format!(
            "filename '{name}' contains a path separator or NUL byte"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(MagnetizeError::InvalidInput(format!(
            "filename '{name}' contains control characters"
        )));
    }
    Ok(name.to_owned())
}

/// Strips any directory prefix (both `/` and `\`) from a header- or
/// URL-supplied name, then strictly validates the remaining component.
///
/// Returns `None` when nothing usable remains, letting the caller fall
/// through to the next resolution candidate.
pub(super) fn sanitize_component(raw: &str) -> Option<String> {
    let last = raw.split(['/', '\\']).next_back()?.trim();
    if last.is_empty() {
        return None;
    }
    sanitize_name(last).ok()
}

/// Percent-decodes an ASCII string, keeping literal bytes for malformed
/// escape sequences.
pub(super) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(byte) = hex_pair(bytes[i + 1], bytes[i + 2]) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_pair(hi: u8, lo: u8) -> Option<u8> {
    Some(nibble(hi)? * 16 + nibble(lo)?)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Extracts the sanitized, percent-decoded basename of the *original* URL
/// path (query and fragment are ignored by construction).
pub(super) fn url_basename(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?;
    sanitize_component(&percent_decode(segment))
}

/// Extracts the preferred filename from a `Content-Disposition` header.
///
/// Ignores empty trailing `;` segments and prefers RFC 5987 `filename*=`
/// (case-insensitive `utf-8''` prefix, percent-decoded) over plain
/// `filename=`. A `filename*=` candidate that is empty or fails component
/// sanitization falls back to the plain `filename=`.
pub(super) fn content_disposition_filename(header: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    let mut extended: Option<String> = None;
    for segment in header.split(';') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let Some((name, value)) = segment.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("filename") {
            plain = Some(unquote(value));
        } else if name.trim().eq_ignore_ascii_case("filename*") {
            extended = Some(decode_extended(value));
        }
    }
    usable(extended).or_else(|| usable(plain))
}

/// Keeps a disposition candidate only when it is non-empty and survives
/// component sanitization; otherwise it is rejected so the caller can try
/// the next candidate.
fn usable(candidate: Option<String>) -> Option<String> {
    let value = candidate?;
    if value.trim().is_empty() {
        return None;
    }
    sanitize_component(&value)
}

/// Strips one layer of surrounding double quotes from a parameter value.
fn unquote(value: &str) -> String {
    let mut value = value;
    if let Some(stripped) = value.strip_prefix('"') {
        value = stripped;
    }
    if let Some(stripped) = value.strip_suffix('"') {
        value = stripped;
    }
    value.to_owned()
}

/// Decodes an RFC 5987 extended parameter value (`charset'lang'value`),
/// percent-decoding when the charset is UTF-8 (case-insensitive). One layer
/// of surrounding double quotes is stripped first, as servers sometimes
/// quote the whole value.
fn decode_extended(value: &str) -> String {
    let value = unquote(value);
    match value.split_once('\'') {
        Some((charset, rest)) => {
            let value = rest.split_once('\'').map_or(rest, |(_, tail)| tail);
            if charset.eq_ignore_ascii_case("utf-8") {
                percent_decode(value)
            } else {
                value.to_owned()
            }
        }
        None => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_name_rejects_unsafe_components() {
        assert_eq!(sanitize_name("model.gguf").expect("valid"), "model.gguf");
        assert_eq!(sanitize_name(" model ").expect("trimmed"), "model");
        for bad in ["", "   ", ".", "..", "a/b", "a\\b", "na\0me", "ctrl\u{1}x"] {
            assert!(
                matches!(sanitize_name(bad), Err(MagnetizeError::InvalidInput(_))),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn sanitize_component_strips_directory_prefixes() {
        assert_eq!(
            sanitize_component("/cdn/../../model.gguf").as_deref(),
            Some("model.gguf")
        );
        assert_eq!(sanitize_component(r"a\b\c.txt").as_deref(), Some("c.txt"));
        assert_eq!(sanitize_component("/").as_deref(), None);
        assert_eq!(sanitize_component("").as_deref(), None);
        assert_eq!(sanitize_component("bad\u{7}name").as_deref(), None);
    }

    #[test]
    fn percent_decode_handles_mixed_input() {
        assert_eq!(percent_decode("model%20gguf"), "model gguf");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("caf%C3%A9"), "café");
    }

    #[test]
    fn content_disposition_prefers_extended_and_ignores_empty_segments() {
        let header = "attachment; filename*=UTF-8''model.gguf; filename=\"plain.gguf\";";
        assert_eq!(
            content_disposition_filename(header).as_deref(),
            Some("model.gguf")
        );
        let plain_only = "attachment; filename=\"plain.gguf\"";
        assert_eq!(
            content_disposition_filename(plain_only).as_deref(),
            Some("plain.gguf")
        );
        let encoded = "attachment; filename*=utf-8''caf%C3%A9.bin";
        assert_eq!(
            content_disposition_filename(encoded).as_deref(),
            Some("café.bin")
        );
        assert_eq!(content_disposition_filename("attachment").as_deref(), None);
        assert_eq!(
            content_disposition_filename("form-data; name=\"field\"").as_deref(),
            None
        );
    }

    #[test]
    fn content_disposition_falls_back_when_extended_unusable() {
        let empty_extended = "attachment; filename=\"good.gguf\"; filename*=UTF-8''";
        assert_eq!(
            content_disposition_filename(empty_extended).as_deref(),
            Some("good.gguf")
        );
        let unsafe_extended = "attachment; filename=\"good.gguf\"; filename*=UTF-8''..";
        assert_eq!(
            content_disposition_filename(unsafe_extended).as_deref(),
            Some("good.gguf")
        );
        let quoted_extended = "attachment; filename*=\"UTF-8''model.gguf\"";
        assert_eq!(
            content_disposition_filename(quoted_extended).as_deref(),
            Some("model.gguf")
        );
        let traversal = "attachment; filename=\"../../escape.bin\"";
        assert_eq!(
            content_disposition_filename(traversal).as_deref(),
            Some("escape.bin")
        );
    }
}
