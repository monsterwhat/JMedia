# Generated Channels — Virtual Linear TV for JMedia

Status: **approved for planning — implementation not started**
Target version: `1.48.124` → `1.49.0` (MINOR: new feature)
Scope owner: JMedia

---

## 1. What we are building

Let an admin turn library videos into **linear channels**: a channel is an ordered, looping
lineup with a fixed wall-clock anchor, so that "what is on channel 3 right now" is a pure
function of the current time. Clients consume channels through the surfaces JMedia already
speaks — Xtream (`/player_api.php`, `/get.php`), M3U, and `/xmltv.php` — so TiviMate,
UHF, BlueiPTV, Plex/Jellyfin-with-Xtream and the browser UI all work without new client code.

User story:

> I add 40 sitcom episodes to a channel, the server assigns a start time, and from then on the
> channel behaves like a TV station: episode 1 started at 18:00 and is 22 minutes in, the guide
> shows what follows, and anyone who tunes in lands at the correct position.

**What this is not:** a DVR, a catch-up archive, a filler/ad engine, or a replacement for
imported M3U playlists. Generated channels sit **beside** imported ones.

---

## 2. Design invariants

These are the rules every phase is checked against. Breaking one is a design failure, not a
bug to fix later.

1. **The timeline is a pure function of `(anchor, slots, now)`.** No randomness, no counters,
   no per-request state. Two servers with the same data agree on what is on air.
2. **EPG is derived, never stored.** `epg_entry` belongs to imported XMLTV; a scheduled import
   calls `importXmltvReplacingAll` and would wipe generated rows. We never write there.
3. **One FFmpeg process per channel, never per viewer.** All viewers of a channel watch the
   same rolling HLS window.
4. **A channel's position never depends on when its playout started.** If the encoder restarts,
   it restarts at the wall-clock position, not at zero.
5. **`Channel` is the source of truth; `live_channel` rows for generated channels are
   projections.** They are created, updated and deleted only by `ChannelService`.
6. **Imported-channel behaviour is untouched.** No change to `M3uService`, `M3uParserService`,
   catch-up, or the probe/status logic.
7. **Music persistence unit and `video` table are not modified.**
8. **Every failure path logs through SLF4J with channel id and cause.** No silent catches.

---

## 3. Architecture

```
                    ┌─────────────────────────────┐
   admin UI ───────▶│ ChannelService (CRUD)       │
                    │  - validates slots          │
                    │  - syncs live_channel row   │
                    │  - invalidates categories   │
                    └──────────┬──────────────────┘
                               │ reads
                    ┌──────────▼──────────────────┐
                    │ TimelineService (pure)      │
                    │  resolve(now) -> (video,off)│
                    │  programmes(from,to)        │
                    └──────┬───────────┬──────────┘
                           │           │
              ┌────────────▼──┐   ┌────▼─────────────────┐
              │ EPG surfaces  │   │ ChannelPlayoutService│
              │ /xmltv.php    │   │  ffmpeg concat → HLS │
              │ /player_api   │   │  rolling 24s window  │
              └───────────────┘   └────┬─────────────────┘
                                       │ files
                              ┌────────▼─────────┐
                              │ ChannelStreamApi │
                              │ /api/channel/... │
                              └────────┬─────────┘
                                       │ 302
                              /live/user/pass/{id}.m3u8
```

Key property: the **EPG and the playout are computed from the same `TimelineService`**, so the
guide can never disagree with the video.

---

## 4. Data model

### 4.1 New tables (video persistence unit)

