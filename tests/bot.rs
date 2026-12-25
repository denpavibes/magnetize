//! Integration tests for the pure [`BotCore`] controller: authorization,
//! command routing, the inline-keyboard flow (including the two-step delete
//! and the pre-seeding cancel flow), and the callback codec — driven through
//! the harness fakes with no teloxide types involved.

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{Harness, Outcome, ScriptedBuilder, ScriptedDownloader, record, wait_phase};
use magnetize::{
    bot::{BotCore, BotResponse, CallbackAction, job_keyboard},
    build_info::{BUILD_DATE, VERSION},
    config::RssConfig,
    domain::{DiskSpace, JobId, JobPhase, JobRecord},
    rss::auth::feed_url,
};
use uuid::Uuid;

const OWNER: i64 = 42;

fn hex(job_id: JobId) -> String {
    job_id.simple().to_string()
}

fn payloads(keyboard: &magnetize::bot::InlineKeyboard) -> Vec<String> {
    keyboard
        .rows
        .iter()
        .flatten()
        .map(|button| button.data.clone())
        .collect()
}

fn labels(keyboard: &magnetize::bot::InlineKeyboard) -> Vec<String> {
    keyboard
        .rows
        .iter()
        .flatten()
        .map(|button| button.text.clone())
        .collect()
}

fn core(harness: &Harness) -> BotCore {
    BotCore::new(harness.manager.clone(), vec![OWNER], None, Instant::now())
}

/// Second whitelisted user for the `/feed` per-user URL test.
const OTHER: i64 = 77;

/// RSS settings for the `/feed` tests; only `secret` and `public_url`
/// matter, since `feed_url` derives the token without re-validating.
fn feed_cfg() -> RssConfig {
    RssConfig {
        bind_addr: "127.0.0.1:8080".to_owned(),
        public_url: "https://rss.test".to_owned(),
        secret: "feed-secret-0123456789abcdef0123456789abcdef".to_owned(),
        max_items: 50,
    }
}

/// A `BotCore` with the feed enabled and two whitelisted users.
fn feed_core(harness: &Harness) -> BotCore {
    BotCore::new(
        harness.manager.clone(),
        vec![OWNER, OTHER],
        Some(feed_cfg()),
        Instant::now(),
    )
}

fn expected(id: JobId, prefixes: &[&str]) -> Vec<String> {
    prefixes
        .iter()
        .map(|prefix| format!("{prefix}:{}", hex(id)))
        .collect()
}

/// A job record whose torrent is already live.
fn seeded(phase: JobPhase) -> JobRecord {
    let mut job = record(Uuid::new_v4(), "model.gguf", phase);
    job.info_hash = Some("abcd".to_owned());
    job
}

#[tokio::test]
async fn unauthorized_sender_is_ignored_for_messages_and_callbacks() {
    let h = Harness::build(vec![], 1);
    let bot = core(&h);
    // Messages from an intruder drop silently...
    assert_eq!(bot.on_message(999, "/start").await, BotResponse::Ignore);
    assert_eq!(
        bot.on_message(999, "/add https://a.test/x").await,
        BotResponse::Ignore
    );
    // ...and so do their callbacks, even bound to a real job.
    let job = h.manager.enqueue(vec![url("x")], None).await.unwrap();
    for prefix in ["p", "c", "cc", "cx"] {
        assert_eq!(
            bot.on_callback(999, &format!("{prefix}:{}", hex(job.id)))
                .await,
            BotResponse::Ignore
        );
    }
    // The owner is allowed and gets a real answer.
    assert_ne!(bot.on_message(OWNER, "/start").await, BotResponse::Ignore);
}

#[tokio::test]
async fn start_help_and_empty_input_render_the_same_help() {
    let h = Harness::build(vec![], 1);
    let bot = core(&h);
    let start = bot.on_message(OWNER, "/start").await;
    let help = bot.on_message(OWNER, "/help").await;
    let bare = bot.on_message(OWNER, "   ").await;
    let with_bot_suffix = bot.on_message(OWNER, "/help@magnetize_bot").await;
    assert_eq!(start, help);
    assert_eq!(start, bare);
    assert_eq!(start, with_bot_suffix);
    let BotResponse::Send { text, keyboard } = start else {
        panic!("expected Send, got {start:?}");
    };
    assert!(text.contains("/add"));
    assert!(text.contains("/status"));
    assert!(text.contains("/feed"));
    assert!(text.contains("/version"));
    assert!(text.contains("magnetize"));
    // The overview is headed by the version banner.
    assert!(
        text.starts_with(&format!("🧲 <b>magnetize v{VERSION}</b>")),
        "{text}"
    );
    assert!(keyboard.is_none());
}

