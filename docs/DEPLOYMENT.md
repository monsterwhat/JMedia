# Production deployment (Ubuntu host)

This documents the live JMedia Rust deployment on the Ubuntu host (`10.50.1.112`,
user `alvaro`) after the Java → Rust cutover on **2026-12-16**. In the JMedia
repository (`monsterwhat/JMedia`), `main` is this Rust project at the repository
root; the legacy Java JMedia project is preserved on the `java-legacy` branch.

## Topology

- **nginx** terminates TLS for `https://media.alvaropadilla.com` and proxies `/`
  to `http://127.0.0.1:8080` (WebSocket upgrade headers and long timeouts are
  unchanged from the Java deployment).
- **`jmedia.service`** runs the Rust backend on `0.0.0.0:8080`.
- **Mercurius** (`mercurius.service` / screen session, Java, port `8081`) is a
  separate application and was left untouched.
- TLS/certbot configuration, nginx sites, and DNS were not modified.

## Runtime layout

| Path | Purpose |
|---|---|
| `/home/alvaro/JMedia-Rust/jmedia-server` | Installed release binary |
| `/home/alvaro/JMedia-Rust/assets` | `JMEDIA_ASSETS_DIR` — templates, pages, static assets, `run_parakeet.py` |
| `/home/alvaro/JMedia-Rust/.jmedia-version` | Installed release tag maintained by the Rust auto-updater (e.g. `v2.0.8`) |
| `/home/alvaro/JMedia-Rust/backups/previous` | Previous binary/assets kept by the updater for manual rollback |
| `/home/alvaro/JMedia-Rust/update-jmedia.sh` | Rust auto-updater script (unit `jmedia-updater.service`) |
| `/home/alvaro/.jmedia` | `JMEDIA_HOME` — SQLite DBs + media/user data |
| `/home/alvaro/.jmedia/jmedia-settings.db` | Settings, users, profiles, sessions |
| `/home/alvaro/.jmedia/jmedia-music.db` | Music library, playlists, analysis, playback state |
| `/home/alvaro/.jmedia/jmedia-video.db` | Video library, series, collections, IPTV, scan state |
| `/home/alvaro/.jmedia/logs/jmedia.YYYY-MM-DD.log` | Daily rolling Rust logs (30 files retained) |
| `/home/alvaro/.jmedia/artwork`, `thumbnails`, `storyboards`, `music-transcode`, `scripts`, `parakeet_venv`, `cookies.txt` | Existing media/user data kept in place |
| `/home/alvaro/JMedia` | Old Java jar/scripts kept only as rollback archive; no service runs it |

SQLite is opened in WAL mode; databases are created/migrated automatically at
startup by `jmedia-db`. Settings paths remain `/home/alvaro/Music` (symlink to
`/mnt/music`) and `/mnt/media`.

## systemd service

Installed unit: `/etc/systemd/system/jmedia.service` (copy in
[`../deploy/jmedia.service`](../deploy/jmedia.service)).

