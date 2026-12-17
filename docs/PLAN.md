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
- `src/config.rs`: TOML parsing, schema defaults, strict validation, and `"[REDACTED]"` `Debug` masking for `bot_token` and `password`.
- `src/state.rs`: `JsonStateStore` with unique sibling temp files, `flush` + `sync_all` + atomic rename, and corrupt-JSON backup.

### Phase 2 — Pure-Rust BitTorrent v1 Builder `[DONE]`
- `src/torrent.rs`, `src/torrent/{bencode,payload}.rs`: BEP 3 raw-byte-sorted bencode encoder, deterministic single/multi-file directory walking with symlink-escape rejection, 64 KiB streaming SHA-1 hashing in `spawn_blocking`, trackerless/public metadata with BEP 5 textual IP `nodes`, and `&x.pe` magnet formatting.

### Phase 3 — Resumable HTTP Downloader `[DONE]`
- `src/downloader.rs`, `src/downloader/{fetch,names,staging,transfer}.rs`: `reqwest` 0.12 (`rustls-tls`) + `fs4` 1.1 (`statvfs` in `spawn_blocking`), 302 redirect handling with `Range` preservation and original-URL refresh, deterministic `<staging>/<sha1>/<index>.part` resume (`206`/`200`/`416`), exponential backoff retries, cooperative `CancellationToken`, RFC 5987 `Content-Disposition`, and TOCTOU-safe hard-link finalization.

### Phase 4 — Transmission JSON-RPC Client `[DONE]`
- `src/transmission.rs`, `src/transmission/{rpc,status}.rs`: legacy Transmission RPC compatible with 3.x/4.0.x/4.1.x, cached `X-Transmission-Session-Id` with single `409` retry, Basic Auth + `set_sensitive(true)` headers, secret redaction, and live `#[ignore]` `transmission-daemon` smoke test.

### Phase 5 — Job Manager, Telegram Bot & Binary Wiring `[DONE]`
- `src/manager.rs`, `src/manager/{transitions,controls,input,pipeline}.rs`: `Semaphore`-bounded `JobManager`, serialized `persist_lock`, generation-guarded lifecycle, `recover()`, `shutdown()`, resilient `status_snapshot()`.
- `src/bot/{mod,callback,errors,keyboard,parser,ui,wire}.rs` + `src/main.rs`: silent whitelist drop, `<= 64`-byte callback codec, 2-step delete confirmation, HTML escaping & length budgeting, token-redacting error handler, dynamic chat routing, and optional IPv4 auto-detection.

### Phase 6 & 6.1 — Packaging, Hardening & Test Alignment (`v0.1.0`) `[DONE]`
- Multi-stage `Dockerfile`, `.dockerignore`, two-service `docker-compose.yml`, `.env.example`, hardened `deploy/magnetize.service`, `config/magnetize.example.toml`, `README.md`, and relocation of `src/bot/ui/tests.rs` to `tests/bot_ui.rs`. Released as `v0.1.0`.

### Phase 7 — Pre-Seeding Cancel Cleanup & Race Fix `[DONE]`
- Added `Downloader::cleanup_staging` with strict direct-child containment (`is_direct_child`), preserving `.part` files on `pause()` while purging staging on permanent cancel/delete, and `src/manager/cleanup.rs` closing download-to-hashing and error-vs-delete finalization races.

### Phase 8 — Pre-Seeding Cancel UI, Seeding Stats & Dockerfile Fix (`v0.1.1`) `[DONE]`
- Split pre-seeding `[Cancel]` (`c:`, `cc:`, `cx:`) from seeding `[Delete]` (`d:`, `dt:`, `da:`, `dx:`) with atomic `JobManager::cancel_pre_seeding` guard, wired live `TorrentStatus` `Speed` and `Ratio` into cards and `/status`, and fixed `Dockerfile` stub-binary caching with a build-time `--config` guard. Released as `v0.1.1`.

### Phase 9 & 9.1 — Multi-File Progress, Quote/Name Parser & Human Disk Errors (`v0.1.2`) `[DONE]`
- Updated pre-seeding Cancel buttons to `❌ Cancel` / `❌ Confirm Cancel`.
- Added quote-aware `/add` parser supporting `name=<value>`, `-o`, `--output`, Telegram em/en-dash variants (`—output`, `–output`), ASCII & curly quotes, and mid-token apostrophe safety.
- Removed `Verify:` from seeding cards and `/status`, switched seeding cards (`info_hash.is_some()`) from `Progress:` to `Size:`, accumulated monotonic `downloaded_bytes` across multi-URL downloads, and persisted `artifact.total_size` in `mark_seeded`.
- Moved `human_bytes` to `src/error.rs` (re-exported from `src/bot/ui.rs`) and formatted `InsufficientDiskSpace` in human-readable units with `(short by ...)` collision disambiguation. Released as `v0.1.2`.

### Phase 10 — Interpolated Progress Bar & Live Download Speed (`v0.1.3`) `[DONE]`
- Extended `DownloadProgress` with per-file bundle telemetry (`completed_files`, `total_files`, `current_file_bytes`, `current_file_total`) emitted on every tick, with clean file-boundary ticks (including `416` already-complete files) for multi-URL jobs; `state.json` schema unchanged.
- Added transient `live_progress` tracking in `JobManager` (speed zeroed on `pause()`, cleared on `Hashing`/`Seeding`/`Failed`/`delete()`/`cancel_pre_seeding()`) exposed via `get_progress()` and `StatusSnapshot.progress`.
- Rendered `▰▰▰▱…` Unicode block progress bars and live speed in job cards and compact `/status` lines: single-space `<bar> <pct>% · bytes[ · speed/s]` via `pre_seeding_line`/`bar_line`/`speed_segment`, with `Progress:` byte fallbacks for chunked or telemetry-less states.
- QA follow-up: generation-guarded `apply_progress` (matching run generation, live token, and `Downloading` phase) so stale ticks from paused or cancelled workers cannot revive the speed or resurrect telemetry. Released as `v0.1.3`.

## Active / Upcoming Phase

_No phases remain; Phase 10 ships as `v0.1.3`._
