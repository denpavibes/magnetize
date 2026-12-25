//! `/add` argument parsing: whitespace/newline-separated URLs with an
//! optional output-name flag (`-o`/`--output`, glued or spaced, with
//! em/en-dash aliases), a bare `-p`/`--paused` flag, and a tokenizer that
//! keeps whitespace inside `"…"`, `'…'`, `“…”`, and `‘…’`.

use url::Url;

/// Output-name flags whose value is the *next* token (`-o NAME` form).
const OUTPUT_FLAGS: [&str; 4] = ["--output", "—output", "–output", "-o"];

/// Output-name flags whose value is glued after `=` (`-o=NAME` form).
const NAME_PREFIXES: [&str; 4] = ["-o=", "--output=", "—output=", "–output="];

/// Bare pause flags: queue the job `Paused` without starting it. They never
/// take a value; value-attached and duplicate forms are rejected.
const PAUSE_FLAGS: [&str; 4] = ["--paused", "—paused", "–paused", "-p"];

/// A validated `/add` request ready for [`crate::manager::JobManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    pub urls: Vec<String>,
    pub output_name: Option<String>,
    /// Queue the job `Paused`: no worker or disk check until it is resumed.
    pub paused: bool,
}

/// Parses the argument string following `/add`. Errors are user-facing
/// sentences rendered verbatim by the bot.
pub fn parse_add(args: &str) -> Result<AddRequest, String> {
    let mut urls = Vec::new();
    let mut output_name = None;
    let mut paused = false;
    let tokens = tokenize(args)?;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        index += 1;
        // Glued forms (`-o=NAME`, `--output=NAME`, …).
        if let Some(prefix) = NAME_PREFIXES
            .iter()
            .find(|prefix| token.starts_with(**prefix))
        {
            output_name = Some(parse_output_name(&token[prefix.len()..])?);
            continue;
        }
        // Space-separated forms (`--output NAME`, `-o NAME`, …).
        if OUTPUT_FLAGS.contains(&token.as_str()) {
            let value = match tokens.get(index) {
                Some(value) => {
                    index += 1;
                    value
                }
                None => return Err(format!("'{token}' requires a value")),
            };
            output_name = Some(parse_output_name(value)?);
            continue;
        }
        // Bare pause flags: `-p`, `--paused`, and the em/en-dash aliases.
        if PAUSE_FLAGS.contains(&token.as_str()) {
            if paused {
                return Err(format!("'{token}' was given twice"));
            }
            paused = true;
            continue;
        }
        // Value-attached pause forms (`-p=true`, `paused=…`) are rejected.
        if let Some((flag, _)) = token.split_once('=') {
            if PAUSE_FLAGS.contains(&flag) || flag == "paused" {
                return Err(format!("'{flag}' takes no value"));
            }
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
    Ok(AddRequest {
        urls,
        output_name,
        paused,
    })
}

/// The matching close for an opening quote character. `”` and `’` are
/// closers only, so a token starting with one stays literal.
fn quote_closer(ch: char) -> Option<char> {
    match ch {
        '"' | '\'' => Some(ch),
        '“' => Some('”'),
        '‘' => Some('’'),
        _ => None,
    }
}

/// True when a quote may open a quoted region: at a token start, or right
/// after `=` in a name flag. Mid-token apostrophes never enter quote mode.
fn quote_opens(current: &str) -> bool {
    current.is_empty() || NAME_PREFIXES.contains(&current)
}

/// Splits `args` into tokens, keeping whitespace *inside* matched quotes
/// and stripping the quote characters themselves. A quote region that
/// never closes is an error.
fn tokenize(args: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut session: Option<(char, char)> = None;
    for ch in args.chars() {
        match session {
            Some((_, close)) if ch == close => session = None,
            Some(_) => current.push(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() || quoted {
                    tokens.push(std::mem::take(&mut current));
                    quoted = false;
                }
            }
            None => match quote_closer(ch) {
                Some(close) if quote_opens(&current) => {
                    session = Some((ch, close));
                    quoted = true;
                }
                _ => current.push(ch),
            },
        }
    }
    if let Some((open, _)) = session {
        return Err(format!("unclosed quote ({open}) in '{current}'"));
    }
    if !current.is_empty() || quoted {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Validates one output-flag value: trims it and rejects blanks.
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
        assert!(!request.paused);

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
        let err = parse_add("https://a.test/x name=Foo").unwrap_err();
        assert!(err.contains("not a valid URL"), "{err}");
    }

    #[test]
    fn parses_bare_pause_flags_anywhere() {
        for args in [
            "-p https://a.test/x",
            "https://a.test/x -p",
            "https://a.test/x -o name —paused",
            "https://a.test/x --output \"My Model\" –paused",
        ] {
            let request = parse_add(args).unwrap();
            assert!(request.paused, "{args}");
            assert_eq!(request.urls, ["https://a.test/x"]);
        }
        for (args, hint) in [
            ("-p=true https://a.test/x", "takes no value"),
            ("--paused=true https://a.test/x", "takes no value"),
            ("—paused=true https://a.test/x", "takes no value"),
            ("paused=true https://a.test/x", "takes no value"),
            ("-p -p https://a.test/x", "given twice"),
            ("-p --paused https://a.test/x", "given twice"),
        ] {
            let err = parse_add(args).unwrap_err();
            assert!(err.contains(hint), "{args} -> {err}");
        }
    }

    #[test]
    fn parses_glued_name_forms_and_dash_aliases() {
        for args in [
            "https://a.test/x -o=model.bin",
            "https://a.test/x --output=model.bin",
            "https://a.test/x —output=model.bin",
            "https://a.test/x –output=model.bin",
            "https://a.test/x —output model.bin",
            "https://a.test/x –output model.bin",
        ] {
            let request = parse_add(args).unwrap();
            assert_eq!(request.output_name.as_deref(), Some("model.bin"), "{args}");
            assert_eq!(request.urls, ["https://a.test/x"]);
        }
    }

    #[test]
    fn tokenizer_keeps_quoted_spaces_and_rejects_bad_quotes() {
        // Quoted values keep their inner spaces in every flag form, ASCII
        // and curly alike.
        for (args, expected) in [
            ("https://a.test/x -o=\"My Model\"", "My Model"),
            ("https://a.test/x -o='My Model'", "My Model"),
            ("https://a.test/x -o=\u{201c}My Model\u{201d}", "My Model"),
            ("https://a.test/x -o=\u{2018}My Model\u{2019}", "My Model"),
            ("https://a.test/x -o \"My Model\"", "My Model"),
            ("https://a.test/x --output \"Foo\"", "Foo"),
            ("https://a.test/x --output 'My Model'", "My Model"),
            ("https://a.test/x —output=\"My Model\"", "My Model"),
            ("https://a.test/x –output='My Model'", "My Model"),
        ] {
            let request = parse_add(args).unwrap();
            assert_eq!(request.output_name.as_deref(), Some(expected), "{args}");
        }
        // A mid-token apostrophe never enters quote mode.
        let request = parse_add("https://a.test/it's-file.gguf").unwrap();
        assert_eq!(request.urls, ["https://a.test/it's-file.gguf"]);
        // Unclosed quoted values — ASCII and curly — are rejected.
        for args in [
            "https://a.test/x --output \"My Model",
            "https://a.test/x -o=\"My Model",
            "https://a.test/x —output=\u{201c}My Model",
        ] {
            let err = parse_add(args).unwrap_err();
            assert!(err.contains("unclosed quote"), "{args} -> {err}");
        }
        // Empty quoted values are rejected.
        for args in [
            "https://a.test/x -o=\"\"",
            "https://a.test/x -o ''",
            "https://a.test/x --output \"\"",
            "https://a.test/x —output=\u{201c}\u{201d}",
            "https://a.test/x -o \u{2018}\u{2019}",
        ] {
            let err = parse_add(args).unwrap_err();
            assert!(err.contains("must not be empty"), "{args} -> {err}");
        }
    }
}
