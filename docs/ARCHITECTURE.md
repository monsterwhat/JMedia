# JMedia Architecture

JMedia is a Rust implementation of the JMedia self-hosted media server. It is
designed as a functional port of the legacy Java/Quarkus backend: the browser UI,
HTTP API, WebSocket protocols, Xtream endpoints, and database-backed behavior
remain compatible with existing clients.

The legacy Java application is preserved on the `java-legacy` branch (v1.53.6).
The `main` branch is the Rust workspace at the repository root.

## Workspace

| Crate | Responsibility |
|---|---|
| `crates/jmedia-core` | Domain types and pure logic: API envelopes, authentication helpers, playback/queue rules, genre normalization, video naming/season layout, stream/MIME policies, split planning, HLS helpers, subtitle conversion and preference scoring, media path naming, SmartNaming, and audio preference selection |
| `crates/jmedia-db` | SQLite connection setup, embedded SQLx migrations, and repositories for settings, users/profiles/sessions, music, video, IPTV, sync, collections, and session state |
| `crates/jmedia-music` | Music library scanning, tag reading/writing via Lofty, and content-addressed artwork storage |
| `crates/jmedia-video` | FFprobe media analysis and asynchronous video library scanning/naming/track discovery |
| `crates/jmedia-server` | axum HTTP/WebSocket server, static assets and Qute-compatible templates, application state, controllers/actors, workers, transcoding/HLS, enrichment clients, IPTV/Xtream, sync, and admin APIs |

Deployment artifacts live in `deploy/`; architecture and maintenance
documentation live in `docs/`.

## Runtime lifecycle

On startup the server:

1. Reads configuration from environment variables (bind address, port,
   `JMEDIA_HOME`, assets directory, log retention, local-network CIDRs).
2. Creates the home/log directories and initializes rolling daily `tracing`
   logs.
3. Acquires the single-instance lock (`app.lock`) in `JMEDIA_HOME` and starts
   the orphan external-tool reaper.
4. Opens the three SQLite databases in WAL mode and runs pending migrations.
5. Bootstraps an `admin` user and profile on an empty settings database; the
   generated one-time password is written to the startup log.
6. Initializes `AppState`, including the music/video controllers, transcoding
   and segment-cache services, HLS manager, thumbnail/storyboard services,
   metadata-enrichment workers, sync service, desktop controller, and
   background task loops. Deferred migration backfills reclassify legacy
   extras and remap absolute-numbered episodes once, tracked in
   `migration_state`.
7. Starts the axum listener with `ConnectInfo<SocketAddr>` support and graceful
   shutdown on `SIGINT`/`SIGTERM`, stopping workers, HLS sessions, and active
   transcodes cleanly.

`AppState` (`crates/jmedia-server/src/lib.rs`) owns shared service handles and
is passed to route handlers. Configuration is defined in `config.rs`.

## Data and storage

Runtime data is stored under `JMEDIA_HOME` (default `~/.jmedia`):

| Path | Contents |
|---|---|
| `jmedia-settings.db` | Users, profiles, sessions, settings, pairing claims, media directories, sync servers/logs, Xtream sessions |
| `jmedia-music.db` | Artists, albums, songs, genres, song analysis/enrichment caches, playlists, playback state/history |
| `jmedia-video.db` | Series, videos, media files, audio/subtitle tracks, genres, collections, progress/history, scan state, season cache, IPTV/M3U/EPG, external videos |
| `logs/` | Rotating `jmedia.YYYY-MM-DD.log` application logs |
| `artwork/` | Downloaded/extracted music artwork files |
| `thumbnails/`, `storyboards/` | Generated video images and contact sheets |
| `music-transcode/` | Cached iOS AAC transcodes |
| `scripts/`, `parakeet_venv/`, `cookies.txt`, `player-failures.jsonl` | Optional tooling, user cookies, and diagnostics |

SQLite databases use WAL mode with normal synchronous settings and foreign-key
enforcement. Migrations are embedded in the `jmedia-db` crate and applied
automatically; existing deployments keep their data across upgrades.

The static UI, templates, and `run_parakeet.py` live in
`crates/jmedia-server/assets` (or the directory configured with
`JMEDIA_ASSETS_DIR` for installed binaries).

## HTTP, UI, and compatibility

- **HTTP server:** axum 0.8 with tower-http middleware for compression
  (gzip/deflate), CORS, tracing, and normalized trailing-slash paths.
