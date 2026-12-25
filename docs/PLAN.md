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
- Updated pre-seeding Cancel buttons to `❌ Cancel` / `❌ Confirm Cancel`, added quote-aware `/add` parser, removed `Verify:` and switched seeding cards to `Size:`, accumulated monotonic multi-file `downloaded_bytes`, persisted `artifact.total_size` in `mark_seeded`, and formatted `InsufficientDiskSpace` in human-readable units with `(short by ...)` disambiguation. Released as `v0.1.2`.

### Phase 10 — Interpolated Progress Bar & Live Download Speed (`v0.1.3`) `[DONE]`
- Extended in-memory `DownloadProgress` with per-file bundle telemetry (`completed_files`, `total_files`, `current_file_bytes`, `current_file_total`) while keeping `JobRecord` and `state.json` schema unchanged.
- Added transient generation-guarded `live_progress` tracking in `JobManager` and rendered 10-cell Unicode block bars (`▰`/`▱`), interpolated multi-file progress, active file indicators, and live download speed. Released as `v0.1.3`.

### Phase 11 — RSS Config, HMAC Token Auth, XML Renderer & HTTP Server `[DONE]`
- Added optional `[rss]` config (`src/config/rss.rs`), domain-separated HMAC-SHA256 token derivation & constant-time non-short-circuiting verification (`src/rss/auth.rs`), pure-Rust RSS 2.0 magnet XML renderer (`src/rss/xml.rs`), and `axum` 0.8 `GET /feed/{token}` server (`src/rss/server.rs`).

### Phase 12 — `/feed` Bot Command, Server Wiring, Short-Read Hardening & `v0.2.0` `[DONE]`
- Added Telegram `/feed` command with HTML-escaped per-user URL, wired concurrent RSS server startup/shutdown into `src/main.rs` with unspecified-bind warning, added clean-EOF short-read guard in `src/downloader/fetch.rs`, and documented SSH-tunnel / Nginx / Docker deployment. Released as `v0.2.0`.

### Phase 13 — Version Reporting (`/version` + `/help` Banner) & `--generate-secret` CLI (`v0.2.1`) `[DONE]`
- Added pure-Rust UTC `build.rs` and `src/build_info.rs`, OS CSPRNG `generate_secret()` (`getrandom`), `--generate-secret` and `--version` CLI flags, extracted `src/bot/commands.rs`, added `/version` command and `🧲 magnetize v{VERSION}` `/help` banner. Released as `v0.2.1`.

---

## Active / Upcoming Phase

### Phase 14 — Paused Enqueue (`-p` / `--paused`) & Unified `/add` Flags (`v0.2.2`) `[NEXT]`

**Goal:** Allow adding jobs directly in `JobPhase::Paused` (without starting downloads or running disk-space checks until manually resumed from the job card) and unify `/add` syntax around `-o`/`--output` and bare `-p`/`--paused` flags.

1. **Unified `/add` Flag Parser (`src/bot/parser.rs`):**
   - Add `pub paused: bool` (default `false`) to the parsed `/add` command struct.
   - Accept bare pause flags ONLY (in any position relative to URLs and output flags):
     - `-p`
     - `--paused`
     - Telegram auto-typography variants: `—paused` (U+2014 em-dash) and `–paused` (U+2013 en-dash)
   - Do NOT accept value forms (`paused=true`, `--paused=true`, `—paused=true`, `-p=true`, etc.): reject value-attached pause flags with a clear usage error, and reject duplicate pause flags (e.g., `-p --paused`, `-p -p`) cleanly.
   - Remove `name=<value>` support completely for consistency, keeping only `-o <value>`, `-o=<value>`, `--output <value>`, `--output=<value>`, `—output <value>`, `—output=<value>`, `–output <value>`, and `–output=<value>` (preserving existing ASCII and curly quote-aware tokenization and mid-token apostrophe URL safety).