```ini
[Unit]
Description=JMedia (Rust) Application
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=0

[Service]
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

Notes:

- `Restart=always` + `RestartSec=5` + `StartLimitIntervalSec=0` mean the service
  restarts after crashes/signals/kills without hitting a start-limit lockout.
- `PATH` includes `/home/alvaro/.local/bin` so the `spotdl` and `deno` wrappers
  installed there resolve correctly.
- On Linux with no `DISPLAY`/`WAYLAND_DISPLAY`, desktop/tray/browser startup is
  detected as headless automatically. `JMEDIA_HEADLESS=1` and
  `JMEDIA_DESKTOP_DISABLE=1` are available as explicit overrides if ever needed.
- The existing **`jmedia-healthcheck.timer`** (every 15 min) was kept enabled:
  `/usr/local/sbin/jmedia-healthcheck.sh` curls port 8080, allows
  200/301/302/303/307/401/403, restarts `jmedia.service` on the second
  consecutive failure, and reboots the host after six failures (at most once per
  30 minutes).
- Legacy Java **`jmedia-updater.service` / `jmedia-updater.timer`** were stopped,
  disabled, and removed from `/etc/systemd/system` so they cannot overwrite or
  restart the Java jar. The old unit files are archived under
  `/home/alvaro/jmedia-cutover/legacy-systemd/`.
- A **Rust auto-updater** now uses the same unit names with new definitions
  (copies in [`../deploy/jmedia-updater.service`](../deploy/jmedia-updater.service)
  and [`../deploy/jmedia-updater.timer`](../deploy/jmedia-updater.timer)):
  - `jmedia-updater.timer` runs `jmedia-updater.service` every 30 minutes
    (`OnBootSec=2min`, `OnUnitActiveSec=30min`, `Type=oneshot`).
  - `/home/alvaro/JMedia-Rust/update-jmedia.sh` resolves the latest GitHub
    release, compares semver against `.jmedia-version`, safely skips legacy Java
    releases that have no `jmedia-server` asset, and only updates when a newer
    Rust release exists.
  - It downloads `jmedia-server`, `jmedia-assets.tar.gz` and `SHA256SUMS`,
    verifies checksums plus ELF/archive sanity, backs up the current install,
    atomically replaces binary + assets, restarts `jmedia.service`, and verifies
    `/q/health` (HTTP 200). If the new version does not become healthy it
    automatically rolls back to the previous binary/assets and restarts.
  - Installed tag is kept in `/home/alvaro/JMedia-Rust/.jmedia-version`; previous
    files are kept in `/home/alvaro/JMedia-Rust/backups/previous`. A lock file
    prevents concurrent updater runs.

## Operations

```bash
sudo systemctl status jmedia.service --no-pager -l
sudo systemctl restart jmedia.service
sudo systemctl start jmedia.service
journalctl -u jmedia.service -n 100 --no-pager -o short-iso

# Health (direct and through nginx/TLS)
curl -sS http://127.0.0.1:8080/q/health
curl -sS https://media.alvaropadilla.com/q/health

# Application log
tail -n 100 /home/alvaro/.jmedia/logs/jmedia.$(date +%F).log

# Healthcheck / Rust auto-updater status
systemctl status jmedia-healthcheck.timer --no-pager
systemctl status jmedia-updater.timer --no-pager
journalctl -u jmedia-updater.service -n 100 --no-pager -o short-iso

# Trigger an update check immediately
sudo systemctl start jmedia-updater.service
```

## GitHub Actions and auto-updates

The legacy Java workflows (`.github/workflows/release.yml`, which published
`JMedia-runner.jar`, and `.github/workflows/ci.yml`, which built/tested the Java
uber jar) were retired and replaced by `.github/workflows/rust.yml`. It runs on
**every push** (and manually via `workflow_dispatch`):

- Builds on Ubuntu 24.04 with stable Rust; formats-check, clippy, workspace
  tests, and builds `jmedia-server` in release mode.
- Packages `jmedia-server`, `jmedia-assets.tar.gz` (the full
  `crates/jmedia-server/assets` tree) and `SHA256SUMS`, and uploads a workflow
  artifact for every push.
- On pushes to `main`, if tag `v<workspace version>` does not already exist, it
  creates that tag and publishes a GitHub Release named
  `JMedia Rust v<version>` with `jmedia-server`, `jmedia-assets.tar.gz` and
  `SHA256SUMS` marked as latest.
- The Rust auto-updater on the server polls the repository's latest GitHub
  release (`monsterwhat/JMedia`) via the browser redirect (REST API fallback),
  downloads those assets, verifies `SHA256SUMS`, atomically installs them,
  restarts `jmedia.service`, verifies `/q/health`, and rolls back on failure.

**To publish an update:** bump the Rust workspace version in
`Cargo.toml` (`[workspace.package] version`; the legacy `pom.xml` exists only on
the `java-legacy` branch), commit, and push `main`. If the version tag already
exists, the workflow still builds/tests and uploads the artifact, but skips
publishing a release; bump the version to publish a new release. The server's
updater timer picks up the new release within ~30 minutes (or immediately with
`sudo systemctl start jmedia-updater.service`).

## Building and deploying an update manually

The repository `F:\Documents\GitHub\JMedia` (`main`) has the Rust workspace at
its root; the local working mirror is `F:\Desktop\JMedia-Rust`. The legacy Java
project is kept on `java-legacy`. For manual deployments, build on the Ubuntu
host (Rust in `~/.cargo`):

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd /home/alvaro/jmedia-rust-test/src
cargo build --release -p jmedia-server
# Optional gates before deploying:
cargo fmt --check
cargo clippy --workspace --all-targets
cargo test --workspace

# Atomic binary replacement
cp target/release/jmedia-server /home/alvaro/JMedia-Rust/jmedia-server.new
chmod 755 /home/alvaro/JMedia-Rust/jmedia-server.new
mv -f /home/alvaro/JMedia-Rust/jmedia-server.new /home/alvaro/JMedia-Rust/jmedia-server

# Sync static assets/templates if changed
cp -a crates/jmedia-server/assets/. /home/alvaro/JMedia-Rust/assets/

# Keep the updater's installed version file aligned with the binary
printf 'v2.0.8\n' > /home/alvaro/JMedia-Rust/.jmedia-version

sudo systemctl restart jmedia.service
curl -fsS http://127.0.0.1:8080/q/health
```

