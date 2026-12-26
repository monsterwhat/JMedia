# JMedia

JMedia is a self-hosted media server for local music and video libraries, IPTV,
and Xtream Codes clients. The service is written in **Rust** (axum + Tokio +
SQLite) and ships with the same browser UI, HTTP API, WebSocket protocols, and
data model as the legacy Java/Quarkus JMedia application.

- **Architecture:** [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)
- **Deployment and operations:** [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md)
- **Legacy Java application:** preserved on the `java-legacy` branch (v1.53.6)

## Features

- **Music library**: recursive library scanning, tag/artwork handling, playlists,
  search, Range audio streaming, playback queues, shuffle/repeat/Smart Shuffle,
  DJ mode and transition planning, audio analysis, and FLAC→AAC conversion for
  iOS clients. Shuffle and Smart Shuffle use a perceived-random order that
  spaces artists, albums, and genres (with BPM-smoothed Smart Shuffle) and
  produces a fresh ordering each time it is applied.
- **Music enrichment**: MusicBrainz, AcousticBrainz, Deezer, and TheAudioDB
  lookups with per-provider toggles and cached results.
- **Weekly auto-import**: an admin-configurable background job adds 5–15 new
  songs per week (default 10; optional weekly random count) to the global music
  library. It expands JMedia listening/playlist seed artists plus a weekly
  rotating seed from Deezer's keyless chart (library fallback) through Deezer
  related artists/top tracks, then downloads through yt-dlp via the existing
  import pipeline. Already-owned tracks and failed downloads are backfilled so
  the target counts only new additions. No API key is required.
- **Video library**: movie, show, season, and episode organization with
  SmartNaming, watch progress, resume, collections, history, watchlists, and
  metadata from TMDb, OMDb, TVMaze, IntroDB, and other configured providers.
  The cinema episode sidebar shows per-episode progress bars, and next/previous
  episode navigation follows episode order even when episodes are grouped in
  season folders.
- **Video library optimizer**: a persisted Auto-optimize toggle and manual
  selection from the classic Manage Library page (`Optimize Library`). Balanced,
  Space Saver, High Quality, and Compatibility presets re-encode H.264/legacy
  videos while copying audio, subtitles, attachments, and metadata and
  preserving resolution, frame rate, bit depth, and HDR. Storage summaries show
  per-show and per-movie sizes with estimated savings; every conversion verifies
  its output before atomically replacing the original, and failed conversions
  leave the original untouched.
- **Streaming**: browser-friendly direct play, FFmpeg remux/transcode,
  fragmented-MP4 seeking and caching, adaptive HLS sessions, hardware encoder
  discovery with software fallback, and HDR tone mapping where supported.
- **Images and subtitles**: thumbnails, posters, backdrops, storyboards,
  sidecar and embedded subtitles, SRT/ASS→WebVTT conversion, subtitle
  preferences, PGS OCR via Tesseract, and optional AI subtitle generation or
  translation through the Python Parakeet/NLLB sidecar. Preferred subtitle
  languages are remembered per account and selected automatically when the
  audio language differs (for example Japanese audio with English subtitles).
- **IPTV and Xtream**: M3U import, live channel groups, XMLTV EPG, stream
  health checks, Xtream Codes `player_api.php`, live/VOD/series/timeshift
  streaming, catch-up, artwork, and category administration.
- **Accounts and remote access**: multiple users and profiles, session
  management, QR TV pairing, sync servers, HTTPS certificate configuration,
  desktop/tray support on Windows, and activity/admin diagnostics.
- **Web interface**: the original desktop/mobile UI, Qute-compatible
  server-rendered fragments, and WebSocket playback synchronization are served
  directly by the Rust server.

## Repository layout

`main` contains the Rust project at the repository root. The `java-legacy`
branch preserves the legacy Java/Quarkus JMedia project for reference and
rollback.

```text
crates/
  jmedia-core/     Domain types, pure logic, API envelopes, naming/streaming/subtitle helpers
  jmedia-db/       SQLite pools, repositories, and embedded SQLx migrations
  jmedia-music/    Music library scanner, tag handling, and artwork storage
  jmedia-video/    Video library scanner and FFprobe integration
  jmedia-server/   axum server, routes, UI templates, workers, transcoding, and assets
deploy/            systemd units, updater script, SQLite backup script, migration tools
docs/              Architecture and deployment documentation
.github/           Rust build/release workflow
```

