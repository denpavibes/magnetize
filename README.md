# Magnetize

A pure-Rust Telegram bot that turns a small VPS into a BitTorrent download
box: paste direct-download URLs over LTE, the VPS fetches them, mints
`.torrent` files, and hands them to Transmission for seeding — all driven
from Telegram.

```text
Telegram ──▶ BotCore ──▶ JobManager ──▶ HttpDownloader ──▶ V1TorrentBuilder
 (teloxide)  (whitelist   (semaphore,     (reqwest/rustls,   (pure Rust,
  long-poll)  + routing)   generations,    resumable .part)    v1 .torrent)
                            cancel tokens)      │
                            state.json ◀────────┤
                                                ▼
                          Transmission ◀── JSON-RPC (add, verify, seed)
                                                │
                            Telegram ◀── notifications (started/ready/failed)
```

- **`BotCore`** is a pure controller: it whitelists user IDs (unauthorized
  senders are dropped silently — the bot never leaks its presence) and turns
  input into `BotResponse`s.
- **`JobManager`** caps concurrency, tracks run generations so a stale worker
  can never resurrect a deleted or resumed job, and persists every phase
  transition to `state.json` (atomic write-and-rename with corrupt-file
  recovery). On boot, stale `Downloading`/`Hashing` jobs demote to `Paused`.
- **The downloader** resumes from `.part` files in the staging dir, so a
  paused job continues where it left off.
- **The builder** creates v1 `.torrent` files without shelling out, then the
  engine adds them to Transmission and verifies before seeding.

Everything is wired against traits (`src/traits.rs`), so the whole pipeline
is testable without network access.

## Directory layout

| Path | Purpose |
| --- | --- |
| `/etc/magnetize/magnetize.toml` | Config (read-only at runtime) |
| `/var/magnetize/downloads` | Final download location (Transmission seeds from here) |
| `/var/magnetize/staging` | Resume state (`.part` files) while downloading |
| `/var/magnetize/torrents` | Generated `.torrent` files |
| `/var/magnetize/state.json` | Persisted job state |

## Bot commands

| Input | Effect |
| --- | --- |
| `/add <url>…` (alias `/download`) | Queue one or more URLs; optional `-o NAME`/`--output NAME`, and `-p`/`--paused` to queue without downloading (quote names containing spaces) |
| Paste a bare (multi-line) URL | Same as `/add` |
| `/status` (alias `/list`) | Disk space, Transmission status, and all jobs |
| `/feed` | Your personal authenticated RSS feed URL (requires `[rss]` in the config) |
| `/version` | Version banner: build date, uptime, and RSS feed status |
| `/start`, `/help` | Command overview |
| Inline buttons on job cards | ⏸ pause · ▶ resume · 🔄 refresh · 🧲 magnet · ❌ cancel · 🗑 delete |

Example: `/add https://a.test/model.gguf -o "My Model.gguf"` queues the
download under the quoted name; `--output NAME` is an alias. Add `-p`
(`--paused`, or the Telegram-typography `—paused` / `–paused`) to queue a
job without starting the download until it is resumed from its job card.

While a job is still pre-seeding, **❌ Cancel** is two-step: ❌ Confirm Cancel
purges the staged partial files, ↩ Keep backs out. Once the torrent is live,
**Delete** takes over: 🗑 prompts for **Torrent only**, **Torrent + files**,
or **Cancel**. Seeding job cards show the payload **Size** plus live peer
counts, upload speed, and share ratio. While a job is downloading, its card
shows a Unicode block progress bar with the percentage, downloaded bytes out
of the total, and the live download speed; `/status` carries a compact
per-job version of the same telemetry.

## Configuration

Start from [`config/magnetize.example.toml`](config/magnetize.example.toml)
and place it at `/etc/magnetize/magnetize.toml`:

```bash
sudo install -Dm 640 -o root -g magnetize config/magnetize.example.toml \
    /etc/magnetize/magnetize.toml
```

Key points:

- `[telegram]` — BotFather token plus the `allowed_user_ids` whitelist
  (find your ID with @userinfobot).
- `[transmission] rpc_url` — `http://transmission:9091/transmission/rpc` on
  the Docker Compose network, `http://127.0.0.1:9091/transmission/rpc` on
  bare metal.
- `public_ip` is optional; when omitted it is auto-detected at startup.
- `[rss]` is optional: uncomment it to enable the authenticated RSS feed
  server (see the RSS feed section below).
- All secrets are redacted in `Debug` output and logs.

## Deployment — Docker Compose

```bash
# 1. Host directories (UID/GID 1000 matches the image and PUID/PGID).
sudo mkdir -p /var/magnetize/{torrents,downloads,staging,transmission-config}
sudo mkdir -p /etc/magnetize
sudo chown -R 1000:1000 /var/magnetize

# 2. Config + secrets.
sudo install -Dm 640 -o root -g 1000 config/magnetize.example.toml \
    /etc/magnetize/magnetize.toml   # edit token, whitelist, password
                                   # (match the group to PGID if you change it)
cp .env.example .env                            # set TRANSMISSION_USER/PASS, PUID/PGID

# 3. Bring it up.
docker compose up -d --build
```

