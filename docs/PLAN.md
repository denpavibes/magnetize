# Magnetize — Engineering Plan & Phase Tracker

Pure-Rust Telegram bot and background download manager turning large HTTP/Hugging Face downloads into trackerless v1 BitTorrent seeds on a VPS for resilient segmented transfers over weak LTE links.

## Architecture & Core Invariants

### Strict Trait Boundaries (`src/traits.rs`)
- `StateStore` — atomic JSON persistence with corrupt-file preservation (`src/state.rs`)
- `Downloader` — resumable HTTP(S) staging, disk-space probing, and deterministic staging cleanup (`src/downloader.rs`, `src/downloader/`)
- `TorrentBuilder` — pure-Rust BitTorrent v1 bencode encoder, streaming SHA-1 hasher, magnet formatter (`src/torrent.rs`, `src/torrent/`)
- `TorrentEngine` — Transmission legacy JSON-RPC client (`src/transmission.rs`, `src/transmission/`)
- `Notifier` — outbound Telegram alerts and `.torrent` document delivery (`src/bot/wire.rs`)

### Non-Negotiable Rules
- **Pure-Rust TLS only:** `rustls-tls` exclusively; `cargo tree | grep -iE 'openssl-sys|native-tls'` must remain empty.
- **Zero shelling out in `src/`:** External tools (`transmission-show`, `transmission-daemon`) are permitted ONLY in integration tests under `tests/`.
- **Module size cap:** Every `.rs` file under `src/` must stay strictly `< 300 LOC`.
- **Production safety:** Zero `.unwrap()`, `.expect()`, `panic!`, `#[allow(...)]`, `unsafe`, or unguarded blocking I/O on async tasks in production `src/`.
- **Lock hygiene:** Never hold `Mutex` or `RwLock` guards across `.await` points.
- **Secret redaction:** Never leak `bot_token`, Transmission `password`, or `X-Transmission-Session-Id` in `Debug`, logs, or errors.
- **Filesystem safety:** Atomic write-flush-`sync_all`-rename for state and `.torrent` files; hard-link TOCTOU-safe finalization; direct-child containment checks before deletes; symlink-escape rejection.
- **Test layout:** Public-API/integration suites live in `tests/*.rs`; only tiny inline `#[cfg(test)]` private-helper tests live in `src/`. Zero `*/tests.rs` files inside `src/`.
- **Verification gate:** `just check` (`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo llvm-cov nextest --ignore-filename-regex '(src/main\.rs|src/bot/wire\.rs)' --fail-under-lines 85`) must pass cleanly before every commit.
- **Git commits:** Always use `git commit --no-gpg-sign`, derive `AI-Model` via `/detect-running-model`, subject `<= 50` chars in imperative mood with a trailing period, blank line before body, and `Co-Authored-By` trailer.

### Canonical Configuration Schema (`/etc/magnetize/magnetize.toml`)
```toml
[telegram]
bot_token = "123456:REPLACE_ME"
allowed_user_ids = [123456789]

[paths]
torrents_dir = "/var/magnetize/torrents"
downloads_dir = "/var/magnetize/downloads"
staging_dir = "/var/magnetize/staging"
state_file = "/var/magnetize/state.json"

[transmission]
rpc_url = "http://transmission:9091/transmission/rpc" # Docker; bare-metal: [http://127.0.0.1:9091/transmission/rpc](http://127.0.0.1:9091/transmission/rpc)
username = "magnetize"
password = "REPLACE_ME"
peer_port = 51413
# public_ip = "203.0.113.10" # optional; auto-detected via IPv4 lookup if omitted

[download]
max_concurrent = 2
piece_size_kib = 2048
min_free_space_mb = 2048
retry_attempts = 5
```

---

## Completed Phases

### Phase 0 — Skeleton, Domain Types & Traits `[DONE]`
- Established Cargo workspace, `src/error.rs` (`MagnetizeError`), `src/domain.rs` (`JobId`, `JobRecord`, `JobPhase`, `DownloadProgress`, `DiskSpace`, `TorrentArtifact`, `TorrentStatus`, `TransmissionState`, `Notification`), `src/traits.rs`, and `justfile` verification gate.

### Phase 1 — TOML Config & Atomic State Store `[DONE]`
- `src/config.rs`: TOML parsing, schema defaults, strict validation (whitelist, `http`/`https` `rpc_url`, `peer_port > 0`, `public_ip`, power-of-two `piece_size_kib` in `16..=65536`, `max_concurrent > 0`, non-empty paths), and `"[REDACTED]"` `Debug` masking for `bot_token` and `password`.
- `src/state.rs`: `JsonStateStore` using unique sibling temp files, `flush` + `sync_all` + atomic rename, and corrupt-JSON backup to `<path>.corrupt.<unix_ts>`.

