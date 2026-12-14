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

---

## Active / Upcoming Phase

### Phase 10 — Interpolated Progress Bar & Live Download Speed (`v0.1.3`) `[NEXT]`

**Goal:** Give downloading job cards immediate visual progress and live transfer speed for both single-file and multi-file bundles without adding pre-flight `HEAD` requests or changing the persisted `state.json` schema.

1. **Extended In-Memory Download Telemetry (`src/domain.rs`):**
   - Extend `DownloadProgress` with per-file bundle progress fields:
     - `completed_files: usize` (count of fully completed files in the job)
     - `total_files: usize` (total URLs in the job; `1` for single-file)
     - `current_file_bytes: u64` (bytes downloaded so far for the active file)
     - `current_file_total: Option<u64>` (`Content-Length` / `Content-Range` total of the active file, if known)
   - Keep `JobRecord` and `state.json` serialization schema completely unchanged (zero migration needed on VPS).

2. **Downloader Per-File Progress Emission (`src/downloader.rs`, `src/downloader/fetch.rs` — keep every file strictly `< 300 LOC`):**
   - Note: `src/downloader/fetch.rs` is at 292 LOC; keep it `< 300 LOC` (extract a small `src/downloader/progress.rs` helper or pass a compact context struct if needed).
   - Populate `completed_files`, `total_files`, `current_file_bytes`, and `current_file_total` on every emitted `DownloadProgress` tick.
   - Single-URL jobs (`total_files == 1`): emit `completed_files: 0` while streaming, `total_bytes: file_total`, and emit a final boundary tick (`completed_files: 1`, `current_file_bytes: final_size`, `current_file_total: Some(final_size)`, `speed_bps: 0`) upon completion.
   - Multi-URL jobs (`total_files > 1`): keep cumulative `downloaded_bytes = completed_bytes.saturating_add(file_downloaded)` and `total_bytes: None` during streaming, and emit a clean file-boundary tick immediately after each file finishes (including `416` already-complete files) with `completed_files = index + 1`, `current_file_bytes = 0`, `current_file_total = None` so Refresh reflects completed files immediately even while connecting to the next URL.

3. **Transient Live Progress Tracking in `JobManager` (`src/manager.rs`, `src/manager/transitions.rs`, `src/manager/controls.rs`, `src/manager/pipeline.rs`):**
   - Store transient `live_progress: HashMap<JobId, DownloadProgress>` inside `JobTable` (never persisted to `state.json`), mirroring how live `TorrentStatus` is handled for seeding jobs:
     - Update on every `DownloadProgress` tick during `Downloading` (still without hammering `StateStore::save()`).
     - On `pause()` / cancelled-to-`Paused`: preserve the last `DownloadProgress` entry in memory with `speed_bps = 0` so paused cards still show where multi-file progress stopped without displaying a stale download speed.
     - Remove the entry on `Hashing`, `Seeding`, `Failed`, `delete()`, and `cancel_pre_seeding()` so no stale telemetry leaks.
   - Expose `JobManager::get_progress(&self, job_id: JobId) -> Option<DownloadProgress>` and include `pub progress: HashMap<JobId, DownloadProgress>` on `StatusSnapshot`.