## Backups

Crontab entries (user `alvaro`):

```cron
30 3 * * * /home/alvaro/.jmedia/backup-music.sh daily >> /home/alvaro/.jmedia/backup.log 2>&1
45 3 * * 0 /home/alvaro/.jmedia/backup-music.sh weekly >> /home/alvaro/.jmedia/backup.log 2>&1
```

After the cutover `/home/alvaro/.jmedia/backup-music.sh` was replaced with the
SQLite version (copy in [`../deploy/backup-music.sh`](../deploy/backup-music.sh)).
It uses SQLite's online `.backup` API to write consistent snapshots to
`jmedia-music-daily.db` and `jmedia-music-weekly.db` **without stopping** the
service, validates by atomic temp-file rename, and keeps only those two backup
files. The legacy H2 script is archived at
`/home/alvaro/jmedia-cutover/backup-music.sh.java-legacy`.

## Repository rewrite to Rust root (2026-12-16)

- Created branch **`java-legacy`** at the existing Java `main` (`42651de8` /
  v1.53.6), preserving the complete legacy Java JMedia project there.
- Rewrote **`main`** to be the Rust workspace at the repository root: moved
  `rust/` to the root, removed legacy Java source/build files and Java CI/release
  workflows from `main`, kept `GPL-3.0.txt`/`.gitattributes`, and updated
  `.github/workflows/rust.yml` for root paths.
- The worked `rust-rewrite` branch was collapsed into the rewritten `main`;
  future Rust work happens directly on `main`, while Java reference/rollback is
  available on `java-legacy`.

## Rust release/updater rollout (2026-12-16, v2.0.8)

- Bumped Rust workspace and root `pom.xml` to `2.0.8`, rebuilt and deployed the
  `2.0.8` server binary, wrote `v2.0.8` to `/home/alvaro/JMedia-Rust/.jmedia-version`.
- Installed `/home/alvaro/JMedia-Rust/update-jmedia.sh` plus
  `jmedia-updater.service` / `jmedia-updater.timer` and enabled the timer. The
  initial run against GitHub's latest release (`v1.53.6`, a legacy Java release
  with no Rust binary asset) correctly reported no Rust update and left `v2.0.8`
  installed; valid Rust releases are downloaded/verified/installed once the
  GitHub Actions release workflow publishes a newer version.
- Replaced the Java release workflow with `.github/workflows/rust.yml` in the
  repository.

## Migration record (2026-12-16)

1. **Version alignment**: Rust workspace `version` changed `0.1.0` → `2.0.6`
   (and `pom.xml` bumped `2.0.5` → `2.0.6` in the same commit). `/api/update/version`
   now returns `{"version":"2.0.6","currentVersion":"2.0.6"}`, so the UI update
   check sees the current build as newer than the legacy GitHub release line
   instead of reporting a false Java update.
2. **Freeze legacy Java**: stopped/disabled `jmedia-updater.timer` and
   `jmedia-healthcheck.timer`, built the `2.0.6` Rust release binary, generated a
   clean SQLite schema home, then gracefully stopped the Java `jmedia.service`
   (the Java process exited; Mercurius remained running on 8081).
3. **Preserve rollback snapshot**: moved the live H2 databases out of
   `~/.jmedia` into `/home/alvaro/jmedia-cutover/java-db-backup-20261216-031531/`
   (`jmedia-settings.mv.db`, `jmedia-video.mv.db`, `jmedia-music.mv.db`).
4. **Fresh read-only H2 export**: ran `ExportH2` (H2 2.4.240 jar) into
   `/home/alvaro/jmedia-cutover/export/` (68 JSONL files, 1.4 GB; per-DB logs
   `export-{settings,video,music}.log`).
