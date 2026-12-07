# Magnetize Implementation Plan

Pure-Rust Telegram bot for VPS-to-BitTorrent transit downloads over spotty LTE links, paired with Transmission via JSON-RPC.

## Architectural Invariants
- **Strict trait boundaries (`src/traits.rs`):** `StateStore`, `Downloader`, `TorrentBuilder`, `TorrentEngine`, and `Notifier` decouple I/O from `JobManager` orchestration.
- **Verification gate:** Every phase must pass `just check` (`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo llvm-cov nextest` at >= 85% line coverage across core modules).
- **Path parity:** Host systemd and two-service Docker Compose share identical paths (`/etc/magnetize/magnetize.toml` and `/var/magnetize/{torrents,downloads,staging,state.json}`) so Transmission hashes staged files in place without path remapping.
- **Zero-trust bot auth:** Updates from any Telegram `user_id` not listed in `telegram.allowed_user_ids` are dropped silently before command or callback dispatch.

## Configuration Schema (`/etc/magnetize/magnetize.toml`)

```toml
[telegram]
bot_token = "123456:REPLACE_ME"
allowed_user_ids = [123456789]

[paths]
torrents_dir = "/var/magnetize/torrents"    # default
downloads_dir = "/var/magnetize/downloads"  # default
staging_dir = "/var/magnetize/staging"      # default
state_file = "/var/magnetize/state.json"    # default

[transmission]
rpc_url = "http://transmission:9091/transmission/rpc"
username = "admin"
password = "REPLACE_ME"
peer_port = 51413                           # default
# public_ip = "203.0.113.10"                # optional; auto-detected if omitted

[download]
piece_size_kib = 2048                       # default (2 MiB sweet spot for LTE)
max_concurrent = 2                          # default
min_free_space_mb = 2048                    # default (pre-flight disk guard)
retry_attempts = 3                          # default
```

---

## Phase 0: Harness & Contracts [DONE]
- [x] `.devcontainer/`, `Cargo.toml`, `justfile`, `.clinerules`
- [x] `src/domain.rs`, `src/error.rs`, `src/traits.rs`, `src/lib.rs`, `src/main.rs`
- [x] Baseline `just check` green with pure `rustls` TLS

---

## Phase 1: Config & Atomic State Store
**Targets:** `src/config.rs`, `src/state.rs`, export in `src/lib.rs` (leave `src/main.rs` untouched until Phase 5).

### Deliverables
- **`src/config.rs`:**
  - Serde structs: `Config`, `TelegramConfig`, `PathsConfig`, `TransmissionConfig`, `DownloadConfig` with defaults matching the schema above.
  - `Config::from_str(raw: &str) -> Result<Self>` and `Config::load(path: &Path) -> Result<Self>`.
  - `Config::validate(&self) -> Result<()>` rejecting:
    - empty/whitespace `bot_token` or empty `allowed_user_ids`
    - invalid `rpc_url` (must parse via `url::Url` with `http` or `https` scheme)
    - `peer_port == 0`
    - invalid `public_ip` (when `Some`, must parse as `std::net::IpAddr`)
    - `piece_size_kib` outside `16..=65536` or not a power of two
    - `max_concurrent == 0`
    - empty path values in `[paths]`
  - Custom `Debug` implementations on `TelegramConfig` and `TransmissionConfig` that redact `bot_token` and `password` as `"[REDACTED]"`.
- **`src/state.rs`:**
  - `JsonStateStore { path: PathBuf }` implementing `StateStore` (`src/traits.rs`).
  - `load()`: returns `Ok(Vec::new())` if `state_file` does not exist. If the file exists but contains corrupt JSON, renames it to `<state_file>.corrupt.<unix_ts>` (preserving evidence), logs a `tracing::warn!`, and returns `Ok(Vec::new())` so the daemon does not crash-loop.
  - `save(jobs)`: creates parent directories if needed, serializes pretty JSON, writes to a sibling temporary file (`.<filename>.tmp.<uuid>`), calls `sync_all()`, and atomically renames over `self.path`. Cleans up temp file on error.

### Behavioral Tests Required
- Valid full config and minimal config (verifying all defaults apply).
- Every validation failure branch returns `MagnetizeError::Config`.
- `Debug` formatting never contains raw `bot_token` or `password`.
- `JsonStateStore`: missing file returns empty vec; save/load round-trip; overwriting existing state replaces cleanly without leftover `.tmp` files; corrupt JSON triggers backup file creation and returns empty vec; unwritable path returns `MagnetizeError::Io`.

---

## Phase 2: Pure-Rust Torrent Builder
**Targets:** `src/torrent.rs`, export in `src/lib.rs`.

### Deliverables
- `V1TorrentBuilder` implementing `TorrentBuilder`.
- Minimal pure-Rust bencode encoder supporting integers, byte strings, lists, and lexicographically sorted dictionaries.
- Supports both single-file payloads and multi-file directories (deterministic sorted relative paths; rejects empty directories or symlinks escaping the payload root).
- Computes SHA-1 piece hashes across piece boundaries (`piece_size_kib * 1024`) and SHA-1 `info_hash` over the exact bencoded `info` dictionary.
- Trackerless (omits `announce`), public (omits `private`), embeds `nodes = [[public_ip, peer_port]]` when `public_ip` is provided.
- Writes `<name>.torrent` atomically into `torrents_dir` and returns `TorrentArtifact` with `magnet:?xt=urn:btih:<hex>&dn=<encoded>[&x.pe=<ip>:<port>]` (bracketing IPv6 addresses).