#[tokio::test]
async fn unknown_command_suggests_help_and_escapes_html() {
    let h = Harness::build(vec![], 1);
    let bot = core(&h);
    let response = bot.on_message(OWNER, "/bog&gy<x").await;
    let BotResponse::Send { text, .. } = response else {
        panic!("expected Send, got {response:?}");
    };
    assert!(text.contains("Unknown command"));
    assert!(text.contains("/help"));
    // The HTML-unsafe characters in the command are escaped.
    assert!(text.contains("bog&amp;gy&lt;x"));
}

#[tokio::test]
async fn feed_returns_the_personal_url_for_each_allowed_user() {
    let h = Harness::build(vec![], 1);
    let bot = feed_core(&h);
    let cfg = feed_cfg();
    let mine = bot.on_message(OWNER, "/feed").await;
    // The @botname suffix form is accepted like every other command, and
    // trailing arguments are ignored rather than rejected.
    assert_eq!(bot.on_message(OWNER, "/feed@magnetize_bot").await, mine);
    assert_eq!(bot.on_message(OWNER, "/feed extra args").await, mine);
    let BotResponse::Send { text, keyboard } = mine else {
        panic!("expected Send, got {mine:?}");
    };
    assert!(keyboard.is_none());
    let expected = feed_url(&cfg, OWNER).expect("owner feed url");
    assert!(
        text.contains(&format!("<code>{expected}</code>")),
        "missing {expected} in {text}"
    );

    // Each user derives a distinct token, hence a distinct URL.
    let theirs = bot.on_message(OTHER, "/feed").await;
    let BotResponse::Send { text, .. } = theirs else {
        panic!("expected Send, got {theirs:?}");
    };
    let other = feed_url(&cfg, OTHER).expect("guest feed url");
    assert!(
        text.contains(&format!("<code>{other}</code>")),
        "missing {other} in {text}"
    );
    assert_ne!(expected, other);
}

#[tokio::test]
async fn version_reports_metadata_and_rss_status_without_leaks() {
    let h = Harness::build(vec![], 1);
    // Without an `[rss]` section the feed status reads `disabled`.
    let bot = core(&h);
    let disabled = bot.on_message(OWNER, "/version").await;
    // The @botname suffix form is accepted like every other command.
    assert_eq!(
        bot.on_message(OWNER, "/version@magnetize_bot").await,
        disabled
    );
    assert_eq!(bot.on_message(OWNER, "/version extra args").await, disabled);
    let BotResponse::Send { text, keyboard } = disabled else {
        panic!("expected Send, got {disabled:?}");
    };
    assert!(keyboard.is_none());
    assert!(
        text.starts_with(&format!("🧲 <b>magnetize v{VERSION}</b>")),
        "{text}"
    );
    assert!(
        text.contains(&format!("Built: <code>{BUILD_DATE}</code>")),
        "{text}"
    );
    assert!(text.contains("Uptime: <code>"), "{text}");
    assert!(text.contains("RSS feed: <code>disabled</code>"), "{text}");

    // With the feed enabled the status flips, yet neither the `[rss]` secret
    // nor a personal feed URL ever leaks into the reply.
    let bot = feed_core(&h);
    let cfg = feed_cfg();
    let enabled = bot.on_message(OWNER, "/version").await;
    let BotResponse::Send { text, .. } = enabled else {
        panic!("expected Send, got {enabled:?}");
    };
    assert!(text.contains("RSS feed: <code>enabled</code>"), "{text}");
    assert!(!text.contains(&cfg.secret), "{text}");
    assert!(!text.contains("feed/"), "{text}");
}

#[tokio::test]
async fn version_from_unauthorized_sender_is_ignored() {
    let h = Harness::build(vec![], 1);
    assert_eq!(
        core(&h).on_message(999, "/version").await,
        BotResponse::Ignore
    );
    assert_eq!(
        feed_core(&h)
            .on_message(999, "/version@magnetize_bot")
            .await,
        BotResponse::Ignore
    );
}

#[tokio::test]
async fn feed_disabled_unauthorized_and_non_alias_routing() {
    let h = Harness::build(vec![], 1);
    // Without an `[rss]` section the command answers with the disabled notice.
    let bot = core(&h);
    let disabled = bot.on_message(OWNER, "/feed").await;
    let BotResponse::Send { text, .. } = disabled else {
        panic!("expected Send, got {disabled:?}");
    };
    assert!(text.contains("not enabled"), "{text}");
    assert!(text.contains("[rss]"), "{text}");
    // `/rss` is not an alias: it lands in the unknown-command branch.
    let rss = bot.on_message(OWNER, "/rss").await;
    let BotResponse::Send { text, .. } = rss else {
        panic!("expected Send, got {rss:?}");
    };
    assert!(text.contains("Unknown command"), "{text}");
    assert!(text.contains("rss"), "{text}");

    // Unauthorized senders drop silently, even with the feed enabled.
    assert_eq!(
        feed_core(&h).on_message(999, "/feed").await,
        BotResponse::Ignore
    );
    // Unauthorized senders drop silently even when the feed is disabled.
    assert_eq!(bot.on_message(999, "/feed").await, BotResponse::Ignore);
}