- **Authentication:** `JMEDIA_SESSION` cookie sessions backed by SQLite, bcrypt
  password hashes, origin/CSRF checks, login/pairing rate limiting, and
  local-network CIDR controls for cookie `Secure` behavior. API handlers use
  the shared auth middleware and `AuthContext`/admin checks.
- **UI:** The unchanged JMedia frontend (HTML pages, CSS, JS, WASM/HEVC/HLS.js
  assets) is served from the assets directory. Server-rendered fragments use a
  Rust Qute-compatible template engine (`jmedia-server::qute`) supporting the
  directives and expressions used by the existing templates.
- **API envelopes:** Responses preserve the Java shapes: standard
  `success`/`data`/`error` envelopes where expected, raw JSON objects/arrays for
  legacy endpoints, camel-case field names, and omission/null semantics matched
  to existing clients.
- **WebSockets:** music playback, video playback, and import-status sockets keep
  the client message formats and synchronization behavior.
- **Xtream Codes:** `player_api.php`, stream URLs, EPG, catch-up, live/VOD/
  series playback, artwork, and proxy/HLS rewriting are implemented without
  requiring Xtream clients to change.

## Music subsystem

- **Scanning:** recursive scans use `lofty` for tags and `jmedia-music` for
  content-addressed artwork; SQLite repositories track artists, albums, songs,
  genres, and enrichment caches. Library maintenance honors optional
  directory-scoped scans and clears, and duplicate cleanup compares files on
  disk (preferring main-library copies), removes duplicate files with
  playlist-preserving DB deletes, and sweeps orphan rows/artwork.
- **Playback:** a music controller actor manages queue state, shuffle/repeat
  modes, Smart Shuffle scoring, crossfade/volume/seek state, persistence,
  history, and WebSocket broadcasts. Playback state survives restarts.
- **Perceived-random shuffle:** `jmedia-core::shuffle` builds a fresh-seeded
  artist-zoned order with randomized phase/jitter, then runs a local
  improvement pass to reduce nearby same-artist, same-album, and genre repeats.
  Smart Shuffle keeps its configured pool filters (genre/year/BPM and
  strictness/BPM tolerance), adds smooth BPM transitions, and preserves the
  pinned current song first.
- **DJ mode:** transition planning uses BPM/key/energy/beat analysis,
  configurable transition rules, and queue lookahead. Audio analysis decodes
  PCM through FFmpeg and computes onset/beat/BPM features in Rust (DSP output
  is an approximation of the legacy Java analyzers).
- **Metadata writes:** `write_metadata_to_file` performs Java-compatible
  `.jmedia.backup` copy/restore, writes song fields/comments/artwork into
  native tags (preserving unknown native tag extras), embeds completed
  analysis as gzip+base64 (`JMEDIA_ANALYSIS` TXXX/Vorbis/MP4 freeform), and
  restores embedded analysis on song rescan when no completed DB analysis
  exists.
- **Enrichment providers:** MusicBrainz, AcousticBrainz (low-level
  `recording_ids` query), Deezer, and TheAudioDB (current free API key `123`,
  track lookup with artist-art fallback), controlled by settings toggles and a
  persistent cache. Requests are async, rate-limited, and sanitized in logs.
- **Weekly auto-import:** `weekly_import.rs` runs a minute-ticking scheduler
  around one ISO-week run (`weekly_import_config/run/item` tables, migration
  0019). Seeds combine aggregate playback history/playlists with rotating
  keyless Deezer chart artists; Deezer related-artist/top-track expansion
  fills an overflow pool, owned tracks are filtered with the importer's fuzzy
  matcher, and `ImportService::import_youtube_candidates` downloads through
  `DownloadService::download_youtube` (yt-dlp only) until the target count of
  new library additions is reached. Runs are one per ISO week, record
  per-candidate outcomes, defer while a manual import is active or Deezer is
  unavailable, recover interrupted runs on startup, and never create a
  playlist or queue entry. Admin API: `GET/PUT /api/music/weekly-import` and
  `POST /api/music/weekly-import/run`; Settings UI lives in the Weekly Import
  admin tab.
- **Streaming:** Range-capable audio streaming; FLAC is transcoded/cached to AAC
  for iOS clients.

## Video subsystem

