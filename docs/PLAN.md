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
# secret = "REPLACE_WITH_AT_LEAST_32_RANDOM_CHARS"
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
- Added transient generation-guarded `live_progress` tracking in `JobManager` (zeroed speed on `Paused`, cleared on `Hashing`/`Seeding`/`Failed`/`delete`).
- Rendered 10-cell Unicode block bars (`▰`/`▱`), interpolated multi-file progress, active file indicators, and live download speed on cards plus compact single-line `/status` output. Released as `v0.1.3`.

---

## Active / Upcoming Phases (`v0.2.0` — Authenticated RSS 2.0 Feed)

### Phase 11 — RSS Config, HMAC Token Auth, XML Renderer & HTTP Server `[DONE]`

**Goal:** Implement the opt-in `[rss]` configuration, constant-time HMAC-SHA256 token auth derived from `[rss] secret` + `allowed_user_ids`, pure-Rust RSS 2.0 magnet feed renderer, and `axum` 0.8 HTTP server without touching Telegram commands, `src/main.rs`, or `state.json`.

- Added `axum 0.8` (http1+tokio only), `hmac 0.13`, and `sha2 0.11` — zero OpenSSL/native-tls. New `RssConfig` lives in `src/config/rss.rs` (re-exported from `src/config.rs`) with bind-address/`public_url`/secret-length validation and `[REDACTED]`-secret `Debug`. `src/rss/` gained `auth.rs` (domain-separated `magnetize:rss:v1:{user_id}` HMAC tokens verified constant-time across all allowed users), `xml.rs` (dependency-free RSS 2.0 renderer escaping all five XML entities), and `server.rs` (axum 0.8 `/feed/{token}` route, strict headers, upfront `bind`, `CancellationToken`-driven graceful `serve`). Covered by 5 new `tests/config.rs` cases and 15 `tests/rss.rs` cases including a known HMAC vector, loopback server tests, and byte-identical 404 indistinguishability. `just check` green: 255 tests, 94.30% workspace line coverage.

1. **Dependencies (`Cargo.toml` — zero OpenSSL / `native-tls`):**
   - Add `axum = { version = "0.8", default-features = false, features = ["http1", "tokio"] }`, `hmac = "0.13"`, and `sha2 = "0.11"` (MIT/Apache-2.0, pure Rust). Keep `Cargo.toml` version at `0.1.3` until Phase 12.
2. **Optional `[rss]` configuration (`src/config.rs` or `src/config/` submodule to stay `< 300 LOC`):**
   - Add `#[serde(default)] pub rss: Option<RssConfig>` on `Config`.
   - `RssConfig`:
     - `bind_addr: String` (default `"127.0.0.1:8080"`, validated as `std::net::SocketAddr`)
     - `public_url: String` (required when `[rss]` is present; valid `http`/`https` URL with host, no query/fragment)
     - `secret: String` (required, trimmed length `>= 32`, no leading/trailing whitespace, redacted as `"[REDACTED]"` in `Debug`)
     - `max_items: usize` (default `50`, validated `1..=500`)
   - Existing configs without `[rss]` remain 100% valid (`rss: None`).
3. **HMAC-SHA256 Token Derivation & Constant-Time Verification (`src/rss/auth.rs`):**
   - Domain-separated message: `format!("magnetize:rss:v1:{user_id}")` with `Hmac<Sha256>` keyed by `secret.as_bytes()`, encoded as 64-char lowercase hex.
   - `feed_url(&RssConfig, user_id) -> String`: `{public_url_trimmed}/feed/{token}` (preserving any reverse-proxy subpath on `public_url`).
   - `verify_token(secret, allowed_user_ids, candidate) -> bool`: strictly validate 64 hex chars -> 32 bytes, then check ALL `allowed_user_ids` using `Mac::verify_slice` without short-circuiting so neither byte timing nor list-position timing leaks. Never log raw tokens.
4. **Pure-Rust RSS 2.0 Magnet XML Renderer (`src/rss/xml.rs`):**
   - Escape XML text and attributes (`&`, `<`, `>`, `"`, `'`).
   - Filter to `JobPhase::Seeding` records having both `info_hash` and `magnet_link`.
   - Sort newest-first by `updated_at` descending (tie-broken by `id` ascending), truncated to `max_items`.
   - Emit valid RSS 2.0 `<rss version="2.0"><channel>...</channel></rss>` where each `<item>` contains `<title>`, `<link>` (escaped magnet URI with `&x.pe`), `<guid isPermaLink="false">{info_hash}</guid>`, `<pubDate>` (RFC 2822), and `<enclosure url="{escaped_magnet}" length="{size}" type="application/x-bittorrent" />`.