fn url(name: &str) -> String {
    format!("https://a.test/{name}")
}

#[tokio::test]
async fn add_command_queues_with_a_keyboard() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 2);
    let bot = core(&h);
    let response = bot
        .on_message(OWNER, "/add https://a.test/model.gguf")
        .await;
    let BotResponse::Send { text, keyboard } = response else {
        panic!("expected Send, got {response:?}");
    };
    assert!(text.contains("✅ Queued"));
    let keyboard = keyboard.expect("queued card carries a keyboard");
    let hex = hex(h.manager.list_jobs().await[0].id);
    assert_eq!(
        payloads(&keyboard),
        [format!("p:{hex}"), format!("f:{hex}"), format!("c:{hex}")]
    );
    assert_eq!(labels(&keyboard), ["⏸ Pause", "🔄 Refresh", "❌ Cancel"]);
    wait_phase(
        &h.manager,
        h.manager.list_jobs().await[0].id,
        JobPhase::Downloading,
    )
    .await;
}

#[tokio::test]
async fn add_accepts_output_flags_and_bare_urls() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 2);
    let bot = core(&h);
    // `--output NAME` form.
    let long = bot
        .on_message(OWNER, "/add https://a.test/x --output model.bin")
        .await;
    assert!(matches!(long, BotResponse::Send { .. }));
    let job = &h.manager.list_jobs().await[0];
    assert_eq!(job.name, "model.bin");
    // Bare (unprefixed) URL goes straight to /add.
    let bare = bot.on_message(OWNER, "https://a.test/other.bin").await;
    assert!(matches!(bare, BotResponse::Send { .. }));
    // Glued `-o="…"` form keeps its quoted spaces.
    let named = bot
        .on_message(OWNER, "/add https://a.test/y -o=\"My Model\"")
        .await;
    assert!(matches!(named, BotResponse::Send { .. }));
    let jobs = h.manager.list_jobs().await;
    assert_eq!(jobs.len(), 3);
    assert!(
        jobs.iter().any(|job| job.name == "My Model"),
        "quoted name queued: {jobs:?}"
    );
    // Unknown flag surfaces a friendly warning.
    let bad = bot
        .on_message(OWNER, "/add https://a.test/x --frobnicate")
        .await;
    let BotResponse::Send { text, .. } = bad else {
        panic!("expected Send, got {bad:?}");
    };
    assert!(text.contains("⚠️"));
    assert!(text.contains("unknown flag"));
}

#[tokio::test]
async fn add_accepts_every_output_flag_and_quote_form() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 1);
    let bot = core(&h);
    // Space and `=` forms of every flag alias, in ASCII and curly quotes.
    for args in [
        "-o short.bin",
        "-o=glued.bin",
        "--output=long.bin",
        "—output em.bin",
        "—output=emglued.bin",
        "–output en.bin",
        "–output=en2.bin",
        "-o=\"My Model\"",
        "-o='My Model'",
        "-o=\u{201c}My Model\u{201d}",
        "-o=\u{2018}My Model\u{2019}",
        "--output \"Foo\"",
    ] {
        let response = bot
            .on_message(OWNER, &format!("/add https://a.test/x {args}"))
            .await;
        assert!(matches!(response, BotResponse::Send { .. }), "{args}");
    }
    // Each form queued its own job under the fully unquoted name.
    let names: Vec<String> = h
        .manager
        .list_jobs()
        .await
        .iter()
        .map(|job| job.name.clone())
        .collect();
    for expected in [
        "short.bin",
        "glued.bin",
        "long.bin",
        "em.bin",
        "emglued.bin",
        "en.bin",
        "en2.bin",
        "My Model",
        "Foo",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "{expected} missing from {names:?}"
        );
    }
}