### Phase 2 — Pure-Rust BitTorrent v1 Builder `[DONE]`
- `src/torrent.rs`, `src/torrent/{bencode,payload}.rs`: BEP 3 raw-byte-sorted bencode encoder, deterministic single-file & multi-file directory walking with canonical root containment and symlink-escape/loop rejection, bounded 64 KiB streaming SHA-1 hashing inside `spawn_blocking`.
- Trackerless & public (`announce`, `announce-list`, `private` omitted), BEP 5 textual IP `nodes`, atomic `.torrent` write, RFC 3986 percent-encoded magnet URI with `&x.pe=<ip>:<port>` (IPv6 bracketed). Cross-validated via `transmission-show` in `tests/torrent.rs`.

### Phase 3 — Resumable HTTP Downloader `[DONE]`
- `src/downloader.rs`, `src/downloader/{fetch,names,staging,transfer}.rs`: `reqwest` 0.12 (`rustls-tls`) + `fs4` 1.1 (`statvfs` in `spawn_blocking`).
- Handles 301/302/303/307/308 redirects (e.g., Hugging Face -> signed CDN) while preserving `Range` and always re-requesting the original URL on retry/resume.
- Deterministic `<staging_dir>/<sha1>/<index>.part` staging, `206` (`Content-Range` validated) / `200` (truncate after disk guard) / `416` handling, exponential backoff retries on `408`/`429`/`5xx`/transport errors, cooperative `CancellationToken`, non-blocking `try_send` progress, RFC 5987 `Content-Disposition` + original-URL basename fallback, single-file hard-link TOCTOU-safe finalization, and multi-URL bundling with duplicate-filename disambiguation.

### Phase 4 — Transmission JSON-RPC Client `[DONE]`
- `src/transmission.rs`, `src/transmission/{rpc,status}.rs`: legacy Transmission RPC (`method`/`arguments`, no `"tag": false`) compatible with Transmission 3.x / 4.0.x / 4.1.x.
- Cached `X-Transmission-Session-Id` behind `RwLock` (never held across `.await`), single-retry `409 Conflict` handshake, optional Basic Auth, `set_sensitive(true)` headers, `Debug` secret redaction, full `TorrentEngine` methods (`add_torrent`, `list_torrents`, `get_torrent`, `start_torrent`, `stop_torrent`, `verify_torrent`, `remove_torrent`), plus live `#[ignore]` `transmission-daemon` smoke test in `tests/transmission.rs`.

### Phase 5 — Job Manager, Telegram Bot & Binary Wiring `[DONE]`
- `src/manager.rs`, `src/manager/{transitions,controls,input,pipeline}.rs`: `Semaphore`-bounded `JobManager`, serialized `persist_lock`, generation-guarded worker lifecycle (`Queued -> Downloading -> Hashing -> Seeding`), startup `recover()`, graceful `shutdown()`, resilient `status_snapshot()`.
- `src/bot/{mod,callback,errors,keyboard,parser,ui,wire}.rs` + `src/main.rs`: silent whitelist drop on unauthorized messages & callbacks, compact `<= 64`-byte callback codec, 2-step delete confirmation, HTML escaping & Telegram length budgeting, token-redacting `TolerantErrorHandler`, dynamic chat routing, optional IPv4 auto-detection on startup.

### Phase 6 & 6.1 — Packaging, Hardening & Test Alignment (`v0.1.0`) `[DONE]`
- Multi-stage `Dockerfile`, `.dockerignore`, two-service `docker-compose.yml` (`lscr.io/linuxserver/transmission` + `magnetize` sharing `/var/magnetize/downloads`, WebUI locked to `127.0.0.1:9091`), `.env.example`, hardened `deploy/magnetize.service` (`SupplementaryGroups=magnetize`, `ProtectSystem=strict`), `config/magnetize.example.toml` + automated config test, operational `README.md`.
- Phase 6.1 relocated `src/bot/ui/tests.rs` to `tests/bot_ui.rs` (`pub mod ui;`), leaving zero `tests.rs` files under `src/`. Released as `v0.1.0`.

### Phase 7 — Pre-Seeding Cancel Cleanup & Race Fix `[DONE]`
- Added `Downloader::cleanup_staging` with strict direct-child containment (`is_direct_child`), preserving `.part` files on `pause()` while purging staging on permanent pre-seeding delete/cancel.
- Added `src/manager/cleanup.rs` closing download-to-hashing and error-vs-delete finalization races so orphaned files, bundle directories, `.torrent` files, and daemon torrents are never stranded in `/var/magnetize/downloads`.