5. **Axum 0.8 HTTP Server (`src/rss/server.rs` & `src/rss/mod.rs`):**
   - Route `GET /feed/{token}` (using `axum` 0.8 `{token}` brace syntax, NOT `:token`).
   - Valid token -> `200 OK`, `Content-Type: application/rss+xml; charset=utf-8`, `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, rendered XML body fetched live from `JobManager::list_jobs()`.
   - Invalid token / unknown route -> `404 Not Found` with empty body (no auth hints, no token logging).
   - Provide `bind(addr)` + `serve(listener, router, shutdown_token)` for clean startup error detection and `CancellationToken`-driven graceful shutdown.
6. **Tests:** Comprehensive unit + live-loopback integration tests in `tests/config.rs` and `tests/rss.rs`.

### Phase 12 — `/feed` Bot Command, Server Wiring, Deployment Docs & `v0.2.0` `[DONE]`

**Goal:** Expose `/feed` in Telegram, wire the optional RSS server into `src/main.rs` alongside the bot with graceful shutdown, document safe SSH-tunnel / Nginx / Docker deployment, and release `v0.2.0`.

- Added `/feed` to the bot: `BotCore` takes an `Option<RssConfig>`, authorized users receive their personal `feed_url` HTML-escaped inside `<code>` with a keep-it-secret note (new pure `ui.rs` formatters `feed_text`/`FEED_DISABLED`; `HELP` moved to `ui.rs` and gained the `/feed` line), unauthorized senders drop before dispatch, and `/rss` is deliberately not an alias. `src/main.rs` binds the axum listener before the dispatcher (fail-fast on a bad `bind_addr`), `warn!`s on unspecified-address binds, spawns `rss::serve` with a dedicated `CancellationToken`, and drains it under a 5s timeout alongside `manager.shutdown()`. `stream_body` now treats a clean EOF before the declared total as a short read and retries from the flushed `.part` offset instead of finalizing a truncated file. Deployment docs: commented `[rss]` block with security notes in `config/magnetize.example.toml`, loopback `ports:` guidance in `docker-compose.yml`, and a README RSS section (secret generation, SSH tunnel, Nginx proxy, Docker caveat). Released as `v0.2.0`. `just check` green: 261 tests, 94.29% workspace line coverage.

1. **Telegram `/feed` command (`src/bot/mod.rs`, `src/bot/parser.rs`, `src/bot/ui.rs` — stay strictly `< 300 LOC`):**
   - Support `/feed` ONLY (no `/rss` alias; ignore optional `@botname` suffix if standard for Telegram commands).
   - Unauthorized `user_id`s remain silently dropped before dispatch.
   - If `rss` is `None`, reply that RSS feed support is not enabled in config.
   - If `rss` is `Some(cfg)`, reply with the caller's personal `<code>{url}</code>` (HTML-escaped for one-tap copy) plus a short note to keep the private URL secret.
   - Update `/start` / `/help` to document `/feed`.
2. **Runtime lifecycle wiring (`src/main.rs`):**
   - Pass `cfg.rss.clone()` into `BotCore`.
   - If `cfg.rss` is `Some(rss_cfg)`: bind `TcpListener` upfront before starting the Telegram dispatcher (fail fast on port/bind error), spawn `rss::serve(...)` with a dedicated shutdown `CancellationToken`, and log the bound address (with a `tracing::warn!` if bound to an unspecified address like `0.0.0.0` or `::` reminding the operator to ensure TLS/reverse-proxy protection).
   - On bot shutdown (Ctrl+C / SIGTERM), cancel the RSS shutdown token, await server termination cleanly, and run `manager.shutdown().await`.
3. **Deployment & docs (`config/magnetize.example.toml`, `docker-compose.yml`, `README.md`, `Cargo.toml`):**
   - Document commented `[rss]` block in `config/magnetize.example.toml` with explicit security warning explaining why binding directly to `0.0.0.0` without a reverse proxy/TLS is unsafe (plain HTTP + auth token in URL), plus Docker vs. bare-metal guidance.
   - Add commented `127.0.0.1:8080:8080` port mapping guidance to `docker-compose.yml`.
   - Update `README.md` with `/feed` usage, qBittorrent RSS subscription setup, SSH port-forwarding (`ssh -L 8080:127.0.0.1:8080 ...`), and Nginx HTTPS reverse-proxy snippet.
   - Bump `Cargo.toml` `package.version` from `"0.1.3"` to `"0.2.0"` and update `Cargo.lock`.
4. **Tests & gates:** Add `/feed` enabled/disabled/unauthorized/escaping tests in `tests/bot.rs` and `tests/bot_ui.rs`; verify `just check`, release `--config` guard, live daemon smoke test, and zero OpenSSL/native-tls.