```sql
CREATE TABLE IF NOT EXISTS channel (
  id              BIGINT AUTO_INCREMENT PRIMARY KEY,
  name            VARCHAR(255) NOT NULL,
  channel_number  INT,
  group_title     VARCHAR(255),
  logo_url        VARCHAR(2000),
  enabled         BOOLEAN NOT NULL DEFAULT TRUE,
  profile_id      BIGINT,                    -- NULL = every profile
  anchor_at       TIMESTAMP NOT NULL,        -- cycle 0 starts here (UTC instant)
  created_at      TIMESTAMP,
  updated_at      TIMESTAMP
);

CREATE TABLE IF NOT EXISTS channel_slot (
  id           BIGINT AUTO_INCREMENT PRIMARY KEY,
  channel_id   BIGINT NOT NULL,
  slot_index   INT NOT NULL,                 -- 0-based order inside the cycle
  video_id     BIGINT NOT NULL,
  duration_ms  BIGINT NOT NULL,              -- snapshot at save time
  CONSTRAINT uq_channel_slot_pos UNIQUE (channel_id, slot_index)
);

CREATE INDEX IF NOT EXISTS idx_channel_slot_channel ON channel_slot (channel_id, slot_index);

ALTER TABLE live_channel ADD COLUMN IF NOT EXISTS generated_channel_id BIGINT;
CREATE UNIQUE INDEX IF NOT EXISTS uq_live_channel_generated ON live_channel (generated_channel_id);
```

Notes:

- `slot_index`, not `position` — `POSITION` is a function name in H2 and the migration
  splitter is naive (`DatabaseMigration.runScript` splits on `;`), so avoid quoting games.
- `duration_ms` is a **snapshot**. A library rescan that re-probes a file must not silently
  shift the schedule under the user; "Rebuild channel" refreshes snapshots deliberately.
- `generated_channel_id` unique + nullable: H2 treats NULLs as distinct, so the ~13k imported
  rows are unaffected.

### 4.2 Why a shadow `live_channel` row

Everything downstream keys off `LiveChannel.id`: `/live/{u}/{p}/{id}.{ext}`,
`get_live_streams.stream_id`, `/xmltv.php` channel ids, session records, thumbnails.

A parallel id space on `Channel` would require either an offset hack (collision-prone) or
rewriting every Xtream method. Instead each generated channel owns exactly one `live_channel`
row with `playlist = NULL` and `generated_channel_id` set:

| live_channel field | value |
|---|---|
| `name`, `logoUrl`, `groupTitle` | mirrored from `Channel` (projection) |
| `tvgId` | `jmedia-ch-{channel.id}` (stable XMLTV id) |
| `channelNumber` | `Channel.channelNumber` |
| `streamUrl` | **NULL** — a generated channel has no upstream URL |
| `playlist` | NULL |
| `streamStatus` | NULL → `isLiveChannelVisible()` returns true |

`M3uService` refreshes delete with `playlist.id = ?1`, so NULL-playlist rows survive every
import refresh. Verify this in a test (see §10).

### 4.3 Entities

```
Channel        id, name, channelNumber, groupTitle, logoUrl, enabled, profileId,
               anchorAt, createdAt, updatedAt
ChannelSlot    id, channelId, slotIndex, videoId, durationMs
LiveChannel    + generatedChannelId (nullable)
```

`Channel` and `ChannelSlot` live in `Models/Video/` next to `LiveChannel`.

---

## 5. TimelineService — the novel logic

Pure Java, no CDI, no DB, no HTTP. Input is records; output is records. This is what gets the
unit tests.

```java
public record Slot(long slotId, long videoId, long durationMs) {}
public record Programme(long slotId, long videoId, long startEpochMs, long durationMs) {}
public record NowPlaying(long slotId, long videoId, double offsetSeconds,
                         long programmeStartEpochMs, long cycleIndex) {}
```

### 5.1 Resolution

```
MIN_SLOT_MS = 1000

total = Σ max(slot.durationMs, MIN_SLOT_MS)
if slots.isEmpty || total <= 0  ->  OFF_AIR

resolve(now):
    elapsedMs = max(0, now - anchor)          // anchor in the future => channel starts at anchor
    cycleIndex = elapsedMs / total
    offset     = elapsedMs % total
    for slot in slots (slotIndex asc):
        d = max(slot.durationMs, MIN_SLOT_MS)
        if offset < d:
            return NowPlaying(slot, videoId, offset / 1000.0,
                              anchor + cycleIndex*total + (start of this slot), cycleIndex)
        offset -= d
```

