//! Integration tests for [`magnetize::config`], exercising the public
//! parsing, validation, and redaction API end to end.

use std::path::Path;
use std::str::FromStr;

use tempfile::TempDir;

use magnetize::config::Config;
use magnetize::error::MagnetizeError;

const FULL_TOML: &str = r#"
[telegram]
bot_token = "123456:ABCDEF"
allowed_user_ids = [123456789, 987654321]

[paths]
torrents_dir = "/srv/torrents"
downloads_dir = "/srv/downloads"
staging_dir = "/srv/staging"
state_file = "/srv/state.json"

[transmission]
rpc_url = "http://transmission:9091/transmission/rpc"
username = "admin"
password = "s3cret"
peer_port = 51413
public_ip = "203.0.113.10"

[download]
piece_size_kib = 4096
max_concurrent = 3
min_free_space_mb = 1024
retry_attempts = 5
"#;

const MINIMAL_TOML: &str = r#"
[telegram]
bot_token = "123456:ABCDEF"
allowed_user_ids = [123456789]

[transmission]
rpc_url = "http://transmission:9091/transmission/rpc"
username = "admin"
password = "s3cret"
"#;
/// A config whose only distinguishing feature is the optional `[rss]`
/// section, spelled out completely.
const RSS_TOML: &str = r#"
[telegram]
bot_token = "123456:ABCDEF"
allowed_user_ids = [123456789]

[transmission]
rpc_url = "http://transmission:9091/transmission/rpc"
username = "admin"
password = "s3cret"

[rss]
bind_addr = "127.0.0.1:9090"
public_url = "https://rss.example.com/magnetize"
secret = "feed-secret-0123456789abcdef0123456789abcdef0123456789abcdef"
max_items = 25
"#;

/// `[rss]` with only the two required fields; `bind_addr` and `max_items`
/// must fall back to their defaults.
const RSS_MINIMAL_TOML: &str = r#"
[telegram]
bot_token = "123456:ABCDEF"
allowed_user_ids = [123456789]

[transmission]
rpc_url = "http://transmission:9091/transmission/rpc"
username = "admin"
password = "s3cret"

[rss]
public_url = "https://rss.example.com"
secret = "feed-secret-0123456789abcdef0123456789abcdef0123456789abcdef"
"#;

#[test]
fn parses_full_config() {
    let cfg = Config::from_str(FULL_TOML).expect("valid config");
    assert_eq!(cfg.telegram.bot_token, "123456:ABCDEF");
    assert_eq!(cfg.telegram.allowed_user_ids, vec![123456789, 987654321]);
    assert_eq!(cfg.paths.torrents_dir, Path::new("/srv/torrents"));
    assert_eq!(cfg.paths.downloads_dir, Path::new("/srv/downloads"));
    assert_eq!(cfg.paths.staging_dir, Path::new("/srv/staging"));
    assert_eq!(cfg.paths.state_file, Path::new("/srv/state.json"));
    assert_eq!(
        cfg.transmission.rpc_url,
        "http://transmission:9091/transmission/rpc"
    );
    assert_eq!(cfg.transmission.username, "admin");
    assert_eq!(cfg.transmission.password, "s3cret");
    assert_eq!(cfg.transmission.peer_port, 51413);
    assert_eq!(cfg.transmission.public_ip.as_deref(), Some("203.0.113.10"));
    assert_eq!(cfg.download.piece_size_kib, 4096);
    assert_eq!(cfg.download.max_concurrent, 3);
    assert_eq!(cfg.download.min_free_space_mb, 1024);
    assert_eq!(cfg.download.retry_attempts, 5);
}

#[test]
fn minimal_config_applies_defaults() {
    let cfg = Config::from_str(MINIMAL_TOML).expect("valid minimal config");
    assert_eq!(cfg.paths.torrents_dir, Path::new("/var/magnetize/torrents"));
    assert_eq!(
        cfg.paths.downloads_dir,
        Path::new("/var/magnetize/downloads")
    );
    assert_eq!(cfg.paths.staging_dir, Path::new("/var/magnetize/staging"));
    assert_eq!(cfg.paths.state_file, Path::new("/var/magnetize/state.json"));
    assert_eq!(cfg.transmission.peer_port, 51413);
    assert_eq!(cfg.transmission.public_ip, None);
    assert_eq!(cfg.download.piece_size_kib, 2048);
    assert_eq!(cfg.download.max_concurrent, 2);
    assert_eq!(cfg.download.min_free_space_mb, 2048);
    assert_eq!(cfg.download.retry_attempts, 3);
}