4. **Unicode Block Progress Bar & Live Speed UI (`src/bot/ui.rs`, `src/bot/ui/lines.rs`, `src/bot/mod.rs` — keep every file strictly `< 300 LOC`):**
   - Add pure helpers:
     - `pub fn progress_bar(fraction: f64, width: usize) -> String` using 10-cell (`BAR_WIDTH = 10`) Unicode blocks `▰` (filled) and `▱` (empty). Clamp `NaN`/negative to `0.0` and `>= 1.0` to `1.0`. Never show all `width` cells filled for `fraction < 1.0` (cap filled count at `width.saturating_sub(1)` when `fraction < 1.0`).
     - Interpolated progress fraction helper:
       - Single-file (`urls.len() <= 1`): true byte fraction `downloaded / total` when `total > 0` (`None` if unknown chunked total).
       - Multi-file (`urls.len() > 1`): when live progress has `total_files > 0`, compute `1.0` if `completed_files >= total_files`, else `((completed_files as f64 + current_file_frac) / total_files as f64).clamp(0.0, 1.0)` where `current_file_frac` is `(current_file_bytes / current_file_total).clamp(0.0, 1.0)` (or `0.0` if active file total is unknown).
     - Display percentage helper: `100` when `fraction >= 1.0`, else `((fraction * 100.0).round() as u8).min(99)` (never prints `100%` prematurely at `99.6%`).
   - Update `job_card` (taking `progress: Option<&DownloadProgress>` alongside `torrent: Option<&TorrentStatus>`):
     - Seeding / paused-with-`info_hash`: unchanged (`Size:`, `Peers · Up · Speed · Ratio`).
     - Single-file pre-seeding with known `total > 0`:
       `▰▰▰▱▱▱▱▱▱▱ 30% · 3.0 GB / 10.0 GB` (+ ` · 84.2 MB/s` when `phase == Downloading` and `speed_bps > 0`).
     - Single-file pre-seeding with unknown total (`downloaded_bytes > 0`):
       `Progress: 4.5 GB` (+ ` · 84.2 MB/s` when `phase == Downloading` and `speed_bps > 0`).
     - Multi-file pre-seeding with live progress:
       - Active file indicator on `Phase:` line:
         - When `phase == Downloading`: `Phase: <code>downloading</code> · File 2/5 (60%)` (omit `(pct%)` if active file total is unknown).
         - When `phase == Paused`: `Phase: <code>paused</code> · 2/5 files` (when `completed_files > 0`).
       - Progress line: `▰▰▰▱▱▱▱▱▱▱ 32% · 4.5 GB` (+ ` · 78.5 MB/s` when `phase == Downloading` and `speed_bps > 0`).
     - Multi-file pre-seeding without live progress (e.g., after daemon restart while `Paused`): fall back cleanly to `Progress: 4.5 GB` when `downloaded_bytes > 0`.
   - Update compact `/status` lines (`status_job_line` in `src/bot/ui/lines.rs`):
     - Keep single-line compactness (no block bar in `/status`):
       - Single-file with total: ` — 30% (3.0 GB / 10.0 GB · 84.2 MB/s)` (omit speed if 0 or not `Downloading`).
       - Multi-file with live progress: ` — 32% (4.5 GB · file 2/5 · 78.5 MB/s)` (omit speed if 0 or not `Downloading`).
       - Seeding lines: unchanged.

5. **Release Bump & Docs:**
   - Bump `Cargo.toml` `package.version` from `"0.1.2"` to `"0.1.3"` and update `Cargo.lock` (zero dependency changes).
   - Briefly update `README.md` if needed to document the downloading progress bar and live download speed.

6. **Acceptance & Tests:**
   - `tests/bot_ui.rs`: `progress_bar` edge cases (`0.0`, `0.3`, `0.5`, `0.996` -> 9 filled / `99%`, `1.0` -> 10 filled / `100%`, `NaN`, negative, `> 1.0`, `width == 0`), single-file bar + speed, chunked unknown-total fallback, multi-file interpolated bar + active file `(pct%)` + speed, paused multi-file zeroed-speed rendering, `/status` compact single/multi-file rendering, and unchanged seeding cards.
   - `tests/downloader.rs`: verify per-file telemetry (`completed_files`, `total_files`, `current_file_bytes`, `current_file_total`) and file-boundary ticks across both single-URL and multi-URL downloads (including `416` already-complete files).
   - `tests/manager.rs` & `tests/bot.rs`: verify `live_progress` tracking during `Downloading`, speed zeroing on `Paused`, cleanup on `Hashing`/`Seeding`/`Failed`/`delete`, and live progress wired into `Refresh` cards and `/status`.
   - Gates: `just check` green (`>= 85%` line coverage), `cargo build --release --locked` + `--config` guard, `cargo nextest run --test transmission --run-ignored ignored-only` with zero orphan daemons, `cargo tree` free of `openssl-sys`/`native-tls`, and all `src/` files strictly `< 300 LOC`.