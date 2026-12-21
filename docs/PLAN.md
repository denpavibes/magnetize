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
- **Zero shelling out in `src/`:** External tools (`transmission-show`, `transmission-daemon`) are permitted ONLY in integration tests under `tests/`. `build.rs` must also remain pure Rust (no `git` subprocesses, compatible with `.dockerignore` excluding `.git/`).
- **Module size cap:** Every `.rs` file under `src/` must stay strictly `< 300 LOC`.
- **Production safety:** Zero `.unwrap()`, `.expect()`, `panic!`, `#[allow(...)]`, `unsafe`, or unguarded blocking I/O on async tasks in production `src/`.
- **Lock hygiene:** Never hold `Mutex` or `RwLock` guards across `.await` points.
- **Secret redaction:** Never leak `bot_token`, Transmission `password`, `X-Transmission-Session-Id`, or `[rss] secret` / derived feed tokens in `Debug`, logs, or errors.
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

# Optional RSS 2.0 feed for torrent clients (e.g., qBittorrent auto-download).
# Omit this entire section to disable the HTTP feed server.
# [rss]
# # SECURITY: Magnetize serves plain HTTP with the HMAC auth token in the URL path.
# # Keep this bound to 127.0.0.1 on bare metal (access via SSH tunnel or Nginx/Caddy HTTPS).
# # In Docker Compose, bind 0.0.0.0:8080 inside the container and publish ONLY 127.0.0.1:8080:8080 on the host.
# # Never expose 0.0.0.0 directly to the public internet without TLS termination.
# bind_addr = "127.0.0.1:8080"
# public_url = "[http://127.0.0.1:8080](http://127.0.0.1:8080)" # External base URL returned by /feed (e.g. [https://rss.example.com](https://rss.example.com))
# secret = "REPLACE_WITH_AT_LEAST_32_RANDOM_CHARS" # Generate via: magnetize --generate-secret
# max_items = 50
```

---

## Completed Phases

### Phase 0 — Skeleton, Domain Types & Traits `[DONE]`
- Established Cargo workspace, `src/error.rs` (`MagnetizeError`), `src/domain.rs`, `src/traits.rs`, and `justfile` verification gate.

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
- Updated pre-seeding Cancel buttons to `❌ Cancel` / `❌ Confirm Cancel`, added quote-aware `/add` parser (`name=`, `-o`, `--output`, `—output`, `–output`, ASCII/curly quotes), removed `Verify:` and switched seeding cards to `Size:`, accumulated monotonic multi-file `downloaded_bytes`, persisted `artifact.total_size` in `mark_seeded`, and formatted `InsufficientDiskSpace` in human-readable units with `(short by ...)` disambiguation. Released as `v0.1.2`.

### Phase 10 — Interpolated Progress Bar & Live Download Speed (`v0.1.3`) `[DONE]`
- Extended in-memory `DownloadProgress` with per-file bundle telemetry (`completed_files`, `total_files`, `current_file_bytes`, `current_file_total`) while keeping `JobRecord` and `state.json` schema unchanged.
- Added transient generation-guarded `live_progress` tracking in `JobManager` and rendered 10-cell Unicode block bars (`▰`/`▱`), interpolated multi-file progress, active file indicators, and live download speed. Released as `v0.1.3`.

### Phase 11 — RSS Config, HMAC Token Auth, XML Renderer & HTTP Server `[DONE]`
- Added optional `[rss]` config (`src/config/rss.rs`), domain-separated HMAC-SHA256 token derivation & constant-time non-short-circuiting verification (`src/rss/auth.rs`), pure-Rust RSS 2.0 magnet XML renderer (`src/rss/xml.rs`), and `axum` 0.8 `GET /feed/{token}` server (`src/rss/server.rs`).

### Phase 12 — `/feed` Bot Command, Server Wiring, Short-Read Hardening & `v0.2.0` `[DONE]`
- Added Telegram `/feed` command with HTML-escaped per-user URL, wired concurrent RSS server startup/shutdown into `src/main.rs` with unspecified-bind warning, added clean-EOF short-read guard in `src/downloader/fetch.rs`, and documented SSH-tunnel / Nginx / Docker deployment. Released as `v0.2.0`.

---

## Active / Upcoming Phase

### Phase 13 — Version Reporting (`/version` + `/help` Banner) & `--generate-secret` CLI (`v0.2.1`) `[NEXT]`

**Goal:** Surface running version and runtime metadata in Telegram and the CLI, and provide a built-in CSPRNG `--generate-secret` flag so users can bootstrap `[rss] secret` without external tools.

1. **Build Metadata & Uptime Formatting (`build.rs`, `src/build_info.rs`, `src/lib.rs`):**
   - Add a pure-Rust `build.rs` (zero build-dependencies, zero subprocesses) that formats the build timestamp in UTC (`YYYY-MM-DD HH:MM:SS UTC`, honoring `SOURCE_DATE_EPOCH` if set, otherwise `SystemTime::now()`) and emits `cargo:rustc-env=MAGNETIZE_BUILD_DATE=...` plus `cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH`, `cargo:rerun-if-changed=Cargo.toml`, and `cargo:rerun-if-changed=build.rs`.
   - Create `src/build_info.rs` (exported via `pub mod build_info;` in `src/lib.rs`) exposing:
     - `pub const VERSION: &str = env!("CARGO_PKG_VERSION");`
     - `pub const BUILD_DATE: &str = env!("MAGNETIZE_BUILD_DATE");`
     - `pub fn format_uptime(elapsed: std::time::Duration) -> String` (compact human-readable uptime: e.g., `0s`, `45s`, `12m 5s`, `3h 14m`, `2d 5h 10m`).

2. **CSPRNG Secret Generator (`Cargo.toml`, `src/rss/auth.rs`):**
   - Add `getrandom` (pure Rust, matching the major version already in `Cargo.lock` where possible, zero OpenSSL/native-tls) to `Cargo.toml`.
   - Add `pub fn generate_secret() -> Result<String>` in `src/rss/auth.rs` drawing 32 random bytes (256 bits of entropy) from the OS CSPRNG and encoding them as 64 lowercase hex characters (always satisfying `RssConfig` secret validation).

3. **CLI `--generate-secret` & `--version` (`src/main.rs`, `Dockerfile`):**
   - Ensure `clap` enables `#[command(version)]` so `magnetize --version` prints the package version.
   - Add `--generate-secret` flag to the CLI parser (`src/main.rs`). When passed:
     - Execute BEFORE initializing `tracing_subscriber` and WITHOUT reading `/etc/magnetize/magnetize.toml`.
     - Print ONLY the 64-char lowercase hex secret followed by `\n` to `stdout` and exit `0`.
   - Capture `let started_at = std::time::Instant::now();` on daemon startup and pass it into `BotCore`.
   - Update `Dockerfile`: `COPY build.rs ./` alongside `src/`, purge `target/release/build/magnetize*` with the stub artifacts before the final build, and verify `--config`, `--generate-secret`, and `--version` in the build-time guard.