### Phase 8 — Pre-Seeding Cancel UI, Seeding Stats & Dockerfile Fix (`v0.1.1`) `[DONE]`
- Split pre-seeding `[Cancel]` (`c:`, `cc:`, `cx:`) from seeding `[Delete]` (`d:`, `dt:`, `da:`, `dx:`) with atomic `JobManager::cancel_pre_seeding` stale-transition guard.
- Wired live `TorrentStatus` into `job_card` and `/status` to render upload `Speed` and deterministic `Ratio` (`uploaded_ever / total_size`).
- Fixed `Dockerfile` stub-binary caching by purging `.fingerprint/*magnetize*`, touching `src/lib.rs` & `src/main.rs`, and asserting `./target/release/magnetize --help | grep -q -- '--config'` at build time. Released as `v0.1.1`.

---

## Active / Upcoming Phase

### Phase 9 — Multi-File Progress, Quote/Name Parser & Seeding Card Polish (`v0.1.2`) `[NEXT]`

**Goal:** Address real-world multi-file and Telegram UX friction observed during `v0.1.1` VPS usage without altering persistence/RPC schemas or breaking any existing invariants.

1. **Cancel button icon (`src/bot/keyboard.rs`):**
   - Replace `⏳` with `❌` on pre-seeding Cancel buttons (`❌ Cancel` and `❌ Confirm Cancel`).

2. **Telegram-friendly naming & quote-aware `/add` parser (`src/bot/parser.rs`, `/help` text):**
   - Support dash-free `name=<value>` alongside `-o <value>`, `-o=<value>`, `--output <value>`, and `--output=<value>`.
   - Treat Telegram auto-typography em-dash/en-dash variants (`—output`, `–output`, both space and `=` forms) as aliases for `--output`.
   - Implement a quote-aware tokenizer that strips matching enclosing quotes (`"..."`, `'...'`, `“...”`, `‘...’`) at the start of a token or immediately after `=` in name flags, preserving internal spaces (e.g., `--output "Foo"` -> `Foo`, NEVER `_Foo_`; `name="My Model"` -> `My Model`).
   - Reject unclosed quotes and empty quoted names (`""`, `name=""`, `-o ""`) cleanly.
   - Never trigger quote mode on mid-token apostrophes/quotes inside unquoted URLs (e.g., `https://example.com/it's-file.gguf`).

3. **Seeding card cleanup (`src/bot/ui.rs` — stay strictly `< 300 LOC`, split submodule if needed):**
   - Remove `Verify: <pct>%` from both `job_card` and `status_job_line`, leaving `Peers`, `Up`, `Speed`, and `Ratio`.
   - When `job.info_hash.is_some()` (seeding or paused-while-seeding), render `Size: <human_bytes>` instead of `Progress: X / X (100%)`, preferring live `TorrentStatus.total_size` when `> 0` and falling back to `job.total_bytes.unwrap_or(job.downloaded_bytes)`.
   - Keep `Progress:` for pre-seeding jobs (`job.info_hash.is_none()`).

4. **Multi-file bundle progress & persisted total size (`src/downloader.rs`, `src/downloader/fetch.rs`, `src/manager/transitions.rs`):**
   - Track `completed_bytes: u64` across completed files in multi-URL jobs (`urls.len() > 1`), emitting monotonically increasing `downloaded_bytes = completed_bytes.saturating_add(file_downloaded)` and `total_bytes = None` during multi-URL streaming (keeping single-URL `total_bytes: Some(...)` unchanged).
   - In `mark_seeded`, set `job.downloaded_bytes = artifact.total_size` and `job.total_bytes = Some(artifact.total_size)` so `state.json` permanently records the full multi-file bundle size.

5. **Cosmetic hygiene, docs & release bump:**
   - Ensure `Dockerfile` and `README.md` end with a trailing newline (`\n`).
   - Update `README.md` and `/help` with `name=<value>`, quoted names, `❌ Cancel`, and updated seeding card fields.
   - Bump `Cargo.toml` `package.version` from `"0.1.1"` to `"0.1.2"` and update `Cargo.lock` (zero dependency changes).

6. **Acceptance & Tests:**
   - `tests/bot.rs`: `name=`, `-o`, `--output`, `—output`, `–output`, ASCII & curly quotes, spaces inside quotes, unclosed/empty quote errors, URL with apostrophe, `❌ Cancel` / `❌ Confirm Cancel` labels.
   - `tests/bot_ui.rs`: no `Verify:` anywhere; seeding cards show `Size:` (preferring live `TorrentStatus.total_size`) without `Progress:`; pre-seeding cards keep `Progress:`.
   - `tests/downloader.rs`: multi-URL progress increases monotonically across files up to `file1.len() + file2.len()` with `total_bytes == None`.
   - `tests/manager.rs`: `mark_seeded` persists `artifact.total_size` into `downloaded_bytes` and `total_bytes` even when prior progress ticks were smaller.
   - Gates: `just check` green (`>= 85%` line coverage), `cargo build --release --locked` + `--config` guard, `cargo nextest run --test transmission --run-ignored ignored-only` with zero orphan daemons, `cargo tree` free of `openssl-sys`/`native-tls`, and all `src/` files `< 300 LOC`.
   