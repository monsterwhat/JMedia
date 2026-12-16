# JMedia → Rust Migration Plan

> **Status:** historical planning document. Production cutover to the Rust backend completed
> **2026-12-16** — see [`DEPLOYMENT.md`](DEPLOYMENT.md) for the live service layout, migration
> record, backups and rollback procedure.
> **Goal:** replace the Java (Quarkus) backend of JMedia with a Rust backend while keeping the
> browser UI, HTTP API, WebSocket protocols, database content and user-facing behaviour identical.
> **Date:** 2026-12-15
> **Source of truth for the current system:** `F:\Documents\GitHub\JMedia` (v1.53.6)

---

## 1. Scope and non-negotiables

| Requirement | Meaning for this project |
|---|---|
| **Same UI** | `src/main/resources/META-INF/resources/**` (125 JS files, 81 HTML, 16 CSS, wasm/HLS.js/JASSUB/video.js/OPlayer/htmx/Alpine) is served byte-for-byte unchanged. |
| **Same HTTP API** | Every existing route keeps its path, method, query/body shape, status codes, cookie names and JSON envelope. Existing clients (browser, Android app, Xtream TV clients, sync peers) must not need changes. |
| **Same WebSockets** | Music, Video, Import status and Log sockets keep their message formats. |
| **Same data** | Existing H2 databases are migrated once so users keep libraries, watch/play history, playlists, profiles, settings and accounts/password hashes. |
| **Same behaviour** | Naming rules (`SmartNamingService`), season layout folding, subtitle matching, transcoding/HLS logic, auth filter rules, rate limits — identical outcomes. |
| **Backend only** | No new UI features during the port; feature freeze on the Java backend except critical fixes. |

**Non-goal (for v1 of the port):** adding features, redesigning the schema, or changing the frontend build.

**Parity is functional, not structural.** The goal is the same observable behaviour — same UI, same
HTTP/WebSocket contract, same data, same media behaviour. The Rust implementation does **not** have to
mirror Java classes one-to-one: Java-only plumbing (CDI, Panache, Lombok, Quarkus helpers, platform
factory boilerplate) can be collapsed or replaced with crates, and any Java class whose job disappears
can be obviated as long as something else in Rust covers its behaviour and the contract fixtures &
integration tests still pass. See §18 for the explicit list of simplification candidates and the rule
for retiring a Java class.

---

## 2. Current-state inventory (measured from the repo & live server)

| Metric | Value |
|---|---|
| Java source files (main) | **321** (~**91,800 LOC**) across 20 packages |
| Java test files | **48** (unit tests) + 6 shell integration tests in `scripts/it/` |
| REST annotations | 554 `@Path`, 243 `@GET`, 239 `@POST`, 15 `@PUT`, 21 `@DELETE` |
| WebSocket classes | 6 (`API/WS`) |
| JPA entities | **42** (Music 9, Settings 9, Video 24) |
| Databases (H2, file mode) | `~/.jmedia/jmedia-settings` (~10 MB), `jmedia-music` (~1.3 GB), `jmedia-video` (~165 MB) |
| Static resources | 272 files, 12.5 MB — 125 `.js`, 81 `.html`, 16 `.css`, 3 `.wasm`, images, 7 `.sql` migrations |
| Qute templates | 61 HTML fragments using `{#...}` syntax (server-rendered HTMX fragments) |
| Largest services | `VideoMetadataService` 167 KB, `TranscodingService` 164 KB, `VideoService` 142 KB, `HlsService` 135 KB, `SmartNamingService` 103 KB, `VideoConversionService` 86 KB, `ThumbnailService` 83 KB, `SegmentCacheService` 72 KB |
| External binaries | **FFmpeg / FFprobe** (required), Python + Transformers/PyTorch (AI subtitles, optional), Tesseract (PGS OCR, optional), yt-dlp / spotDL + Node/Deno (URL import, optional) |
| Deployment | Single uber-jar `JMedia-runner.jar` (72 MB), systemd unit on Linux, CI builds via GitHub Actions and publishes GitHub Release; server auto-updater polls `/releases/latest` every 30 min |

### Java dependency surface (`pom.xml`)

Quarkus 3 (RESTEasy Reactive, Hibernate ORM with Panache, JDBC H2, Qute, Scheduler, WebSockets/Undertow, SmallRye Health, Fault Tolerance, Cache, Elytron security), Jackson (JSON + JSR-310), `jaudiotagger` (audio tags), `jbcrypt` (password hashing), `webp-imageio` (WebP), Lombok.

---

## 3. Target architecture (Rust)

```
┌────────────────────────────── Browser (unchanged) ──────────────────────────────┐
│  SPA (App.js, musicBar/, player/), HTMX fragments, video.js/HLS.js/JASSUB       │
└───────────────────────────────┬─────────────────────────────────────────────────┘
                 HTTP (JSON + HTML fragments) / WebSocket / Range / HLS
┌───────────────────────────────▼─────────────────────────────────────────────────┐
│                     jmedia-server  (single Rust binary, tokio)                  │
│  axum 0.8 router + tower-http middleware (compression, CORS, range, trace)      │
│  ├─ API layer        : same routes/serializers as today (serde + utoipa docs)   │
│  ├─ Domain services  : music, video, scanning, naming, metadata, subtitles      │
│  ├─ Media engine     : FFmpeg subprocesses (probe, transcode pipe, HLS, thumbs) │
│  ├─ Jobs/workers     : tokio tasks + bounded queues (scan, enrich, thumbs, AI)  │
│  ├─ Persistence      : sqlx + SQLite WAL (settings / music / video DBs)         │
│  ├─ Templates        : miniJinja rendering the existing HTMX fragments          │
│  └─ Static assets    : rust-embed (or on-disk) serving the existing resources   │
└───────────────┬───────────────────────────────┬─────────────────────────────────┘
        FFmpeg/FFprobe (child)          Optional sidecars (Phase 6)
        yt-dlp / spotDL / Tesseract      Parakeet + NLLB (in-process crates or Python)
```

### Core stack decisions

