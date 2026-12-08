//! Integration tests for the pure [`BotCore`] controller: authorization,
//! command routing, the inline-keyboard flow (including the two-step
//! delete), and the callback codec — driven through the harness fakes with
//! no teloxide types involved.

mod common;

use common::{Harness, Outcome, record, wait_phase};
use magnetize::{
    bot::{BotCore, BotResponse, CallbackAction, job_keyboard},
    domain::{JobId, JobPhase},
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

fn core(harness: &Harness) -> BotCore {
    BotCore::new(harness.manager.clone(), vec![OWNER])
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
    assert_eq!(
        bot.on_callback(999, &format!("p:{}", hex(job.id))).await,
        BotResponse::Ignore
    );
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
    assert!(text.contains("magnetize"));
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
        [format!("p:{hex}"), format!("f:{hex}"), format!("d:{hex}")]
    );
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
    assert_eq!(h.manager.list_jobs().await.len(), 2);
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
    let expected = |id: JobId, prefixes: &[&str]| -> Vec<String> {
        prefixes
            .iter()
            .map(|prefix| format!("{prefix}:{}", hex(id)))
            .collect()
    };
    let matrix: [(JobPhase, Vec<&str>); 6] = [
        (JobPhase::Queued, vec!["p", "f", "d"]),
        (JobPhase::Downloading, vec!["p", "f", "d"]),
        (JobPhase::Paused, vec!["r", "f", "d"]),
        (JobPhase::Failed, vec!["r", "f", "d"]),
        (JobPhase::Hashing, vec!["f"]),
        (JobPhase::Seeding, vec!["p", "m", "f", "d"]),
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
            format!("d:{}", hex(job.id))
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
async fn refresh_and_magnet_callbacks_toast_for_unknown_jobs() {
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
}

fn success(name: &str, progress: bool) -> Outcome {
    Outcome::Success {
        file_name: format!("{name}.bin"),
        contents: vec![0xAB; 64],
        progress,
    }
}