#[tokio::test]
async fn add_warns_on_bad_quotes_and_keeps_mid_token_apostrophes() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 2);
    let bot = core(&h);
    // Unclosed quotes — ASCII and curly — are friendly warnings.
    for args in [
        "/add https://a.test/x -o=\"My Model",
        "/add https://a.test/x -o=\u{201c}My Model",
    ] {
        let response = bot.on_message(OWNER, args).await;
        let BotResponse::Send { text, .. } = response else {
            panic!("expected Send for {args}, got {response:?}");
        };
        assert!(text.starts_with("⚠️"), "{text}");
        assert!(text.contains("unclosed quote"), "{text}");
    }
    // Empty quoted values warn about the blank output name.
    for args in [
        "/add https://a.test/x -o=\u{201c}\u{201d}",
        "/add https://a.test/x -o \u{2018}\u{2019}",
    ] {
        let response = bot.on_message(OWNER, args).await;
        let BotResponse::Send { text, .. } = response else {
            panic!("expected Send for {args}, got {response:?}");
        };
        assert!(text.starts_with("⚠️"), "{text}");
        assert!(text.contains("must not be empty"), "{text}");
    }
    // The dropped `name=NAME` form is now just another (invalid) URL.
    let response = bot
        .on_message(OWNER, "/add https://a.test/x name=Foo")
        .await;
    let BotResponse::Send { text, .. } = response else {
        panic!("expected Send for name=, got {response:?}");
    };
    assert!(text.starts_with("⚠️"), "{text}");
    assert!(text.contains("not a valid URL"), "{text}");
    // None of the failing messages queued anything.
    assert!(h.manager.list_jobs().await.is_empty());
    // A mid-token apostrophe in a URL stays literal.
    let response = bot
        .on_message(OWNER, "/add https://a.test/it's-file.gguf")
        .await;
    assert!(matches!(response, BotResponse::Send { .. }));
    let jobs = h.manager.list_jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].name, "it's-file.gguf");
}

#[tokio::test]
async fn add_rejects_missing_urls_and_bad_schemes() {
    let h = Harness::build(vec![], 1);
    let bot = core(&h);
    for text in ["/add", "/add --output x", "/add magnet:?xt=urn:btih:abc"] {
        let response = bot.on_message(OWNER, text).await;
        let BotResponse::Send { text, .. } = response else {
            panic!("expected Send for {text}, got {response:?}");
        };
        assert!(text.starts_with("⚠️"), "{text}");
    }
    // Nothing was queued.
    assert!(h.manager.list_jobs().await.is_empty());
}

// ---- Phase 14: the `-p`/`--paused` enqueue flag ----

#[tokio::test]
async fn add_paused_flag_queues_a_never_started_job() {
    // A successful script and a healthy disk probe: a spawned worker would
    // race straight to `Seeding`, so a record that *stays* `Paused` proves
    // the enqueue spawned neither the pipeline nor the disk pre-flight.
    let dl = Arc::new(ScriptedDownloader::new(
        vec![success("sleeper", false)],
        Some(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        }),
    ));
    let h = Harness::build_with_downloader(dl);
    let bot = core(&h);

    let response = bot
        .on_message(OWNER, "/add -p https://a.test/sleeper")
        .await;
    let BotResponse::Send { text, keyboard } = &response else {
        panic!("unexpected response: {response:?}");
    };
    assert!(text.starts_with("✅ Queued <b>sleeper</b>"), "{text}");
    assert!(text.contains("Phase: <code>paused</code>"), "{text}");
    // The never-started card offers the pre-seeding trio.
    assert_eq!(
        labels(keyboard.as_ref().expect("paused keyboard")),
        ["▶ Resume", "🔄 Refresh", "❌ Cancel"]
    );

    let job = h.manager.list_jobs().await.into_iter().next().expect("job");
    assert_eq!(job.phase, JobPhase::Paused);
    assert!(job.info_hash.is_none());

    // Nothing moves: no worker was spawned behind the paused record.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        h.manager.get_job(job.id).await.expect("job").phase,
        JobPhase::Paused
    );
    assert!(h.engine.calls().is_empty());

    // The card's ▶ Resume button runs the full pipeline to `Seeding`.
    let resumed = bot.on_callback(OWNER, &format!("r:{}", hex(job.id))).await;
    assert!(matches!(resumed, BotResponse::Send { .. }));
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert!(seeded.info_hash.is_some());
}

#[tokio::test]
async fn add_accepts_the_dash_homoglyphs_of_the_paused_flag() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 2);
    let bot = core(&h);
    for (index, flag) in ["-p", "--paused", "—paused", "–paused"]
        .into_iter()
        .enumerate()
    {
        let text = format!("/add {flag} https://a.test/dash{index}");
        let response = bot.on_message(OWNER, &text).await;
        assert!(matches!(response, BotResponse::Send { .. }), "{text}");
    }
    let jobs = h.manager.list_jobs().await;
    assert_eq!(jobs.len(), 4);
    for job in &jobs {
        assert_eq!(job.phase, JobPhase::Paused, "{} queued unpaused", job.name);
    }
}

#[tokio::test]
async fn add_warns_on_repeated_and_value_attached_paused_flags() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 2);
    let bot = core(&h);
    for text in [
        "/add -p -p https://a.test/x",
        "/add https://a.test/x -p -p",
        "/add https://a.test/x --paused -p",
        "/add —paused -p https://a.test/x",
        "/add -p=true https://a.test/x",
        "/add --paused=yes https://a.test/x",
        "/add –paused=true https://a.test/x",
        "/add paused=yes https://a.test/x",
    ] {
        let response = bot.on_message(OWNER, text).await;
        let BotResponse::Send { text: body, .. } = response else {
            panic!("expected Send for {text:?}, got {response:?}");
        };
        assert!(body.starts_with("⚠️"), "{text:?}: {body}");
    }
    // Nothing was queued.
    assert!(h.manager.list_jobs().await.is_empty());
}