- **Library scanning:** FFprobe gathers container/codec/audio/subtitle/technical
  metadata; `SmartNaming` and season-layout logic classify movies, episodes,
  extras, and specially named content. Scans support incremental/full modes,
  persisted resume state, cancellation, and orphan/relocation handling. The
  scanner honors manual-edit flags and folder/provider hints (pinning series
  and episode external IDs), applies Java content-type/season normalization,
  and feeds metadata-backed season lengths into absolute-numbering remapping.
  Scan-triggered thumbnail sweeps are non-destructive and run in background
  mode (no FFmpeg fallback), matching the Java queue semantics.
- **Metadata and images:** TMDb, OMDb, TVMaze, IntroDB, and related provider
  clients enrich titles, ratings, descriptions, genres, cast, artwork,
  thumbnails, and storyboards. IntroDB merges `/segments` and `/media` results
  so an intro/outro missing from one source is filled from the other, and the
  enrichment worker fills recap-only gaps at a low rate (at most one episode
  per interval, each episode revisited at most weekly) instead of blocking the
  intro/outro queue, and transient source failures are retried instead of being
  cached as no-data. Recap markers starting at 0:00 draw their progress band
  and can be edited alongside intro/outro in the video edit form. Providers are toggleable
  and cached; artwork downloads use content validation and atomic file updates.
  Player auto-skip limits the outro band and skip action to the credits region,
  preserving any post-credits tail, with a one-second grace delay before
  automatic intro/outro transitions.
- **Conversion progress:** FFmpeg container progress uses `time=` when
  available and falls back to encoded-frame progress (using probed source
  frame rate) for Matroska outputs where copied subtitle/attachment streams
  make FFmpeg report `time=N/A`; progress can advance to 99% before
  verification/finalization.
- **Hardware encoding fallback:** hardware encoders are tried before software
  encoders; if hardware decoding fails (or is skipped for sources such as
  10-bit H.264 "Hi10P", which QSV/VAAPI/NVDEC cannot decode), the same hardware
  encoder is retried with software decoding via an explicit VAAPI/QSV upload
  filter chain before falling back to software encoding. Decode-only failures
  do not count toward encoder invalidation.
- **Playback and streaming:** Browser direct play uses fast-start Range
  responses when possible. Otherwise FFmpeg remuxes or transcodes to fragmented
  MP4 or HLS. HLS sessions manage fMP4 segments, audio renditions, WebVTT
  subtitle renditions, cleanup, and encoder recovery. Completed local sessions
  stay available across pauses (client keepalive, long grace TTL) and the web
  player rebuilds an expired session when a segment request returns 404;
  Chromium escalations use a fresh HLS session rather than the fragmented-MP4
  progressive route. Series artwork is refreshed from TMDb on demand when a
  poster/backdrop/logo/hero is requested, matching the Java SeriesAPI.
  `TranscodingService`
  enforces concurrency permits and hardware/software fallback; GPU detection,
  encoder probing, GPU scheduling, HDR tone mapping, keyframe indexing, and a
  persistent segment cache support progressive seeking.
- **Subtitles:** Sidecar discovery and embedded-track extraction cover SRT,
  ASS/SSA, WebVTT, forced/SDH tracks, language/dialect preference matching, and
  PGS OCR via Tesseract. Subtitle track changes are persisted per account and
  per video; matching preferred-language subtitles are auto-selected when the
  video's primary audio language differs from the preference. Optional AI
  generation/translation shells out to the Python Parakeet/NLLB sidecar
  (`assets/scripts/run_parakeet.py`).
- **Episode sidebar and navigation:** The cinema player episode sidebar shows
  per-episode watched/progress bars from the active profile's video state and
  refreshes live while the current episode plays. Next/previous episode
  lookups span all episode folders within a season rather than only root-level
  files.
- **Library optimizer:** `video_optimizer` runs a persistent one-at-a-time
  background queue on top of `VideoConversionService`, backed by migration
  `0020_video_optimization.sql` (`video_optimization_config` single row and
  `video_optimization_job` durable jobs) and
  `crates/jmedia-db/src/video_optimization_repo.rs`. The worker ticks every 15 s
  and is kicked after scans, config changes, and enqueues; startup recovery
  cleans temp/rollback files from interrupted jobs. Presets map to fixed
  codec/container/audio settings (`balanced`, `space_saver`, `high_quality`,
  `compatibility`) and every optimizer conversion enforces
  `verify_output=true`, `keep_original=false`, and only requires the verified
  output to be smaller than the source. Output is
  probed and packet-scanned before an atomic swap with rollback; failures keep
  the original file and record the error on the job. Manual enqueue (videos or
  series titles) works while auto-optimize is off; auto-enqueued jobs pause with
  the toggle while manual jobs continue. Classic UI: `optimizeFragment.html` +
  `video-optimize.js` (`Optimize Library` section). Admin API:
  `GET /api/video/manage/optimize`, `GET .../optimize/status`,
  `GET .../optimize/inventory`, and admin-only `POST .../optimize/config`,
  `POST .../optimize/enqueue`, `POST .../optimize/cancel`.