2. **Paused Enqueue in `JobManager` (`src/manager.rs`, `src/manager/transitions.rs`, `src/bot/commands.rs`):**
   - Keep `JobRecord` and `state.json` schema completely unchanged.
   - Add `pub async fn enqueue_paused(&self, urls: Vec<String>, output_name: Option<String>) -> Result<JobRecord>` (or `enqueue_with_pause(..., paused: bool)` with `enqueue` delegating `paused = false` so existing callers remain clean and minimal).
   - When `paused == true`:
     - Run identical URL and `output_name` validation and duplicate/name checks.
     - Persist the new `JobRecord` in `JobPhase::Paused` (`info_hash: None`, `downloaded_bytes: 0`, `total_bytes: None`).
     - Do NOT spawn a worker (zero HTTP requests and zero disk-space pre-flight checks).
   - Wire `parsed.paused` in `src/bot/commands.rs` so `/add -p <url>` returns the standard job card showing `Phase: paused` with `[▶ Resume]`, `[🔄 Refresh]`, and `[❌ Cancel]`.
   - Ensure `recover()` leaves pre-seeding `Paused` jobs paused across restarts, `resume()` starts a never-started paused job cleanly (`Paused -> Queued`), and `cancel_pre_seeding()` / `delete()` removes a never-started paused job cleanly even when no staging directory exists.

3. **UI Hygiene, `Dockerfile` Guard & Docs (`src/bot/ui.rs`, `src/bot/ui/lines.rs`, `Dockerfile`, `README.md`, `Cargo.toml`):**
   - Update `HELP_BODY` in `src/bot/ui.rs` to remove `name=` and document `-o`/`--output` and `-p`/`--paused`.
   - Replace/remove the uncovered `percent` helper in `src/bot/ui.rs` (Phase 13 QA Minor #1) with `progress::percentage` so `src/bot/ui.rs` gains LOC headroom well below 300 and hits 100% line coverage.
   - Update `Dockerfile` build-time `--version` check from hardcoded `0\.2\.1` to a version-agnostic check (`^magnetize [0-9]+\.[0-9]+\.[0-9]+`) so version bumps never break Docker builds, and avoid copying `build.rs` into the stub dependency-cache layer (Phase 13 QA Minor #4).
   - Update `README.md` `/add` examples (removing `name=`, documenting `-p` / `--paused` / `—paused`).
   - Bump `Cargo.toml` `package.version` from `"0.2.1"` to `"0.2.2"` and update `Cargo.lock` (zero dependency changes). Ensure trailing LF newlines on all modified files.

4. **Acceptance & Tests:**
   - `tests/bot.rs` & `src/bot/parser.rs`: `-p`, `--paused`, `—paused`, `–paused` in any flag position combined with `-o`/`--output` (quoted/unquoted), duplicate pause flag rejection, value-form rejection (`--paused=true`, `—paused=true`, `-p=true`, `paused=true`), `name=Foo` rejection, end-to-end `/add -p <url>` returning `Phase: paused` card with `[▶ Resume]` / `[🔄 Refresh]` / `[❌ Cancel]` without invoking `Downloader`, and resuming/cancelling a never-started paused job.
   - `tests/manager.rs`: `enqueue_paused` persists `JobPhase::Paused` without calling `Downloader::download_job` or `check_disk_space`; `recover()` preserves pre-seeding `Paused` jobs; `resume()` transitions never-started paused job to `Queued` and completes end-to-end; `cancel_pre_seeding()` / `delete()` cleanly removes a never-started paused job with no staging directory.
   - `tests/bot_ui.rs`: `help_text` reflects `-p`/`--paused`, omits `name=`, and displays `v0.2.2`.
   - `tests/cli.rs`: `--version` matches `0.2.2`.
   - Gates: `just check` green (`>= 85%` line coverage), `cargo build --release --locked` + `--help`/`--version`/`--generate-secret` guards, live daemon smoke test with zero orphan daemons, `cargo tree` free of `openssl-sys`/`native-tls`, and all `src/` files strictly `< 300 LOC`.