#[tokio::test]
async fn cancel_removes_a_never_started_paused_job_end_to_end() {
    // A never-started paused job has no worker to unwind: the `cc:`
    // confirmation must purge staging itself and confirm immediately.
    let downloader = Arc::new(ScriptedDownloader::new(
        vec![Outcome::CancelGate],
        Some(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        }),
    ));
    let h = Harness::build_with_downloader(downloader.clone());
    let bot = core(&h);

    let queued = bot
        .on_message(OWNER, "/add -p https://a.test/sleeper")
        .await;
    assert!(matches!(queued, BotResponse::Send { .. }));
    let job = h.manager.list_jobs().await.into_iter().next().expect("job");
    let id = hex(job.id);

    // Step 1: `c` prompts with the two-button confirm keyboard.
    let prompt = bot.on_callback(OWNER, &format!("c:{id}")).await;
    let BotResponse::Send { text, keyboard } = prompt else {
        panic!("expected Send, got {prompt:?}");
    };
    assert!(text.contains("Cancel <b>sleeper</b>?"));
    assert_eq!(
        payloads(&keyboard.expect("prompt carries a keyboard")),
        [format!("cc:{id}"), format!("cx:{id}")]
    );

    // Step 2: `cc` removes the never-started job and confirms at once.
    let cancelled = bot.on_callback(OWNER, &format!("cc:{id}")).await;
    let BotResponse::Send { text, keyboard } = cancelled else {
        panic!("expected Send, got {cancelled:?}");
    };
    assert!(text.contains("Cancelled <b>sleeper</b>"));
    assert!(text.contains("staged files removed"));
    assert!(keyboard.is_none());
    assert!(h.manager.list_jobs().await.is_empty());
    // The synchronous purge already ran, and no pipeline was ever spawned.
    assert_eq!(downloader.cleanup_calls().len(), 1);
    assert!(h.engine.calls().is_empty());
}

#[tokio::test]
async fn status_lists_disk_transmission_and_jobs() {
    let h = Harness::build(vec![common::Outcome::CancelGate], 2);
    let bot = core(&h);
    // Empty state.
    let empty = bot.on_message(OWNER, "/status").await;
    let BotResponse::Send { text, .. } = empty else {
        panic!("expected Send, got {empty:?}");
    };
    assert!(text.contains("Disk:"));
    assert!(text.contains("Transmission:"));
    assert!(text.contains("No jobs yet"));
    // With a job, `/list` behaves identically.
    h.manager.enqueue(vec![url("model")], None).await.unwrap();
    let listed = bot.on_message(OWNER, "/list").await;
    let BotResponse::Send { text, .. } = listed else {
        panic!("expected Send, got {listed:?}");
    };
    assert!(text.contains("model"));
    assert!(!text.contains("No jobs yet"));
}