- **Management:** Collections, playback queues, history, watchlists, progress
  rules, resume/watch state, video conversion jobs, episode splitting, and
  metadata verification/management views are exposed through the same REST and
  UI fragment endpoints as the Java application. Main-profile history clears
  cover all profiles; database resets also remove generated thumbnail and
  storyboard files and clear in-memory caches.

## IPTV, Xtream, sync, and platform features

- **IPTV:** M3U playlists, live channels/groups, XMLTV EPG import/export, and
  background stream status checks. Playlist import/refresh/delete and channel
  delete run in single SQLite transactions; live categories are cached for
  120 s with generation-based invalidation; XMLTV channel order emulates Java
  `HashSet` iteration.
- **Xtream:** category/stream/material generation, series/VOD/live/timeshift
  and catch-up URL handling, session lifecycle tracking, artwork endpoints, and
  private-source SSRF protections consistent with settings.
- **Sync and pairing:** Sync servers/exchange with gzip payloads and API-key
  authentication; QR pairing creates short-lived codes and redeemable sessions
  for TV clients.
- **Operations/UI support:** activity/audit/statistics APIs, system/GPU/FFmpeg
  discovery endpoints, settings and installation/import services, HTTPS
  certificate configuration, update-check endpoints, desktop browser/tray
  behavior on Windows, and headless-safe behavior on servers.

## External tools and providers

Core functionality depends on **FFmpeg/FFprobe** for media processing. The
following remain optional external integrations wrapped as subprocesses:

| Tool / provider | Purpose |
|---|---|
| FFmpeg / FFprobe | Probing, remux/transcode, HLS, thumbnails, storyboards, subtitle extraction/muxing, audio decode |
| Python Parakeet/NLLB sidecar | Optional AI subtitle generation and translation |
| Tesseract | PGS/DVD/DVB subtitle OCR |
| `yt-dlp`, `spotDL`, Node/Deno | Optional URL media downloads/imports |
| Java `keytool` | Optional self-signed HTTPS keystore generation |

Metadata providers (TMDb, OMDb, TVMaze, IntroDB, MusicBrainz, AcousticBrainz,
Deezer, TheAudioDB) are small async `reqwest` clients using rustls. Base URLs
and the update API URL can be overridden with environment variables for
offline/local verification; see the corresponding modules in
`crates/jmedia-server/src`.

## Configuration summary

| Variable | Default | Description |
|---|---|---|
| `JMEDIA_HOST` | `0.0.0.0` | Listen address |
| `JMEDIA_PORT` | `8080` | Listen port |
| `JMEDIA_HOME` | `~/.jmedia` | Data root for SQLite DBs, logs, artwork, caches, and user files |
| `JMEDIA_ASSETS_DIR` | compile-time crate `assets/` path | Directory containing templates, pages, static assets, scripts |
| `JMEDIA_LOG_MAX_FILES` | `30` | Rolling log retention count |
| `JMEDIA_LOCAL_NETWORK_CIDRS` | default LAN/loopback list | CIDRs eligible for non-`Secure` session cookies |
| `JMEDIA_HEADLESS`, `JMEDIA_DESKTOP_DISABLE` | unset | Explicitly disable desktop/tray/browser behavior on servers |

## Reliability, security, and testing

- External process wrappers use timeouts, cancellable Tokio task groups, and
  graceful cleanup; the single-instance lock prevents duplicate servers sharing
  one home.
- Logging uses `tracing` daily rolling files; error paths emit structured
  context and sensitive values (API keys, passwords, tokens, URL credentials)
  are masked.
- Input validation, SSRF protection for proxy/Xtream streams, path handling,
  admin authorization, and rate limiting are enforced in handlers and shared
  helpers.
- Unit tests cover pure core logic, database/repository helpers, parsers,
  streaming naming/policy rules, provider payload parsing, and server
  components. Run:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
```