Complexity O(n) per call with n = slots in one cycle; channels are capped at 2 000 slots
(§8, L-F2). If profiling demands it, add a prefix-sum array built once per request.

### 5.2 Programme window (for EPG)

```
programmes(from, to, maxEntries):
    start = resolve(from)
    t     = start.programmeStartEpochMs
    i     = start.slotIndex
    while t < to && emitted < maxEntries:
        emit(Programme(slot[i], t, dur[i]))
        t += dur[i]; i = (i + 1) % n
```

Wrap across cycle boundaries is implicit because `i` is modulo `n` and durations repeat. No
allocation of a full 48 h list: we stop at `maxEntries`.

### 5.3 Edge cases (each one becomes a test)

| Case | Behaviour |
|---|---|
| No slots / all zero duration | `OFF_AIR`; channel hidden from all surfaces |
| Single slot | loops correctly, `cycleIndex` grows |
| `anchorAt` in the future | clamped to cycle 0 offset 0 |
| Slot duration < 1 s | clamped to `MIN_SLOT_MS` |
| Video missing / `isActive = false` | slot dropped at load; cycle shortens (documented, accepted) |
| Slot duration changed after save | ignored until "Rebuild channel" (snapshot semantics) |
| `now` exactly on a boundary | belongs to the **next** slot (strict `<`) |
| Year-long elapsed | `long` math; no overflow up to ~292 M years |

### 5.4 Loading slots

`ChannelService.loadSlots(channelId)` joins `channel_slot` → `video`, filters
`video.isActive = true` and non-empty `path`, orders by `slot_index`, and returns immutable
`Slot` records. Empty result ⇒ channel is off air.

---

## 6. ChannelPlayoutService — one encoder per channel

### 6.1 Why not reuse per-viewer HLS sessions

`HlsService.createSession` is built for VOD: one FFmpeg per session, `-hls_list_size 0`
(keeps every segment), and it **destroys any existing session with the same
video/device/profile/codec**. Two viewers on the same channel at different offsets would
fight, and a 24 h channel would produce an unbounded playlist. Channels need a single shared,
sliding-window stream.

### 6.2 Model

- Directory: `<videoLibraryPath>/hls/channels/{channelId}/`
- One process per channel, started on first viewer, killed after idle.
- Rolling window: `-hls_time 4 -hls_list_size 6` ⇒ ~24 s of live edge. Joiners start at the
  live edge, which is the correct TV behaviour.

Command (v1, software encode):

```
ffmpeg -hide_banner -nostdin -loglevel warning \
  -re -ss {offsetIntoCurrentSlot} \
  -f concat -safe 0 -i concat.txt \
  -fflags +genpts \
  -vf scale=-2:720 \
  -c:v libx264 -preset veryfast -crf 23 -pix_fmt yuv420p \
  -force_key_frames expr:gte(t,n_forced*4) \
  -c:a aac -b:a 128k -ac 2 \
  -f hls -hls_time 4 -hls_list_size 6 \
  -hls_flags delete_segments+omit_endlist+append_list \
  -hls_segment_filename seg_%06d.ts index.m3u8
```

- `-re` is mandatory: without it FFmpeg races through the concat and the "live" stream is
  pre-rendered.
- `-ss` before `-i` seeks the concat demuxer to the wall-clock position.
- `concat.txt` covers only a **horizon** (default 6 h), generated from `TimelineService`,
  not the whole cycle — so a 5 000-slot channel still has a ~60-line concat file.

### 6.3 Lifecycle

| Event | Action |
|---|---|
| Viewer requests manifest, no process | start process at `resolve(now)`, delete stale dir, wait for `index.m3u8` (≤ 3 s), serve 302 |
| Viewer requests manifest, process running | serve manifest (touch `lastActivity`) |
| No active `XtreamSession` (`type = "live"`, `streamId = channelId`) within 120 s | `@Scheduled(every = "30s")` kills process, deletes dir |
| Process exits unexpectedly | watchdog logs at WARN with exit code + last stderr lines, restarts at `resolve(now)` (max 3 attempts / 10 min, then mark channel degraded) |
| `now > startedAt + horizon - 30 min` | rebuild concat, restart at `resolve(now)`; a 1–2 s gap is acceptable and self-correcting |
| Channel edited / deleted | kill process, delete dir, invalidate category cache |
| JVM shutdown | `@PreDestroy` kill all |