After the first start, point Transmission at the shared downloads dir: edit
`/var/magnetize/transmission-config/settings.json` (with the daemon stopped)
and set `"download-dir": "/var/magnetize/downloads"`, then `docker compose
up -d`. The WebUI/RPC listens on loopback only — reach it through an SSH
tunnel:

```bash
ssh -L 9091:127.0.0.1:9091 <vps>   # then open http://127.0.0.1:9091
```

Keep `peer_port` in the TOML in sync with the compose `PEERPORT` (51413) and
your firewall/NAT mapping.

## Deployment — bare metal (Ubuntu + systemd)

```bash
# 1. Transmission daemon, sharing the downloads dir.
sudo apt install transmission-daemon
sudo systemctl stop transmission-daemon
# /etc/transmission-daemon/settings.json:
#   "download-dir": "/var/magnetize/downloads",
#   "rpc-username": "...", "rpc-password": "...", "rpc-enabled": true
sudo systemctl start transmission-daemon

# 2. User, directories, and the binary.
sudo useradd --no-create-home --shell /usr/sbin/nologin magnetize
sudo mkdir -p /var/magnetize/{torrents,downloads,staging}
sudo chown -R magnetize:debian-transmission /var/magnetize
# Group-writable downloads lets transmission-daemon delete local files on
# "Torrent + Files" removal; torrents/staging stay private to magnetize.
sudo chmod 2775 /var/magnetize/downloads
sudo chmod 750 /var/magnetize/{torrents,staging}
cargo build --release --locked
sudo install -m 755 target/release/magnetize /usr/local/bin/magnetize

# 3. Config and unit (install also creates /etc/magnetize if missing).
sudo install -Dm 640 -o root -g magnetize config/magnetize.example.toml \
    /etc/magnetize/magnetize.toml   # edit token, whitelist, rpc_url 127.0.0.1
sudo cp deploy/magnetize.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now magnetize
journalctl -u magnetize -f
```

The unit runs as `magnetize:debian-transmission` with `SupplementaryGroups=magnetize`
(config group access) and `UMask=0002` so seeded files stay group-writable by
both, and is hardened with `ProtectSystem=strict` (only `/var/magnetize` is
writable; `/etc/magnetize` is read-only).

## RSS feed (qBittorrent auto-download)

Uncomment `[rss]` in `/etc/magnetize/magnetize.toml`, restart magnetize, and
send `/feed` to the bot: every whitelisted user gets a personal, HMAC-derived
feed URL. Paste it into qBittorrent (Tools → Options → RSS) and newly seeded
torrents auto-download without anyone touching the bot.

```bash
# 1. Generate the shared secret with the built-in CSPRNG, then configure
#    the section with the printed 64-hex string.
magnetize --generate-secret
# Docker Compose alternative:
# docker compose run --rm magnetize --generate-secret
# [rss]
# bind_addr = "127.0.0.1:8080"
# public_url = "http://127.0.0.1:8080"
# secret = "<the 64-hex string from above>"
# max_items = 50
```

The feed speaks plain HTTP with the auth token in the URL path, so never
expose it on a public interface directly:

- **Bare metal** — keep `bind_addr` on loopback and tunnel from your machine:
  `ssh -N -L 8080:127.0.0.1:8080 user@vps`, then subscribe to
  `http://127.0.0.1:8080/feed/<token>`. For a remote client, put a
  TLS-terminating reverse proxy in front (Nginx):

  ```nginx
  location /feed/ {
      proxy_pass http://127.0.0.1:8080;
  }
  ```

  and set `public_url = "https://feeds.example.com"`.
- **Docker Compose** — a container cannot publish a loopback bind, so set
  `bind_addr = "0.0.0.0:8080"` (magnetize logs a reminder) and publish host
  loopback only: uncomment the `ports:` entry in `docker-compose.yml`
  (`"127.0.0.1:8080:8080"`) and use the same SSH tunnel.

## Development

Requires the DevContainer (or Rust 1.85+ with `cargo-nextest` and
`cargo-llvm-cov`).

```bash
just check   # fmt --check, clippy -D warnings, nextest, ≥85% line coverage
just test    # nextest only
just cov     # coverage report
```

For a live smoke test, point the binary at a dev config and tail logs:

```bash
RUST_LOG=magnetize=debug ./target/release/magnetize --config ./magnetize.toml
```

Tests use `wiremock` for HTTP/RPC and `tempfile` for the filesystem — no
live Transmission or Telegram needed.

## License

Distributed under the MIT License. See [LICENSE](LICENSE) for details.

```text
MIT License
Copyright (c) 2026 denpamusic
```
