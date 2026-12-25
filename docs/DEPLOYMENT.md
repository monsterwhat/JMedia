# Deployment and Operations

This guide covers building, deploying, updating, backing up, and migrating
JMedia. The checked-in deployment artifacts (`deploy/jmedia.service`,
`deploy/update-jmedia.sh`, `deploy/jmedia-updater.service/.timer`, and
`deploy/backup-music.sh`) use the reference layout `/home/alvaro/JMedia-Rust`
with a service user named `alvaro`; adjust those paths/names for your host.

## Topology

A typical production deployment is:

```text
Browser / mobile / TV / Xtream clients
                  |
              nginx (TLS 443/80)
                  |  reverse proxy, WebSocket upgrade, streaming passthrough
                  v
        jmedia-server (Rust, 127.0.0.1:8080)
                  |
                  +-- SQLite DBs + caches + artwork under JMEDIA_HOME (~/.jmedia)
                  +-- read-only media libraries (/mnt/music, /mnt/media, etc.)
                  +-- external tools (ffmpeg/ffprobe, optional Python/Tesseract/yt-dlp)
```

- nginx terminates HTTPS and forwards `/` to the Rust server, including
  WebSocket upgrade headers and long streaming timeouts.
- `jmedia.service` runs the Rust binary with `Restart=always`.
- `jmedia-updater.timer` periodically checks GitHub Releases for a newer Rust
  build and installs it atomically with automatic rollback on failed health.
- The optional `jmedia-healthcheck.timer` watchdog probes port `8080` and can
  restart the service (or the host) when it stays unreachable.

## Prerequisites

- Linux server (the checked-in workflow builds on Ubuntu 24.04, requiring
  GLIBC <= 2.39; newer Ubuntu releases run it directly).
- Rust stable toolchain for manual source builds (see `rust-toolchain.toml`).
- FFmpeg and FFprobe installed and on the service `PATH`.
- Optional: Python env for Parakeet/NLLB AI subtitles, Tesseract for PGS OCR,
  yt-dlp/spotDL with Node/Deno, JDK `keytool` for HTTPS certificate generation.