4. **Telegram Version Display & `/version` Command (`src/bot/mod.rs`, `src/bot/commands.rs`, `src/bot/ui.rs`):**
   - Note: `src/bot/mod.rs` is at 297 LOC — extract command helpers into a small `src/bot/commands.rs` submodule so every `src/` file remains strictly `< 300 LOC`.
   - Update the `/help` (and `/start`) banner from `🧲 magnetize` to `🧲 magnetize v{VERSION}` (e.g., `<b>🧲 magnetize v0.2.1</b>`) and list `/version` in the command list.
   - Add `/version` (and `/version@<botname>` matching `/feed`/`/status`/`/help`), strictly behind the `allowed_user_ids` whitelist guard (`BotResponse::Ignore` for unauthorized senders).
   - Render `/version` via a pure `pub fn version_text(uptime: Duration, rss_enabled: bool) -> String` helper in `src/bot/ui.rs` showing version (`v{VERSION}`), UTC build date, monotonic uptime, and RSS feed status (`enabled` / `disabled`, never leaking secret or URL).

5. **Docs & Release Bump (`Cargo.toml`, `Cargo.lock`, `config/magnetize.example.toml`, `README.md`):**
   - Bump `package.version` from `"0.2.0"` to `"0.2.1"` and update `Cargo.lock`.
   - Update `config/magnetize.example.toml` and `README.md` to document `magnetize --generate-secret` (including `docker compose run --rm magnetize --generate-secret`) and `/version`.

6. **Acceptance & Tests:**
   - `tests/bot_ui.rs`: verify `help_text` renders `🧲 magnetize v0.2.1` and lists `/version`; verify `version_text` and `format_uptime` across seconds/minutes/hours/days boundaries and RSS enabled/disabled states.
   - `tests/bot.rs`: verify authorized `/version` returns version, build date, uptime, and RSS status; verify unauthorized `/version` returns `BotResponse::Ignore`.
   - `tests/rss.rs`: verify `generate_secret()` produces 64 lowercase hex chars, distinct outputs on consecutive calls, and passes `RssConfig` validation.
   - `tests/cli.rs`: invoke `env!("CARGO_BIN_EXE_magnetize")` with `--generate-secret` (no config file required, exit `0`, single 64-hex line on `stdout`, empty `stderr`, two runs differ) and `--version` (contains `0.2.1`).
   - Gates: `just check` green (`>= 85%` line coverage), release `--help`/`--version` guard, live daemon smoke test with zero orphan daemons, `cargo tree` free of `openssl-sys`/`native-tls`, and all `src/` files strictly `< 300 LOC`.