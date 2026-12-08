//! Input validation and deterministic naming for [`super::JobManager`]
//! enqueue requests.

use url::Url;

use crate::{
    domain::JobId,
    error::{MagnetizeError, Result},
};

/// Mirrors the downloader's URL validation: non-empty, parseable, and
/// `http`/`https` only.
pub(super) fn validate_urls(urls: &[String]) -> Result<()> {
    if urls.is_empty() {
        return Err(MagnetizeError::InvalidInput(
            "at least one download URL is required".to_owned(),
        ));
    }
    for (index, raw) in urls.iter().enumerate() {
        let url = Url::parse(raw).map_err(|err| {
            MagnetizeError::InvalidInput(format!("url[{index}] '{raw}' is not a valid URL: {err}"))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(MagnetizeError::InvalidInput(format!(
                "url[{index}] '{raw}' must use the http or https scheme"
            )));
        }
    }
    Ok(())
}

/// Strictly validates an explicit output name as a single path component.
pub(super) fn validate_output_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        return Err(MagnetizeError::InvalidInput(format!(
            "output name '{name}' is empty or a directory reference"
        )));
    }
    if name.contains(['/', '\\', '\0']) || name.chars().any(char::is_control) {
        return Err(MagnetizeError::InvalidInput(format!(
            "output name '{name}' contains a path separator, NUL, or control character"
        )));
    }
    Ok(name.to_owned())
}

/// Deterministic display name for a job without an explicit output name:
/// the first non-empty path segment of the first URL, falling back to
/// `job-<id prefix>`. Pure, so resume paths can re-derive it exactly.
pub(super) fn derive_name(urls: &[String], job_id: JobId) -> String {
    if let Some(raw) = urls.first() {
        if let Ok(url) = Url::parse(raw) {
            let mut last = None;
            if let Some(segments) = url.path_segments() {
                for segment in segments {
                    if !segment.is_empty() {
                        last = Some(segment);
                    }
                }
            }
            if let Some(segment) = last {
                return segment.to_owned();
            }
        }
    }
    format!("job-{}", short_id(job_id))
}

fn short_id(job_id: JobId) -> String {
    job_id.simple().to_string()[..8].to_owned()
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{derive_name, validate_output_name, validate_urls};

    fn urls(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn validate_urls_accepts_http_and_https() {
        let urls = urls(&["https://a.test/x.bin", "http://b.test/y"]);
        assert!(validate_urls(&urls).is_ok());
    }

    #[test]
    fn validate_urls_rejects_empty_scheme_and_separators() {
        let err = validate_urls(&[]).unwrap_err();
        assert!(err.to_string().contains("at least one"));

        let err = validate_urls(&urls(&["ftp://a.test/x"])).unwrap_err();
        assert!(err.to_string().contains("http or https"));

        let err = validate_urls(&urls(&["not a url"])).unwrap_err();
        assert!(err.to_string().contains("url[0]"));
    }

    #[test]
    fn validate_output_name_trims_and_rejects_unsafe_names() {
        assert_eq!(validate_output_name("  model.gguf ").unwrap(), "model.gguf");
        for bad in ["", "   ", ".", "..", "a/b", "a\\b", "nul\0byte", "tab\ty"] {
            assert!(validate_output_name(bad).is_err(), "'{bad}' should fail");
        }
    }

    #[test]
    fn derive_name_uses_last_path_segment_with_fallback() {
        let id = Uuid::new_v4();
        let named = derive_name(&urls(&["https://a.test/files/model.gguf"]), id);
        assert_eq!(named, "model.gguf");

        let root_only = derive_name(&urls(&["https://a.test/"]), id);
        assert!(root_only.starts_with("job-"));

        let empty = derive_name(&[], id);
        assert!(empty.starts_with("job-"));
    }
}
