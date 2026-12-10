# JMedia

- Path: `JMedia`
- Branch: `main`
- Remote: `https://github.com/monsterwhat/JMedia.git`

## What this is

Self-hosted media server: local music library, local video library, and IPTV
exposed over the Xtream Codes API. A Quarkus (Java) application with a Qute
browser UI for desktop and mobile; media stays on the host and is streamed by
the server. Ships as one runnable uber-jar, `target/JMedia-runner.jar`. Optional
external tools: FFmpeg/FFprobe, Python + Transformers/PyTorch (AI subtitles),
Tesseract (PGS OCR), yt-dlp/spotDL (URL imports), Node.js/Deno for those.

State: active. Version lives only in `pom.xml` (currently `1.53.3` under
`com.playdeca.jmedia:JMedia`).

## Stack

- Java 25 (`maven.compiler.release` 25), Quarkus 3.34.1, Maven 3.9.15.
- Quarkus extensions: rest + jackson, websockets, vertx-http, hibernate-orm-panache,
  jdbc-h2, qute, scheduler, rest-client, security, undertow,
  elytron-security-properties-file.
- H2 file databases in `~/.jmedia/` (`jmedia-settings`, `jmedia-music`,
  `jmedia-video`); log at `~/.jmedia/jmedia.log`.
- Tests: JUnit 5 via Surefire 3.5.4 (Maven's default 2.17 silently ran zero
  tests before this was pinned).

## Commands

Verified on this machine on 2026-12-10 unless marked TODO.

- **JDK 25 is required and is not the default on PATH.** `java` on PATH is
  Microsoft JDK 21. Set `JAVA_HOME` first:
  ```powershell
  $env:JAVA_HOME = 'C:\Program Files\GraalVM\graalvm-community-openjdk-25.0.1+8.1'
  ```
- Build uber-jar: `mvn -o -B -ntp -DskipTests package` → `target/JMedia-runner.jar`
  (`-o` = offline; drop it on a cold `~/.m2`). Verified: BUILD SUCCESS, ~27 s warm.
- Run: `java -jar target/JMedia-runner.jar` → http://localhost:8080
- Docs gate (required by CI, also run before claiming a docs change is done):
  `bash scripts/check-docs.sh`
- Tests: `mvn test` — TODO, not yet run in this checkout.
- Uber-jar startup smoke test: `bash scripts/smoke-jar.sh target/JMedia-runner.jar`

## Conventions

- Layout is flat: `src/main/java`, `src/main/resources` (Qute pages, JS, assets),
  `src/test/java`, `docs/`, `scripts/`.
- `docs/sync-matrix.md` is mandatory: `scripts/check-docs.sh` fails without it.
- `scripts/check-docs.sh` also fails on: a hardcoded version in `README.md` (the
  version lives only in `pom.xml`), the banned marketing claims listed in the
  script, README paths that do not resolve, and any doc naming a `*-runner.jar`
  that the workflows do not publish. Docs are enforced, not decorative.
- Integration tests are shell scripts in `scripts/it/` (`it-bootstrap`,
  `it-profiles`, `it-migration`, `it-sync-exchange`, `it-sync`, `it-hls`), driven
  by CI against the packaged jar. They use a throwaway `user.home`.
- Support packages (`Utils`, `Services`, `API.*`) use capitalised directory
  names; domain code is `com.playdeca.jmedia.*`.
- Frontend is server-rendered Qute + vanilla JS modules under
  `src/main/resources/META-INF/resources/js`.

## Gotchas

- Wrong JDK is the number-one build trap: without `JAVA_HOME` pointing at a 25
  JDK, Maven fails on `maven.compiler.release=25`. Do not "fix" it by lowering
  the release.
- `-o` (offline) builds only work because `~/.m2/repository` is populated; CI
  never uses `-o`.
- Build output is `target/JMedia-runner.jar`, renamed from `JMedia.jar` by
  Quarkus. Docs and README must use that exact name — `check-docs.sh` compares
  against what the workflows upload.
- `target/` is ~100+ MB and gitignored; do not commit build output.
- The repo was checked out as `JMusic/` with the module nested under
  `JMedia/com.playdeca.JMedia/` until 2026-12-10. Any surviving doc or script
  reference to that prefix is stale — the project is now the repository root.
- Runtime state (H2 DBs, logs) is outside the repo in `~/.jmedia/`; deleting it
  resets the server.

## Notes

- 2026-12-10: folder renamed `JMusic` → `JMedia`; module flattened to the repo
  root; JMusic-era docs/scripts removed; CI, `check-docs.sh`, README and
  `player-checks.mjs` paths rewritten for the flat layout.
- 2026-12-10: the Rust desktop client was extracted to its own repo,
  `F:\Documents\GitHub\JMediaPlayer`.