5. **Import into SQLite** in `~/.jmedia` using the production importer
   (`deploy/migration/import_to_rust_prod.py`, log
   `/home/alvaro/jmedia-cutover/import.log`). Imported counts:
   - Settings: 12 users, 12 profiles, 390 sessions; all existing password hashes,
     sessions and provider toggles/keys preserved (`tmdbApiKey` present,
     `omdbApiKey` empty as before); `currentVersion` realigned to `2.0.6`.
   - Video: 209 series, 15,022 videos, 22,151 media files, 17,180 audio tracks,
     46,048 subtitle tracks, 33,003 video-progress rows, 50,770 live channels.
   - Music: 12,078 songs, 12,078 analysis rows, 60 playlists, 11,732 playlist
     entries, 5,734 history rows, 5 playback states.
   - Importer reported a legacy-data-only foreign-key warning: 170
     `video_progress` rows in the old H2 data referenced videos that no longer
     exist. They were preserved unchanged (SQLite FK enforcement is off during
     import; joins ignore them), matching prior behavior.
6. **Install Rust service**: archived legacy systemd units into
   `/home/alvaro/jmedia-cutover/legacy-systemd/`, removed the Java updater units,
   installed the Rust `jmedia.service` unit, daemon-reloaded, enabled and started
   it. Re-enabled `jmedia-healthcheck.timer` after verifying health.
7. **Update backup script** to the SQLite online version and test `daily`:
   produced `jmedia-music-daily.db` (960 MB) with `quick_check = ok` and
   12,078 songs while the service was running.
8. **Verification**:
   - `jmedia.service` active/running as `jmedia-server`; `ss` shows `:8080`
     owned by Rust, Mercurius PID still on `:8081` untouched.
   - `/q/health` returns 200 UP with all three SQLite databases UP, both directly
     and through nginx HTTPS; `/logo.png` 200; `/` returns the 307 login redirect.
   - An existing production session cookie still authenticates after migration
     (`/api/auth/status`, `/api/auth/current-user`, `/api/profiles`), proving
     users/sessions survived without re-login; server-rendered fragments respond
     200.
   - Crash recovery test: `kill -9` on the main PID triggered a systemd automatic
     restart in ~5 seconds, new PID active and health 200; the imported playback
     state resumed for the reconnecting client.
   - Startup logs had zero `ERROR` entries; 32 `WARN` entries were expected
     external provider/genre misses (including `api.imdbapi.dev` DNS failures).

## Rollback to Java (if ever needed)

The old Java jar/scripts remain in `/home/alvaro/JMedia` and the H2 DB snapshot
from cutover is in `/home/alvaro/jmedia-cutover/java-db-backup-<timestamp>/`
(timestamp recorded in `backup_timestamp.txt`). Rollback restores the cutover-time
H2 data; writes made by Rust after cutover are not replayed into H2.

```bash
# Stop Rust service and disable the Rust auto-updater so it cannot replace the
# binary or restart jmedia.service while Java is restored.
sudo systemctl disable --now jmedia-updater.timer
sudo systemctl stop jmedia.service
sudo systemctl disable jmedia.service

# Move Rust SQLite DBs aside (do not mix with H2 files)
mkdir -p /home/alvaro/jmedia-cutover/rust-db-rolled-back-$(date +%Y%m%d-%H%M%S)
mv /home/alvaro/.jmedia/jmedia-{settings,music,video}.db* /home/alvaro/jmedia-cutover/rust-db-rolled-back-*/

# Restore H2 snapshot from cutover
TS=$(cat /home/alvaro/jmedia-cutover/backup_timestamp.txt)
cp -a "/home/alvaro/jmedia-cutover/java-db-backup-$TS/." /home/alvaro/.jmedia/

# Restore legacy backup script and Java unit, then start Java
cp -a /home/alvaro/jmedia-cutover/backup-music.sh.java-legacy /home/alvaro/.jmedia/backup-music.sh
sudo install -o root -g root -m 644 \
  /home/alvaro/jmedia-cutover/legacy-systemd/jmedia.service \
  /etc/systemd/system/jmedia.service
sudo systemctl daemon-reload
sudo systemctl enable --now jmedia.service

# The legacy Java updater is intentionally not restored; no Java release is
# published anymore. If rollback is temporary, keep jmedia-updater.timer
# disabled until returning to the Rust service.
```