#[test]
fn load_reads_config_from_disk() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("magnetize.toml");
    std::fs::write(&path, FULL_TOML).expect("write config");
    let cfg = Config::load(&path).expect("load config");
    assert_eq!(cfg.download.retry_attempts, 5);
}

#[test]
fn load_missing_file_returns_io_error() {
    let dir = TempDir::new().expect("tempdir");
    let err = Config::load(&dir.path().join("nope.toml")).expect_err("missing file");
    assert!(matches!(err, MagnetizeError::Io { .. }));
}

#[test]
fn invalid_toml_returns_config_error() {
    let err = Config::from_str("[telegram\nbot_token = 1").expect_err("broken TOML");
    assert!(matches!(err, MagnetizeError::Config(_)));
}

#[test]
fn validation_failures_return_config_error() {
    let rpc_url = "http://transmission:9091/transmission/rpc";
    let cases = [
        (
            "bot_token = \"123456:ABCDEF\"",
            "bot_token = \"   \"",
            "bot_token",
        ),
        (
            "allowed_user_ids = [123456789, 987654321]",
            "allowed_user_ids = []",
            "allowed_user_ids",
        ),
        (rpc_url, "not a url", "rpc_url"),
        (rpc_url, "ftp://transmission/rpc", "scheme"),
        ("peer_port = 51413", "peer_port = 0", "peer_port"),
        (
            "public_ip = \"203.0.113.10\"",
            "public_ip = \"999.1.1.1\"",
            "public_ip",
        ),
        (
            "piece_size_kib = 4096",
            "piece_size_kib = 8",
            "piece_size_kib",
        ),
        (
            "piece_size_kib = 4096",
            "piece_size_kib = 131072",
            "piece_size_kib",
        ),
        (
            "piece_size_kib = 4096",
            "piece_size_kib = 3000",
            "power of two",
        ),
        ("max_concurrent = 3", "max_concurrent = 0", "max_concurrent"),
        (
            "torrents_dir = \"/srv/torrents\"",
            "torrents_dir = \"\"",
            "torrents_dir",
        ),
        (
            "downloads_dir = \"/srv/downloads\"",
            "downloads_dir = \"\"",
            "downloads_dir",
        ),
        (
            "staging_dir = \"/srv/staging\"",
            "staging_dir = \"\"",
            "staging_dir",
        ),
        (
            "state_file = \"/srv/state.json\"",
            "state_file = \"\"",
            "state_file",
        ),
    ];
    for (from, to, needle) in cases {
        let raw = FULL_TOML.replace(from, to);
        match Config::from_str(&raw) {
            Err(MagnetizeError::Config(msg)) => {
                assert!(
                    msg.contains(needle),
                    "expected '{needle}' in '{msg}' for {from} -> {to}"
                );
            }
            other => panic!("expected Config error for {from:?}, got {other:?}"),
        }
    }
}

#[test]
fn validate_can_be_called_directly() {
    let mut cfg = Config::from_str(FULL_TOML).expect("valid config");
    cfg.download.max_concurrent = 0;
    assert!(matches!(cfg.validate(), Err(MagnetizeError::Config(_))));
    cfg.download.max_concurrent = 1;
    assert!(cfg.validate().is_ok());
}

#[test]
fn debug_output_redacts_secrets() {
    let cfg = Config::from_str(FULL_TOML).expect("valid config");
    let formatted = format!("{cfg:?}");
    assert!(!formatted.contains("123456:ABCDEF"));
    assert!(!formatted.contains("s3cret"));
    assert!(formatted.contains("[REDACTED]"));
    assert!(formatted.contains("9091"), "non-secret fields stay visible");
}