The restart-at-wall-clock property (invariant 4) is what makes this safe: every recovery path
just asks the timeline where it should be.

### 6.4 Idle detection

Do **not** keep an in-memory viewer counter — it dies with the JVM. Query existing state:
`XtreamSession.find("type = 'live' and streamId = ?1 and active = true and lastActivity > ?2")`.
`XtreamSessionService` already bumps `lastActivity` on HLS proxy reads; the new
`ChannelStreamApi` must do the same on every manifest and segment request.

---

## 7. Exposure — exact touch points

> Several call sites reject `streamUrl == null`. These are the traps; the plan calls them out
> so the implementation does not silently ship invisible channels.

### 7.1 `API/Rest/GetPhpApi.java`

- `if (ch.streamUrl == null || ch.streamUrl.isBlank()) continue;` → skip only when
  `generatedChannelId == null` **and** `streamUrl` is blank.
- `group-title`: use `ch.groupTitle` (already mirrored) — falls back to `"JMedia Channels"`.
- Emit `radioTag = ""`, `catchup` absent (no archive).
- Stream URL stays `/live/{user}/{pass}/{id}.{ext}` — unchanged shape.

### 7.2 `API/Rest/XtreamStreamAPI.java`

- `streamLive`: branch **before** the `streamUrl == null` guard:

```java
if (ch.generatedChannelId != null) {
    return streamGeneratedChannel(ch, user, ext, ip);
}
```

  `streamGeneratedChannel`:
  1. `Channel` loaded, `enabled` checked, timeline resolves (404 if `OFF_AIR`).
  2. `xtreamSessionService.startSession("live", user, uid, ch.id, ext, ip)` → `rec`.
  3. `channelPlayoutService.ensureStarted(channel)` (blocks up to 3 s for the first segment).
  4. `302` → `{base}api/channel/{channelId}/{rec.sessionId}/index.m3u8`.

  Serving HLS for `.ts` requests too is deliberate: redirecting TS clients to an HLS manifest
  is what ErsatzTV/Tunarr-backed Xtream servers do, and every tested client follows it.
  Compatibility matrix in §10.

- `serveTimeshift`: generated channels have no catch-up metadata ⇒ `catchupService.isAvailable`
  is false and the existing 404 path handles it. No change, but add a test.

### 7.3 New `API/Rest/ChannelStreamApi.java`

```
GET /api/channel/{channelId}/{token}/index.m3u8
GET /api/channel/{channelId}/{token}/{segment}
```

