# JMedia — Contributor and Agent Guide

## Repository layout

- `main` is the Rust JMedia workspace at the repository root.
- `java-legacy` preserves the legacy Java/Quarkus JMedia project (v1.53.6) for
  reference and rollback only. Do not add Java build files or Java workflows to
  `main`.
- Key paths:
  - `crates/jmedia-core`, `jmedia-db`, `jmedia-music`, `jmedia-video`,
    `jmedia-server`
  - `crates/jmedia-server/assets` — UI templates/pages/static files and
    `scripts/run_parakeet.py`
  - `deploy/` — systemd units, updater script, backup script, migration tools
  - `docs/ARCHITECTURE.md`, `docs/DEPLOYMENT.md`
  - `.github/workflows/rust.yml` — build/test/release pipeline

## Build and verification

Run these from the repository root:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
cargo build --release --locked -p jmedia-server
```

Use the rustup toolchain (see `rust-toolchain.toml`); on Windows prefer the
MSVC toolchain rather than incomplete MinGW shims. Do not commit `target/`,
SQLite databases, logs, downloaded media, or generated artwork.

## Versioning and releases

- The Rust workspace version in `Cargo.toml` (`[workspace.package] version`) is
  the canonical project version. Update `Cargo.lock` alongside it.
- Bump the version on every commit (SemVer: breaking / feature / patch; docs or
  chore-only changes are PATCH).
- Pushing `main` triggers `.github/workflows/rust.yml`. If tag
  `v<workspace version>` does not exist it creates the tag and publishes the
  latest GitHub Release containing `jmedia-server`, `jmedia-assets.tar.gz`, and
  `SHA256SUMS`; if the tag already exists the workflow builds and uploads an
  artifact but skips publishing, so bump the version to release.
- The server auto-updater (`deploy/update-jmedia.sh` and
  `jmedia-updater.service/.timer`) tracks the latest GitHub Release and safely
  skips legacy Java releases that have no Rust binary asset.

## Code standards

- **Async runtime:** keep backend paths async (`tokio`, `tokio::fs`,
  `tokio::time::sleep`, `tokio::process::Command`, async `reqwest`). Never block
  the runtime with `std::fs`, `std::thread::sleep`, `std::process::Command`,
  `reqwest::blocking`, or `std::net::TcpStream`; use `spawn_blocking` for CPU or
  blocking work. Do not hold locks across `.await` (enforced by `clippy.toml`).
- **Concurrency:** prefer bounded queues and `CancellationToken` for workers;
  respect graceful shutdown paths and process cleanup.
- **Logging:** use `tracing` with structured context. Every error path,
  background failure, and exceptional branch must emit an appropriate log level
  (`ERROR` failures, `WARN` recoverable issues, `INFO` lifecycle events,
  `DEBUG` diagnostic detail). Never log API keys, passwords, session tokens, or
  credentials — sanitize provider URLs and request data.
- **Database:** use SQLx repositories and embedded migrations; keep schema
  changes additive and safe for existing user data. Quote `"current_time"` in
  SQLite `SELECT` lists. Preserve WAL-compatible backup behavior.
- **Security:** keep bcrypt password hashing, session cookie flags/CIDR logic,
  CSRF/origin checks, rate limits, admin checks, and SSRF guards on proxy/XTream
  endpoints intact. Validate paths and uploads.

## Product compatibility

- Preserve observable behavior of the JMedia UI, REST JSON shapes, HTTP status
  codes/headers, WebSocket messages, Range streaming, and Xtream endpoints.
  Existing browser, mobile, TV, and sync clients must keep working without
  changes.
- Templates and static UI assets are rendered by the Rust Qute-compatible engine
  or served unchanged. Keep server-rendered fragment behavior consistent with
  the UI JavaScript.
- Keep external media tools (`ffmpeg`, `ffprobe`, Parakeet/NLLB Python sidecar,
  Tesseract, `yt-dlp`, `spotDL`, Node/Deno, `keytool`) as external process
  wrappers rather than bundling/reimplementing them.
- When fixing a provider/API integration, verify its live request/response
  shape and add parser/unit coverage.

## Documentation

- Update `README.md` for user-facing behavior, configuration, or quick-start
  changes.
- Update `docs/ARCHITECTURE.md` for component, data-flow, or subsystem changes.
- Update `docs/DEPLOYMENT.md` for service unit, nginx, release workflow,
  auto-updater, backup, migration, or rollback changes.
- Keep documentation free of secrets, API keys, passwords, and private host
  credentials. Keep relative links and runnable commands valid.

## Notes

- 2026-12-26: Conversation progress falls back to FFmpeg `frame=` count when
  `time=` is `N/A` (MKV with copied subs/attachments); Hi10P H.264 has no
  hardware decoder on QSV/VAAPI/NVDEC, so video conversion keeps hardware
  encoding with software decoding (`-init_hw_device` + `hwupload` filters)
  before falling back to software encoding. Recap-only gaps are backfilled by
  a slow worker phase (one lookup per 5 min, weekly TTL per episode), recap
  bands render for 0:00 starts, and the video edit form accepts recap
  start/end.

- 2026-12-19: `zip` must stay >=9.0.5 (fixes RUSTSEC-2026-0367/0368/0369/0429/
  0545/0548). `cargo audit` baseline is 0 vulnerabilities and 2 allowed
  unmaintained warnings (chrono, paste).
- 2026-12-19: On this Windows host, Chocolatey `rustc.exe`/`cargo.exe` in
  `C:\ProgramData\chocolatey\bin` shadow rustup's MSVC shims; prepend
  `$HOME\.cargo\bin` to `PATH` before building.
- 2026-12-21: Web-player regression test:
  `node --test crates/jmedia-server/tests/player-recovery.test.mjs` (run from
  the repo root). Completed HLS sessions use `COMPLETED_SESSION_IDLE_TTL_MS`
  (1 h grace) and the client keepalives every 25 s.
- 2026-12-23: Startup data backfills (`crates/jmedia-video/src/scanner.rs`
  `run_startup_backfills`, deferred 60 s in `main.rs`) track completion in
  `migration_state` (SQL migration `0018_migration_state.sql`). Scan sweeps
  call non-destructive background `regenerate_all` (no deletes, no FFmpeg).
- 2026-12-23: `write_metadata_to_file` in `jmedia-music/tags.rs` handles the
  `.jmedia.backup` copy/restore and writes analysis payloads through native
  tags (ID3v2 TXXX / Vorbis `JMEDIA_ANALYSIS` / MP4 freeform
  `----:com.jmedia:JMEDIA_ANALYSIS`); `analysis_tag::decode` restores them on
  rescan. `middleware::map_path_rejection_to_not_found` maps axum path/query
  rejection 400s to JAX-RS-style 404.
- 2026-12-23: M3U import/refresh/delete and channel delete use SQLite
  transactions; XMLTV channel ordering and live-playback snapshot ordering
  reproduce JDK 8+ `HashSet`/`ConcurrentHashMap` bucket order;
  `tags::write_tags` captures/restores native tag extras that the generic
  `lofty::Tag` conversion would drop (also used by artwork replacement).
- 2026-12-23: Manual numeric query parsing should use
  `http::query_int`/`query_long`/`query_double` (present-but-invalid answers
  404 like JAX-RS conversion) instead of silently defaulting.
- 2026-12-23: JAX-RS `@PathParam Long/Integer` conversion applies even when a
  handler ignores the path value (e.g. `PlaybackAPI` and `SettingsApi`
  `{profileId}` routes); extract `Path<i64>` as a typed guard. Path booleans
  use Java `Boolean.valueOf` semantics (`eq_ignore_ascii_case("true")`),
  not Axum's strict `Path<bool>`.
- 2026-12-23: Raw-body handlers must enforce method/class Java `@Consumes`
  with `http::require_content_type` (JSON or form-urlencoded); Axum `Json`/
  `Form` extractors only enforce their own media type. Optional JSON helpers
  reject non-empty malformed JSON with 400 instead of silently ignoring it.
- 2026-12-23: `ArtworkAPI`/thumbnail/HLS/XtreamStream extension-qualified
  JAX-RS routes map to generic Rust routes whose handlers validate suffix
  (`.jpg`, `.m3u8`, etc.) and return 404 on mismatch.
- 2026-12-23: JAX-RS `@FormParam Integer/Long/Double` conversion failures
  return 404 (never silently default); `Boolean.valueOf` accepts only
  case-insensitive `"true"`. Apply this to collection forms, setup, video
  management forms and booleans. Class-level JSON `@Consumes` also applies
  to no-body POST routes: enforce with `require_content_type` before the
  handler (415 on mismatch).
- 2026-12-23: Video scanner fingerprint is Java `MediaAnalysisService.generateFingerprint`:
  MD5 over 8-byte big-endian size + first 1 MiB + (if size > 1 MiB) last 1 MiB.
  Scan skip compares stored `lastModified` only (not size).
- 2026-12-23: `get_resume_time` reads through `get_or_create_video_state` (Java
  `VideoService.getResumeTime` materializes an empty `video_progress` row);
  `VideoController.onClientDisconnect` reads an existing row only and does not
  save. HLS Xtream sessions use device token `xtream:<sessionId>`.
- 2026-12-23: `parse_id_ext` for JAX-RS `{id}.{ext}` routes splits at the LAST dot
  (greedy template parameter), rejecting ids containing dots/empty ext. TheAudioDB
  enrichment intentionally uses the current public key `123` endpoints (legacy
  keys 1/2 are 404 upstream).
- 2026-12-23: Never port `JMediaAuthFilter` `/views/` blocking into the Axum
  middleware: Quarkus serves `META-INF/resources` (including active
  `views/*.html` SPA fragments) through Vert.x before JAX-RS filters, so `/views/`
  must remain in `STATIC_RESOURCES` and be served by `ServeDir`.
- 2026-12-24: Width-variant caches must treat zero-byte files as invalid and be
  written through a temp file then renamed; a reboot during FFmpeg otherwise
  leaves a fresh-mtime empty `*_288.webp` that gets served as a 0-byte image.
- 2026-12-24: Subtitle timing: `jmedia_subtitle_correction` is positive = later;
  JASSUB adds `timeOffset` to mediaTime, so use `streamStartOffset - correction`.
  HLS `data.startTime` and `X-Stream-Origin` are authoritative (`exact=1`), and
  recreating an HLS session must rebuild active subtitles for the new offset.
- 2026-12-24: Weekly auto-import (`weekly_import.rs`, migration 0019) is keyless:
  Deezer public API + yt-dlp only. It runs one ISO-week job (5–15 new songs,
  default 10), backfills owned/failed candidates, writes straight to the global
  library (no playlist/queue), and exposes admin API `GET/PUT
  /api/music/weekly-import` + `POST /api/music/weekly-import/run`. Tests:
  `cargo test -p jmedia-server weekly_import --lib --locked` and
  `cargo test -p jmedia-db weekly_import_repo --lib --locked`.
- 2026-12-25: IntroDB merges `/segments` + `/media` so missing intro/recap/outro
  from one source is filled by the other; the metadata worker skips recap-only
  gaps and recently-attempted rows. Next/previous episode queries include
  folder-grouped episodes. Subtitles persist preferred language/per-video
  choices via the authenticated session.
- 2026-12-25: Video library optimizer (workspace 2.2.0) lives in
  `video_optimizer.rs` / `video_optimizer_api.rs` with migration
  `0020_video_optimization.sql` + `video_optimization_repo.rs`; classic UI is
  `optimizeFragment.html` + `video-optimize.js` (Manage Library → Optimize
  Library). Tests: `cargo test -p jmedia-db video_optimization_repo --locked`,
  `cargo test -p jmedia-server video_optimizer --locked`,
  `cargo test -p jmedia-server video_conversion --locked`, and
  `node --check` on the new JS. Server deploys require building on Linux
  (copy source bundle to the server, build with `$HOME/.cargo/bin` on PATH);
  the Windows release binary is not deployable.
- 2026-12-30: Activity stats are app-specific: `cpuLoadPct` is JMedia's own
  process CPU (Linux `/proc/self/stat`, Windows `GetProcessTimes`, normalized
  by logical processors), App RAM is process RSS, and Bandwidth comes from
  `middleware::track_app_network` counting JMedia request/response body bytes
  (not host interfaces). Windows RAM/CPU probes use `windows-sys`
  (`GlobalMemoryStatusEx`, `GetProcessTimes`, `GetProcessMemoryInfo`); tool
  versions are probed in `installation::detect_status` and shown in the
  Installation Manager. `update_api::check_for_updates` always returns
  `currentVersion = VERSION`; the cinema About panel reads
  `/api/update/version`.
- 2026-12-30: Weekly import "Download completed but no song was imported" was
  masking yt-dlp failures; `execute_download_with_retry` now returns the last
  `ERROR:` line from yt-dlp output instead of `Ok(empty)`. Root cause on prod
  (2026-W53/W52): apt yt-dlp 2026.03.17 gets YouTube HTTP 403 and the cookies
  file is stale; Linux update now installs `yt-dlp` with `pip --user` (then
  `--break-system-packages` fallback).
- 2026-12-30: The cinema `#settings-modal` and music `#dockSettingsModal` /
  `#dockImportModal` carry `data-theme="dark"` so embedded settings/import
  fragments stay dark glass regardless of page theme; labels need explicit
  light colour because Bulma resolves `--bulma-label-color` at `:root`.
  Subtitle sidebar scrolls inside `.subtitle-search-body` (no empty
  `#subtitle-search-track-tabs` flex row); Subtitle Style preview uses
  `top:50%` + translateY and closes from Save Settings.
- 2026-12-30: PiP cannot show DOM canvases/overlays; for ASS/SSA tracks on
  enterpictureinpicture `SubtitleController.syncForPictureInPicture` hides
  `#assCanvas` and attaches a temporary native WebVTT `<track>` for the same
  track (server converts ASS?VTT), removes the Firefox overlay mode, and
  restores JASSUB/overlay on leave (rebuilding if selected during PiP).
- 2026-12-30: Windows tray helper (PowerShell WinForms NotifyIcon) polls its
  parent PID and removes the icon when the server dies hard, so force-killed
  servers no longer leave ghost JMedia tray icons behind.