## Requirements

- **Rust**: stable toolchain with clippy and rustfmt (see `rust-toolchain.toml`).
- **FFmpeg and FFprobe**: required for media probing, transcoding, HLS,
  thumbnails, storyboards, subtitle extraction/muxing, and audio analysis.
- **Optional external tools** (kept as external wrappers, never bundled):
  - Python virtualenv with the Parakeet/NLLB stack for AI subtitles
  - Tesseract for PGS OCR
  - `yt-dlp`, `spotDL`, Node.js/Deno for URL import workflows
  - JDK `keytool` for generating self-signed HTTPS certificates

SQLite is embedded; no separate database server or Java runtime is required.

## Quick start

```bash
# Build the server binary (workspace root)
cargo build --release --locked -p jmedia-server

# Run from the repository root (uses the crate assets directory by default)
cargo run --release --locked -p jmedia-server
```

The server listens on `http://0.0.0.0:8080` by default. On first start it creates
an `admin` account with a one-time password and prints the credentials in the
startup log. The browser UI is available at `/` (redirects to `/login.html`).

### Configuration

| Variable | Default | Purpose |
|---|---|---|
| `JMEDIA_HOST` | `0.0.0.0` | Bind address |
| `JMEDIA_PORT` | `8080` | Listen port |
| `JMEDIA_HOME` | `~/.jmedia` | Data directory containing SQLite databases, logs, artwork, thumbnails, storyboards, caches, and user media files |
| `JMEDIA_ASSETS_DIR` | crate `assets/` directory for source builds | Templates, pages, static assets, and `run_parakeet.py`; set explicitly for installed binaries |
| `JMEDIA_LOG_MAX_FILES` | `30` | Number of rotating application log files to keep |
| `JMEDIA_LOCAL_NETWORK_CIDRS` | built-in LAN ranges plus loopback | CIDRs that receive a non-`Secure` session cookie |

For headless servers, set `JMEDIA_HEADLESS=1` and/or `JMEDIA_DESKTOP_DISABLE=1`
if desired. Provider endpoints, update API URL, and worker/test delays also
have environment overrides documented in the corresponding source modules.

Data created under `JMEDIA_HOME` includes:

```text
jmedia-settings.db    Users, profiles, sessions, settings
jmedia-music.db       Music library, playlists, analysis, playback state
jmedia-video.db       Video library, collections, IPTV, scan state
logs/                 Daily rolling jmedia.YYYY-MM-DD.log files
artwork/ thumbnails/ storyboards/ music-transcode/ cookies.txt scripts/
```

SQLite databases run in WAL mode and are migrated automatically at startup.

### Health check

`GET /q/health` is public and returns the database connection health used by
the production health check and reverse proxy.

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
cargo build --release --locked -p jmedia-server
```

External service providers are implemented as small async `reqwest` clients
with base-URL overrides for offline tests. Keep FFmpeg/FFprobe, Parakeet,
Tesseract, yt-dlp, and spotDL as external process wrappers.

## Releases and deployment

The release workflow is [`.github/workflows/rust.yml`](.github/workflows/rust.yml):

- Every push builds, checks, and tests the Rust workspace on Ubuntu 24.04 and
  uploads a workflow artifact.
- Pushes to `main` also check for tag `v<Cargo.toml workspace version>`. If the
  tag does not exist, the workflow creates it and publishes the latest GitHub
  Release with:
  - `jmedia-server` (Linux x86_64 binary)
  - `jmedia-assets.tar.gz`
  - `SHA256SUMS`
- Bump `[workspace.package] version` in `Cargo.toml` (and refresh
  `Cargo.lock`) to publish a new release.

The production deployment uses systemd, nginx TLS termination, and the Rust
auto-updater (`deploy/update-jmedia.sh`). See
[`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) for installation, nginx, updater,
SQLite backups, Java→Rust migration, and rollback instructions.

## License

JMedia is licensed under the GNU General Public License v3.0 only
(`GPL-3.0-only`). See [`GPL-3.0.txt`](GPL-3.0.txt).