Remove the stale SQLite `-wal`/`-shm` files only if starting from a clean
SQLite DB copy. The Java service expects its H2 files at the original paths.

## Migration tooling

Copies of the production migration helpers are kept in the repo:

- [`../deploy/migration/ExportH2.java`](../deploy/migration/ExportH2.java) —
  read-only H2 table exporter to JSONL (base64-encodes BLOBs, lowercases column
  labels to match the importer).
- [`../deploy/migration/import_to_rust_prod.py`](../deploy/migration/import_to_rust_prod.py) —
  clears the migrated SQLite tables (keeping `_sqlx_migrations`/`app_meta`),
  rewrites nothing else for production (`HOME=/home/alvaro/.jmedia`), imports
  users/profiles/sessions/settings/video/music rows, runs `PRAGMA foreign_key_check`,
  and vacuums each DB. Paths are configured at the top of the script for the
  production host layout.

Re-running an export against the archived H2 DBs (service stopped or using the
preserved snapshot path):

```bash
H2=/home/alvaro/.m2/repository/com/h2database/h2/2.4.240/h2-2.4.240.jar
TS=$(cat /home/alvaro/jmedia-cutover/backup_timestamp.txt)
BACK=/home/alvaro/jmedia-cutover/java-db-backup-$TS
OUT=/home/alvaro/jmedia-cutover/export
for spec in settings:jmedia-settings video:jmedia-video music:jmedia-music; do
  sub=${spec%%:*}; name=${spec#*:}
  java -Xmx1g -cp "$H2:/home/alvaro/jmedia-migration" ExportH2 "$BACK/$name" "$OUT/$sub"
done
```

## External metadata provider probe (2026-12-16)

A read-only probe was run from the production host without printing API keys.
The host uses `systemd-resolved` (`127.0.0.53`) with link DNS `10.50.1.1` plus
IPv6 Google resolvers; there is no Pi-hole block involved.

| Provider / endpoint | Result from host | Conclusion |
|---|---|---|
| TMDb (`api.themoviedb.org`) | DNS OK, HTTP 200 | Working; production API key present (32 chars) |
| TVMaze (`api.tvmaze.com`) | DNS OK, HTTP 200 | Working |
| IntroDB (`api.introdb.app` / `api.theintrodb.org`) | DNS OK, HTTP 200 | Working |
| MusicBrainz (`musicbrainz.org`) | DNS OK, HTTP 200 | Working |
| Deezer (`api.deezer.com`) | DNS OK, HTTP 200 | Working |
| `api.imdbapi.dev` | **NXDOMAIN** from local resolver, `dig @1.1.1.1`, and Google DoH (status 3) | Domain does not resolve publicly — not Pi-hole; provider URL/domain is dead. Java and Rust both call this host. |
| AcousticBrainz | Legacy `?mbid=` returned HTTP 400 requiring `recording_ids`; **fixed in Rust 2.0.7** to call `/api/v1/low-level?recording_ids=<mbid>` and parse the MBID/offset-wrapped `rhythm`/`tonal` document (`bpm`, `key_key`, `key_scale`). Verified live with production MBIDs (e.g. 155.93 BPM / E major and 146.48 BPM / A# minor). | Legacy Java jar still uses the old URL, but no Java service is active. |
| TheAudioDB `/api/v1/json/{1,2}/search.php?s=Metallica` | Legacy keys `1`/`2` returned HTTP 404 `{"Message":"Not found"}`; **fixed in Rust 2.0.7** to use the current public free key `123` with `/123/searchtrack.php?s=<artist>&t=<title>` (`strAlbumThumb`/`strTrackThumb`) and fallback `/123/search.php?s=<artist>` artist art. Verified live (Metallica/The Police/Daft Punk track thumbs). | Legacy Java jar still uses the old key/path, but no Java service is active. |
| OMDb (`www.omdbapi.com`) | Key empty in production settings (`omdbApiKey` not configured) | Configuration choice carried over from Java; not a DNS issue |

Startup enrichment logs on Rust show the same expected provider misses (TMDb
404s for nonexistent/new series, `api.imdbapi.dev` network errors, no-genres
warnings) without any Rust-only provider regression.