#[tokio::test]
async fn refresh_renders_the_bar_and_live_speed_while_downloading() {
    // `ProgressGate` parks the job mid-download after one live tick, so the
    // Refresh card can render the telemetry bar and speed.
    let h = Harness::build(
        vec![Outcome::ProgressGate {
            contents: vec![0u8; 4096],
        }],
        1,
    );
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    // Wait for the tick to land in the manager's live telemetry table.
    let mut progress = None;
    for _ in 0..200 {
        progress = h.manager.get_progress(job.id).await;
        if progress.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let progress = progress.expect("live telemetry recorded");
    assert_eq!(progress.speed_bps, 2 * 1024 * 1024);
    let card = bot.on_callback(OWNER, &format!("f:{}", hex(job.id))).await;
    let BotResponse::Send { text, .. } = card else {
        panic!("expected Send, got {card:?}");
    };
    assert!(
        text.contains("▰▰▰▰▰▱▱▱▱▱ 50% · 2.0 KB / 4.0 KB · 2.0 MB/s"),
        "card should carry the telemetry bar and speed, got: {text}"
    );
}

#[tokio::test]
async fn status_renders_live_telemetry_end_to_end() {
    // `ProgressGate` parks the job mid-download after one live tick, so a
    // `/status` snapshot mid-flight carries the compact telemetry segment.
    let h = Harness::build(
        vec![Outcome::ProgressGate {
            contents: vec![0u8; 4096],
        }],
        1,
    );
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    // Wait for the tick to land in the manager's live telemetry table.
    let mut progress = None;
    for _ in 0..200 {
        progress = h.manager.get_progress(job.id).await;
        if progress.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(progress.is_some(), "live telemetry recorded");
    let status = bot.on_message(OWNER, "/status").await;
    let BotResponse::Send { text, .. } = status else {
        panic!("expected Send, got {status:?}");
    };
    assert!(text.contains("model"), "status lists the job, got: {text}");
    assert!(
        text.contains("— 50% (2.0 KB / 4.0 KB · 2.0 MB/s)"),
        "status should carry the compact live telemetry, got: {text}"
    );
}

#[tokio::test]
async fn callback_codec_round_trips_and_stays_under_the_wire_limit() {
    let id = Uuid::new_v4();
    let actions = [
        CallbackAction::Pause(id),
        CallbackAction::Resume(id),
        CallbackAction::Refresh(id),
        CallbackAction::Magnet(id),
        CallbackAction::DeletePrompt(id),
        CallbackAction::DeleteTorrent(id),
        CallbackAction::DeleteAll(id),
        CallbackAction::DeleteCancel(id),
        CallbackAction::CancelPrompt(id),
        CallbackAction::CancelConfirm(id),
        CallbackAction::CancelAbort(id),
    ];
    for action in actions {
        let encoded = action.encode();
        assert!(encoded.len() <= 64, "payload exceeds 64 bytes: {encoded}");
        assert_eq!(CallbackAction::decode(&encoded), Some(action));
        assert_eq!(CallbackAction::job_id(&action), id);
    }
}

#[tokio::test]
async fn unknown_callback_payload_toasts() {
    let h = Harness::build(vec![], 1);
    let bot = core(&h);
    let response = bot
        .on_callback(OWNER, "zz:not-even-32-chars-long!!!!")
        .await;
    assert_eq!(response, BotResponse::Toast("🤷 Unknown action".to_owned()));
}

#[tokio::test]
async fn job_keyboard_matrix_follows_phase() {
    // Pre-seeding (no info hash yet): Cancel replaces Delete.
    let matrix: [(JobPhase, Vec<&str>); 5] = [
        (JobPhase::Queued, vec!["p", "f", "c"]),
        (JobPhase::Downloading, vec!["p", "f", "c"]),
        (JobPhase::Paused, vec!["r", "f", "c"]),
        (JobPhase::Failed, vec!["r", "f", "c"]),
        (JobPhase::Hashing, vec!["f"]),
    ];
    for (phase, prefixes) in matrix {
        let job = record(Uuid::new_v4(), "model.gguf", phase);
        assert_eq!(
            payloads(&job_keyboard(&job)),
            expected(job.id, &prefixes),
            "{phase}"
        );
    }
}

#[tokio::test]
async fn job_keyboard_restores_delete_once_a_torrent_exists() {
    let matrix: [(JobPhase, Vec<&str>); 3] = [
        (JobPhase::Seeding, vec!["p", "m", "f", "d"]),
        (JobPhase::Paused, vec!["r", "f", "d"]),
        (JobPhase::Failed, vec!["r", "f", "d"]),
    ];
    for (phase, prefixes) in matrix {
        let job = seeded(phase);
        assert_eq!(
            payloads(&job_keyboard(&job)),
            expected(job.id, &prefixes),
            "{phase}"
        );
    }
}

#[tokio::test]
async fn pause_then_resume_callbacks_toggle_a_downloading_job() {
    let h = Harness::build(vec![Outcome::CancelGate], 2);
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;

    // Pause via its keyboard payload.
    let paused = bot.on_callback(OWNER, &format!("p:{}", hex(job.id))).await;
    let BotResponse::Send { text, keyboard } = paused else {
        panic!("expected Send, got {paused:?}");
    };
    assert!(text.contains("paused"));
    let keyboard = keyboard.expect("card carries a keyboard");
    assert_eq!(
        payloads(&keyboard),
        [
            format!("r:{}", hex(job.id)),
            format!("f:{}", hex(job.id)),
            format!("c:{}", hex(job.id))
        ]
    );

    // Resume re-queues it.
    let resumed = bot.on_callback(OWNER, &format!("r:{}", hex(job.id))).await;
    let BotResponse::Send { text, .. } = resumed else {
        panic!("expected Send, got {resumed:?}");
    };
    assert!(text.contains("queued"));
}

#[tokio::test]
async fn magnet_button_uploads_the_torrent_or_toasts() {
    let h = Harness::build(vec![Outcome::CancelGate, success("model", false)], 2);
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    // No torrent yet.
    let toast = bot.on_callback(OWNER, &format!("m:{}", hex(job.id))).await;
    assert_eq!(
        toast,
        BotResponse::Toast("🧲 No torrent file yet".to_owned())
    );
    // Park the worker on the cancel gate, then resume into the success script.
    bot.on_callback(OWNER, &format!("p:{}", hex(job.id))).await;
    wait_phase(&h.manager, job.id, JobPhase::Paused).await;
    bot.on_callback(OWNER, &format!("r:{}", hex(job.id))).await;
    // After seeding, the `.torrent` is sent as a document with the magnet.
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let response = bot.on_callback(OWNER, &format!("m:{}", hex(job.id))).await;
    let BotResponse::Document { path, caption } = response else {
        panic!("expected Document, got {response:?}");
    };
    assert_eq!(path, seeded.torrent_path.unwrap());
    assert!(caption.contains("🧲"));
    assert!(caption.contains("magnet:?xt=urn:btih:"));
}

#[tokio::test]
async fn two_step_delete_flow_covers_torrent_only_all_and_cancel() {
    // Torrent-only delete keeps local data.
    let h = Harness::build(vec![success("kept", false)], 2);
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("kept")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let hash = seeded.info_hash.clone().unwrap();

    // Step 1: `d` prompts with the three-outcome keyboard.
    let prompt = bot.on_callback(OWNER, &format!("d:{}", hex(job.id))).await;
    let BotResponse::Send { text, keyboard } = prompt else {
        panic!("expected Send, got {prompt:?}");
    };
    assert!(text.contains("Delete"));
    assert_eq!(
        payloads(&keyboard.expect("prompt carries a keyboard")).len(),
        3
    );
    // Step 2: `dt` removes the torrent but keeps the files.
    let deleted = bot.on_callback(OWNER, &format!("dt:{}", hex(job.id))).await;
    let BotResponse::Send { text, .. } = deleted else {
        panic!("expected Send, got {deleted:?}");
    };
    assert!(text.contains("Deleted"));
    assert!(text.contains("(torrent only)"));
    assert_eq!(h.engine.last_remove(&hash), Some(false));
    assert!(h.manager.list_jobs().await.is_empty());

    // `da` removes torrent + files.
    let job = h.manager.enqueue(vec![url("purged")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let hash = seeded.info_hash.clone().unwrap();
    bot.on_callback(OWNER, &format!("d:{}", hex(job.id))).await;
    let deleted = bot.on_callback(OWNER, &format!("da:{}", hex(job.id))).await;
    let BotResponse::Send { text, .. } = deleted else {
        panic!("expected Send, got {deleted:?}");
    };
    assert!(text.contains("(torrent + files)"));
    assert_eq!(h.engine.last_remove(&hash), Some(true));

    // `dx` backs out back to the regular job card.
    let job = h.manager.enqueue(vec![url("spared")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    bot.on_callback(OWNER, &format!("d:{}", hex(job.id))).await;
    let card = bot.on_callback(OWNER, &format!("dx:{}", hex(job.id))).await;
    let BotResponse::Send { text, keyboard } = card else {
        panic!("expected Send, got {card:?}");
    };
    assert!(text.contains("seeding"));
    assert!(keyboard.is_some());
    assert_eq!(h.manager.list_jobs().await.len(), 1);
}

#[tokio::test]
async fn refresh_on_a_seeding_job_renders_live_transmission_stats() {
    // `mark_seeded` stores the builder's info hash while `MockEngine` keys
    // its map by `add_torrent`'s return, so both fakes must agree on it.
    let builder = ScriptedBuilder::ok();
    builder.with_hash("feedface");
    let h = Harness::build_with(
        vec![success("model", false)],
        2,
        builder,
        Some(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        }),
        false,
    );
    h.engine.with_fixed_hash("feedface");
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;

    // The card callback enriches the card with the live torrent (the
    // harness engine reports 7 peers, 2.0 KB uploaded of 1.0 KB, 0 B/s).
    let card = bot.on_callback(OWNER, &format!("f:{}", hex(job.id))).await;
    let BotResponse::Send { text, .. } = card else {
        panic!("expected Send, got {card:?}");
    };
    assert!(
        text.contains("Size: 1.0 KB"),
        "card should carry the live torrent size, got: {text}"
    );
    assert!(
        text.contains("Peers: 7 · Up: 2.0 KB · Speed: 0 B/s · Ratio: 2.00"),
        "card should carry live stats, got: {text}"
    );
}

#[tokio::test]
async fn cancel_prompt_then_keep_restores_the_job_card() {
    let h = Harness::build(vec![Outcome::CancelGate], 2);
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    let id = hex(job.id);

    // Step 1: `c` prompts with the two-button confirm keyboard.
    let prompt = bot.on_callback(OWNER, &format!("c:{id}")).await;
    let BotResponse::Send { text, keyboard } = prompt else {
        panic!("expected Send, got {prompt:?}");
    };
    assert!(text.contains("Cancel <b>model</b>?"));
    assert!(text.contains("Stop download and delete partial files?"));
    let kb = keyboard.expect("prompt carries a keyboard");
    assert_eq!(payloads(&kb), [format!("cc:{id}"), format!("cx:{id}")]);
    assert_eq!(labels(&kb), ["❌ Confirm Cancel", "↩ Keep"]);

    // Step 2: `cx` backs out back to the regular job card.
    let card = bot.on_callback(OWNER, &format!("cx:{id}")).await;
    let BotResponse::Send { text, keyboard } = card else {
        panic!("expected Send, got {card:?}");
    };
    assert!(text.contains("downloading"));
    assert_eq!(
        payloads(&keyboard.expect("card carries a keyboard")),
        expected(job.id, &["p", "f", "c"])
    );
    assert_eq!(h.manager.list_jobs().await.len(), 1);
}

#[tokio::test]
async fn cancel_confirm_purges_the_staged_files_of_a_pre_seeding_job() {
    // A concrete downloader so the recorded `cleanup_staging` calls are
    // observable: the parked worker owns the purge once cancelled.
    let downloader = Arc::new(ScriptedDownloader::new(
        vec![Outcome::CancelGate],
        Some(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        }),
    ));
    let h = Harness::build_with_downloader(downloader.clone());
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    let id = hex(job.id);

    let prompt = bot.on_callback(OWNER, &format!("c:{id}")).await;
    assert!(matches!(prompt, BotResponse::Send { .. }));
    let cancelled = bot.on_callback(OWNER, &format!("cc:{id}")).await;
    let BotResponse::Send { text, keyboard } = cancelled else {
        panic!("expected Send, got {cancelled:?}");
    };
    assert!(text.contains("Cancelled <b>model</b>"));
    assert!(text.contains("staged files removed"));
    assert!(keyboard.is_none());
    assert!(h.manager.list_jobs().await.is_empty());

    // The cancelled worker unwinds and purges staging asynchronously.
    let mut cleanups = downloader.cleanup_calls();
    for _ in 0..200 {
        if !cleanups.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        cleanups = downloader.cleanup_calls();
    }
    assert_eq!(cleanups.len(), 1);
    assert_eq!(cleanups[0].urls, [url("model")]);
    assert_eq!(cleanups[0].output_name, None);
}

#[tokio::test]
async fn stale_cancel_clicks_refresh_the_card_with_a_toast() {
    // The torrent finished while a cancel card was on screen: both cancel
    // steps must refresh the card and explain via toast instead of acting.
    let h = Harness::build(vec![success("model", false)], 2);
    let bot = core(&h);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let id = hex(job.id);

    let prompt = bot.on_callback(OWNER, &format!("c:{id}")).await;
    let BotResponse::SendWithToast {
        text,
        keyboard,
        toast,
    } = prompt
    else {
        panic!("expected SendWithToast, got {prompt:?}");
    };
    assert!(text.contains("seeding"));
    assert_eq!(toast, "🧲 Torrent is ready — use Delete to remove it.");
    assert_eq!(
        payloads(&keyboard.expect("refreshed card")),
        expected(job.id, &["p", "m", "f", "d"])
    );

    let confirm = bot.on_callback(OWNER, &format!("cc:{id}")).await;
    let BotResponse::SendWithToast { toast, .. } = confirm else {
        panic!("expected SendWithToast, got {confirm:?}");
    };
    assert_eq!(
        toast,
        "⏳ Download already finished; use Delete to remove torrent."
    );
    // The stale confirm must not have deleted the job.
    assert_eq!(h.manager.list_jobs().await.len(), 1);
}

#[tokio::test]
async fn refresh_magnet_and_cancel_callbacks_toast_for_unknown_jobs() {
    let h = Harness::build(vec![], 1);
    let bot = core(&h);
    let ghost = Uuid::new_v4();
    assert_eq!(
        bot.on_callback(OWNER, &format!("f:{}", hex(ghost))).await,
        BotResponse::Toast("🤷 Job not found".to_owned())
    );
    assert_eq!(
        bot.on_callback(OWNER, &format!("m:{}", hex(ghost))).await,
        BotResponse::Toast("🤷 Job not found".to_owned())
    );
    assert_eq!(
        bot.on_callback(OWNER, &format!("d:{}", hex(ghost))).await,
        BotResponse::Toast("🤷 Job not found".to_owned())
    );
    assert_eq!(
        bot.on_callback(OWNER, &format!("c:{}", hex(ghost))).await,
        BotResponse::Toast("🤷 Job not found".to_owned())
    );
    assert_eq!(
        bot.on_callback(OWNER, &format!("cc:{}", hex(ghost))).await,
        BotResponse::Toast("🤷 Job not found".to_owned())
    );
    assert_eq!(
        bot.on_callback(OWNER, &format!("cx:{}", hex(ghost))).await,
        BotResponse::Toast("🤷 Job not found".to_owned())
    );
}

fn success(name: &str, progress: bool) -> Outcome {
    Outcome::Success {
        file_name: format!("{name}.bin"),
        contents: vec![0xAB; 64],
        progress,
    }
}