| Concern | Choice | Why |
|---|---|---|
| Async runtime / HTTP | **tokio + axum 0.8** (hyper/tower) | Tokio-team maintained, first-party WebSockets + SSE, `tower-http` gives compression/CORS/range/trace layers, dominant 2026 default. `actix-web 4.14` is the fallback if raw throughput ever matters (≤5% difference in JSON workloads). |
| Database | **SQLite in WAL mode via `sqlx` 0.9** (three files mirroring today's three DBs) | H2 has no Rust driver. SQLite keeps the "no external service, single-user home server" deployment model and file backup story. Postgres remains an option behind sqlx if multi-writer becomes necessary. |
| Templates (Qute → ?) | **miniJinja 2.x** | Jinja-like syntax maps cleanly onto Qute's `{#for}`/`{#if}`/`{#include}`; supports auto-escaping and custom filters. (Alternative: `askama` compile-time templates — faster, but a bigger rewrite and recompile per edit.) |
| Static assets | `rust-embed` (fallback: plain directory serving) | One binary deliverable; dev override from disk. |
| Serialization | `serde` + `serde_json` (+ `serde_with`) | Matches Jackson output; explicit `#[serde(rename_all = "camelCase")]` DTOs. |
| Logging | `tracing` + `tracing-subscriber` + `tracing-appender` (rolling 10 MB × 30, **not** rotating on boot) | Mirrors the behaviour just fixed in v1.53.4. |
| Auth | `tower-sessions` (opaque cookie `JMEDIA_SESSION`) + `argon2`/`bcrypt` for verifying existing `$2a$` jBCrypt hashes + `tower_governor` for login rate limits | No password reset needed on migration. |
| FFmpeg | **subprocess CLI** (`tokio::process::Command`, helper crate `ffmpeg-sidecar`) | Matches today's `TranscodingService`/`HlsService`/`FFmpegDiscoveryService` design 1:1 — same command lines, same behaviour, no libav linking pain. Consider `rsmpeg` only for in-process probing later. |
| Errors / config | `thiserror` / `anyhow`, `figment` or `config` + env | |
| API docs | `utoipa` + `utoipa-scalar`/`utoipa-swagger-ui` | Replaces `docs/api.md` drift; contract tests compare against today's responses. |
| Concurrency model | **fully async**: tokio tasks + bounded `mpsc` queues + `CancellationToken`; CPU/blocking work only in `spawn_blocking` or dedicated worker pools | No blocking call ever runs on a runtime worker thread (see "Fully asynchronous design" below). |

### Fully asynchronous design (no blocking on the async runtime)

The whole backend is **async end-to-end** on one Tokio multi-thread runtime. Nothing that waits on I/O
or CPU runs on a runtime worker thread without an explicit offload.

| Layer | Async rule |
|---|---|
| **Runtime** | One `#[tokio::main(flavor = "multi_thread")]`; worker threads default to `available_parallelism()`. `tokio::runtime::Handle` lives in `AppState`. No `block_on`, no `std::thread::sleep`, no `block_in_place` inside handlers. |
| **HTTP (axum)** | Every handler is `async fn`. Responses stream via `Body::from_stream` / `tower_http::services::ServeFile` (Range) — no buffering whole files, transcodes or HLS segments in memory. Client disconnect drops the handler future and cancels its work. |
| **Database** | `sqlx` async pools (one per DB file, `SqlitePoolOptions`), every query/transaction `.await`, transactions kept short. No synchronous `rusqlite`/Diesel on the server. *(sqlx runs SQLite on its own worker thread internally — that is the supported async path.)* |
| **Outbound HTTP** | One shared async `reqwest::Client` (keep-alive, timeouts, rustls); every provider call wrapped in `tokio::time::timeout` + a per-provider `Semaphore`. No `reqwest::blocking`. |
| **Subprocesses** | `tokio::process::Command` for ffmpeg / ffprobe / yt-dlp / spotDL / tesseract / python; stdout/stderr consumed with async `BufReader::lines()`; `kill_on_drop(true)` + `CancellationToken`; progress forwarded over `mpsc`/`broadcast`. Never `std::process::Command`. |
| **Filesystem** | `tokio::fs` for request paths and scans; `notify` watcher bridged into a Tokio channel. |
| **Templates / static** | miniJinja render (CPU) runs in `spawn_blocking` (templates are tiny, the pool is bounded); `rust-embed` asset reads are cheap and async-served. |
| **Sync primitives** | Only `tokio::sync` (`RwLock`, `Mutex`, `Notify`, `Semaphore`, `mpsc`, `broadcast`, `watch`, `oneshot`). A `std`/`parking_lot` lock is allowed only for fields never held across `.await` (caches, counters). Rule: **no lock across an `.await`.** |
| **Background workers** | Every queue is a Tokio task reading a **bounded** `mpsc` channel (backpressure): library scan, enrichment, thumbnails, storyboards, segment-cache cleanup, sync, stream checker, AI subtitle jobs. Shutdown = `CancellationToken` + `with_graceful_shutdown`, all tasks tracked in a `TaskTracker`/`JoinSet` and drained on SIGTERM. |
| **Concurrency limits** | Global `Semaphore` for media processes (replaces `MediaProcessLimiter` / `GpuScheduler` with the same caps), per-provider semaphores, `tower_governor` for login throttling; optional `ConcurrencyLimitLayer` on heavy endpoints. |
| **Caches** | `moka` async caches with per-key loading/coalescing (replaces Quarkus `@CacheResult`); `DashMap` only for short synchronous lookups; `EnrichmentNegativeCache` → `moka` with TTL. |
| **Realtime** | WebSockets (`axum::extract::ws`) and SSE are native async; `WebSocketManager` → `tokio::sync::broadcast` handling `Lagged` receivers; each connection gets a bounded outbound `mpsc` so a slow client can't stall a broadcast. |
| **Logging** | `tracing` + non-blocking rolling appender (`tracing-appender` writes on its own thread; 10 MB × 30, rotate-on-boot off). |

**CPU / blocking work is explicitly offloaded** (never inline in an `async fn`):

| Work | Where it runs |
|---|---|
| WebP/PNG encoding, resize, contact sheets, placeholder generation | `tokio::task::spawn_blocking` (and a `rayon` pool for batch image jobs), capped by a semaphore |
| Audio analysis (BPM/beats/spectral up to 38 KB of Java logic, bliss/beat-this) | Dedicated analysis worker threads consuming a bounded queue (keeps a core free for playback/API) |
| Parakeet transcription / NLLB translation (when moved in-process; or the Python sidecar) | Dedicated blocking worker (`spawn_blocking`), single-flight; job state in memory + broadcast progress |
| Hashing/large file copies, archive/unzip, metadata tag write-back | `spawn_blocking` |
| Directory walking for very large libraries | Async `tokio::fs::read_dir` with bounded concurrency, or `spawn_blocking` per directory chunk |
| Startup DB migrations | `spawn_blocking` before the listener binds |

**Guardrails that keep it fully async (enforced in CI):**

- `clippy.toml` → `disallowed-methods` for `std::fs::*`, `std::thread::sleep`, `std::process::Command::{output,status,spawn}`, `reqwest::blocking::*`, `futures::executor::block_on`, `std::net::TcpStream`, `std::sync::Mutex` in async modules; workspace lints: `clippy::disallowed_methods = "deny"`, `clippy::await_holding_lock = "deny"`, `clippy::unwrap_used = "warn"`.
- Review checklist: every `async fn` may only await; any blocking call must be inside `spawn_blocking` or a worker thread.
- `tokio-console` in debug builds: soak test (concurrent playback + HLS transcode + library scan + metadata enrichment) must show no stalled worker threads; `tokio::task::block_in_place` is banned.
- Concurrency tests use `#[tokio::test(flavor = "multi_thread")]`; every external call has a timeout so no task can hang forever.

### Why not port Java packages 1:1

Keep the **same module boundaries and names** (Service → service module, Resource → handler module) so
Java code stays readable as the reference oracle, but exploit Rust where it simplifies: shared
`AppState` instead of CDI, `sqlx` queries instead of Panache, channels/`tokio::spawn` instead of
CDI events/ManagedExecutor.

---

## 4. Open-source Rust projects to study or borrow from

These are real, public repositories found during research. **License caution:** JMedia is GPL-3.0.
Copying code from **MIT/Apache-2.0** projects is compatible. Copying from **AGPL-3.0** projects into a
GPL-3.0 codebase is not (AGPL adds network-use obligations) — read them for architecture/patterns and
re-implement, or keep them as separate optional tools. **GPL-3.0** projects are license-compatible.

### Media servers (architecture + scanner + streaming references)

| Project | License | What it is | What to borrow / study |
|---|---|---|---|
| [lostb1t/remux](https://github.com/lostb1t/remux) | AGPL-3.0 | Rust Jellyfin-compatible media server, workspace split (`remux-server`, `remux-desktop` tray app, `remux-sdks` with Stremio/IntroDB/TMDB clients) | Workspace layout, tray-wrapped server binary, axum route macros, TMDB/IntroDB client patterns, cover/backdrop handling |
| [mangoleaf/ferrofin](https://github.com/mangoleaf/ferrofin) | GPL-3.0 (compatible) | Drop-in Rust Jellyfin server, all 412 ops, live HLS transcoding with NVENC/VAAPI/QSV, M3U/XMLTV Live TV + DVR, scheduled tasks, trickplay/storyboards, metrics | **Best reference for HLS/transcoding pipeline, hardware-encoder selection, Live TV/EPG, scheduled tasks.** GPL-3.0 so code can be reused with attribution |
| [vibecook-dev/flux](https://github.com/vibecook-dev/flux) | MIT | Rust media server: in-process MKV/MP4 probes, filename parser, SQLite catalog, fMP4/CMAF HLS remux, text subs → WebVTT, PGS burn-in, HDR→SDR tone map | **MIT-licensed** in-process probing/HLS ideas, subtitle-to-WebVTT approach, watcher/rescan logic |
| [kromatv/kroma](https://github.com/kromatv/kroma) | AGPL-3.0 | Rust axum + SQLite single-binary media server, filename-based library scan → seasons, TMDB metadata | Single-binary deployment pattern, embedded web assets, filename parser fixtures |
| [menonones/rustyfin](https://github.com/mensonones/rustyfin) | MIT | Minimal axum+SQLite media server with Jellyfin API, range streaming, HLS, subtitles | Simple reference implementation (MIT) |
| [ontele/ontele](https://github.com/ontele/ontele) | — | Rust media server with HDHomeRun live TV, EPG grid, DVR, commercial detection | EPG grid + DVR concepts (matches JMedia's M3U/EPG/Xtream area) |
| [DoodzDev/Musonic](https://github.com/DoodzDev/Musonic) | PolyForm Noncommercial | Rust music server + admin console + web player, Subsonic API, real-time device sync, daily backups | Real-time multi-device sync design, library checks (missing/duplicates) |
| [tsirysndr/smolsonic](https://github.com/tsirysndr/smolsonic) | MIT | Tiny actix-web + sqlx + lofty music/video server with Subsonic + Jellyfin sidecar APIs | **MIT**: lofty scanning + cover fallback + stable IDs + SQLite FTS |
| [Deaftone/Deaftone](https://github.com/Deaftone/Deaftone) | GPL-3.0 | Axum + SeaORM music server | Axum+ORM structure for a music server |
| [vleerapp/juuz](https://github.com/vleerapp/juuz) | AGPL-3.0 | OpenSubsonic server in Rust: live SQLite watching, audio-based song identity, synced lyrics, pure-Rust Opus/MP3/AAC transcoding | Tag/identity patterns, FTS ideas |
| [InstaZDLL/waveflow-server](https://github.com/InstaZDLL/waveflow-server) | AGPL-3.0 | Single-binary Rust music server, SQLite catalogue, embedded web player, ReplayGain/loudness | Loudness/ReplayGain pipeline, single-file DB+key backup layout |

### Focused libraries (candidates for direct reuse)

| Need | Crate / repo | License | Notes |
|---|---|---|---|
| Audio tags read/write (replaces `jaudiotagger`) | [`lofty`](https://crates.io/crates/lofty) 0.26 | MIT/Apache-2.0 | MP3/FLAC/OGG/Opus/M4A/WAV/AIFF/APE tags, embedded cover art, write-back, ratings. Used by smolsonic, tagrex, Deaftone |
| Pure-Rust audio decode | [`symphonia`](https://crates.io/crates/symphonia) 0.6 | MPL-2.0 | Used for BPM/analysis without FFmpeg |
| Music analysis (BPM, key, spectral → playlists/DJ) | [`bliss-audio`](https://crates.io/crates/bliss-audio) 0.14, [`beat-this`](https://crates.io/crates/beat-this) 1.x | GPL-3.0 / MIT | bliss = loudness/tempo/key fingerprint; **beat-this** (MIT) is an ONNX beat/downbeat tracker with a pure-Rust `rten` runtime — strong candidate for DJ Mode beat alignment |
| Speech-to-text (replaces Python Parakeet) | [`parakeet-rs`](https://github.com/altunenes/parakeet-rs) (ONNX Runtime / burn), [`whisper-rs`](https://crates.io/crates/whisper-rs), [`whisper-candle`](https://crates.io/crates/whisper-candle) | MIT-ish (check each) | parakeet-rs runs the **same `parakeet-tdt-0.6b-v3` model** in-process (ONNX or burn/wgpu/metal); `whisper-rs` via whisper.cpp is the mature fallback |
| Translation (replaces NLLB Python) | `candle` + NLLB/M2M100 weights, or keep Python sidecar | — | **Note:** NLLB-200 weights are CC-BY-NC-4.0 (non-commercial). Keep the existing Python sidecar as the drop-in first step; evaluate a permissive translation model later |
| FFmpeg | `ffmpeg-sidecar` 2.x (MIT), `ffmpeg-next`, `rsmpeg` | MIT | Start with CLI subprocess (same behaviour); `ffmpeg-sidecar` for structured progress/parse |
| HLS / M3U8 | `m3u8-rs` / `hls` crate | MIT | Generate/parse playlists; ffmpeg does segmentation |
| Subtitles | [`subparse`](https://crates.io/crates/subparse) | MIT | Parse/modify SRT/ASS/SSA/VTT/SUB non-destructively |
| OCR (PGS subtitles) | [`leptess`](https://github.com/houqp/leptess), [`tesseract-rs`](https://github.com/cafercangundogdu/tesseract-rs), `ocrs` (pure Rust) | MIT | leptess links system Tesseract (same external dependency as today) |
| Images / thumbnails | `image`, `webp`, `fast_image_resize` | MIT/Apache | Replaces `webp-imageio` |
| Caches | `moka` (TinyLFU + TTL), `dashmap` | MIT/Apache | Song context cache, metadata caches, negative cache |
| Background jobs | `tokio` tasks + bounded `mpsc`; optional `apalis`, `tokio-cron-scheduler` | MIT | Scan queues, enrichment workers, sync schedule |
| Auth sessions | `tower-sessions`, `axum-login`, `argon2`, `bcrypt`, `jsonwebtoken` | MIT/Apache | Existing jBCrypt `$2a$` hashes verify with `bcrypt` |
| Rate limiting | `tower_governor` / `governor` | MIT | Login IP/username throttling |
| Static assets | `rust-embed` | MIT | |
| OpenAPI | `utoipa`, `utoipa-swagger-ui` | MIT/Apache | |
| Filesystem watch | `notify` | MIT/Apache | Optional live library watch (improvement over rescan-only) |
| XML (XMLTV/EPG) | `quick-xml` | MIT | |
| System / installers | `sysinfo`, `which`, `directories`, `self-replace`, `open`, `tray-icon` | MIT | Replaces `PlatformOperations` desktop/service pieces |

---

## 5. Database migration: H2 → SQLite

> H2 is a Java database. There is no production-ready H2 server compatible with a Rust client, so
> the plan is a **one-time export/convert + schema rewrite**, not a live bridge.

**Facts about today's data:** three H2 file DBs (Settings, Music, Video), Hibernate-generated schema
with 42 entities, plus 7 hand-written `db/migrate-*.sql` migrations and startup migrations in
`Services/SchemaMigrationService`, `DatabaseMigration`, `VideoFavoriteBackfill`, `BootReconciliation`.

**Steps:**

1. **Freeze the schema** — add a `SCRIPT` export (DDL + `INSERT`s) or query `INFORMATION_SCHEMA` on a
   copy of each H2 DB (`jmedia-settings/video/music.mv.db`). Produce `schema.sql` and per-table CSV/JSON
   dumps. Record row counts and a checksum per table.
2. **Translate types**: `BIGINT IDENTITY` → `INTEGER PRIMARY KEY AUTOINCREMENT`; `BOOLEAN`;
   `CLOB/VARCHAR(n)` → `TEXT`; `TIMESTAMP WITH TIME ZONE` → `TEXT` ISO-8601 UTC (or INTEGER epoch);
   `ENUM` → `TEXT CHECK(...)`; `DOUBLE PRECISION` → `REAL`; `BINARY` → `BLOB`.
3. **Fix identifiers & semantics**: unquoted H2 folds names to UPPER — SQLite is case-insensitive for
   column names but preserve the exact names used in queries; handle reserved words (`year`, `to`,
   `group`, `order` — `HTE_media_request` already tripped on `year`); `LIKE` is ASCII-case-insensitive
   by default in SQLite (matches H2's default for ASCII); add `PRAGMA foreign_keys=ON`; WAL mode;
   `busy_timeout`; one writer at a time (or separate `SqlitePool`s per DB file, exactly as today).
4. **Migrations**: port the 7 `db/migrate-*.sql` + Hibernate auto-migrations into `sqlx::migrate!`
   numbered SQL files; add a `schema_version` table matching today's migration-state table so the
   migration tool can also upgrade an existing DB dump.
5. **Importer**: a `jmedia-migrate` binary (or subcommand: `jmedia-server --import-h2 dump_dir`) that
   loads CSV/JSON into SQLite inside transactions, then verifies counts + checksums per table and
   prints a report.
6. **Keep the Java DB intact**: copy the H2 files first; never run the importer against the originals.
7. **Password hashes**: `users.password_hash` stays BCrypt; the Rust `bcrypt` crate verifies `$2a$`
   hashes so logins keep working without resetting passwords.
8. **Rollback**: keep the Java jar + original H2 files on the host during the shadow period; the Rust
   server uses new DB files (or a copied directory) until cutover is accepted.

**Risk note:** SQLite is single-writer. JMedia's current H2 setup is also single-process; with WAL and
short write transactions the expected workload (a home server with a few concurrent viewers) fits
comfortably. If multi-instance or heavy concurrent writes appear, `sqlx` lets the same queries run on
PostgreSQL.

---

## 6. Module-by-module migration map

Sizes: **S** ≤1 week, **M** 1–2 weeks, **L** 2–4 weeks, **XL** 4+ weeks (one experienced Rust dev).

The module names below are a **starting point**, not a structural requirement. Adjacent services can be
merged into one Rust module, split differently, or replaced by a crate wherever that produces the same
behaviour more simply (§18). Use the map to ensure every Java responsibility is covered — not to
recreate the Java package tree.

### 6.1 Platform / infrastructure

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| Quarkus bootstrap, `application.properties`, profiles | `main.rs`, `config.rs` (figment/env/TOML), `AppState` | S | Same property names read from env/`application.properties` style for familiarity |
| `Filters/JMediaAuthFilter`, `SessionService`, `AuthService`, `EnhancedAuthAPI`, `RateLimitService` | `middleware/auth.rs`, `services/session.rs`, `handlers/auth.rs`, `tower_governor` | M | Must reproduce: public endpoint list, `JMEDIA_SESSION` cookie, `Secure` cookie rule by `jmedia.local-network-cidrs`, bootstrap-password gate, 401 JSON vs 302 redirect, login throttling |
| `API/Rest/ApiResponse` envelope, `ApiException` mappers | `api/response.rs`, `error.rs` (`IntoResponse`) | S | Byte-compatible `{success,data,error}` shapes |
| `API/WS/*` (MusicSocket, VideoSocket, ImportStatusSocket, LogSocket, WebSocketManager, auth) | `ws/` modules on `axum::extract::ws` | M | Same JSON message types; `WebSocketManager` → `tokio::sync::broadcast` channels |
| Quarkus scheduler (`@Scheduled` sync, cache refresh, health bounces) | `tokio-cron-scheduler` or `tokio::time::interval` tasks | S–M | |
| `Services/Cache` (Quarkus cache), `EnrichmentNegativeCache` | `moka` | S | |
| Logging (SLF4J/logback, `jmedia.log` rotation) | `tracing` + `tracing-appender` | S | Keep the 10 MB × 30, size-only rotation |

### 6.2 Music

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| `SongService` (52 KB), `SongAPI`, `MusicUiApi` (86 KB), `MusicAdminApi`, `AlbumAPI`, `ArtworkAPI`, `GenreAPI`, `SongEnrichmentService`, `MusicEnrichmentService`, `SongEnrichmentBackfill`, `MusicGenreBackfillService` | `music/library.rs`, `music/metadata.rs`, `music/enrich.rs`, `handlers/music_*.rs` | L–XL | Scan → `lofty`; enrichment HTTP clients (`reqwest`); MusicBrainz/Deezer/TheAudioDB/AcousticBrainz clients |
| `AudioAnalysisService` (38 KB), `AnalysisWorker`, `MediaAnalysisService`, `DjScoring`, `DjTransitionService`, `DjEnrichmentService` | `music/analysis.rs` (bliss/beat-this), `music/dj.rs` | L | BPM, beat grid, spectral features; DJ scoring & 45 s clamp logic must match `scripts/dj-fade-check.mjs` gate |
| `PlaybackController` (84 KB), `PlaybackQueueController` (71 KB), `PlaybackPersistenceController`, `PlaybackQueue*` | `music/playback.rs`, `music/queue.rs`, `handlers/playback.rs` | XL | Largest behavioural surface: shuffle modes, smart shuffle, repeat, crossfade, queue persistence, profile isolation. Port tests first |
| `QueueAPI`, `MusicPlaylistApi`, `PlaylistService`, `ProfileMusicDataService` | `music/playlist.rs`, `handlers/playlist.rs` | M | |
| `SongService` metadata write-back (`MetadataWriteService` for video; music tags via jaudiotagger) | `lofty` tag writing | M | |

### 6.3 Video library

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| `VideoImportService` (45 KB), `VideoScanExecutor`, `SmartNamingService` (103 KB), `VideoTypeDetection`, `SiblingInference` | `video/scan.rs`, `video/naming.rs` | XL | Port every regex/pattern table and the 3 unit test files (`SmartNamingServiceTest`, `SiblingInferenceTest`, `SeasonEpisodeCountsTest`) as Rust tests before touching behaviour |
| `VideoMetadataService` (167 KB), `MetadataEnrichmentApi`, `VideoEnrichmentWorker`, `MetadataEnrichmentWorker`, `FreeMetadataService`, `EnhancedFreeMetadataService`, `TmdbCatalogService`, `IMDbApiService`, `IntroDbService`, `ImdbIdBackfillService` | `video/metadata.rs`, `metadata/{tmdb,omdb,tvmaze,introdb,imdb,musicbrainz}.rs` | XL | Provider JSON models + caches (`SeasonMetadataCache`); must preserve the 6-hour show cache and season cache semantics |
| `SeasonLayoutService`, `SeriesService`, `SeriesAPI`, `MetadataSeasonLengthProvider` | `video/season_layout.rs`, `series.rs` | M | The display-folding logic (absolute numbering, folded metadata, regrouped, specials ordering). Port existing tests first |
| `ThumbnailService` (83 KB), `ThumbnailQueueProcessor`, `ThumbnailJob`, `ArtworkService`, `VideoStoryboardService` | `media/thumbnails.rs`, `media/storyboards.rs` | L | `image` + `webp` + `fast_image_resize`; 10×10 storyboard grid via ffmpeg; width variants & ETag caching |
| `VideoService` (142 KB), `VideoQueryService`, `VideoUiApi` (134 KB), `VideoAPI` (78 KB), `VideoManagementApi` | `video/query.rs`, `handlers/video_*.rs` | XL | Largest endpoint group; HTMX fragments rendered through miniJinja |
| `CollectionService`, `CollectionApi`, `CollectionUiApi`, `CollectionPlaybackAPI`, `CollectionWatchProgressService` | `video/collections.rs` | M | |

### 6.4 Streaming / media engine

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| `TranscodingService` (164 KB), `VideoConversionService` (86 KB), `FFmpegDiscoveryService` (30 KB), `FFprobeAudioService`, `FFprobeSubtitleService`, `HwAccel` detection (`GpuDetectionService`, `GpuScheduler`, `HdrToneMapService`, `MediaProcessLimiter`, `ProcessReaper`) | `media/ffmpeg.rs`, `media/transcode.rs`, `media/hwaccel.rs`, `media/probe.rs`, `media/process_limiter.rs` | XL | Keep **subprocess** model; port exact command-line construction + unit tests (`TranscodingServiceTest`, `HlsServiceCommandTest`, `HlsServiceTest`, `HdrToneMapServiceTest`); `FragmentedMp4Seeker` (54 KB) port with its test |
| `HlsService` (135 KB), `SegmentCacheService` (72 KB), `VideoStreamResource` (102 KB), `HlsResource`, `StreamAPI`, `ProgressivePlaybackRegistry` | `media/hls.rs`, `media/segment_cache.rs`, `handlers/stream.rs` | XL | Range requests via `tower-http` `ServeFile`; session registry, segment cache, cleanup |
| `VideoPlaybackAPI`, `VideoQueueAPI`, `VideoController`, `PlaybackStateService`, `VideoHistoryService`, `PlaybackHistoryService`, `PlaybackHistoryFeedService` | `video/playback.rs`, `history.rs` | L | |

### 6.5 Subtitles & AI

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| `SubtitleAPI`, `SubtitleTrackService`, `SubtitlePreferenceEngine`, `EnhancedSubtitleMatcher`, `Detectors/SubtitleMatcher`, `SubtitleFormatConverter`, `SubtitleMuxService`, `FFprobeSubtitleService` | `subs/tracks.rs`, `subs/match.rs`, `subs/format.rs`, `subs/prefs.rs` | L | Sidecar matching rule (basename / `.tag`), embedded extraction, ASS/SRT/VTT conversion, per-profile preferences |
| `AiSubtitleApi`, `AiSubtitleJobService`, `ParakeetService` (45 KB), `parakeet_venv` + `run_parakeet.py` | Phase 1: keep Python sidecar + existing script; Phase 6: `parakeet-rs` (ONNX/burn) + candle translation | XL | Replacing Python is optional; in-process would drop the venv dependency. Keep the script refresh behaviour (v1.53.5/6 fix) if Linux sidecar remains |
| `PgsOcrService` (24 KB), `PgsSubtitleParser`, `TesseractDiscoveryService` | `subs/pgs.rs` + `leptess`/`tesseract-rs` | M | Same external Tesseract dependency |

### 6.6 IPTV / Xtream / EPG

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| `XtreamCodesAPI` (97 KB), `XtreamStreamAPI`, `XtreamCategoryAdminAPI` (32 KB), `M3uImportApi`, `M3uService`, `M3uParserService` (18 KB), `EpgService`, `EpgApi`, `XmlTvApi`, `CatchupService` (19 KB), `LiveChannelService`, `LivePlaybackRegistry`, `StreamCheckerService`, `StreamCheckExecutor` | `xtream/{api,m3u,epg,catchup,live}.rs` | XL | TV clients (BlueiPTV/TCL) depend on exact `/player_api.php`, `/get.php`, `/xmltv.php` shapes; port the M3U/catch-up/group tests (`M3uParser*Test`, `CatchupServiceTest`, `LiveGroupServiceTest`) |
| `MediaRequestResource`, `MediaRequest` | `handlers/media_request.rs` | S | |

### 6.7 Downloads / import / sync / admin

| Java today | Rust target | Size | Notes |
|---|---|---|---|
| `DownloadService` (50 KB), `ImportService` (27 KB), `ImportApi`, `ImportStatusSocket`, `InstallationService` (22 KB), `InstallationApi`, `SetupApi`, `UpdateService` | `import/*.rs`, `install/*.rs` | L | Still shells out to yt-dlp/spotDL; dependency detection/install command construction ported from `PlatformOperations` |
| `SyncService` (32 KB), `SyncExchangeService`, `SyncServerService`, `RemoteJMediaClient`, `SyncAPI`, `SyncExchangeAPI` | `sync/*.rs` | L | Key auth (`X-JMedia-Sync-Key`) only on `/api/sync/exchange` and `/api/sync/ping`; idempotency; 2-instance integration test `it-sync-exchange.sh` |
| `SettingsApi` (64 KB), `SettingsController` (95 KB), `ProfileAPI`, `UserManagementAPI`, `EnhancedAuthAPI`, `PairingAPI`, `ActivityAPI`, `StatsController`, `SystemAPI`, `StandardizationApi`, `NamingController`, `DesktopController`, `NavigationController` | `handlers/settings.rs`, `admin.rs`, `pairing.rs`, `pages.rs` | L | Settings JSON model is big (`Settings.java` 22 KB); double-entry: serde struct with `#[serde(default)]` |
| `VideoLinkResolver`, `VideoExternalAPI`, `ExternalVideoService`, `GenreSeedingService`, `GenreService` | `handlers/external.rs`, `genre.rs` | M | |

**Rough Rust code size:** ~45–65k LOC (Java is verbose; handler + serde structs are compact), plus
templated HTML unchanged.

---

## 7. Keeping the UI identical

1. **Static assets**: copy `src/main/resources/META-INF/resources` as-is into the Rust project's
   `assets/` (or serve from the same tree). No JS/CSS changes.
2. **Qute → miniJinja template port** (61 files in `src/main/resources/templates`):
   - Mechanical syntax map: `{#for x in list}` → `{% for x in list %}`, `{#if cond}` → `{% if cond %}`,
     `{#include file}` / `{#insert}` → `{% include "file" %}` / `{% block %}`, `{item.field}` →
     `{{ item.field }}`, `{#else}` → `{% else %}`, `{#let}` → `{% set %}`.
   - Qute escapes HTML by default; configure miniJinja autoescape for `.html`.
   - Build a script to flag remaining `{#` occurrences in CI so no template is missed.
   - Verify each fragment against golden HTML snapshots captured from the Java server.
3. **HTMX fragment routes**: unchanged paths/params; handlers return the same HTML partials.
4. **Response contract**: capture real responses from the Java server for every endpoint (happy path +
   error path) into `contract/fixtures/*.json` (normalize volatile fields: ids, timestamps, ETags).
   Rust handlers are tested against those fixtures. This is the primary anti-drift tool.
5. **Cookie/session compatibility**: `JMEDIA_SESSION` cookie, `HttpOnly`, `SameSite`, `Secure` rules
   from `jmedia.local-network-cidrs` (loopback + RFC1918 default).
6. **Compression**: Quarkus has `quarkus.http.enable-compression=true` → `tower-http` `CompressionLayer`.
7. **CORS**: same allowed origins/methods/headers list from `application.properties`.
8. **Errors**: keep JSON error strings where clients might match on them (e.g.
   `{"error":"Authentication required"}`, `PASSWORD_CHANGE_REQUIRED`).
9. **Xtream endpoints** live at the root (`/player_api.php`, `/get.php`, `/xmltv.php`), not under `/api`.

---

## 8. Phased roadmap

Estimates assume one experienced Rust developer with the Java source as reference; a pair or heavy AI
assistance compresses calendar time roughly proportionally.

| Phase | Deliverable | Key exit criteria | Est. |
|---|---|---|---|
| **0. Contract & harness** | Freeze scope; export H2 schemas/dumps; build Java "oracle" capture harness; scaffold Cargo workspace, CI (fmt/clippy/test), contract fixture format **and the async guardrails (`clippy.toml` disallowed-methods, `await_holding_lock = deny`)** | Every route listed; fixtures captured for auth + 1 sample per API group; importer round-trips H2 → SQLite locally; clippy async lints active from the first commit | 1–2 wks |
| **1. Rust skeleton** | axum server on :8080, config, tracing/log rotation, SQLite pools + sqlx migrations, session auth filter, rate limit, static asset serving, miniJinja template engine (`spawn_blocking` render), graceful shutdown, `/api/auth/*`, `/api/settings*` read | Admin login from existing DB hash works; `GET /` serves unchanged UI; health endpoint matches; auth integration test (`it-bootstrap`) passes; `tokio-console` shows no stalled workers under concurrent requests | 2–3 wks |
| **2. Music vertical slice** | Scan with `lofty`, songs/albums/artists/genres, streaming with Range, queue + playback state + persistence, playlists, history, Music WebSocket | Music library fully usable from the unchanged UI; `it-profiles`-style per-profile isolation test passes; scan of 10k tracks benchmarked | 4–6 wks |
| **3. Video library** | Scan + naming + season layout, series/movies, metadata providers, thumbnails/storyboards, collections, video queue/history, Video WebSocket | Library scans real `TV Shows/` + `Movies/`; naming/layout unit tests ported; UI browse + details fragments match golden HTML | 6–8 wks |
| **4. Streaming engine** | ffprobe, transcode/remux pipe, HLS sessions + segment cache, subtitles discovery/extraction/conversion/preferences, PGS OCR | `it-hls` passes with real ffmpeg; browser playback of MKV/HEVC/AV1 with subs matches Java; hardware encoder selection verified on host GPU | 5–7 wks |
| **5. IPTV / Xtream / EPG** | M3U import, Xtream endpoints, XMLTV/EPG, catch-up, live groups, stream checker | Xtream API contract fixtures pass; TV client smoke test; `M3uParser*` tests ported | 3–4 wks |
| **6. Extras** | AI subtitles (Parakeet/NLLB), DJ Mode/analysis, downloads/import, sync, pairing, admin/settings write, update/installers, desktop/tray, sync exchange | `dj-fade-check.mjs` passes; AI generate+translate verified via API; two-instance sync test passes | 4–6 wks |
| **7. Cutover** | Parity audit (route-by-route), performance & memory comparison, packaging (single binary, systemd unit, GitHub Release + server updater), backup/restore, docs | All integration tests green; existing H2 data migrated & verified; updater can ship the Rust binary; Java jar retired | 2–3 wks |

**Total:** roughly **6–9 months for one developer**, **3–4 months for a small team**, not counting the
optional in-process ML replacement (AI subtitles/translation), which can stay as the Python sidecar
indefinitely.

**Recommended order of attack inside each phase:** port the **unit tests first** (they encode the
behaviour), then the service, then the handlers + golden fixtures.

---

## 9. External integrations to re-implement (HTTP clients via `reqwest` + `serde`)

TMDb, OMDb, MusicBrainz, Deezer, TheAudioDB, AcousticBrainz, IMDbAPI, TVMaze, IntroDB, GitHub Releases
(update check), Hugging Face (model download). All are simple JSON REST lookups already wrapped by
service classes; port each into its own small module with its own cached client + negative cache, and
keep provider keys in the settings DB exactly as today. Logos/artwork download + WebP conversion moves
to `image`/`webp`.

---

## 10. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| **Subtle behaviour drift** (naming, season folding, subtitle matching, queue shuffle, auth filter) | High — users notice immediately | Golden contract fixtures + port existing 48 unit tests verbatim + keep Java jar running for comparison |
| **Qute templates behave differently under miniJinja** | High — UI fragments break | Snapshot each template's rendered HTML from Java; CI diff; check escaping/whitespace |
| **H2 → SQLite semantics** (collation, LIKE, dates, reserved words, single writer) | Medium | Schema translation checklist; importer verifies row counts + checksums; test long SQL queries; WAL + busy_timeout; keep Postgres as escape hatch |
| **Transcoding/HLS parity** (ffmpeg args, fragmented MP4 seeking, subtitle offsets) | High | Reuse exact ffmpeg command builders; port `FragmentedMp4Seeker` + tests; run `it-hls.sh` and real playback matrix |
| **Scope is huge** (92k LOC, 500+ routes) | High | Vertical slices, feature flag, shadow-run alongside Java, don't port untested/deprecated code (e.g., dead Xtream code paths) until a route is actually called |
| **Licensing contamination** | Medium | Only copy code from MIT/Apache/GPL-3.0 sources; treat AGPL projects as read-only references; keep GPL-3.0 headers and NOTICE/credits |
| **Single-developer context loss** | Medium | Repo `AGENTS.md` memory, module-per-Java-service mapping doc, contract fixtures as executable spec |
| **Accidental blocking in async code** (std fs, sync subprocess, lock across `.await`) | High — stalls the whole reactor, seen as playback/API freezes | Enforced by `clippy::disallowed_methods` + `clippy::await_holding_lock = "deny"` in CI; review checklist; `tokio-console` soak test in Phase 1 and before cutover; every external call has a timeout |
| **AI subtitle parity** | Low (optional) | Keep Python sidecar first; switch to parakeet-rs only after a side-by-side quality check. NLLB weights are non-commercial — check before redistribution |

---

## 11. Suggested repository layout

Either a new branch/folder in the same repo (`rust/` workspace, Java kept on `main` until cutover) or a
new repo `JMedia-rs` with the same release-workflow pattern:

```
jmedia-rs/
  Cargo.toml                 # [workspace]
  crates/
    jmedia-server/           # axum binary: main, config, state, routing, middleware
    jmedia-core/             # domain: models, naming, season layout, settings
    jmedia-db/               # sqlx pools, migrations, repositories, importer
    jmedia-media/            # ffmpeg/ffprobe, transcode, hls, segment cache, thumbs
    jmedia-music/            # scan, tags (lofty), analysis, dj, queue
    jmedia-video/            # scan, metadata providers, subtitles, collections
    jmedia-xtream/           # m3u, epg, xtream, catchup, live
    jmedia-sync/             # cross-server sync
    jmedia-templates/        # miniJinja templates + static assets (rust-embed)
    jmedia-cli/              # migrate-h2, admin utilities
  tests/contract/            # golden JSON/HTML fixtures captured from Java
  scripts/                   # ported scripts/it/*.sh against the Rust binary
```

---

## 12. Immediate next steps (first two weeks)

1. **Create the workspace + CI** (cargo fmt, clippy `-D warnings`, `cargo test`, cross-build for Linux
   x86_64 debug/release) — mirrors current `Build` workflow. Add `clippy.toml` with the async
   guardrails (`disallowed-methods` for `std::fs`, `std::thread::sleep`, `std::process::Command`,
   `reqwest::blocking`, `block_on`; `await_holding_lock = "deny"`) so no blocking code can merge.
2. **Snapshot the contract**: script that logs into the running Java server and dumps normalized
   responses for a representative endpoint from every section of `docs/api.md` (auth, music, video,
   subtitles, collections, hls, xtream, settings, users, profiles, import, setup, update) plus every
   WebSocket handshake and message type.
3. **Export H2 schemas** from a copy of `~/.jmedia/jmedia-{settings,music,video}.mv.db` and write the
   SQLite schema + importer skeleton; round-trip counts.
4. **Port the pure-logic units first** (no I/O): `SmartNamingService` patterns, `SeasonLayoutService`
   folding, `SubtitleMatcher`, `FragmentedMp4Seeker`, `EpisodeSplitPlanner` — each alongside its Java
   test as a Rust test.
5. **Spike the media path** on a throwaway binary: ffprobe → transcode pipe → fragmented MP4 seek →
   HLS playlist, validated against a real MKV (e.g. an AV1/HEVC episode) and the existing HLS test.
6. **Decide the deployment contract**: keep the same updater (GitHub Release asset name must stay
   `JMedia-runner.jar` unless the server updater is changed in the same release) or publish a new
   Rust binary asset + update `update-jmedia.sh` once.

---

## 13. License and attribution

- JMedia is **GPL-3.0**. The Rust port must remain GPL-3.0, keep copyright notices, and preserve the
  `GPL-3.0.txt`.
- Compatible sources to reuse directly: MIT, Apache-2.0, BSD, MPL-2.0 (file-level), GPL-3.0.
- **Do not copy code** from AGPL-3.0 projects (`remux`, `kroma`, `juuz`, `waveflow-server`) into
  JMedia unless you are prepared to license the combined work under AGPL-3.0; use them as architecture
  references only.
- `bliss-audio` is GPL-3.0 (compatible). `symphonia` is MPL-2.0 (compatible for the files used).
- Model weights: NVIDIA Parakeet is CC-BY-4.0; **NLLB-200 is CC-BY-NC-4.0 (non-commercial)** — verify
  before shipping a redistributable binary that bundles NLLB.


---

## 14. Complete Java → Rust inventory (every source file accounted for)

**Why this section exists:** it is a **traceability checklist**, so no Java behaviour is forgotten.
Every file under `src/main/java` must be accounted for here as one of: *ported* (behaviour implemented
in a Rust module, possibly merged/renamed), *replaced* (covered by a crate or merged Rust module),
*obviated* (the Java class only existed for Quarkus/CDI/Panache plumbing or is dead — behaviour
covered elsewhere, reason recorded), or *stays external* (§15). It is **not** a requirement to
recreate the Java class structure — see §18. Counts: **321 main Java files** — 52 REST resources + 1 REST
filter, 6 WebSocket classes, 7 filters/root API, 127 services (+ 7 Platform + 3 Thumbnail helper
classes), 15 controllers, 42 entities + 30 DTOs + 15 other model classes, 12 utils, 3 migrations, 1
detector, 5 exception types — plus **48 test files** and **272 resource files**.

Sizes: S ≤ 1 week, M 1–2 weeks, L 2–4 weeks, XL 4+ weeks.

### 14.1 REST resources (`src/main/java/API/Rest`, 52 resources)

| Java class (KB) | Base `@Path` | Rust handler module | Size |
|---|---|---|---|
| `ActivityAPI` (8) | `/api/admin/activity` | `handlers/admin/activity.rs` | S |
| `AiSubtitleApi` (13) | `/api/ai-subtitles` | `handlers/ai_subtitles.rs` | M |
| `AlbumAPI` (7) | `/api/music/albums` | `handlers/music/albums.rs` | S |
| `ArtworkAPI` (9) | `/art` | `handlers/artwork.rs` | S |
| `CollectionApi` (12) | `/api/collections` | `handlers/collections.rs` | M |
| `CollectionPlaybackAPI` (6) | `/api/collections` | `handlers/collections.rs` (playback routes) | S |
| `CollectionUiApi` (5) | `/api/video/ui` | `handlers/video_ui/collections.rs` | S |
| `EnhancedAuthAPI` (14) | `/api/auth` | `handlers/auth.rs` | M |
| `EpgApi` (3) | `/api/epg` | `handlers/epg.rs` | S |
| `GenreAPI` (6) | `/api/genres` | `handlers/genres.rs` | S |
| `GetPhpApi` (9) | `/get.php` (root) | `xtream/get_php.rs` | S |
| `HlsResource` (11) | `/api/hls` | `handlers/hls.rs` | M |
| `ImdbBackfillResource` (4) | `/api/video/backfill` | `handlers/video/backfill.rs` | S |
| `ImportApi` (18) | `/api/import` | `handlers/import.rs` | L |
| `InstallationApi` (10) | `/api/installation` | `handlers/installation.rs` | M |
| `M3uImportApi` (17) | `/api/video/m3u` | `handlers/iptv_m3u.rs` | M |
| `MediaRequestResource` (8) | `/api/library/requests` | `handlers/media_requests.rs` | S |
| `MetadataEnrichmentApi` (24) | `/api/metadata` | `handlers/metadata.rs` | L |
| `MusicAdminApi` (1) | `/api/music/admin` | `handlers/music/admin.rs` | S |
| `MusicPlaylistApi` (21) | `/api/music/playlists` | `handlers/music/playlists.rs` | M |
| `MusicUiApi` (86) | `/api/music/ui` | `handlers/music_ui.rs` | XL |
| `PairingAPI` (8) | `/api/pairing` | `handlers/pairing.rs` | M |
| `PlaybackAPI` (13) | `/api/music/playback` | `handlers/music/playback.rs` | M |
| `ProfileAPI` (11) | `/api/profiles` | `handlers/profiles.rs` | M |
| `QueueAPI` (16) | `/api/music` | `handlers/music/queue.rs` | M |
| `SeriesAPI` (9) | `/api/series` | `handlers/series.rs` | M |
| `SettingsApi` (64) | `/api/settings` | `handlers/settings.rs` | L |
| `SetupApi` (6) | `/api/setup` | `handlers/setup.rs` | S |
| `SongAPI` (14) | `/api/song` | `handlers/music/song.rs` | M |
| `StandardizationApi` (2) | `/api/standardize` | `handlers/standardize.rs` | S |
| `StatsController` (1) | `/api/admin/stats` | `handlers/admin/stats.rs` | S |
| `StreamAPI` (13) | `/api/music/stream` | `handlers/music/stream.rs` | M |
| `SubtitleAPI` (33) | `/api/video/subtitles` | `handlers/video/subtitles.rs` | L |
| `SyncAPI` (15) | `/api/sync` | `handlers/sync.rs` | M |
| `SyncExchangeAPI` (4) | `/api/sync` | `handlers/sync_exchange.rs` | S |
| `SystemAPI` (1) | `/api/system` | `handlers/system.rs` | S |
| `UpdateAPI` (2) | `/api/update` | `handlers/update.rs` | S |
| `UserManagementAPI` (10) | `/api/users` | `handlers/users.rs` | M |
| `VideoAPI` (78) | `/api/video` | `handlers/video.rs` | XL |
| `VideoCategoryApi` (4) | `/api/video/genres` | `handlers/video/genres.rs` | S |
| `VideoExternalAPI` (20) | `/api/video/external` | `handlers/video/external.rs` | M |
| `VideoLinkResolver` (16) | `/api/video/resolve` | `handlers/video/resolve.rs` | M |
| `VideoManagementApi` (60) | `/api/video/manage` | `handlers/video/manage.rs` | XL |
| `VideoPlaybackAPI` (34) | `/api/video/playback` | `handlers/video/playback.rs` | L |
| `VideoQueueAPI` (4) | `/api/video/queue` | `handlers/video/queue.rs` | S |
| `VideoStreamResource` (105) | `/api/video` | `handlers/video/stream.rs` | XL |
| `VideoUiApi` (134) | `/api/video/ui` | `handlers/video_ui.rs` | XL |
| `WasmAssetResource` (3) | `/wasm` | `handlers/wasm.rs` | S |
| `XmlTvApi` (8) | `/xmltv.php` (root) | `xtream/xmltv.rs` | S |
| `XtreamCategoryAdminAPI` (32) | `/api/admin/xtream-categories` | `handlers/admin/xtream_categories.rs` | L |
| `XtreamCodesAPI` (97) | `/player_api.php` (root) | `xtream/player_api.rs` | XL |
| `XtreamStreamAPI` (29) | `/` (root stream paths) | `xtream/stream.rs` | L |

`UiFragmentCacheFilter` (1 KB, `API/Rest`) is a filter — see §14.3.

### 14.2 WebSockets (`src/main/java/API/WS`, 6)

| Java class (KB) | Rust module | Protocol to keep |
|---|---|---|
| `MusicSocket` (9) | `ws/music.rs` | Music player state sync messages |
| `VideoSocket` (12) | `ws/video.rs` | Video session/queue/state messages + disconnect hooks (`VideoController.onClientDisconnect`) |
| `ImportStatusSocket` (7) | `ws/import.rs` | Import progress events |
| `WebSocketManager` (14) | `ws/manager.rs` (`broadcast` channels + per-connection `mpsc`) | Registry of sockets/sessions |
| `WebSocketAuthConfigurator` (1) | `ws/auth.rs` | Handshake auth from `JMEDIA_SESSION` cookie |
| `WebSocketAuthService` (2) | `ws/auth.rs` | Session validation for upgrade |

*(The Log WebSocket and SSE endpoints documented in `docs/api.md` are served from `SettingsApi`/`SystemAPI`/
`SettingsController`; they must be preserved too — verify against `docs/api.md` §WebSocket Endpoints.)*

### 14.3 Filters, API filter & API root (7)

| Java class (KB) | Role | Rust target | Size |
|---|---|---|---|
| `Filters/JMediaAuthFilter` (11) | Session cookie auth, public/streaming endpoint allow-lists, bootstrap-password gate, redirect vs 401 | `middleware/auth.rs` | M |
| `Filters/CsrfOriginFilter` (4) | CSRF origin check for state-changing requests | `middleware/csrf.rs` | S |
| `Filters/PlaylistAccessFilter` (5) | Playlist ownership/access checks | `middleware/playlist_access.rs` | S |
| `Filters/StaticAssetCacheFilter` (2) | Cache headers for static assets | `middleware/static_cache.rs` | S |
| `API/Filter/AuthGateFilter` (3) | Auth gate for page routes | `middleware/auth.rs` | S |
| `API/Filter/UserContextFilter` (2) | Resolve current user/profile into request context | `middleware/user_context.rs` | S |
| `API/ApiResponse` (1) | `{success,data,error}` envelope | `api/response.rs` | S |
| `API/Rest/UiFragmentCacheFilter` (1) | HTMX fragment cache headers | `middleware/ui_cache.rs` | S |

### 14.4 Services (`src/main/java/Services`, 127) + `Platform` (7) + `Thumbnail` (3)

| Java class (KB) | Role | Rust module | Size |
|---|---|---|---|
| `ActivitySnapshotService` (35) | Activity dashboard snapshots | `admin/activity.rs` | M |
| `AdminAuditService` (2) | Admin audit trail | `admin/audit.rs` | S |
| `AdminUserService` (5) | Admin user operations | `auth/users.rs` | S |
| `AiSubtitleJobService` (8) | In-memory AI subtitle job state | `ai/jobs.rs` | S |
| `AlbumArtService` (8) | Album art fetch/cache | `music/artwork.rs` | S |
| `AlbumLinkService` (6) | Album/artist link resolution | `music/library.rs` | S |
| `AnalysisWorker` (11) | Background audio-analysis queue worker | `music/analysis_worker.rs` | M |
| `AnnouncementService` (4) | Announcement banner | `admin/announcements.rs` | S |
| `ArtworkService` (8) | Artwork download/store | `media/artwork.rs` | S |
| `AudioAnalysisService` (38) | BPM, beats, spectral features (TarsosDSP today) | `music/analysis.rs` (`bliss-audio`, `beat-this`) | L |
| `AudioArtworkService` (11) | Embedded cover extraction/cache | `music/artwork.rs` | S |
| `AudioPreferenceEngine` (10) | Audio-track auto-selection | `video/audio_prefs.rs` | M |
| `AuthService` (2) | Credential check, admin check | `auth/service.rs` | S |
| `BootReconciliation` (2) | Startup data reconciliation | `db/reconcile.rs` | S |
| `BootstrapCredentials` (2) | One-time admin password | `auth/bootstrap.rs` | S |
| `CatchupService` (19) | IPTV catch-up/timeshift | `xtream/catchup.rs` | M |
| `CertificateService` (5) | TLS certificate handling | `platform/cert.rs` | S |
| `CollectionService` (18) | Collections CRUD/entries | `video/collections.rs` | M |
| `CollectionWatchProgressService` (3) | Per-collection progress | `video/collections.rs` | S |
| `DjEnrichmentService` (22) | DJ-mode feature enrichment | `music/dj_enrichment.rs` | M |
| `DjScoring` (7) | DJ mix scoring | `music/dj.rs` | S |
| `DjTransitionService` (24) | Beat-aligned crossfade planner | `music/dj.rs` | M |
| `DownloadService` (50) | URL downloads via yt-dlp/spotDL (external tools) | `import/download.rs` | L |
| `EnhancedFreeMetadataService` (35) | Metadata fallback chain | `video/metadata/*.rs` | L |
| `EnhancedSubtitleMatcher` (17) | Fuzzy subtitle matching | `subs/match.rs` | M |
| `EnrichmentNegativeCache` (5) | Retry-suppression cache | `metadata/cache.rs` (`moka`) | S |
| `EpgService` (8) | EPG storage/query | `xtream/epg.rs` | M |
| `EpisodeSplitPlanner` (9) | Multi-episode split planning | `video/episode_split.rs` | S |
| `EpisodeSplitService` (24) | Split execution via ffmpeg | `video/episode_split.rs` | M |
| `FFmpegDiscoveryService` (30) | Locate/validate ffmpeg/ffprobe, capabilities | `media/ffmpeg.rs` | M |
| `FFprobeAudioService` (9) | Audio stream probing | `media/probe.rs` | S |
| `FFprobeSubtitleService` (14) | Subtitle stream probing | `media/probe.rs` | S |
| `FreeMetadataService` (20) | Free metadata providers | `video/metadata/*.rs` | M |
| `GenreSeedingService` (18) | Seed genre tables | `video/genres.rs` | S |
| `GenreService` (0) | Genre lookups | `video/genres.rs` | S |
| `GpuDetectionService` (14) | Hardware encoder detection | `media/hwaccel.rs` | M |
| `GpuScheduler` (4) | Serialize GPU jobs | `media/hwaccel.rs` | S |
| `HdrToneMapService` (15) | HDR→SDR tone mapping | `media/hdr.rs` | M |
| `HlsService` (135) | HLS sessions, playlists, segments | `media/hls.rs` | XL |
| `IMDbApiService` (3) | IMDb API client | `metadata/imdb.rs` | S |
| `ImdbIdBackfillService` (17) | Backfill IMDb IDs | `video/metadata/backfill.rs` | M |
| `ImportService` (27) | Import job orchestration | `import/service.rs` | L |
| `InstallationService` (22) | Dependency detection/installation | `install/deps.rs` | L |
| `IntroDbService` (9) | Intro/outro timestamps | `metadata/introdb.rs` | S |
| `JsRuntimeResolver` (12) | Locate node/deno for yt-dlp | `import/js_runtime.rs` | S |
| `KeyframeIndexService` (7) | Keyframe index for seeks/storyboards | `media/keyframes.rs` | M |
| `ListeningPresenceService` (3) | Live listening presence | `music/presence.rs` | S |
| `LiveChannelService` (1) | Live channel helpers | `xtream/live.rs` | S |
| `LiveGroupService` (6) | Live group categorization | `xtream/live.rs` | S |
| `LivePlaybackRegistry` (7) | Active live playback registry | `xtream/live.rs` | M |
| `M3uParserService` (18) | M3U parser | `xtream/m3u.rs` | M |
| `M3uService` (9) | M3U playlist CRUD | `xtream/m3u.rs` | S |
| `MediaAnalysisService` (23) | Combined media analysis pipeline | `music/analysis.rs` | M |
| `MediaDirectoryService` (5) | Media directory config | `settings/dirs.rs` | S |
| `MediaProcessLimiter` (3) | Limit concurrent ffmpeg procs (`Semaphore`) | `media/limits.rs` | S |
| `MetadataEnrichmentWorker` (13) | Background metadata queue | `video/metadata_worker.rs` | M |
| `MetadataOrganizerService` (13) | Metadata organization/backfill helpers | `video/metadata.rs` | M |
| `MetadataSeasonLengthProvider` (7) | Season lengths from metadata | `video/season_layout.rs` | S |
| `MetadataService` (18) | Audio tag read/write (`jaudiotagger`) | `music/tags.rs` (`lofty`) | M |
| `MetadataWriteService` (15) | Metadata write-back | `music/tags.rs` / `video/metadata_write.rs` | M |
| `MusicEnrichmentService` (33) | MusicBrainz/Deezer/TheAudioDB/AcousticBrainz enrichment | `music/enrich.rs` | L |
| `MusicGenreBackfillService` (7) | Backfill music genres | `music/genres.rs` | S |
| `MusicTranscodeService` (8) | Music transcoding (ffmpeg) | `media/audio_transcode.rs` | M |
| `NetworkStatsService` (4) | Network stats | `admin/system.rs` | S |
| `OrphanProcessReaper` (8) | Reap orphan ffmpeg/parakeet children | `media/process_reaper.rs` | S |
| `PairingService` (10) | QR device pairing | `auth/pairing.rs` | M |
| `ParakeetService` (45) | AI subtitle transcription/translation driver (Python sidecar) | `ai/parakeet.rs` | L |
| `PgsOcrService` (24) | PGS OCR via Tesseract | `subs/pgs_ocr.rs` | M |
| `PgsSubtitleParser` (14) | PGS bitmap parsing | `subs/pgs.rs` | M |
| `PlaybackHistoryFeedService` (7) | History feed queries | `music/history.rs` | S |
| `PlaybackHistoryService` (7) | Playback history writes | `music/history.rs` | S |
| `PlaybackStateService` (11) | Per-profile playback state | `music/playback_state.rs` | M |
| `PlayerFailureService` (14) | Player failure telemetry (`player-failures.jsonl`) | `diagnostics/player_failures.rs` | S |
| `PlaylistService` (22) | Playlist CRUD/items | `music/playlists.rs` | M |
| `ProfileMusicDataService` (3) | Per-profile music cleanup | `music/profile_data.rs` | S |
| `ProfileService` (4) | Profiles CRUD | `profiles.rs` | S |
| `ProfileSessionStateService` (4) | Per-profile session UI state | `profiles.rs` | S |
| `ProgressivePlaybackRegistry` (7) | Progressive stream session registry | `media/streams.rs` | M |
| `RateLimitService` (5) | Login rate limiting (`governor`) | `auth/rate_limit.rs` | S |
| `RemoteJMediaClient` (6) | HTTP client for sync peers | `sync/client.rs` | S |
| `RenameQueueProcessor` (5) | Queued rename jobs | `video/rename_queue.rs` | S |
| `SchemaMigrationService` (4) | App-level schema migrations | `db/migrate.rs` | S |
| `SeasonLayoutService` (13) | Display season folding/re-mapping | `video/season_layout.rs` | M |
| `SeasonLengthProvider` (1) | Season-length SPI | `video/season_layout.rs` | S |
| `SeasonMetadataWorker` (1) | Season cache refresh | `video/metadata_worker.rs` | S |
| `SegmentCacheService` (72) | HLS segment cache & cleanup | `media/segment_cache.rs` | XL |
| `SeriesService` (10) | Series queries | `video/series.rs` | M |
| `SessionService` (5) | Session create/validate | `auth/sessions.rs` | S |
| `SettingsService` (10) | Settings read/write | `settings.rs` | M |
| `SingleInstanceGuard` (11) | Single-instance lock (desktop) | `platform/instance.rs` | S |
| `SmartNamingService` (103) | Filename/path → show/season/episode parsing | `video/naming.rs` | XL |
| `SongEnrichmentBackfill` (1) | Enrichment backfill trigger | `music/enrich.rs` | S |
| `SongEnrichmentService` (16) | Song enrichment | `music/enrich.rs` | M |
| `SongService` (52) | Song library scan/query | `music/library.rs` | L |
| `StreamCheckerService` (9) | IPTV stream health checks | `xtream/checker.rs` | M |
| `StreamCheckExecutor` (2) | Checker runner | `xtream/checker.rs` | S |
| `SubtitleFormatConverter` (20) | SRT/ASS/VTT conversion + offsets | `subs/format.rs` | M |
| `SubtitleMuxService` (13) | Subtitle extraction/mux helpers | `subs/mux.rs` | M |
| `SubtitlePreferenceEngine` (8) | Auto subtitle selection | `subs/prefs.rs` | M |
| `SubtitleTrackService` (14) | Subtitle track CRUD/discovery | `subs/tracks.rs` | M |
| `SyncExchangeService` (12) | Sync payload exchange | `sync/exchange.rs` | M |
| `SyncServerService` (2) | Sync peer config | `sync/server.rs` | S |
| `SyncService` (32) | Sync orchestration/diff/schedule | `sync/service.rs` | L |
| `SystemInfoService` (6) | Host system info/stats | `admin/system.rs` | S |
| `TesseractDiscoveryService` (4) | Locate Tesseract | `subs/ocr_deps.rs` | S |
| `ThumbnailService` (83) | Thumbnails, variants, ETag cache | `media/thumbnails.rs` | XL |
| `TmdbCatalogService` (19) | TMDb show/season cache | `metadata/tmdb.rs` | M |
| `TranscodingService` (164) | Transcode command building/execution | `media/transcode.rs` | XL |
| `UnifiedVideoEntityCreationService` (16) | Create video/series entities during scan | `video/import.rs` | M |
| `UpdateService` (10) | GitHub release check | `update.rs` | S |
| `UserInteractionService` (7) | Favorites/watchlist toggles | `video/interactions.rs` | S |
| `UserService` (5) | User CRUD | `auth/users.rs` | S |
| `VideoConversionService` (86) | Background MP4 conversion pipeline | `media/convert.rs` | XL |
| `VideoDurationRepairService` (5) | Repair missing durations | `video/repair.rs` | S |
| `VideoEnrichmentWorker` (24) | Video enrichment queue worker | `video/enrichment_worker.rs` | L |
| `VideoHistoryService` (8) | Watch history | `video/history.rs` | S |
| `VideoImportService` (45) | Video import/scan pipeline | `video/import.rs` | XL |
| `VideoMetadataService` (167) | TMDb/OMDb/TVMaze/IntroDB matching & caches | `video/metadata.rs` + `metadata/*.rs` | XL |
| `VideoQueryService` (21) | Video list/filter queries | `video/query.rs` | M |
| `VideoScanExecutor` (2) | Scan task wiring | `video/scan.rs` | S |
| `VideoService` (142) | Core video CRUD/queries | `video/service.rs` | XL |
| `VideoStateService` (12) | Per-profile watch state | `video/state.rs` | M |
| `VideoStoryboardService` (17) | 10×10 storyboard grids | `media/storyboards.rs` | M |
| `VideoSuggestionService` (1) | Video suggestions | `video/suggestions.rs` | S |
| `VideoTypeDetection` (3) | Movie vs episode detection | `video/naming.rs` | S |
| `XtreamSessionService` (11) | Xtream login/session | `xtream/auth.rs` | M |
| `Platform/PlatformOperations` + `WindowsPlatformOperations`, `LinuxPlatformOperations`, `MacOSPlatformOperations`, `PlatformOperationsFactory` | OS install/paths/service/parakeet-python resolution | `platform/{mod,windows,linux,macos}.rs` | L |
| `Platform/InstallerGuidance` (2) | Installer hints/messages | `install/guidance.rs` | S |
| `Platform/RemoteScriptPolicy` (2) | Policy for remote scripts | `platform/script_policy.rs` | S |
| `Thumbnail/ThumbnailJob`, `ThumbnailProcessingStatus`, `ThumbnailQueueProcessor` | Thumbnail queue types + processor | `media/thumbnails.rs` | M |

### 14.5 Controllers (`src/main/java/Controllers`, 15) — page & legacy form routes

| Java class (KB) | Role | Rust target | Size |
|---|---|---|---|
| `AuthController` (12) | Login/logout pages | `pages/auth.rs` | S |
| `ChangePasswordController` (8) | Change-password page/flow | `pages/change_password.rs` | S |
| `DesktopController` (7) | Desktop/tray-shell actions | `platform/desktop.rs` | S |
| `ImportController` (5) | Import page | `pages/import.rs` | S |
| `InstallationController` (3) | Installation page | `pages/installation.rs` | S |
| `NamingController` (6) | Naming settings/rules UI | `pages/naming.rs` | S |
| `NavigationController` (6) | Serves SPA pages / template routing | `pages/navigation.rs` | S |
| `PlaybackController` (84) | Music UI playback HTMX/form endpoints | `handlers/music_ui/playback.rs` | XL |
| `PlaybackPersistenceController` (1) | State persistence calls | `handlers/music_ui/playback.rs` | S |
| `PlaybackQueueController` (71) | Queue manipulation UI endpoints | `handlers/music_ui/queue.rs` | XL |
| `SettingsController` (95) | Settings page & HTMX forms | `handlers/settings_ui.rs` | XL |
| `SetupController` (3) | Setup wizard pages | `pages/setup.rs` | S |
| `VideoController` (20) | Video page + WebSocket disconnect hooks | `pages/video.rs` | M |
| `VideoPersistenceController` (1) | Video state persistence | `handlers/video_ui.rs` | S |
| `VideoQueueController` (6) | Video queue UI endpoints | `handlers/video_ui/queue.rs` | S |

### 14.6 Models (`src/main/java/Models`)

**Entities (42, one table each):**
`Music`: Album, Artist, PlaybackHistory, PlaybackState, Playlist, Song, SongAnalysis, SongEnrichment, SongGenre.
`Settings`: MediaDirectory, PairingClaim, Profile, Session, Settings, SyncLog, SyncServer, User, XtreamSession.
`Video`: AudioTrack, CollectionEntry, CollectionWatchProgress, EpgEntry, ExternalVideo, Genre, LiveChannel, LiveGroupCategory, M3uPlaylist, MediaCollection, MediaFile, MediaRequest, ProfileSessionState, ScanState, SeasonMetadataCache, Series, SubtitleTrack, UserPerVideoSubtitlePreference, UserSubtitlePreferences, Video, VideoGenre, VideoHistory, VideoState, VideoSuggestion.
→ SQLite tables via `sqlx::migrate!`; Rust structs in `jmedia-db::models` with identical column names (so the H2 importer and any external tooling keep working).

**DTOs (30):** AudioTrackDTO, CollectionEntryDTO, ContinueWatchingDTO, DjSettingsDTO, EpisodeRenameDTO, ImportInstallationStatus, ImportSettingsDTO, LocalSubtitleFile, M3uImportRequest, M3uImportResponse, PaginatedMovieResponse, PlaybackNextRequest, QueueSongView, SeasonGroup, SeriesGroup, SimpleEpisodeDTO, SubtitleTrackDTO, SyncCollectionData, SyncExchangeRequest, SyncExchangeResponse, SyncSongData, SyncSubtitleData, SyncVideoData, TextPlaylistRequest, TextPlaylistResponse, TvShowDTO, VerificationField, VerificationPreview, VideoItem, VideoMetadataDTO → `jmedia-core::dto` / handler `serde` structs with `camelCase` renames; every field name must match Jackson output (contract fixtures check this).

**Other models (15):** `Models/ExistingVideo`, `Models/GitHubRelease`, `Models/Video/…` non-entity types covered above, `Models/Music/SongLinks`, `Models/Music/SongListItem`, `Models/Xtream/*` (NumericCategoryIdsSerializer, XtreamCategory, XtreamIds, XtreamLoginResponse, XtreamSeries, XtreamVodStream) → `xtream/dto.rs`, `music/dto.rs`, `update.rs`.

### 14.7 Utils, Migrations, Detectors, exceptions

| Java class (KB) | Role | Rust target |
|---|---|---|
| `Utils/FragmentedMp4Seeker` (54) | Byte-level fMP4 seeking for progressive playback | `media/fmp4_seeker.rs` — port 1:1 + `FragmentedMp4SeekerTest` |
| `Utils/GenreFamilies` (8) | Genre family grouping | `video/genres.rs` |
| `Utils/GenreNormalizer` (10) | Genre name normalization | `video/genres.rs` + `GenreNormalizerTest` |
| `Utils/GzipJsonConverter` (4) | Gzip JSON serialization (sync exchange?) | `api/gzip_json.rs` |
| `Utils/IpResolutionUtils` (4) | Client IP from proxies/headers | `net/client_ip.rs` |
| `Utils/MediaPathResolver` (5) | Resolve media-relative paths | `media/paths.rs` |
| `Utils/OSDetector` / `OSType` (1/0) | OS detection | compile-time `cfg!` / `platform` |
| `Utils/PanacheIdentityProvider` (2) | Hibernate identity helper | drop (sqlx handles ids) |
| `Utils/PoolSizeResolver` (2) | Worker pool sizing | `config.rs` (`available_parallelism`) |
| `Utils/SongAnalysisTagCodec` (9) | Encode/decode analysis into tags | `music/analysis_tags.rs` |
| `Utils/VersionComparator` (3) | SemVer compare for updater | `update.rs` (`semver` crate or port) |
| `Migrations/DatabaseMigration` (8) | Startup DB migrations (video) | `db/migrations.rs` (sqlx migrate) |
| `Migrations/MusicPlaybackStateMigration` (4) | Music playback-state migration | `db/migrations.rs` |
| `Migrations/VideoFavoriteBackfill` (2) | Backfill favorite flag | `db/migrations.rs` |
| `Detectors/SubtitleMatcher` (3) | Sidecar subtitle basename/tag matching | `subs/match.rs` |
| `com/playdeca/jmedia/service/ApiException` + 4 subclasses (5 files) | Typed API client errors (rate limit/timeout/parse/unavailable) | `metadata/errors.rs` (`thiserror`) |

### 14.8 Tests to port (48 files → Rust `#[test]` / `#[tokio::test]`)

`AbsoluteBackfillTest`, `AbsoluteOverrideTest`, `BootstrapCredentialsTest`, `CatchupServiceTest`, `DjQueueAdvanceTest`, `DjScoringKeyTest`, `DjScoringTest`, `DjTransitionEntryClampTest`, `DjTransitionFadePolicyTest`, `DjTransitionStrictnessTest`, `EnrichmentNegativeCacheTest`, `EpisodeSplitPlannerTest`, `FragmentedMp4SeekerTest`, `GenreNormalizerTest`, `HdrToneMapServiceTest`, `HlsServiceCommandTest`, `HlsServiceSessionCleanupTest`, `HlsServiceTest`, `InstallerGuidanceTest`, `IntroDbServiceTest`, `LiveChannelGroupsTest`, `LiveGroupServiceTest`, `M3uParserCatchupTest`, `M3uParserExtgrpTest`, `M3uParserGroupsTest`, `M3uParserRadioTest`, `PanacheQueryBindingTest` (→ SQL binding tests), `PlaybackControllerDjFallbackTest`, `PlaybackDataHlsFlagTest`, `PlaybackQueueControllerAdvanceTest`, `PlaybackQueueControllerGenreTest`, `PlaybackQueueControllerSmartPickTest`, `PlaybackStateSerializationTest`, `PlayerFailureServiceTest`, `ProviderHintTest`, `RemoteScriptPolicyTest`, `SeasonEpisodeCountsTest`, `SiblingInferenceTest`, `SmartNamingServiceTest`, `TranscodingServiceTest`, `UserPasswordStorageTest`, `VideoControllerCommandsTest`, `VideoConversionSafetyTest`, `VideoProgressRulesTest`, `VideoStreamMimeTypeTest`, `VideoUiApiEpisodeNumberingTest`, `XtreamIdsTest`, `XtreamStreamHlsPreferenceTest`.

**Rule:** each ported test keeps the original name + scenarios; Phase 7 cannot pass with any unported test.

### 14.9 Resources (`src/main/resources`, 272 files)

| Group | Files | Handling |
|---|---|---|
| Qute templates (`templates/**/*.html`, `pages/*.html`) | 61 + 3 pages + 5 views | Convert to miniJinja (§7); `views/` retired → 404 as today |
| Static SPA/JS/CSS/libs (`META-INF/resources/**`) | 125 JS, 16 CSS, images, wasm, maps | Served unchanged via `rust-embed` |
| `db/migrate-*.sql` (7) | 7 | Ported into `sqlx` migrations |
| `scripts/run_parakeet.py` | 1 | Stays external (or replaced in Phase 6 by `parakeet-rs`) |
| `application.properties` | 1 | Mapped to Rust config (`config.rs`), same keys where sensible |

---

## 15. What stays external (Java calls them; Rust keeps calling them the same way)

These are **not** reimplemented. The Rust services only replace the Java wrappers around them, using
`tokio::process::Command` (async) with the same arguments and the same discovery logic.

| External tool | Used by (Java class) | Rust wrapper | Notes |
|---|---|---|---|
| **FFmpeg / FFprobe** | `FFmpegDiscoveryService`, `TranscodingService`, `HlsService`, `VideoConversionService`, `ThumbnailService`, `VideoStoryboardService`, `AudioAnalysisService`, `FFprobe*Service`, `HdrToneMapService`, `KeyframeIndexService`, `PgsOcrService` (frame extraction), `SubtitleMuxService` | `jmedia-media::ffmpeg` / `probe` | Exact command builders ported; ffmpeg still discovered on PATH / platform paths; hardware encoders detected as today |
| **Python venv for AI subtitles** (`~/.jmedia/parakeet_venv`, `run_parakeet.py`, Parakeet TDT, NLLB) | `ParakeetService`, `AiSubtitleJobService`, `InstallationService` | `ai/parakeet.rs` shelling to python (Phase 1) | Keep script-refresh logic from v1.53.5/6. Optional Phase 6: `parakeet-rs` + candle |
| **Tesseract / Leptonica** | `PgsOcrService`, `TesseractDiscoveryService` | `subs/pgs_ocr.rs` (`leptess` or CLI) | Same external install; CLI is simplest for parity |
| **yt-dlp** | `DownloadService`, `ImportService`, `InstallationService` | `import/download.rs` | Same args, progress parsing |
| **spotDL** | `DownloadService`, `ImportService` | `import/download.rs` | Same |
| **Node.js / Deno** (JS runtime for yt-dlp) | `JsRuntimeResolver`, `InstallationService` | `import/js_runtime.rs` | Discovery only |
| **GitHub Releases + server updater script** | `UpdateService`, `systemd jmedia-updater` / `update-jmedia.sh` | `update.rs` | Updater downloads `JMedia-runner.jar` from latest release tag — keep asset name or update script in the same release (§12.6) |

Not in Java but part of the deployment and also untouched: systemd units (`jmedia.service`,
`jmedia-healthcheck`, `jmedia-updater`), `start.sh`, nginx, the SQL backups (`backup-music.sh`), CI
workflows, and the GitHub Release publishing flow.

---

## 16. Completeness gate & definition of done

A Java class is only **accounted for** when one of these is true: **(a)** a Rust module (or crate) now
owns its behaviour (`// port-of: <JavaClass[,JavaClass…]>` marker in the Rust module header — one Rust
module may list many Java classes), **(b)** it is explicitly **obviated** in §18 / the inventory with a
reason (Quarkus/CDI/Panache plumbing, unused/dead code, behaviour folded into another module), or
**(c)** it is listed in §15 as an external-tool wrapper. Whatever the route, the *observable behaviour*
must still be covered: routes/DTOs match the contract fixtures, the ported unit tests (if any) pass,
and the Rust server is exercised against a real library.

Enforce with a small script (`scripts/check-inventory.sh`, run in CI):

1. List every file under `src/main/java/**/*.java`.
2. Extract the class names from §14 and the `// port-of:` markers from `crates/**/*.rs`.
3. Fail if any Java class is missing from the inventory, or if an inventory row has no matching Rust
   `// port-of:` reference and no recorded *obviated* reason in the inventory/§18 table.

**Definition of done for the whole port (Phase 7 exit):**
- All 321 main Java classes accounted for: behaviour implemented in Rust, obviated with a recorded
  reason (behaviour covered elsewhere), or an external-tool wrapper from §15.
- No Java-only behaviour was silently dropped: every route, WebSocket message, background job and
  external-tool invocation from §14 has a Rust equivalent or an explicit "obviated" entry.
- All 48 ported unit tests green; 6 `scripts/it/*.sh` integration scenarios pass against the Rust binary.
- Every route in `docs/api.md` has a golden contract fixture and passes against the Rust server.
- Real-library soak: scan + browse music/video, play MKV/MP4/AV1/HEVC with HLS + subtitles, Xtream
  endpoints from a TV client, AI subtitle generate + translate via API, two-instance sync — all on the
  Rust binary with the migrated H2→SQLite data.
- `tokio-console` soak shows no blocked worker threads; clippy async lints clean.
- Deployment: release asset published, updater installs it, existing data migrates with verified row
  counts/checksums, rollback to the Java jar documented.

---

## 17. Notes and assumptions

- Line/KB counts and route prefixes were read from the current `main` (v1.53.6). A few responsibilities
  in §14.4 are inferred from class names where the source was not read in full; confirm each while
  porting (the inventory gate forces a real look at every file).
- "Everything that is Java moves to Rust; external binaries stay external" is the working rule.
- The plan intentionally keeps the existing database **contents**, HTTP API and frontend unchanged;
  any cleanup (e.g. dropping Panache helpers, H2-specific SQL) happens inside the Rust modules without
  changing observable behaviour.

---

## 18. Where the Rust port may differ, simplify or obviate Java code

**Rule:** the contract is *behaviour*, not *structure*. Anything below is allowed if (1) the UI and
HTTP/WebSocket responses stay identical, (2) data in the migrated DB keeps working, and (3) the
existing unit tests + contract fixtures + integration tests still pass. Every obviated Java class gets
a one-line reason in the inventory.

### 18.1 Safe to collapse / replace (no behaviour lost)

| Java today | Why it exists | Rust approach |
|---|---|---|
| Quarkus CDI `@Inject`, `@ApplicationScoped`, `Instance<>`, `ManagedExecutor` | DI container | plain `AppState` struct + `Arc` handles; modules constructed in `main.rs` |
| Panache `PanacheEntity`, `PanacheIdentityProvider`, `find/list/count` helpers | Hibernate ergonomics | `sqlx` query functions per repository; ids from SQLite `last_insert_rowid()`/`RETURNING` |
| Lombok `@Data`/`@EqualsAndHashCode` | boilerplate | `#[derive(Serialize, Deserialize, Clone, Debug)]`; explicit impls only where needed |
| 42 entities + 30 DTOs as separate classes | JPA vs API split | keep separate `db` row structs and `api` DTOs only where the wire shape differs; otherwise one struct with `#[serde(rename_all = "camelCase", skip_serializing_if…)]` — JSON must stay identical |
| `PlatformOperationsFactory` + `Windows/Linux/MacOSPlatformOperations` | OS strategy pattern | `#[cfg(target_os)]` modules + a small `Platform` trait only for the few OS-specific calls (installers, parakeet python path, service/tray) |
| `OSDetector` / `OSType` | runtime OS checks | compile-time `cfg!` |
| `PoolSizeResolver` | worker-pool sizing | computed in `config.rs` from `available_parallelism()` |
| `ApiException` + 4 subclasses | checked exception hierarchy | one `thiserror` enum `MetadataError { RateLimited, Timeout, Parse, Unavailable, … }` |
| `Utils/GzipJsonConverter` | Quarkus gzip handling | `tower-http` `CompressionLayer` (verify gzip responses match) |
| `StaticAssetCacheFilter` + `UiFragmentCacheFilter` | two servlet filters | one `tower-http` middleware layer / per-route headers |
| `CertificateService` | Quarkus TLS keystore | TBD: TLS is terminated by nginx per README — verify it is unused and obviate, or keep via `rustls` if the app really serves HTTPS |
| `SingleInstanceGuard`, `DesktopController` | desktop/tray launcher | only needed if the tray/desktop mode is kept — can be a separate tiny `jmedia-desktop` crate or obviated if server-only deployment is the target |
| `SchemaMigrationService`, `DatabaseMigration`, `MusicPlaybackStateMigration`, `VideoFavoriteBackfill`, `BootReconciliation` | startup fix-ups spread over 5 classes | one `db::migrate::run()` (sqlx migrations + the few data backfills as idempotent SQL steps) |
| `MediaProcessLimiter`, `GpuScheduler`, `OrphanProcessReaper`, `ProcessReaper` bits | process bookkeeping | one `media::supervisor` (global `Semaphore` + GPU semaphore + `CancellationToken` tree); no orphan reaping needed if every child uses `kill_on_drop(true)` |
| `SeasonLengthProvider`, `MetadataSeasonLengthProvider`, `SeasonLayoutService` | SPI + impl + service | one `video::season_layout.rs` with pure functions (unit-testable without DB) |
| `ThumbnailJob`, `ThumbnailProcessingStatus`, `ThumbnailQueueProcessor`, `ThumbnailService` (83 KB) | 4 classes for one queue | one `media::thumbnails` module: job struct + worker task + pure functions |
| `GenreSeedingService`, `GenreService`, `GenreFamilies`, `GenreNormalizer`, `VideoCategoryApi` | 5 small genre files | one `video::genres` module + static lookup tables |
| `LiveChannelService`, `LiveGroupService`, `LivePlaybackRegistry` (1–7 KB each) | tiny helpers | one `xtream::live` module |
| `SyncServerService` + `SyncExchangeService` + `SyncService` + `RemoteJMediaClient` | 4 sync classes | one `sync` crate: `model`, `diff`, `client`, `service` |
| `ProfileMusicDataService`, `ProfileSessionStateService`, `ProfileService` | 3 profile helpers | one `profiles` module |
| `ActivitySnapshotService`, `NetworkStatsService`, `SystemInfoService` | admin stats | one `admin::stats` module using `sysinfo` |
| `EpisodeSplitPlanner`, `EpisodeSplitService`, `VideoDurationRepairService`, `RenameQueueProcessor` | small video maintenance helpers | fold into `video::maintenance` |
| `MediaAnalysisService`, `AnalysisWorker`, `AudioAnalysisService` | three layers around analysis | one `music::analysis` worker module (bliss/beat-this crates) |
| `SongEnrichmentBackfill`, `SongEnrichmentService`, `MusicEnrichmentService`, `MusicGenreBackfillService` | enrichment scripts | one `music::enrich` module with provider clients |
| `ArtworkService`, `AlbumArtService`, `AudioArtworkService` | artwork helpers | one `media::artwork` module (download + embedded extraction + WebP cache) |
| `EnhancedFreeMetadataService`, `FreeMetadataService`, `MetadataOrganizerService`, `MetadataEnrichmentWorker`, `SeasonMetadataWorker` | enrichment layers | `video::metadata` + provider clients; moka caches instead of Quarkus cache |
| `PgsSubtitleParser` + `PgsOcrService` + `TesseractDiscoveryService` | PGS pipeline | one `subs::pgs` module; Tesseract stays external |
| `SessionService` + `RateLimitService` + `BootstrapCredentials` + `PairingService` | auth helpers | `auth::{session,rate_limit,bootstrap,pairing}` (or `tower-sessions` + `tower_governor` + small pair module) |
| Quarkus `@CacheResult`, `EnrichmentNegativeCache` | caching | `moka` in-process caches; no DB-backed cache unless it survives restart today |

### 18.2 Allowed to use a crate instead of porting Java code

| Behaviour | Replace Java implementation with |
|---|---|
| Audio tag read/write (`jaudiotagger`, `MetadataService`, `MetadataWriteService`) | **`lofty`** (read/write tags, cover art). Keep output field-for-field identical; port `SmartNamingService`'s use of tags via a thin adapter |
| Password hashing/verification (`jbcrypt`) | **`bcrypt`** crate (verifies `$2a$` hashes) or `argon2` for new hashes; keep existing hashes working |
| Image/WebP processing (`webp-imageio`, parts of `ThumbnailService`) | `image` + `webp` + `fast_image_resize` |
| Audio decode/analysis (`TarsosDSP` in `AudioAnalysisService`) | `symphonia` + `bliss-audio`/`beat-this`; **verify DJ-mode numbers** against `dj-fade-check.mjs` and `DjScoringTest`/`DjTransition*Test` — if results drift, port the Java math or calibrate |
| SemVer/update compare (`VersionComparator`) | `semver` crate (or keep the exact algorithm if edge cases matter) |
| TOML/JSON/HTTP clients (`FreeMetadataService` etc.) | `reqwest` + `serde`; one module per provider |
| Cron/scheduling (`quarkus-scheduler`) | `tokio-cron-scheduler` or `tokio::time::interval` tasks |

### 18.3 The line we do **not** cross

- No API route, JSON field name/type, HTML fragment output, cookie name/flag, WebSocket message,
  header (CORS/cache/compression/range/MIME), stream URL or Xtream response may change.
- No existing DB data may be lost or renamed in a way the importer doesn't handle.
- No Java **behaviour** is dropped silently: if a class is obviated, its observable effect must be
  covered by another Rust module, a crate, or an external tool — demonstrable via fixtures/tests.
- External tools (§15) stay external and are invoked with the same effective command lines.

### 18.4 Practical consequence for the plan

- Effort estimates in §6/§8 are for **behaviour**, and may shrink where §18 applies (the Java line count
  overstates the work because CDI/Panache/Lombok/Quarkus plumbing is a large share of the 92k LOC).
- The repository layout (§11) can be leaner than §14's module hints: a handful of focused crates is
  enough; submodules can be merged freely.
- The inventory (§14) remains the checklist to ensure nothing is forgotten, with every "obviated" row
  pointing to where its behaviour now lives.


---

## 19. Second research pass — more crates/projects that simplify or accelerate the port

Findings from a second round of searching (crates.io, docs.rs, GitHub, 2026). Use these where the
behaviour matches; always check the crate's licence before adding it (the repo is GPL-3.0 — MIT,
Apache-2.0, BSD, MPL-2.0, LGPL-3.0 and GPL-3.0 are compatible; **AGPL-3.0 is reference-only**, and
"Other" licences need a look at the actual file).

### 19.1 IPTV / Xtream / M3U / EPG (accelerates §14.4 M3U/Epg/Xtream classes, §14.1 Xtream* APIs)

| Crate / project | Licence | What it gives | JMedia classes it can cover / inspire |
|---|---|---|---|
| [`crispy-xmltv`](https://docs.rs/crispy-xmltv/latest/crispy_xmltv/) + [crispy-m3u](https://github.com/moabualruz/crispy-m3u) + [crispy-xtream](https://github.com/moabualruz/crispy-xtream) + [crispy-iptv-types](https://github.com/moabualruz/crispy-iptv-types) | "Other" — **verify** | Streaming XMLTV parser/writer over `quick_xml` (handles 100 MB+ EPG, gzip/XZ), episode-number parsing, M3U and Xtream types/clients | `EpgService`, `XmlTvApi`, `M3uParserService`, `M3uService`, `XtreamCodesAPI`, `XtreamSessionService` — if the licence fits, huge shortcut; otherwise copy the *approach* (streaming quick-xml + gzip) |
| [patina-iptv](https://github.com/teng-lin/patina-iptv) workspace | AGPL-3.0 (reference only) | `iptv-core`, `iptv-providers` (M3U, Xtream, Stalker clients), `iptv-epg` (XMLTV plain/gzip + channel matching), `iptv-guide` (schedule + stream resolution), `iptv-import`, `iptv-search` | Blueprint for how to split JMedia's IPTV domain into modules: `catchup`, `epg`, `live`, `guide`; channel-matching algorithm for EPG ↔ channels (`LiveGroupService`, `EpgService`) |
| `lostb1t/remux` `iptv` module | AGPL-3.0 (reference) | M3U/XMLTV Live TV in a Rust media server | Cross-check channel/EPG data models |
| [`quick-xml`](https://crates.io/crates/quick-xml) | MIT | Streaming XML pull parser | XMLTV (`XmlTvApi`, `EpgService`), M3U EXTINF attributes if needed |
| [`m3u8-rs`](https://crates.io/crates/m3u8-rs) / `hls` crate | MIT | M3U8 (HLS playlist) parse/write | `HlsService` master/media playlists; not IPTV M3U (different format) |

**Recommendation:** try `crispy-xmltv` for XMLTV first (licence check); implement the M3U parser with
`nom`/`regex` + the 4 M3U parser test files as spec (it is only ~18 KB of Java and heavily tested —
porting takes ~1 week and is lower risk than adopting a tiny unknown crate).

### 19.2 Subtitles (accelerates §14.4 SubtitleFormatConverter, PgsSubtitleParser, PgsOcrService)

| Crate | Licence | What it gives | Fit |
|---|---|---|---|
| [`subcue`](https://docs.rs/subcue/latest/subcue/) | check on crates.io | Parse, compose **and convert** SRT, WebVTT, ASS/SSA; typed cues/styles/override tags; preserves unknown ASS sections | **Best fit** for `SubtitleFormatConverter` (SRT↔VTT↔ASS, offsets) and validation; replaces a 20 KB Java class with a dependency |
| [`oxideav-ass`](https://crates.io/crates/oxideav-ass) | MIT | Byte-stable ASS/SSA parser+writer with structured document model, direct SRT↔ASS↔WebVTT helpers, animated rendering | Strong alternative/complement to `subcue`; useful if byte-stable round-tripping matters |
| [`oximedia-subtitle`](https://crates.io/crates/oximedia-subtitle) | Apache-2.0 | SRT, VTT, ASS parsing/rendering, **plus `parser::pgs::PgsDecoder`** (PGS bitmap subtitle decoder), CEA-608/708, conversions, formatting/validation | Could cover `PgsSubtitleParser` **and** `SubtitleFormatConverter` in one crate; `PgsDecoder` outputs bitmap regions that `PgsOcrService` can feed to OCR |
| [`subtile`](https://crates.io/crates/subtile) | LGPL-3.0-or-later (compatible) | Subtitle utils: parse/convert/transform, VobSub, **PGS** | Alternative for PGS/VobSub parsing |
| [`subparse`](https://crates.io/crates/subparse) | MIT | Non-destructive SRT/ASS/SSA/VTT/SUB parse/edit/save | Already listed in §4; simpler if only text formats are needed |
| [`leptess`](https://github.com/houqp/leptess) / [`tesseract-rs`](https://github.com/cafercangundogdu/tesseract-rs) / `ocrs` | MIT | Tesseract bindings (or CLI) / pure-Rust OCR | `PgsOcrService` — keep Tesseract external via CLI for parity, or link with `tesseract-rs` |
| `diogo464/sup-to-srt` | — | Reference: PGS `.sup` → SRT using Tesseract | Reference algorithm for `PgsOcrService` |

**Recommendation:** `oximedia-subtitle` (Apache-2.0) for PGS parsing + one of `subcue` / `oxideav-ass`
for SRT/VTT/ASS conversion; keep the existing conversion tests as fixtures to verify identical output.

### 19.3 Pure-Rust container probing (accelerates §14.4 FFprobe*Service, VideoImportService, KeyframeIndexService)

| Crate | Licence | What it gives | Fit |
|---|---|---|---|
| [`mediamaster-probe`](https://docs.rs/mediamaster-probe/latest/mediamaster_probe/) | — (check) | Pure-Rust probe of MP4/MOV, Matroska/WebM, MPEG-TS, audio containers, images; returns container/codec/duration/dimensions/profile/bit-depth with **zero ffmpeg spawns** | Fast path for library scanning (like `flux` does) — read headers in-process for 95% of files, fall back to `ffprobe` for odd cases. Replaces/short-circuits much of `FFprobeAudioService`/`FFprobeSubtitleService`/`VideoImportService` probing |
| [`oxideav-mkv`](https://crates.io/crates/oxideav-mkv) | MIT | Pure-Rust Matroska/WebM demuxer/muxer (EBML, clusters, Cues/SeekHead, CRC, tags) | MKV-specific probing/seek-table reading if a focused crate is preferred |
| [`mp4parse`](https://docs.rs/mp4parse/latest/mp4parse/) | MPL-2.0 | Mozilla's ISO-BMFF (MP4) parser (used by Firefox) | MP4 metadata/track probing |
| `flux`'s in-process MKV/MP4 probes | MIT | Reference implementation of header-only probing + ffprobe fallback | Pattern to copy (MIT) |
| [`nom`](https://crates.io/crates/nom) | MIT | Parser combinators | EBML/MP4/M3U/IPv4/range parsing if needed |

**Recommendation:** keep **ffprobe as the source of truth** for stream details in v1 (parity), but use
`mediamaster-probe` as a fast header pre-scan for change detection (mtime+size already avoids re-probes)
and for `SmartNamingService` content hints. In-process probe is an optional optimisation, not required
for parity.

### 19.4 Audio analysis / loudness (accelerates DjScoring, DjTransitionService, AudioAnalysisService)

| Crate | Licence | What it gives |
|---|---|---|
| [`bliss-audio`](https://crates.io/crates/bliss-audio) | GPL-3.0 (compatible) | Loudness, tempo/BPM, key, spectral features; symphonia decoder |
| [`beat-this`](https://crates.io/crates/beat-this) | MIT | Beat + downbeat tracking, BPM (ONNX, pure-Rust `rten` runtime) — strong for DJ Mode beat-grid alignment |
| [`ebur128`](https://crates.io/crates/ebur128) | MIT | EBU R128 loudness + true peak (libebur128 port, test-compliant) — ReplayGain/loudness normalisation if JMedia uses it |
| [`audio-stack-rs`](https://github.com/obazin/audio-stack-rs) | MIT | Host-agnostic audio backend: EBU R128/ReplayGain while playing, optional BPM/key analysis with `analysis` feature; shows how to integrate ebur128 + symphonia + rubato |
| [`symphonia`](https://crates.io/crates/symphonia) + `rubato` | MPL-2.0 / MIT | Decode + resample (feeds bliss / ebur128 / analysis) |

**Recommendation:** keep the **Java analysis outputs as golden vectors** (the `Dj*` tests + a few real
tracks) and calibrate `bliss-audio`/`beat-this` against them. If DJ-mode numbers must match the Java
implementation exactly (the Playwright gate and `DjScoringTest`), port the Java math first, then swap
in crates only if outputs agree within tolerance.

### 19.5 Testing & contract fixtures (accelerates Phases 0, 1, 7 — the anti-drift harness)

| Crate | Licence | Use in the port |
|---|---|---|
| [`insta`](https://crates.io/crates/insta) | Apache-2.0 | **Snapshot testing for golden HTML fragments and JSON bodies** (`assert_json_snapshot!` with redactions for ids/timestamps). Turns the "golden fixtures" plan into a one-liner per endpoint; `cargo insta review` for diffs; `CI=true` fails on drift |
| [`wiremock`](https://crates.io/crates/wiremock) | MIT/Apache-2.0 | Mock TMDb/OMDb/TVMaze/IntroDB/MusicBrainz/Deezer/TheAudioDB/etc. so provider clients and enrichment pipelines are deterministic |
| [`axum-test`](https://crates.io/crates/axum-test) | MIT | In-process HTTP tests against the axum `Router` with a browser-like cookie jar (`save_cookies()`), JSON assertions, and **WebSocket round-trip tests** (`http_transport()`) — matches how the frontend actually talks to JMedia |
| `tower::ServiceExt::oneshot` + `http-body-util` | MIT | Fastest per-handler tests (no port); `MockConnectInfo` supplies client IP for the CIDR cookie rule tests |
| [`#[sqlx::test]`](https://docs.rs/sqlx/latest/sqlx/attr.test.html) | MIT/Apache-2.0 | Fresh migrated SQLite DB per test (file or in-memory), parallel-safe; tests migrations + queries without mocks |
| `criterion` / `rstest` / `proptest` / `mockall` | MIT/Apache | Benchmarks (scan, HLS, naming), table-driven tests, property tests (naming parser, range/seek arithmetic), trait mocks where useful |
| `assert_cmd` + `trycmd` | MIT/Apache | CLI tests for `jmedia-migrate` (H2 importer) and `jmedia-server --check` |

**Recommendation:** build the contract harness around **insta + axum-test + wiremock + sqlx::test**.
That directly implements the golden-fixture strategy from §7/§16 and keeps the UI identical by
construction (any HTML/JSON change fails a snapshot).

### 19.6 Desktop, service, updates, single-instance (accelerates §14.4 PlatformOperations, UpdateService, SingleInstanceGuard, DesktopController)

| Crate | Licence | Use |
|---|---|---|
| [`self_update`](https://crates.io/crates/self_update) + [`self-replace`](https://crates.io/crates/self-replace) | MIT / Apache-2.0 | Self-update from GitHub Releases + in-place binary replacement (Windows-safe). `UpdateService` check + optional in-app updater; server systemd updater stays as-is |
| [`tray-icon`](https://crates.io/crates/tray-icon) (Tauri) | MIT/Apache-2.0 | Tray icon/menu — replaces the tray part of `DesktopController` / `SingleInstanceGuard` desktop mode |
| `fastframe-tray`, `fastframe-shell`, `fastframe-instance`, `fastframe-autostart`, `fastframe-update`, `fastframe-log`, `fastframe-dirs`, `fastframe-file` | MIT | Small single-purpose crates (from fastframe): tray, close-to-tray, single instance, launch-at-login, signed rollback updates, per-run capped logs, config dirs, atomic file saves — a ready-made desktop shell if the tray mode is kept |
| `directories` / `dirs` | MIT/Apache | Cross-platform home/data dirs (replaces `PlatformOperations` path bits) |
| `which` | MIT | Locate ffmpeg/yt-dlp/python/tesseract/node/deno (replaces `FFmpegDiscoveryService`/`TesseractDiscoveryService`/`JsRuntimeResolver` lookups) |
| `sysinfo` | MIT | Host stats (`SystemInfoService`, `NetworkStatsService`, `ActivitySnapshotService`) |
| `daemonize` / `windows-service` | MIT | Only if native Windows service mode is wanted (systemd covers Linux today) |
| `open` | MIT | Open browser to the UI from tray mode |

### 19.7 Recommended "accelerator" shortlist (highest leverage first)

1. **Contract harness:** `insta` + `axum-test` + `wiremock` + `#[sqlx::test]` — cheapest way to guarantee identical UI/API while rewriting (Phase 0).
2. **Auth/session/rate-limit:** `tower-sessions` + `axum-login` + `bcrypt`/`argon2` + `tower_governor` — replaces SessionService/RateLimitService/AuthService plumbing.
3. **Music tags & analysis:** `lofty` + `symphonia` (+ `ebur128`, `bliss-audio`/`beat-this` after calibration).
4. **Subtitles:** `oximedia-subtitle` (PGS + SRT/VTT/ASS) or `subcue`/`oxideav-ass`; keep Tesseract external.
5. **IPTV/EPG:** evaluate `crispy-xmltv` / `crispy-xtream`; use `patina-iptv`/`remux` as (AGPL) architecture references; `quick-xml` as the safe baseline.
6. **Media subprocess:** `ffmpeg-sidecar` (or `tokio::process` directly) + `mediamaster-probe` as optional fast header scan.
7. **Desktop/update (if retained):** `self_update` + `tray-icon` or `fastframe-*`.
8. **DB:** `sqlx` + SQLite WAL + `moka` caches; `#[sqlx::test]` for DB tests.

Every item above is optional acceleration: if a crate's licence is unclear (e.g. `crispy-*`,
`mediamaster-probe`, `subcue`), check the crate metadata before adding, otherwise implement the same
approach directly with `quick-xml`/`nom` (small effort, no licence risk).


---

## 20. Third research pass — clients, scheduling, static serving, TLS, downloads

More crates found that directly map to specific Java helpers. Same licence rule as §19.

### 20.1 Metadata / provider clients (accelerates §14.4 FreeMetadataService, MusicEnrichmentService, TmdbCatalogService, IMDbApiService)

| Crate | Licence | Covers | Notes |
|---|---|---|---|
| [`tmdb_rs`](https://docs.rs/tmdb-rs/latest/tmdb_rs/) (Hunam6) | MIT | Full TMDb v3 + v4 async client; compile-time `append_to_response` (`with_credits()`, `with_images()`…); rustls; automatic 429 retry honoring `Retry-After`; image URL builders; `stream` feature for paginated results | Closest drop-in for `TmdbCatalogService` + the TMDb calls inside `VideoMetadataService`. Keep the same caching model (6 h show cache, `SeasonMetadataCache`) on top |
| [`tmdb_client`](https://crates.io/crates/tmdb_client) | MIT | OpenAPI-generated TMDb v3/v4 client, 152 + 21 operations, async feature, `append_to_response` fields, daily ID exports | Bigger surface; use if the generated models are preferred |
| `tmdb-async` | MIT | Older simple async wrapper | Only if above two lack something |
| [`musicbrainz_rs`](https://crates.io/crates/musicbrainz_rs) | MIT | Typed MusicBrainz API (fetch/search/includes), **async feature**, built-in 1 req/s rate-limit via `governor`, rustls | Replaces the MusicBrainz HTTP code in `MusicEnrichmentService`; keep JMedia's own cache/negative cache |
| [`discogs_rs`](https://docs.rs/discogs-rs/latest/discogs_rs/) | MIT | Async Discogs API v2 | Only if Discogs is/was planned (tagrex uses it) — JMedia does not list Discogs today, so not needed for parity |
| OMDb, TVMaze, IntroDB, TheAudioDB, Deezer, AcousticBrainz, IMDbAPI (`api.imdbapi.dev`) | — | No notable dedicated crate | Keep as small `reqwest` + `serde` modules (per §9); use `backon` for retries |

### 20.2 HTTP middleware, client IP, resilience

| Crate | Licence | Replaces / adds |
|---|---|---|
| [`axum-client-ip`](https://crates.io/crates/axum-client-ip) 1.3 | MIT | `Utils/IpResolutionUtils` + proxy-header trust: `ClientIp` extractor with `ClientIpSource` (rightmost `X-Forwarded-For`, `X-Real-Ip`, Cloudflare, `ConnectInfo`). Needed for the `Secure`-cookie-by-CIDR rule and login rate limiting; keeps the "rightmost IP" security fix |
| [`axum-extra`](https://crates.io/crates/axum-extra) 0.12 | MIT | `CookieJar`/`PrivateCookieJar`, `TypedHeader`, `Multipart` (subtitle upload), `Form`, `Query`, `Cached` headers, `file-stream` responses, `TypedPath` routing — covers many small needs in `SubtitleAPI`, `ImportApi`, auth cookie handling |
| [`backon`](https://crates.io/crates/backon) 1.7 | Apache-2.0 | Retry with exponential backoff/jitter, `Retry-After`-aware; replaces the retry side of `smallrye-fault-tolerance` (album art, metadata providers) |
| [`reqwest-middleware`](https://crates.io/crates/reqwest-middleware) + [`reqwest-retry`](https://crates.io/crates/reqwest-retry) + `reqwest-tracing` | MIT/Apache-2.0 | Middleware chain for the shared `reqwest::Client`: retries, tracing spans on outbound metadata calls |
| [`catcher-http`](https://crates.io/crates/catcher-http) | MIT | Optional: retry + circuit breaker (CLOSED/OPEN/HALF_OPEN) + adaptive timeouts — alternative to hand-rolling the circuit breaker used for album-art/metadata fetches (`AlbumArtService` "circuit breaker" per docs) |
| [`tower-http`](https://crates.io/crates/tower-http) 0.7 | MIT | `ServeFile`/`ServeDir` (Range, `If-Range`, `Last-Modified` via `ServeFileSystemResponseBody`), `CompressionLayer` (gzip/br/zstd), `CorsLayer`, `TraceLayer`, `SetResponseHeaderLayer` (cache headers / ETag), `RequestBodyLimitLayer`, `TimeoutLayer` |
| `static-serve` 0.6 | MIT | Alternative to `rust-embed` + custom headers: `embed_assets!` embeds a directory with gzip/zstd, **ETag / 304**, `Accept-Ranges`/206 handling, cache-bust `Cache-Control`. Good fit for the unchanged `META-INF/resources` tree + `StaticAssetCacheFilter`/`UiFragmentCacheFilter` behaviour |
| [`axum-server`](https://crates.io/crates/axum-server) 0.9 + [`rcgen`](https://crates.io/crates/rcgen) 0.14 | MIT | Only if JMedia serves TLS itself: rustls TLS, HTTP/1+2, cert reload, self-signed cert generation (`CertificateService`). If nginx terminates TLS as documented, this is obviated (§18.1) |
| `qrcodegen` / `qrcode` | MIT/Apache | QR generation for `PairingAPI` device-pairing codes |

### 20.3 Scheduling, background jobs, file watching

| Crate | Licence | Use |
|---|---|---|
| [`tokio-cron-scheduler`](https://crates.io/crates/tokio-cron-scheduler) 0.15 | MIT/Apache-2.0 | Replace `@Scheduled` jobs: sync schedule (`sync.schedule` 6-field cron), cache refresh, season metadata refresh, backups/cleanup; supports timezones (`chrono-tz`) and graceful `shutdown()` |
| [`apalis`](https://crates.io/crates/apalis) + `apalis-sqlite` + `apalis-cron` | MIT/Apache-2.0 | Optional: durable background job queue on SQLite (retries, timeouts, idempotency, prioritisation) if the in-memory tokio-task queues from §3 are not enough for scan/enrichment jobs across restarts |
| `notify` + [`notify-debouncer-full`](https://crates.io/crates/notify-debouncer-full) 0.8 | MIT/Apache-2.0 | Optional live library watching (music/video dirs) feeding the scan queue; inotify/FSEvents/ReadDirectoryChangesW; debounced |
| `clokwerk` | MIT | Only for simple interval schedulers (not needed if `tokio-cron-scheduler` is used) |

### 20.4 URL downloads (yt-dlp / spotDL wrappers)

| Crate | Licence | Assessment |
|---|---|---|
| [`yt-dlp`](https://crates.io/crates/yt-dlp) (boul2gom) 2.11 | **GPL-3.0** (compatible) | Async wrapper with typed extractors (YouTube, generic 1800+ sites), progress, metadata. **But** it auto-downloads its own `yt-dlp` and `ffmpeg` binaries — JMedia's `InstallationService` already manages dependencies and expects a specific yt-dlp path/progress format. Use as reference or with explicit `Libraries::new(existing_yt_dlp_path, ffmpeg_path)` so it uses the managed binaries |
| [`ytd-rs`](https://crates.io/crates/ytd-rs) | non-standard (check) | Lightweight async wrapper around the system `yt-dlp`: builder args, JSON info, streamed stdout progress lines. Closest to JMedia's current `DownloadService` behaviour (custom args + progress parsing) |
| `ytdown` | MIT/Apache-2.0 | Pure-Rust extractor/downloader (no yt-dlp). **Not parity** (fewer sites, different progress) — skip for v1 |
| spotDL | — | No wrapper crate; keep shelling out to `spotdl` exactly as today (`JsRuntimeResolver`, `InstallationService` stay) |

**Recommendation:** for parity keep `tokio::process::Command` wrappers with the exact existing arguments and parse stdout progress as the Java code does; `ytd-rs`-style wrappers can replace the boilerplate only if they expose raw stdout lines + arbitrary args (they do). Do not let a crate auto-install binaries behind `InstallationService`'s back.

### 20.5 Quick-reference: adopt now vs evaluate later

| Need | Adopt in plan now (low risk, high leverage) | Evaluate during implementation |
|---|---|---|
| Web/HTTP | axum 0.8, tower-http 0.7, axum-extra | `static-serve` for embedded assets/ETag |
| DB | sqlx 0.9 + SQLite WAL, `#[sqlx::test]` | apalis-sqlite for durable job queue |
| Auth/session | tower-sessions, axum-login, bcrypt, tower_governor, axum-client-ip | — |
| TMDb / MusicBrainz | `tmdb_rs` (or `tmdb_client`), `musicbrainz_rs` | hand-rolled `reqwest` if a crate's model misses a field JMedia needs |
| Outbound resilience | `backon` / `reqwest-retry` | `catcher-http` circuit breaker |
| Templates/static | miniJinja, rust-embed | `static-serve` |
| Audio | lofty, symphonia, ebur128 | bliss-audio, beat-this (calibrate vs Java tests) |
| Subtitles | subcue / oxideav-ass, oximedia-subtitle (PGS) | leptess/tesseract-rs in-process OCR |
| IPTV/EPG | quick-xml baseline | crispy-xmltv / crispy-xtream (licence check), patina-iptv as reference |
| Media | ffmpeg-sidecar / tokio::process, ffprobe | mediamaster-probe / oxideav-mkv fast header scan |
| AI | keep Python sidecar | parakeet-rs, whisper-rs, candle |
| Scheduling | tokio-cron-scheduler | notify-debouncer-full live watch |
| Downloads | direct yt-dlp/spotdl subprocess (same args) | yt-dlp crate (GPL-3.0) / ytd-rs (licence check) |
| QR pairing | qrcodegen | — |
| Testing | insta, axum-test, wiremock, tower oneshot, assert_cmd | proptest, criterion, mockall |
| Desktop/update | self_update, self-replace, tray-icon / fastframe-* | — |

**Rule of thumb:** every crate replaces *boilerplate or a well-isolated algorithm*; none replaces the **HTTP/WebSocket/HTML contract**. Whatever is adopted, the same golden-fixture suite from Phase 0 proves the behaviour is unchanged.
