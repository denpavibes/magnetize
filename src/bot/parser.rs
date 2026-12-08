//! `/add` argument parsing: whitespace/newline-separated URLs with an
//! optional `--output NAME` / `--output=NAME` / `-o NAME` flag.

use url::Url;

/// A validated `/add` request ready for [`crate::manager::JobManager::enqueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    pub urls: Vec<String>,
    pub output_name: Option<String>,
}

/// Parses the argument string following `/add`. Errors are user-facing
/// sentences rendered verbatim by the bot.
pub fn parse_add(args: &str) -> Result<AddRequest, String> {
    let mut urls = Vec::new();
    let mut output_name = None;
    let mut tokens = args.split_whitespace().peekable();
    while let Some(token) = tokens.next() {
        if token == "--output" || token == "-o" {
            let value = match tokens.next() {
                Some(value) => value,
                None => return Err(format!("'{token}' requires a value")),
            };
            output_name = Some(parse_output_name(value)?);
            continue;
        }
        if let Some(value) = token.strip_prefix("--output=") {
            output_name = Some(parse_output_name(value)?);
            continue;
        }
        if token.starts_with('-') {
            return Err(format!("unknown flag '{token}'"));
        }
        validate_url(token)?;
        urls.push(token.to_owned());
    }
    if urls.is_empty() {
        return Err("no download URLs given".to_owned());
    }
    Ok(AddRequest { urls, output_name })
}

/// Validates one `--output` flag value: trims it and rejects blanks. Pure —
/// the caller decides what to do with the result.
fn parse_output_name(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("the output name must not be empty".to_owned());
    }
    Ok(value.to_owned())
}

fn validate_url(raw: &str) -> Result<(), String> {
    let url = Url::parse(raw).map_err(|err| format!("'{raw}' is not a valid URL: {err}"))?;
    if matches!(url.scheme(), "http" | "https") {
        Ok(())
    } else {
        Err(format!("'{raw}' must use the http or https scheme"))
    }
}

#[cfg(test)]
mod tests {
    use super::parse_add;

    #[test]
    fn parses_single_and_multiple_urls() {
        let request = parse_add("https://a.test/one.bin").unwrap();
        assert_eq!(request.urls, ["https://a.test/one.bin"]);
        assert_eq!(request.output_name, None);

        let request = parse_add("https://a.test/one.bin\nhttps://a.test/two.bin").unwrap();
        assert_eq!(request.urls.len(), 2);
    }

    #[test]
    fn parses_all_output_flag_forms() {
        for args in [
            "https://a.test/x --output model.bin",
            "https://a.test/x --output=model.bin",
            "https://a.test/x -o model.bin",
        ] {
            let request = parse_add(args).unwrap();
            assert_eq!(request.output_name.as_deref(), Some("model.bin"), "{args}");
            assert_eq!(request.urls.len(), 1);
        }
    }

    #[test]
    fn rejects_missing_values_and_unknown_flags() {
        for args in ["", "   ", "--output", "-o", "--output=", "--output=  "] {
            let err = parse_add(args).unwrap_err();
            assert!(
                err.contains("no download URLs")
                    || err.contains("must not be empty")
                    || err.contains("requires a value"),
                "{args} -> {err}"
            );
        }
        let err = parse_add("--nope https://a.test/a").unwrap_err();
        assert!(err.contains("unknown flag '--nope'"));
    }

    #[test]
    fn rejects_invalid_urls() {
        let err = parse_add("ftp://a.test/x").unwrap_err();
        assert!(err.contains("http or https"), "{err}");

        let err = parse_add("not a url").unwrap_err();
        assert!(err.contains("not a valid URL"), "{err}");

        let err = parse_add("https://a.test/ok ftp://b.test/no").unwrap_err();
        assert!(err.contains("http or https"), "{err}");
    }
}