- nginx with certificates (for example Let's Encrypt/certbot) if exposing HTTPS.

## Build and layout

From the repository root:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
cargo build --release --locked -p jmedia-server
```

Installed layout:

| Path | Purpose |
|---|---|
| `/home/alvaro/JMedia-Rust/jmedia-server` | Release binary |
| `/home/alvaro/JMedia-Rust/assets` | `JMEDIA_ASSETS_DIR`: templates, pages, static assets, `run_parakeet.py` |
| `/home/alvaro/.jmedia` | `JMEDIA_HOME`: SQLite databases, logs, artwork, thumbnails, storyboards, caches, cookies |
| `/home/alvaro/JMedia-Rust/update-jmedia.sh` | Auto-updater script |
| `/home/alvaro/JMedia-Rust/.jmedia-version` | Installed release tag maintained by the updater (e.g. `v2.0.10`) |
| `/home/alvaro/JMedia-Rust/backups/previous` | Previous binary/assets kept for manual rollback |

SQLite databases (`jmedia-settings.db`, `jmedia-music.db`, `jmedia-video.db`)
are created and migrated automatically on first start. Existing library paths
and settings are read from the settings database.

## systemd service

Install the unit from [`../deploy/jmedia.service`](../deploy/jmedia.service)
(adjust `User`, `WorkingDirectory`, paths, and `PATH` for your host):

```ini
[Unit]
Description=JMedia (Rust) Application
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=0

[Service]
LimitNOFILE=65536:524288
Type=simple
User=alvaro
Group=alvaro
WorkingDirectory=/home/alvaro/JMedia-Rust
Environment=HOME=/home/alvaro
Environment=PATH=/home/alvaro/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
Environment=JMEDIA_HOME=/home/alvaro/.jmedia
Environment=JMEDIA_HOST=0.0.0.0
Environment=JMEDIA_PORT=8080
Environment=JMEDIA_ASSETS_DIR=/home/alvaro/JMedia-Rust/assets
Environment=JMEDIA_LOG_MAX_FILES=30
ExecStart=/home/alvaro/JMedia-Rust/jmedia-server
Restart=always
RestartSec=5
TimeoutStopSec=90
KillMode=control-group

[Install]
WantedBy=multi-user.target
```

```bash
sudo install -o root -g root -m 644 deploy/jmedia.service /etc/systemd/system/jmedia.service
sudo systemctl daemon-reload
sudo systemctl enable --now jmedia.service
sudo systemctl status jmedia.service --no-pager
curl -fsS http://127.0.0.1:8080/q/health
```

Notes:

- `Restart=always`, `RestartSec=5`, and `StartLimitIntervalSec=0` restart the
  process automatically after exits and kills.
- `LimitNOFILE=65536:524288` raises the service soft file-descriptor limit;
  scheduled IPTV stream checks can probe tens of thousands of channel URLs, and
  the default Ubuntu soft limit of 1024 is too low. The stream-checker HTTP
  clients also disable idle connection pooling (`pool_max_idle_per_host(0)`) to
  avoid accumulating idle sockets.
- Include the directory containing `spotdl`/`deno` (`~/.local/bin` in the
  reference unit) in `PATH` if URL import tools are installed there.
- On a headless Linux host the server detects the missing `DISPLAY` and skips
  browser/tray behavior. `JMEDIA_HEADLESS=1` is available as an explicit
  override.

## nginx reverse proxy

Terminate TLS at nginx and proxy to the Rust server on `127.0.0.1:8080`:

```nginx
server {
    server_name media.example.com;

    listen 443 ssl;
    listen [::]:443 ssl;
    http2 on;
    ssl_certificate /etc/letsencrypt/live/media.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/media.example.com/privkey.pem;
    include /etc/letsencrypt/options-ssl-nginx.conf;
    ssl_dhparam /etc/letsencrypt/ssl-dhparams.pem;

    # Reject proxy-form request targets from scanners.
    if ($request ~* "^[A-Z]+ +[a-z][a-z0-9+.-]*://") { return 400; }

    client_max_body_size 100m;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

Keep `proxy_buffering off` and the long timeouts for media streaming and HLS.
Use certbot or your certificate manager to manage TLS certificates. Settings
paths and `JMEDIA_LOCAL_NETWORK_CIDRS` determine whether local clients receive
non-`Secure` session cookies.

## Video library optimizer

The optimizer re-encodes eligible H.264/legacy videos to HEVC (or H.264/MP4
with the Compatibility preset) using the installed FFmpeg/FFprobe (`libx265`
or `libx264` must be available). It runs inside `jmedia.service` one file at a
time and stores its config, queue, and history in `jmedia-video.db`
(migration `0020_video_optimization.sql`).

- Enable or pause background conversion and choose a preset from **Manage
  Library → Optimize Library**; the toggle is persisted and defaults to off.
- Temporary outputs are written next to the source file, so the video library
  filesystem needs free space for at least one re-encoded file. Logs are written
  through the normal `tracing` daily rolling log.
- Status and inventory are available at `GET /api/video/manage/optimize/status`
  and `GET /api/video/manage/optimize/inventory`. Mutating optimizer endpoints
  require an admin session and `Content-Type: application/json`.
- Cancel active/queued work with `POST /api/video/manage/optimize/cancel`
  (`{"clearQueued":true}` clears the queue; `false` stops only the active job).
  Failed or cancelled jobs leave the original file untouched.

## GitHub Actions and releases

The release workflow is [`.github/workflows/rust.yml`](../.github/workflows/rust.yml).
It runs on **every push** to any branch and manually via `workflow_dispatch`:

1. Installs the stable Rust toolchain on Ubuntu 24.04 with rustfmt/clippy.
2. Runs `cargo fmt --all --check`, `cargo clippy --workspace --all-targets
   --locked`, `cargo test --workspace --locked`, and builds `jmedia-server` in
   release mode.
3. Packages `dist/jmedia-server`, `dist/jmedia-assets.tar.gz` (the
   `crates/jmedia-server/assets` tree), and `dist/SHA256SUMS`, and uploads a
   workflow artifact.
4. For pushes to `main`, resolves the version from `[workspace.package] version`
   in `Cargo.toml`. If tag `v<version>` does not exist, it creates the tag and
   publishes the latest GitHub Release `JMedia Rust v<version>` with the three
   assets above.

**Publishing an update:** bump `[workspace.package] version` in `Cargo.toml`
(and keep `Cargo.lock` in sync), commit, and push to `main`. If the tag already
exists, the workflow still builds/tests and uploads an artifact but skips
publishing, so bump the version to release. The server's auto-updater picks up
the new release within about 30 minutes.

## Auto-updater

The Rust updater lives in [`../deploy/update-jmedia.sh`](../deploy/update-jmedia.sh)
with units [`jmedia-updater.service`](../deploy/jmedia-updater.service) and
[`jmedia-updater.timer`](../deploy/jmedia-updater.timer). Install it as root:

```bash
sudo install -o alvaro -g alvaro -m 755 deploy/update-jmedia.sh \
  /home/alvaro/JMedia-Rust/update-jmedia.sh
sudo install -o root -g root -m 644 deploy/jmedia-updater.service \
  /etc/systemd/system/jmedia-updater.service
sudo install -o root -g root -m 644 deploy/jmedia-updater.timer \
  /etc/systemd/system/jmedia-updater.timer
printf 'v2.0.10\n' | sudo tee /home/alvaro/JMedia-Rust/.jmedia-version >/dev/null
sudo systemctl daemon-reload
sudo systemctl enable --now jmedia-updater.timer
```

Keep `.jmedia-version` aligned with the currently installed binary when doing a
manual deployment. The timer runs every 30 minutes (`OnBootSec=2min`,
`OnUnitActiveSec=30min`) as a oneshot service. The script:

1. Uses an exclusive lock so two update runs cannot overlap.
2. Resolves the latest GitHub Release tag via the browser redirect
   (`https://github.com/monsterwhat/JMedia/releases/latest`), falling back to
   the REST API, and compares semver with `.jmedia-version`.
3. Skips legacy Java releases that have no Rust `jmedia-server` asset.
4. Requires `jmedia-server`, `jmedia-assets.tar.gz`, and `SHA256SUMS`; downloads
   them and verifies checksums, ELF magic, binary size, and archive paths.
5. Backs up the current binary/assets, atomically swaps in the new binary and
   assets, updates ownership, restarts `jmedia.service`, and waits for
   `/q/health` to return HTTP 200.
6. On a failed restart/health check it automatically restores the previous
   binary/assets/version file and restarts the service. The previous successful
   installation is retained in `backups/previous`.

```bash
sudo systemctl start jmedia-updater.service
journalctl -u jmedia-updater.service -n 100 --no-pager -o short-iso
systemctl status jmedia-updater.timer --no-pager
```

## Health checks and backups

- `GET /q/health` is public and reports database health; use it from systemd
  `ExecStartPost`, nginx, or an external watchdog. A lightweight watchdog can
  curl `http://127.0.0.1:8080/q/health` and restart `jmedia.service` after
  repeated failures.
- [`../deploy/backup-music.sh`](../deploy/backup-music.sh) performs an online
  SQLite `.backup` of `jmedia-music.db` to `jmedia-music-daily.db` and
  `jmedia-music-weekly.db` without stopping the service. Example crontab:

```cron
30 3 * * * /home/alvaro/.jmedia/backup-music.sh daily >> /home/alvaro/.jmedia/backup.log 2>&1
45 3 * * 0 /home/alvaro/.jmedia/backup-music.sh weekly >> /home/alvaro/.jmedia/backup.log 2>&1
```

Also back up the full `JMEDIA_HOME` (settings/video databases, artwork,
thumbnails, storyboards, cookies) and the installed binary/assets directory for
complete disaster recovery. SQLite backups can be verified with
`sqlite3 <backup.db> 'PRAGMA quick_check;'`.

## Migrating an existing Java JMedia installation

The legacy Java application (H2 databases in `~/.jmedia`) is preserved on the
`java-legacy` branch. A migration to Rust moves settings/users/sessions, video,
music, collections, IPTV/Xtream, and enrichment state into SQLite:

1. Stop the Java service and take a snapshot of `~/.jmedia` (especially the
   `*.mv.db` H2 files: settings, music, video).
2. Export H2 tables read-only to JSONL with
   [`../deploy/migration/ExportH2.java`](../deploy/migration/ExportH2.java)
   using the H2 jar (`org.h2.tools`). Example:

   ```bash
   H2=/path/to/h2-2.4.240.jar
   BACK=/path/to/java-db-backup
   OUT=/path/to/export
   for spec in settings:jmedia-settings video:jmedia-video music:jmedia-music; do
     sub=${spec%%:*}; name=${spec#*:}
     java -Xmx1g -cp "$H2:deploy/migration" ExportH2 "$BACK/$name" "$OUT/$sub"
   done
   ```

3. Generate a fresh SQLite schema home by briefly starting the Rust binary with
   an empty temporary `JMEDIA_HOME`, then stop it. Copy the migrated database
   files into the desired home, or apply SQLx migrations with the rust server.
4. Configure the paths at the top of
   [`../deploy/migration/import_to_rust_prod.py`](../deploy/migration/import_to_rust_prod.py)
   (`HOME`, `EXPORT`) and run it. The importer clears application tables
   (keeping migrations/metadata), maps H2 enum/ordinal/boolean values, loads
   users/profiles/sessions/settings/video/music rows, checks foreign keys, and
   vacuums the SQLite databases.
5. Install the Rust `jmedia.service`, assets, and updater, then start the
   service and verify `/q/health`, login/session continuity, and library data.

To roll back to the legacy Java app, preserve the cutover-time H2 snapshot and
install the Java service from the `java-legacy` branch; disable
`jmedia-updater.timer` first so the Rust updater cannot overwrite the service
binary, stop `jmedia.service`, move the Rust SQLite DBs aside, restore the H2
files, restore the Java unit/backup script from `java-legacy`, then start the
Java service. Writes made after the Rust cutover are not replayed back into H2.

## Operations reference

```bash
# Service status and logs
sudo systemctl status jmedia.service --no-pager -l
sudo systemctl restart jmedia.service
journalctl -u jmedia.service -n 100 --no-pager -o short-iso
tail -n 100 ~/.jmedia/logs/jmedia.$(date +%F).log

# Health and version
curl -sS http://127.0.0.1:8080/q/health
curl -sS https://media.example.com/q/health

# Auto-updater status and manual trigger
systemctl status jmedia-updater.timer --no-pager
sudo systemctl start jmedia-updater.service
journalctl -u jmedia-updater.service -n 100 --no-pager -o short-iso
```

Application logs roll daily and retain `JMEDIA_LOG_MAX_FILES` files (30 by
default). SQLite migrations run automatically at startup and are additive across
upgrades.
