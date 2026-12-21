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