### Behavioral Tests Required
- Known bencode test vectors (strings, ints, nested dicts with sorted keys).
- Single-file and multi-file directory torrent creation; piece count and hash verification.
- Magnet URI formatting with IPv4, IPv6, special characters in filenames, and omitted `public_ip`.
- Integration test (run in DevContainer) validating generated `.torrent` against `transmission-show` hash and file listing.

---

## Phase 3: Resumable HTTP Downloader
**Targets:** `src/downloader.rs`, export in `src/lib.rs`.

### Deliverables
- `HttpDownloader` implementing `Downloader` using `reqwest` 0.12 (`rustls-tls`).
- Filename resolution order: explicit `output_name` -> `Content-Disposition` filename -> URL path basename -> fallback; strict sanitization rejecting `/`, `\`, `..`, NUL, or empty names (`MagnetizeError::InvalidInput`).
- Pre-flight disk guard via `fs4` checking `Content-Length` + `min_free_space_mb` against `available_space`.
- Streaming download to `.part` file with `Range: bytes=<offset>-` resume handling `206 Partial Content`, `200 OK` (truncate & restart), and `416 Range Not Satisfiable`.
- Exponential backoff retries (`retry_attempts`) on transient network/5xx failures; immediate fail on 4xx.
- Cooperative `CancellationToken` pausing cleanly while preserving `.part` files; multi-URL bundling into a single staged directory before atomic move to `downloads_dir`.

### Behavioral Tests Required (`wiremock` + `tempfile`)
- Fresh single-file download and progress channel updates.
- Mid-stream interruption followed by `206 Partial Content` resume assembling exact original bytes.
- Server ignoring `Range` (`200 OK`) truncates `.part` and succeeds without file corruption.
- `404`/`403` fail immediately without retry; `503` retries and succeeds.
- Cancellation via `CancellationToken` returns `MagnetizeError::Cancelled` and leaves `.part` intact.
- Multi-URL download bundles all files into one folder; path-traversal `output_name` rejected; insufficient disk space returns `MagnetizeError::InsufficientDiskSpace`.

---

## Phase 4: Transmission JSON-RPC Client
**Targets:** `src/transmission.rs`, export in `src/lib.rs`.

### Deliverables
- `TransmissionClient` implementing `TorrentEngine`.
- HTTP Basic Auth + `RwLock<Option<String>>` caching `X-Transmission-Session-Id` with transparent single retry on `409 Conflict`.
- Typed RPC methods: `torrent-add` (base64 metainfo + `download-dir`, handling `torrent-added` and `torrent-duplicate`), `torrent-get`, `torrent-start`, `torrent-stop`, `torrent-verify`, `torrent-remove` (`delete-local-data`).
- Maps Transmission integer status codes cleanly to `TransmissionState`.

### Behavioral Tests Required (`wiremock` + optional DevContainer integration test)
- Cold `409 Conflict` handshake stores session ID and retries successfully; subsequent call reuses cached header.
- Non-`"success"` RPC result maps to `MagnetizeError::Transmission`.
- `401 Unauthorized` and malformed JSON responses return typed errors.
- Full coverage of `add`, `list`, `get` (found & `None`), `start`, `stop`, `verify`, `remove(false/true)`.
- `#[ignore]` integration test against local DevContainer `transmission-daemon`.

---

## Phase 5: Job Manager & Telegram Bot UI
**Targets:** `src/manager.rs`, `src/bot/mod.rs`, `src/bot/wire.rs`, `src/main.rs`.

### Deliverables
- **`src/manager.rs`:** `JobManager` owning concurrency semaphore (`max_concurrent`), active `CancellationToken` map, state persistence via `StateStore`, and pipeline execution (`Queued -> Downloading -> Hashing -> Seeding`, plus `Paused` and `Failed`). Startup recovery transitions stale `Downloading`/`Hashing` records safely to `Paused`.
- **`src/bot/mod.rs`:** Pure, testable handler/router logic:
  - Whitelist guard rejecting unauthorized `user_id`s silently.
  - `/add` (single URL, multi-line URLs, optional custom filename), `/status` / `/list` (active downloads, Transmission torrents, VPS free disk space).
  - Inline keyboard builders and callback decoder: Pause, Resume, Refresh, Magnet, Cancel/Delete with 2-step confirmation (`Torrent Only` / `Torrent + Files` / `Cancel`).
- **`src/bot/wire.rs` & `src/main.rs`:** Thin `teloxide` dispatcher, `TelegramNotifier` sending lifecycle notifications and attaching `.torrent` files on `TorrentReady`, public IP auto-detection fallback when `public_ip` is unset, graceful shutdown.

### Behavioral Tests Required
- Mocked `JobManager` tests covering happy path (download -> torrent build -> Transmission add/verify -> `TorrentReady` notification), pause/resume, delete (with and without local data), failure notification, and startup recovery.
- Bot router tests covering unauthorized user drop, `/add` parsing (single, multi-URL, custom name, invalid URL), callback routing, and 2-step delete confirmation.

---

## Phase 6: Packaging, Hardening & Final QA
**Targets:** `Dockerfile`, `docker-compose.yml`, `deploy/magnetize.service`, `config/magnetize.example.toml`, `README.md`.

### Deliverables
- Multi-stage `Dockerfile` (`rust:1-bookworm` -> `debian:bookworm-slim` with `ca-certificates` only, non-root user).
- Two-service `docker-compose.yml` (`lscr.io/linuxserver/transmission` + `magnetize`) sharing `/var/magnetize/downloads` and UID/GID.
- Hardened `deploy/magnetize.service` (`ProtectSystem=strict`, `NoNewPrivileges=true`, `ReadWritePaths=/var/magnetize`, `Restart=on-failure`).
- Antigravity final security & edge-case audit across the entire codebase.