- `{token}` = `XtreamSession.sessionId`; validate with `findBySessionId`, `active = true`,
  `type = "live"`, `streamId = channelId`. Tokens live in the **path prefix** so relative
  segment URIs inherit them — no per-segment query strings, no cookie needed (same trick as
  `HlsResource`'s token model).
- Auth filter: add `/api/channel/` to the `JMediaAuthFilter` allow-list; the token is the
  credential.
- Manifest is served as `application/vnd.apple.mpegurl`, segments with correct `Content-Type`
  and `Cache-Control: no-store` on the manifest (must be re-fetched).
- Bump `lastActivity` on every hit.

### 7.4 `API/Rest/XtreamCodesAPI.java`

- `buildLiveCategories`: if any enabled generated channel exists, add
  `XtreamCategory(GENERATED_CATEGORY_ID, "JMedia Channels")` after the "All" bucket.
  Constant `GENERATED_CATEGORY_ID = "999998"` (the `"999999"` "All" bucket already reserves
  that namespace; playlist ids are small auto-increments so collision is theoretical).
- `getLiveStreams`: add a branch for `GENERATED_CATEGORY_ID` before the `Long.parseLong`
  path, returning generated shadow rows. Set `tv_archive = 0`,
  `tv_archive_duration = 0`, `epg_channel_id = tvgId`.
- `getShortEpg` / `getFullEpg`: if `ch.generatedChannelId != null`, build `epg_listings` from
  `TimelineService.programmes(now, now + window)` instead of `epgService`. Reuse
  `buildEpgResponse` so the JSON shape is identical.
- `getLiveStreamInfo`: same branch for `info.name` / `info.category`.
- Category cache: call `LiveGroupService.invalidateCategories()` on any channel
  create/update/delete (it already gates the two-minute TTL).

### 7.5 `API/Rest/XmlTvApi.java`

- Channel list already comes from `LiveChannel`; shadow rows have `tvgId`, so they appear
  automatically. `findChannelName` / `findChannelLogo` work off the mirrored fields.
- Programmes: after the existing `EpgEntry` loop, append a loop over generated channels
  emitting `TimelineService.programmes(now - 2h, now + 48h, 200)` with
  `channel = tvgId`, `start`/`stop` in XMLTV UTC format, `title`, `desc`, `icon`.
- Keep the existing `+0000` formatting helper; do not introduce a second formatter.

---

## 8. Design limits (guidance, not an enforced manifest)

**Decision (2026-12-02):** no separate `LIMITS.md` for this feature. The repo's existing
`LIMITS.md` stays as the shipped Music Multi-Genre record. The numbers below are acceptance
criteria for the phases — they are reviewed at each phase exit, not enforced by a CI gate.

### Architecture
- **L-A1** `TimelineService` is pure: no CDI, no Panache, no HTTP imports.
  Measure: `grep -E 'jakarta|io.quarkus|javax' TimelineService.java` → empty. Enforce: review + test.
- **L-A2** Each new Java file ≤ 250 non-blank non-comment lines. Enforce: review.
- **L-A3** Two new tables, one nullable column. No other schema change. Enforce: migration diff.
- **L-A4** ≤ 6 new REST endpoints, all under `/api/channels` or `/api/channel`. Enforce: route grep.

### Feature
- **L-F1** v1 mode is **rotation only**. No absolute time slots, no filler, no ads, no DVR.
- **L-F2** ≤ 2 000 slots per channel; ≤ 50 channels. Enforce: service validation.
- **L-F3** EPG is derived on demand; ≤ 200 programmes per channel per request.
- **L-F4** Generated channels never advertise catch-up (`tv_archive = 0`).

### Data
- **L-D1** `video` table and music persistence unit untouched. Enforce: migration diff.
- **L-D2** `duration_ms` is a snapshot; only "Rebuild" rewrites it.
- **L-D3** Deleting a `Channel` deletes its `live_channel` projection in the same transaction.

### Performance
- **L-S1** `TimelineService.resolve` p95 ≤ 5 ms with 2 000 slots (JMH-free microbench in a test).
- **L-S2** One FFmpeg process per channel regardless of viewer count.
- **L-S3** First viewer to first segment ≤ 3 s on the reference host.
- **L-S4** Idle channel consumes 0 processes and 0 MB RAM after 120 s.

### Scope (per phase)
- **L-C1** Phase A ≤ 8 files / ≤ 400 changed lines.
- **L-C2** No mixed refactors; imported-channel code paths keep behaviour.
- **L-C3** Existing test suite stays green.

### Dependencies
- **L-Dep1** No new runtime dependencies. FFmpeg is already required.

### Scope decisions already made
- **S-1** Channels are **global and admin-managed**. `profileId` stays in the schema (nullable,
  unused) so per-profile channels can be added later without a migration. Every profile sees
  every channel in Xtream, M3U and XMLTV.
- **S-2** No player/UI work is required to consume channels; existing clients are the target.

---

## 9. Phased implementation

### Phase A — Timeline core (no I/O, no UI)

| # | Task | File |
|---|---|---|
| A1 | `Channel`, `ChannelSlot` entities | `Models/Video/Channel.java`, `ChannelSlot.java` |
| A2 | Migration SQL + one `runScript` line | `resources/db/migrate-generated-channels.sql`, `Migrations/DatabaseMigration.java` |
| A3 | Pure `TimelineService` (`resolve`, `programmes`, `Slot`/`Programme`/`NowPlaying`) | `Services/TimelineService.java` |
| A4 | Unit tests for every row of §5.3 | `src/test/java/Services/TimelineServiceTest.java` |

**Exit criteria:** tests green; no endpoint, no UI, no FFmpeg. The whole hard part of the
feature is provably correct before anything streams.

### Phase B — Channel CRUD + projection

| # | Task | File |
|---|---|---|
| B1 | `ChannelService`: create/update/delete, add/remove/reorder slots, seeded shuffle, rebuild durations | `Services/ChannelService.java` |
| B2 | Shadow `live_channel` sync + `generated_channel_id` field | `Models/Video/LiveChannel.java`, `ChannelService` |
| B3 | Admin REST: `GET/POST/PUT/DELETE /api/channels`, `POST /api/channels/{id}/slots`, `POST /api/channels/{id}/shuffle`, `GET /api/channels/{id}/now` | `API/Rest/ChannelApi.java` |
| B4 | Category cache invalidation on every mutation | `ChannelService` |
| B5 | Integration check: refresh an M3U playlist, assert generated projection survives | `scripts/it/it-channels.sh` |

**Exit criteria:** a channel exists and appears in `get_live_streams`; `/get.php` lists it.

### Phase C — Playout + streaming

| # | Task | File |
|---|---|---|
| C1 | `ChannelPlayoutService`: concat builder, process start/stop, watchdog, idle sweep, `@PreDestroy` | `Services/ChannelPlayoutService.java` |
| C2 | Manifest/segment endpoint with session-token path auth | `API/Rest/ChannelStreamApi.java` |
| C3 | `streamLive` branch + 302 | `API/Rest/XtreamStreamAPI.java` |
| C4 | `GetPhpApi` null-`streamUrl` fix | `API/Rest/GetPhpApi.java` |
| C5 | Auth-filter allow-list entry | `Filters/JMediaAuthFilter.java` |
| C6 | Config: `jmedia.channels.idle-seconds=120`, `horizon-minutes=360`, `segment-seconds=4` | `application.properties` |

**Exit criteria:** VLC and TiviMate both play a generated channel; two simultaneous viewers
share one FFmpeg; killing FFmpeg by hand recovers within one watchdog cycle.

### Phase D — Guide + Xtream polish

| # | Task | File |
|---|---|---|
| D1 | XMLTV programmes from timeline | `API/Rest/XmlTvApi.java` |
| D2 | `get_short_epg` / `get_epg` / `get_simple_data_table` from timeline | `API/Rest/XtreamCodesAPI.java` |
| D3 | Generated category in `get_live_categories` / `get_live_streams` | `API/Rest/XtreamCodesAPI.java` |
| D4 | `get_live_stream_info` branch | `API/Rest/XtreamCodesAPI.java` |

**Exit criteria:** the TV guide in TiviMate shows correct programme names and times; the
programme shown in the guide is the file actually playing (spot-check three channels).

### Phase E — Admin UI

| # | Task |
|---|---|
| E1 | "Channels" tab in settings: list, create (name, number, group, logo), enable/disable |
| E2 | Slot editor: add from library (multi-select), drag/up/down reorder, remove, shuffle, rebuild |
| E3 | "Now / Next" preview using `GET /api/channels/{id}/now` |
| E4 | Reuse existing HTMX fragment style; no new JS framework |

**Exit criteria:** a channel can be built end-to-end without touching the database.

### Phase F (deferred) — out of scope for 1.49.0

Absolute-time slots, filler/commercials, hardware encoders, `-c copy` when the horizon is
codec-homogeneous, per-channel output profiles, catch-up from playout archives.

---

## 10. Test plan

**Unit (must exist before Phase C):**

- Timeline: empty, single slot, exact boundary, anchor in future, sub-second slot, wrap across
  3 cycles, 2 000 slots, `programmes()` window that starts mid-slot and ends across a cycle.
- Projection sync: create → shadow row exists with `tvgId`; update → mirrored; delete → gone.
- Import survival: `M3uService` refresh by playlist id does not touch NULL-playlist rows.
- EPG derivation: programme start/stop are contiguous (no gaps, no overlaps) over 48 h.

**Integration (`scripts/it/it-channels.sh`, packaged runtime, mirrors existing `it-*.sh`):**

1. Create channel with 3 slots (short clips), anchor = now − 1 min.
2. `get_live_streams` contains it; `get_short_epg` returns the expected programme.
3. `curl -L /live/user/pass/{id}.m3u8` returns a manifest with ≥ 1 segment.
4. Segment fetch succeeds; second viewer gets the same manifest and does **not** spawn a
   second FFmpeg (`ps` count assertion).
5. Idle 130 s → process gone.
6. Restart FFmpeg mid-programme → next manifest still points at the wall-clock position
   (compare `resolve(now)` before and after).

**Manual matrix (no browser automation):**

| Client | Expectation |
|---|---|
| VLC (`.m3u8` and `.ts`) | plays, joins at live edge |
| TiviMate | channel in guide, programme names, play |
| BlueiPTV / TCL | plays after 302 |
| Jellyfin with Xtream plugin | channel listed, EPG populated |
| Browser (existing live-tv fragment) | not required in v1 |

---

## 11. Risks

| # | Risk | Mitigation |
|---|---|---|
| R1 | `-ss` on the concat demuxer lands a second or two off | Accepted for TV; assert within ±3 s in the integration test |
| R2 | Clients that insist on raw MPEG-TS rather than an HLS redirect | Test matrix; fallback plan is a `-f mpegts` pipe endpoint (Phase F, not v1) |
| R3 | CPU cost of 24/7 encoding | Idle shutdown (L-S4) + 720p default + `veryfast`; hardware encoders deferred but the seam exists |
| R4 | Mixed-container concat produces timestamp warnings | `-fflags +genpts`, log at WARN, restart watchdog |
| R5 | A deleted/re-scanned video invalidates the concat file mid-run | Watchdog rebuild window is 30 min; a missing file kills FFmpeg and the restart path resolves the new timeline |
| R6 | Wall-clock jumps (NTP/DST) | Everything is epoch-ms UTC; a jump simply moves the channel, which is correct |
| R7 | Schema drift on users' existing H2 files | Idempotent SQL, `ADD COLUMN IF NOT EXISTS`, verified by an upgrade test against a 1.48.x database |

---

## 12. Non-goals (explicit)

- DVR / recording / catch-up for generated channels.
- Filler, bumpers, commercials (the Tunarr differentiator we are consciously not copying yet).
- Absolute "a movie at 20:00" slots.
- Multi-bitrate ladders per channel (single 720p rendition in v1).
- Syncing channels across servers (`SyncAPI` untouched).

---

## 13. Delivery

- One PR per phase; Phase A merges independently and ships no user-visible change.
- Version bump `1.48.124 → 1.49.0` in `pom.xml`, in the Phase C commit (first user-visible
  release of the feature), not before.
- Logging: every new `catch` logs at WARN/ERROR with `channelId`; no `System.out`, no
  swallowed exceptions. `DatabaseMigration.runScript`'s `System.err.println` is a pre-existing
  gap — if touched, fix it in a **separate** commit (L-C2).

---

## 14. Decisions and remaining questions

**Recorded (2026-12-02):**

1. **Limits:** no separate manifest file; the numbers in §8 are phase acceptance criteria only.
2. **Channel visibility:** global, admin-managed (`profileId` reserved but unused).
3. **Delivery:** plan only for now. Phase A begins when you ask for it.

**Still open (non-blocking for Phase A):**

1. **Output resolution:** is 720p the right v1 default, or must it honour source resolution?
   (Affects L-S3 and the FFmpeg command in §6.2.)
2. **Shuffle:** author-time shuffle (stable, stored order) is what Phase B implements. Is
   per-cycle reshuffling ever wanted? It would break invariant 1 and is not planned.