/// The shipped example config must parse and validate through the same
/// [`Config::load`] path the daemon uses, so it can never drift from the
/// schema in `src/config.rs`.
#[test]
fn shipped_example_config_parses_and_validates() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/magnetize.example.toml");
    let cfg = Config::load(&example).expect("the shipped example config must load");
    assert_eq!(cfg.telegram.allowed_user_ids, vec![123456789]);
    assert!(!cfg.telegram.bot_token.trim().is_empty());
    assert_eq!(cfg.paths.torrents_dir, Path::new("/var/magnetize/torrents"));
    assert_eq!(
        cfg.paths.downloads_dir,
        Path::new("/var/magnetize/downloads")
    );
    assert_eq!(cfg.paths.staging_dir, Path::new("/var/magnetize/staging"));
    assert_eq!(cfg.paths.state_file, Path::new("/var/magnetize/state.json"));
    assert_eq!(
        cfg.transmission.rpc_url,
        "http://transmission:9091/transmission/rpc"
    );
    assert_eq!(cfg.transmission.peer_port, 51413);
    assert_eq!(cfg.transmission.public_ip, None);
    assert_eq!(cfg.download.piece_size_kib, 2048);
    assert_eq!(cfg.download.max_concurrent, 2);
    assert_eq!(cfg.download.min_free_space_mb, 2048);
    assert_eq!(cfg.download.retry_attempts, 3);
    assert!(cfg.rss.is_none(), "example config ships without [rss]");
}

#[test]
fn rss_section_parses_explicit_values() {
    let cfg = Config::from_str(RSS_TOML).expect("valid config with [rss]");
    let rss = cfg.rss.as_ref().expect("rss section present");
    assert_eq!(rss.bind_addr, "127.0.0.1:9090");
    assert_eq!(rss.public_url, "https://rss.example.com/magnetize");
    assert_eq!(
        rss.secret,
        "feed-secret-0123456789abcdef0123456789abcdef0123456789abcdef"
    );
    assert_eq!(rss.max_items, 25);
}

#[test]
fn rss_defaults_apply_when_fields_omitted() {
    let cfg = Config::from_str(RSS_MINIMAL_TOML).expect("valid minimal [rss]");
    let rss = cfg.rss.as_ref().expect("rss section present");
    assert_eq!(rss.bind_addr, "127.0.0.1:8080");
    assert_eq!(rss.max_items, 50);
    assert_eq!(rss.public_url, "https://rss.example.com");
}

#[test]
fn rss_absent_when_section_omitted() {
    for raw in [MINIMAL_TOML, FULL_TOML] {
        let cfg = Config::from_str(raw).expect("config without [rss]");
        assert!(cfg.rss.is_none());
    }
}

#[test]
fn rss_validation_failures_return_config_error() {
    let secret_line = "secret = \"feed-secret-0123456789abcdef0123456789abcdef0123456789abcdef\"";
    let url_line = "public_url = \"https://rss.example.com/magnetize\"";
    let cases = [
        (
            "bind_addr = \"127.0.0.1:9090\"",
            "bind_addr = \"localhost:9090\"",
            "bind_addr",
        ),
        (url_line, "public_url = \"not a url\"", "public_url"),
        (url_line, "public_url = \"ftp://rss.example.com\"", "scheme"),
        (
            url_line,
            "public_url = \"https://rss.example.com/?a=1\"",
            "query",
        ),
        (
            url_line,
            "public_url = \"https://rss.example.com/#frag\"",
            "fragment",
        ),
        (secret_line, "secret = \"too-short\"", "at least 32"),
        (
            secret_line,
            "secret = \"  feed-secret-0123456789abcdef0123456789abcdef0123456789abcdef  \"",
            "whitespace",
        ),
        ("max_items = 25", "max_items = 0", "max_items"),
        ("max_items = 25", "max_items = 501", "max_items"),
    ];
    for (from, to, needle) in cases {
        let raw = RSS_TOML.replace(from, to);
        match Config::from_str(&raw) {
            Err(MagnetizeError::Config(msg)) => {
                assert!(
                    msg.contains(needle),
                    "expected '{needle}' in '{msg}' for {from} -> {to}"
                );
            }
            other => panic!("expected Config error for {from:?}, got {other:?}"),
        }
    }
}

#[test]
fn rss_debug_output_redacts_secret() {
    let cfg = Config::from_str(RSS_TOML).expect("valid config with [rss]");
    let formatted = format!("{cfg:?}");
    assert!(!formatted.contains("feed-secret-0123456789"));
    assert!(formatted.contains("[REDACTED]"));
    assert!(
        formatted.contains("127.0.0.1:9090"),
        "non-secret fields stay visible"
    );
}
