package Services;

import Models.Settings.Settings;
import Models.Video.AudioTrack;
import Models.Video.Video;
import Utils.FragmentedMp4Seeker;
import jakarta.annotation.PostConstruct;
import jakarta.annotation.PreDestroy;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.stream.Collectors;
import java.util.Locale;
import java.util.Map;
import java.util.Scanner;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

@ApplicationScoped
public class TranscodingService {

    private static final Logger LOG = LoggerFactory.getLogger(TranscodingService.class);

    private static final List<String> MP4_COMPATIBLE_AUDIO_CODECS = List.of(
        "aac", "mp3", "ac3", "eac3", "opus", "vorbis"
    );

    /** Output-codec tags used for stream selection and cache-key partitioning. */
    public static final String CODEC_COPY = "copy";
    public static final String CODEC_H264 = "h264";
    public static final String CODEC_HEVC = "hevc";

    /**
     * Parses the client capability query parameter ({@code ?codecs=hevc,av1})
     * into a normalized set. Accepts the common aliases and is deliberately
     * lenient: unknown tokens are kept (callers only test for known ones) and
     * a null/blank value yields an empty set, meaning "legacy client, no
     * declared capabilities".
     */
    public static java.util.Set<String> parseClientCodecs(String raw) {
        if (raw == null || raw.isBlank()) {
            return java.util.Set.of();
        }
        java.util.Set<String> codecs = new java.util.LinkedHashSet<>();
        for (String token : raw.split(",")) {
            String c = token.trim().toLowerCase(Locale.ROOT);
            if (c.isEmpty()) {
                continue;
            }
            if ("h265".equals(c)) {
                c = CODEC_HEVC;
            } else if ("av01".equals(c)) {
                c = "av1";
            } else if ("ac-3".equals(c)) {
                c = "ac3";
            } else if ("ec-3".equals(c)) {
                c = "eac3";
            }
            codecs.add(c);
        }
        return java.util.Set.copyOf(codecs);
    }

    @Inject
    VideoService videoService;

    @Inject
    FFmpegDiscoveryService discoveryService;

    @Inject
    GpuScheduler gpuScheduler;

    @Inject
    HdrToneMapService hdrToneMapService;

    @Inject
    SettingsService settingsService;

    @Inject
    VideoConversionService videoConversionService;

    @Inject
    SegmentCacheService segmentCacheService;

    private final Map<String, Process> activeProcesses = new ConcurrentHashMap<>();
    private final Map<String, Long> processLastOutput = new ConcurrentHashMap<>();
    private final Map<Long, java.util.Set<String>> videoProcessKeys = new ConcurrentHashMap<>();
    /** Process keys whose transcodes were intentionally killed by a
     *  latest-seek-wins supersede (releaseStaleTranscodesForVideo). Their partial
     *  output is KEPT as a complete cache segment — see runFFmpeg completion. */
    private final java.util.Set<String> supersededProcessKeys = ConcurrentHashMap.newKeySet();
    /** Process keys killed as zombies by {@link #zombieKillWriters}: their completion
     *  handler must keep the segment file (trimmed, without a .done marker) so the
     *  restart transcode can resume-append into it. A plain kill deletes the file. */
    private final java.util.Set<String> zombieRestartProcessKeys = ConcurrentHashMap.newKeySet();

    private static final long TRANSCODE_IDLE_TTL_MS = 48 * 60 * 60 * 1000L;
    private static final long CACHE_FILE_TTL_MS = 7 * 24 * 60 * 60 * 1000L;
    /* Poll interval + no-reader grace for the segment reader watchdog: a
     * segment-backed transcode whose client disconnected keeps writing only
     * while a reader is attached; after this long with zero readers it is
     * stopped instead of transcoding an entire movie to EOF for nobody. */
    private static final long READER_WATCHDOG_POLL_MS = 1000L;
    private static final long SEGMENT_READER_KILL_GRACE_MS = 10 * 1000L;
    /* Default cap on complete (".done"-marked) cache files kept in the temp
     * dir, used when the maxCompleteCacheFiles setting is unset. Eviction is
     * LRU: mtime is refreshed on every cache serve, so the oldest files are
     * the least-recently-watched. Independent of the 7-day TTL sweep above,
     * which still runs for whatever survives. */
    private static final int DEFAULT_MAX_COMPLETE_CACHE_FILES = 15;
    private static final long TRANSCODE_START_TIMEOUT_MS = 90_000L;
    private static final long TRANSCODE_STALL_TTL_MS = 10 * 60 * 1000L; // no output for 10min => abandoned
    private static final long PARTIAL_CACHE_GRACE_MS = 60 * 60 * 1000L; // delete partial (no .done) after 1h idle
    private static final long TRANSCODE_FILE_REMOVED_GRACE_MS = 5_000L; // waiters allow this long for a writer to re-create the temp file
    // Mirror of VideoStreamResource.FAR_SEEK_AHEAD_SECONDS: a seek target this far past a
    // growing segment's written frontier is served by a fresh transcode, not the segment.
    private static final double FAR_SEEK_AHEAD_SECONDS = 15.0;

    // The Arc A380 does the encoding work in hardware, so the old cores/4 rule (4 on a
    // 16-core box) throttled playback far below what the GPU can sustain. What actually
    // bounds concurrency here is system RAM per ffmpeg child plus disk read bandwidth, so
    // the auto size now scales with cores/2 and caps at 12.
    private static final int AUTO_MAX_CONCURRENT_TRANSCODES = Math.max(1, Math.min(Runtime.getRuntime().availableProcessors() / 2, 12));
    private volatile java.util.concurrent.Semaphore transcodePermits; // swapped live by updateMaxConcurrentTranscodes(); each acquire/release pair uses the instance captured at acquire time
    private volatile int transcodePoolSize; // current pool size (mirrors transcodePermits.availablePermits() at creation time)
    private volatile boolean transcodingDisabled = false;

    private final AtomicLong transcodeAttemptCount = new AtomicLong(0);
    private final AtomicLong transcodeFailureCount = new AtomicLong(0);
    private final AtomicLong transcodeOomCount = new AtomicLong(0);
    private final AtomicLong transcodeEofRetryCount = new AtomicLong(0);
    private final AtomicLong transcodeHwFallbackCount = new AtomicLong(0);
    private final AtomicLong transcodeRetryCount = new AtomicLong(0);

    private static class ActiveTranscode {
        final String key;
        volatile Process process; // non-final so placeholder can be updated after FFmpeg starts
        final Path tempFile;
        final String codecTag; // effective codec ("copy"/"hevc"/"hw-h264"/"sw-h264")
        final AtomicInteger refCount = new AtomicInteger(1);
        final StringBuilder errorOutput = new StringBuilder();
        volatile long lastAccessed = System.currentTimeMillis();
        volatile boolean completed;
        volatile boolean failed;
        final AtomicBoolean discontinuityDetected = new AtomicBoolean(false); // New flag for discontinuity
        /** Latest FFmpeg -progress values (speed, fps, bitrate, out_time...). */
        final Map<String, String> progress = new ConcurrentHashMap<>();
        ScheduledFuture<?> cleanupFuture;
        volatile long lastFileGrowth = System.currentTimeMillis();
        volatile long lastFileSize = 0;

        ActiveTranscode(String key, Process process, Path tempFile, String codecTag) {
            this.key = key;
            this.process = process;
            this.tempFile = tempFile;
            this.codecTag = codecTag;
        }
    }

    private final ConcurrentHashMap<String, ActiveTranscode> activeTranscodes = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, Boolean> transcodeNeededCache = new ConcurrentHashMap<>();
    private final ScheduledExecutorService cleanupExecutor = Executors.newSingleThreadScheduledExecutor(r -> {
        Thread t = new Thread(r, "transcode-cleanup");
        t.setDaemon(true);
        return t;
    });

    private final ScheduledExecutorService cacheCleanupExecutor = Executors.newSingleThreadScheduledExecutor(r -> {
        Thread t = new Thread(r, "cache-cleanup");
        t.setDaemon(true);
        return t;
    });

    // ── Gap backfill (SegmentCacheService) ─────────────────────────────────

    /* Serializes background gap transcodes outside the streaming permit pool.
     * Shutdown uses a Quarkus ShutdownEvent observer (onShutdown below) because
     * CDI allows at most one @PreDestroy per bean and stopAllTranscoding()
     * already takes that slot. */
    private final ExecutorService gapExecutor = Executors.newSingleThreadExecutor(r -> {
        Thread t = new Thread(r, "gap-transcode");
        t.setDaemon(true);
        return t;
    });
    private final Map<String, Process> activeGapProcesses = new ConcurrentHashMap<>();

    @PostConstruct
    void init() {
        cacheCleanupExecutor.scheduleAtFixedRate(this::cleanupOldCacheFiles, 1, 1, TimeUnit.HOURS);
        cleanupExecutor.scheduleAtFixedRate(this::sweepStalledProcesses, 1, 1, TimeUnit.MINUTES);
        Integer configured = readConfiguredMaxConcurrentTranscodes();
        if (configured != null && configured < 0) {
            disableTranscoding();
            return;
        }
        int poolSize = resolveMaxConcurrentTranscodes();
        transcodePoolSize = poolSize;
        transcodePermits = new java.util.concurrent.Semaphore(poolSize, true);
        LOG.info("Max concurrent transcodes: {} ({} available processors)", poolSize, Runtime.getRuntime().availableProcessors());
    }

    private Integer readConfiguredMaxConcurrentTranscodes() {
        try {
            Settings settings = settingsService.getSettingsOrNull();
            return settings != null ? settings.getMaxConcurrentTranscodes() : null;
        } catch (Exception e) {
            LOG.warn("Failed to read maxConcurrentTranscodes setting: {}", e.getMessage());
            return null;
        }
    }

    private void disableTranscoding() {
        int oldSize = transcodePoolSize;
        transcodingDisabled = true;
        transcodePoolSize = 0;
        transcodePermits = new java.util.concurrent.Semaphore(0, true);
        LOG.info("Max concurrent transcodes set to OFF (-1), was: {}", oldSize);
    }

    private int resolveMaxConcurrentTranscodes() {
        try {
            Settings settings = settingsService.getSettingsOrNull();
            Integer configured = settings != null ? settings.getMaxConcurrentTranscodes() : null;
            if (configured != null && configured > 0) {
                return Math.max(1, configured);
            }
        } catch (Exception e) {
            LOG.warn("Failed to read maxConcurrentTranscodes setting, falling back to auto: {}", e.getMessage());
        }
        return AUTO_MAX_CONCURRENT_TRANSCODES;
    }

    /**
     * Resizes the transcode permit pool immediately, without a restart. Invoked when the
     * maxConcurrentTranscodes setting is updated via the API.
     *
     * A fresh Semaphore is swapped in so the new size applies to every subsequent request.
     * In-flight transcodes release into the pool instance they acquired from (see runFFmpeg),
     * so the new pool's permit count can never drift and the swap cannot over-commit.
     */
    public void updateMaxConcurrentTranscodes(int configured) {
        if (configured < 0) {
            disableTranscoding();
            return;
        }
        transcodingDisabled = false;
        int newSize = configured > 0 ? Math.max(1, configured) : AUTO_MAX_CONCURRENT_TRANSCODES;
        int oldSize = transcodePoolSize;
        transcodePoolSize = newSize;
        transcodePermits = new java.util.concurrent.Semaphore(newSize, true);
        LOG.info("Max concurrent transcodes updated live: {} -> {} ({} available processors)",
                 oldSize, newSize, Runtime.getRuntime().availableProcessors());
    }

    public int getCurrentMaxConcurrentTranscodes() {
        return transcodePoolSize;
    }

    private int resolveMaxCompleteCacheFiles() {
        try {
            Settings settings = settingsService.getOrCreateSettings();
            Integer configured = settings != null ? settings.getMaxCompleteCacheFiles() : null;
            if (configured != null && configured > 0) {
                return configured;
            }
        } catch (Exception e) {
            LOG.warn("Failed to read maxCompleteCacheFiles setting, falling back to default {}: {}", DEFAULT_MAX_COMPLETE_CACHE_FILES, e.getMessage());
        }
        return DEFAULT_MAX_COMPLETE_CACHE_FILES;
    }

    private void cleanupOldCacheFiles() {
        try {
            Path dir = getTempDir();
            long cutoff = System.currentTimeMillis() - CACHE_FILE_TTL_MS;
            try (java.util.stream.Stream<Path> files = java.nio.file.Files.list(dir)) {
                files.filter(p -> p.getFileName().toString().startsWith("cache-") && p.toString().endsWith(".mp4"))
                     .filter(p -> {
                         try {
                             return java.nio.file.Files.getLastModifiedTime(p).toMillis() < cutoff;
                         } catch (IOException e) {
                             return false;
                         }
                     })
                     .filter(p -> segmentCacheService.getActiveReaderCount(p) == 0)
                     .forEach(p -> {
                         try {
                             java.nio.file.Files.delete(p);
                             java.nio.file.Files.deleteIfExists(completedMarkerPath(p));
                             java.nio.file.Files.deleteIfExists(Paths.get(p.toString() + ".json"));
                             LOG.info("Deleted stale cache file: {}", p);
                         } catch (IOException e) {
                             LOG.warn("Failed to delete stale cache file {}: {}", p, e.getMessage());
                         }
                     });
            }
            // Partial cache files (no .done marker) left by aborted or abandoned
            // transcodes are garbage even when recently modified. Active transcodes
            // keep writing so their files never reach the grace cutoff.
            long partialCutoff = System.currentTimeMillis() - PARTIAL_CACHE_GRACE_MS;
            try (java.util.stream.Stream<Path> files = java.nio.file.Files.list(dir)) {
                files.filter(p -> p.getFileName().toString().startsWith("cache-") && p.toString().endsWith(".mp4"))
                     .filter(p -> !java.nio.file.Files.exists(completedMarkerPath(p)))
                     .filter(p -> !isCacheBeingWritten(p))
                     .filter(p -> segmentCacheService.getActiveReaderCount(p) == 0)
                     .filter(p -> {
                         try {
                             return java.nio.file.Files.getLastModifiedTime(p).toMillis() < partialCutoff;
                         } catch (IOException e) {
                             return false;
                         }
                     })
                     .forEach(p -> {
                         try {
                             java.nio.file.Files.delete(p);
                             java.nio.file.Files.deleteIfExists(Paths.get(p.toString() + ".json"));
                             LOG.info("Deleted abandoned partial cache file: {}", p);
                         } catch (IOException e) {
                             LOG.warn("Failed to delete abandoned partial cache file {}: {}", p, e.getMessage());
                         }
                     });
            }
            // LRU cap on complete caches: these (concatenated/fully-watched
            // episodes) are the biggest files, so bound how many we keep even
            // though each is still subject to the 7-day TTL sweep above.
            // Complete files carry a .done marker and their mtime is refreshed
            // on every cache serve, so evicting the oldest = evicting the
            // least-recently-watched.
            try (java.util.stream.Stream<Path> files = java.nio.file.Files.list(dir)) {
                int cap = resolveMaxCompleteCacheFiles();
                List<Path> completeCaches = files
                        .filter(p -> p.getFileName().toString().startsWith("cache-") && p.toString().endsWith(".mp4"))
                        .filter(p -> java.nio.file.Files.exists(completedMarkerPath(p)))
                        .sorted(Comparator.comparingLong(TranscodingService::lastModifiedMillis))
                        .collect(Collectors.toList());
                int excess = completeCaches.size() - cap;
                if (excess > 0) {
                    for (Path p : completeCaches.subList(0, excess)) {
                        if (segmentCacheService.getActiveReaderCount(p) > 0) {
                            LOG.debug("Skipping LRU eviction of active reader target: {}", p);
                            continue;
                        }
                        try {
                            java.nio.file.Files.delete(p);
                            java.nio.file.Files.deleteIfExists(completedMarkerPath(p));
                            java.nio.file.Files.deleteIfExists(Paths.get(p.toString() + ".json"));
                            LOG.info("Evicted complete cache file (cap {}): {}", cap, p);
                        } catch (IOException e) {
                            LOG.warn("Failed to evict complete cache file {}: {}", p, e.getMessage());
                        }
                    }
                }
            }
            // Stale-chain purge: a chain whose source file changed on disk is
            // invalidated wholesale so stale bytes are never served.
            try {
                segmentCacheService.sweepStaleChains();
            } catch (Exception e) {
                LOG.warn("Stale-chain sweep failed: {}", e.getMessage());
            }
            // Orphan sweep: sidecars (.json) and completion markers (.done) whose
            // base cache-*.mp4 no longer exists. Every pass above anchors on .mp4,
            // so sidecars stranded by a failed delete/purge were never visited.
            // Safe: startSegment writes the .mp4 before the sidecar, and .done is
            // only written after the segment completes.
            try (java.util.stream.Stream<Path> files = java.nio.file.Files.list(dir)) {
                files.filter(p -> {
                            String name = p.getFileName().toString();
                            return name.startsWith("cache-") && (name.endsWith(".json") || name.endsWith(".done"));
                        })
                     .filter(p -> {
                            String name = p.getFileName().toString();
                            String base = name.endsWith(".json")
                                    ? name.substring(0, name.length() - ".json".length())
                                    : name.substring(0, name.length() - ".done".length());
                            return !java.nio.file.Files.exists(p.resolveSibling(base));
                        })
                     .forEach(p -> {
                            try {
                                java.nio.file.Files.delete(p);
                                LOG.info("Deleted orphaned cache sidecar/marker: {}", p);
                            } catch (IOException e) {
                                LOG.warn("Failed to delete orphaned cache sidecar/marker {}: {}", p, e.getMessage());
                            }
                        });
            }
        } catch (IOException e) {
            LOG.warn("Cache cleanup failed: {}", e.getMessage());
        }
    }

    /**
     * Canonical cache identity for a (video, audio track, quality) stream.
     *
     * <p>The output codec is part of the identity: an H.264 and an HEVC variant
     * of the same request must never share a segment file, a sidecar or a
     * transcode lifecycle entry — one device would otherwise be served the
     * other device's bytes (and a codec it may not be able to decode).
     *
     * <p>Shared with {@link SegmentCacheService} so segment names and transcode
     * cache names can never drift apart (they did before: the segment hash
     * ignored the codec while the temp-file hash included it, which broke the
     * "keep the segment my request reads" protection during drag-seeks).
     */
    static String cacheKey(Long videoId, int audioTrackIndex, int qualityHeight, String codecTag) {
        String base = videoId + "|" + audioTrackIndex + "|" + qualityHeight;
        return (codecTag == null || codecTag.isEmpty()) ? base : base + "|" + codecTag;
    }

    /** Safe absolute hashCode — Math.abs returns negative when
     *  hashCode == Integer.MIN_VALUE, producing cache file names like
     *  cache--2147483648-... which break prefix matching. */
    private static int safeAbsHash(String key) {
        int h = key.hashCode();
        return (h == Integer.MIN_VALUE) ? Integer.MAX_VALUE : Math.abs(h);
    }

    /** File mtime in millis; Long.MAX_VALUE if unreadable, so a file we can't
     *  inspect is never the LRU-eviction victim. */
    private static long lastModifiedMillis(Path p) {
        try {
            return java.nio.file.Files.getLastModifiedTime(p).toMillis();
        } catch (IOException e) {
            return Long.MAX_VALUE;
        }
    }

    /** Kills FFmpeg processes that have produced no output for TRANSCODE_STALL_TTL_MS.
     *  Backstop for abandoned transcodes whose client vanished without a socket-write
     *  failure (e.g. FFmpeg blocked reading its input while the stream loop idles). */
    private void sweepStalledProcesses() {
        long cutoff = System.currentTimeMillis() - TRANSCODE_STALL_TTL_MS;
        activeProcesses.forEach((key, proc) -> {
            if (!proc.isAlive()) return;
            Long lastOutput = processLastOutput.get(key);
            if (lastOutput != null && lastOutput < cutoff) {
                LOG.warn("Killing stalled FFmpeg process {} (no output for over {} ms)", key, TRANSCODE_STALL_TTL_MS);
                proc.destroyForcibly();
            }
        });
    }

    private boolean isHardwareAccelerationEnabled() {
        try {
            Models.Settings.Settings settings = settingsService.getOrCreateSettings();
            return settings.getHardwareAccelerationEnabled() != null ? settings.getHardwareAccelerationEnabled() : true;
        } catch (Exception e) {
            LOG.debug("Could not read hardware acceleration setting, defaulting to enabled: {}", e.getMessage());
            return true;
        }
    }

    // Only codecs that EVERY browser (Chrome/Edge/Firefox/Safari incl. iOS)
    // Audio codecs that can be copied verbatim — all modern browsers decode
    // these natively: AAC/MP3 (universal), FLAC (Safari 17+, others), and
    // Opus/Vorbis (Chrome 33+/Firefox 22+/Edge 17+/Safari 17.1+).
    // AC3/EAC3 are decoded natively by Chrome/Edge on Windows (OS codec),
    // Firefox on Windows (OS codec), and Safari (VideoToolbox).  They are NOT
    // decoded by Chrome on macOS or Firefox on Linux — those UAs fall through
    // to audio transcode via canCopyAudioForClient().
    // DTS/TrueHD are never natively decodable in browsers and stay transcoded.
    private static final java.util.Set<String> COPYABLE_AUDIO_CODECS = java.util.Set.of(
        "aac", "mp3", "flac", "opus", "vorbis", "ac3", "eac3"
    );

    /** Codecs that need UA-based gating: the browser *can* decode them on some
     *  platforms but not others.  If the UA check fails, audio is transcoded. */
    private static final java.util.Set<String> UA_GATED_AUDIO_CODECS = java.util.Set.of(
        "ac3", "eac3"
    );

    private boolean canCopyAudio(Video video) {
        if (video.audioCodec == null) {
            return false;
        }
        String codec = video.audioCodec.toLowerCase(Locale.ROOT);
        return COPYABLE_AUDIO_CODECS.contains(codec);
    }

    /** Like {@link #canCopyAudio(Video)} but also gates UA-sensitive codecs
     *  (AC3/EAC3) on browsers that can't decode them. */
    private boolean canCopyAudioForClient(Video video, String userAgent) {
        return canCopyAudioForClient(video, userAgent, null);
    }

    /**
     * Client-capability-aware audio copy decision.
     *
     * @param audioCodecsParam the browser's declared audio capabilities
     *                         ({@code ?audioCodecs=ac3,eac3}). A non-null value
     *                         is authoritative: an empty string means the client
     *                         can decode none of the gated codecs, so AC-3/E-AC-3
     *                         must be transcoded to AAC. A null value (legacy
     *                         client) falls back to the UA heuristic.
     */
    public boolean canCopyAudioForClient(Video video, String userAgent, String audioCodecsParam) {
        return video.audioCodec != null
                && canCopyAudioCodecForClient(video.audioCodec, userAgent, audioCodecsParam);
    }

    /**
     * Same decision as {@link #canCopyAudioForClient(Video, String, String)} but
     * for an explicit codec name (HLS checks each audio rendition track).
     */
    public boolean canCopyAudioCodecForClient(String audioCodec, String userAgent, String audioCodecsParam) {
        if (audioCodec == null) {
            return false;
        }
        String codec = audioCodec.toLowerCase(Locale.ROOT);
        if (!COPYABLE_AUDIO_CODECS.contains(codec)) {
            return false;
        }
        if (!UA_GATED_AUDIO_CODECS.contains(codec)) {
            return true;
        }
        // Modern clients prove support themselves. Never assume a Chromium
        // browser on Windows has the OS Dolby codec installed.
        if (audioCodecsParam != null) {
            return parseClientCodecs(audioCodecsParam).contains(codec);
        }
        if (userAgent == null) {
            return true;
        }
        String ua = userAgent.toLowerCase(Locale.ROOT);
        // Chrome on macOS has limited AC3/EAC3 support — transcode to be safe.
        if (ua.contains("macintosh") && ua.contains("chrome") && !ua.contains("edge")) {
            return false;
        }
        // Firefox on Linux depends on gstreamer — transcode to be safe.
        if (ua.contains("linux") && ua.contains("firefox")) {
            return false;
        }
        return true;
    }

    /**
     * Resolves a raw audioTrack query value (which may be a DATABASE AudioTrack.id such as
     * 829068 from saved preferences / localStorage / AudioPreferenceEngine) to the correct
     * ffmpeg audio selector index (0:a:N). AudioTrack rows carry the real ffprobe stream
     * position in {@link AudioTrack#trackIndex} (populated by {@link FFprobeAudioService}).
     *
     * <p>Resolution: query the video's AudioTracks by DB id; if found use its stream index
     * mapped to an audio-relative index (0:a:N). If the row or its trackIndex is missing
     * / unparseable, WARN and fall back to the default audio (return -1, caller emits
     * 0:a:0?). Never emits -map 0:&lt;dbId&gt;.</p>
     */
    private int resolveAudioTrackSelector(Video video, int rawAudioTrackParam) {
        if (rawAudioTrackParam < 0) {
            return -1;
        }
        List<AudioTrack> tracks = null;
        try {
            if (video.audioTracks != null && !video.audioTracks.isEmpty()) {
                tracks = video.audioTracks;
            } else {
                // Fall back to a direct DB query when the lazy collection is not initialized.
                tracks = AudioTrack.list("video.id", video.id);
            }
        } catch (Exception e) {
            LOG.warn("Failed to load audio tracks for video {} while resolving audioTrack {}: {}", video.id, rawAudioTrackParam, e.getMessage(), e);
            return -1;
        }
        if (tracks == null || tracks.isEmpty()) {
            LOG.warn("No audio tracks found for video {} while resolving audioTrack {}; falling back to default audio", video.id, rawAudioTrackParam);
            return -1;
        }

        // 1) Treat raw param as DATABASE id: search by AudioTrack.id
        for (AudioTrack t : tracks) {
            if (t.id != null && t.id.longValue() == rawAudioTrackParam) {
                if (t.trackIndex == null) {
                    LOG.warn("AudioTrack {} for video {} has null trackIndex (unparseable); falling back to default audio for audioTrack {}", t.id, video.id, rawAudioTrackParam);
                    return -1;
                }
                int ordinal = toAudioOrdinal(tracks, t);
                if (ordinal >= 0) {
                    LOG.info("Resolved audioTrack DB id {} to ffmpeg audio selector 0:a:{} (global stream index {}) for video {}", rawAudioTrackParam, ordinal, t.trackIndex, video.id);
                    return ordinal;
                }
                // Fallback: use global index as ordinal if ordinal could not be computed (should not happen)
                LOG.warn("Failed to compute audio ordinal for AudioTrack {} (trackIndex {}); using global index as fallback for video {}", t.id, t.trackIndex, video.id);
                return t.trackIndex;
            }
        }

        // 2) No DB match — raw param may already be an ffmpeg index sent by an already-fixed client.
        //    If it matches a known global trackIndex, treat it as the correct index and convert to ordinal.
        for (AudioTrack t : tracks) {
            if (t.trackIndex != null && t.trackIndex == rawAudioTrackParam) {
                int ordinal = toAudioOrdinal(tracks, t);
                if (ordinal >= 0) {
                    LOG.warn("audioTrack param {} did not match any DB id for video {} but matches known stream index {} (audio ordinal {}); using resolved ordinal", rawAudioTrackParam, video.id, t.trackIndex, ordinal);
                    return ordinal;
                }
                LOG.warn("audioTrack param {} matches known stream index {} for video {} but ordinal unresolved; using stream index directly", rawAudioTrackParam, t.trackIndex, video.id);
                return rawAudioTrackParam;
            }
        }

        // 3) Check if raw param is already a plausible audio-ordinal (0..numAudio-1) — accept with WARN for backwards compat
        List<AudioTrack> sorted = tracks.stream()
                .filter(at -> at.trackIndex != null)
                .sorted(Comparator.comparingInt(at -> at.trackIndex))
                .collect(Collectors.toList());
        if (rawAudioTrackParam >= 0 && rawAudioTrackParam < sorted.size()) {
            LOG.warn("audioTrack param {} did not match any DB id or global index for video {}; treating as audio ordinal {} (backwards-compat)", rawAudioTrackParam, video.id, rawAudioTrackParam);
            return rawAudioTrackParam;
        }

        LOG.warn("Failed to resolve audioTrack {} for video {}: no AudioTrack with that DB id and no matching stream index ({} audio tracks); falling back to default audio", rawAudioTrackParam, video.id, tracks.size());
        return -1;
    }

    /**
     * Returns the AudioTrack that an ffmpeg audio-relative selector (0:a:N) maps
     * to, or null when the selector is negative (default mapping) or the track
     * list cannot be loaded.
     */
    private AudioTrack findAudioTrackBySelector(Video video, int selector) {
        if (video == null || selector < 0) {
            return null;
        }
        List<AudioTrack> tracks;
        try {
            if (video.audioTracks != null && !video.audioTracks.isEmpty()) {
                tracks = video.audioTracks;
            } else {
                tracks = AudioTrack.list("video.id", video.id);
            }
        } catch (Exception e) {
            LOG.warn("Failed to load audio tracks for video {} while resolving selector {}: {}", video.id, selector, e.getMessage(), e);
            return null;
        }
        if (tracks == null) {
            return null;
        }
        for (AudioTrack track : tracks) {
            if (toAudioOrdinal(tracks, track) == selector) {
                return track;
            }
        }
        return null;
    }

    private int toAudioOrdinal(List<AudioTrack> tracks, AudioTrack target) {
        List<AudioTrack> sorted = tracks.stream()
                .filter(at -> at.trackIndex != null)
                .sorted(Comparator.comparingInt(at -> at.trackIndex))
                .collect(Collectors.toList());
        for (int i = 0; i < sorted.size(); i++) {
            AudioTrack at = sorted.get(i);
            if (at.id != null && at.id.equals(target.id)) {
                return i;
            }
            if (at.trackIndex != null && at.trackIndex.equals(target.trackIndex) && at.id == null) {
                return i;
            }
        }
        return -1;
    }

    private boolean isStreamMappingError(String errors, int exitCode) {
        if (errors != null && errors.contains("matches no streams")) {
            return true;
        }
        // FFmpeg maps the error to exit 1 in most builds, but the incident log reports 234
        if (exitCode == 234 && errors != null && errors.contains("Stream map")) {
            return true;
        }
        return false;
    }

    private String getScaleFilter(boolean isNvidia, int qualityHeight, String resolution) {
        if (qualityHeight <= 0) return null;
        int w = 1920, h = 1080;
        try {
            if (resolution != null && resolution.contains("x")) {
                String[] p = resolution.split("x");
                w = Integer.parseInt(p[0]);
                h = Integer.parseInt(p[1]);
            }
        } catch (Exception e) {
            LOG.debug("Unparseable resolution '{}', defaulting scale to 1920x1080: {}", resolution, e.getMessage());
        }
        // Never upscale — if source is already below the target, no scaling needed.
        if (h > 0 && qualityHeight >= h) return null;
        double aspect = (double) w / h;
        int targetH = qualityHeight;
        int targetW = (int) Math.round(targetH * aspect);
        if (targetW % 2 != 0) targetW--;
        if (targetH % 2 != 0) targetH--;
        return isNvidia ? "scale_cuda=" + targetW + ":" + targetH : "scale=" + targetW + ":" + targetH;
    }

    private static int parseSourceHeight(String resolution) {
        if (resolution == null || !resolution.contains("x")) return 0;
        try {
            String[] parts = resolution.split("x");
            return parts.length >= 2 ? Integer.parseInt(parts[1]) : 0;
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    /**
     * Builds the scale filter string based on decoder and encoder vendor matching.
     * Uses vendor-matched zero-copy pipelines where possible, falls back to CPU.
     */
    private String buildScaleFilter(String hardwareDecoder, String videoEncoder, int qualityHeight, String resolution) {
        if (qualityHeight <= 0) return null;
        
        int w = 1920, h = 1080;
        try {
            if (resolution != null && resolution.contains("x")) {
                String[] p = resolution.split("x");
                w = Integer.parseInt(p[0]);
                h = Integer.parseInt(p[1]);
            }
        } catch (Exception e) {
            LOG.debug("Unparseable resolution '{}', defaulting scale to 1920x1080: {}", resolution, e.getMessage());
        }
        // Never upscale — if source is already below the target, no scaling needed.
        if (h > 0 && qualityHeight >= h) return null;
        double aspect = (double) w / h;
        int targetH = qualityHeight;
        int targetW = (int) Math.round(targetH * aspect);
        if (targetW % 2 != 0) targetW--;
        if (targetH % 2 != 0) targetH--;

        boolean decoderIsCuda = hardwareDecoder != null && hardwareDecoder.contains("cuvid");
        boolean decoderIsQsv = hardwareDecoder != null && hardwareDecoder.contains("qsv");
        boolean decoderIsVaapi = hardwareDecoder != null && hardwareDecoder.contains("vaapi");
        boolean decoderIsAmf = hardwareDecoder != null && hardwareDecoder.contains("amf");
        boolean decoderIsVideoToolbox = hardwareDecoder != null && hardwareDecoder.contains("videotoolbox");
        boolean decoderIsD3d11va = hardwareDecoder != null && hardwareDecoder.contains("d3d11va");
        boolean decoderIsDxva2 = hardwareDecoder != null && hardwareDecoder.contains("dxva2");

        boolean encoderIsNvenc = videoEncoder != null && videoEncoder.contains("nvenc");
        boolean encoderIsQsv = videoEncoder != null && videoEncoder.contains("qsv");
        boolean encoderIsVaapi = videoEncoder != null && videoEncoder.contains("vaapi");
        boolean encoderIsAmf = videoEncoder != null && videoEncoder.contains("amf");
        boolean encoderIsVideoToolbox = videoEncoder != null && videoEncoder.contains("videotoolbox");

        // Vendor-matched zero-copy pipelines
        if (decoderIsCuda && encoderIsNvenc) {
            return "scale_cuda=" + targetW + ":" + targetH + ":format=nv12";
        } else if (decoderIsQsv && encoderIsQsv) {
            // Convert to nv12 on the GPU (VPP). hwdownload cannot convert: the
            // qsv surface keeps the source format, so for 10-bit HEVC (P010)
            // "hwdownload,format=nv12" fails with "Invalid output format nv12
            // for hwframe download" and the encoder dies before any output.
            return "scale_qsv=" + targetW + ":" + targetH + ":format=nv12";
        } else if (decoderIsVaapi && encoderIsVaapi) {
            return "scale_vaapi=" + targetW + ":" + targetH + ":format=nv12";
        } else if (decoderIsAmf && encoderIsAmf) {
            return "vpp_amf=w=" + targetW + ":h=" + targetH + ":format=nv12";
        } else if (decoderIsVideoToolbox && encoderIsVideoToolbox) {
            // VideoToolbox doesn't have a dedicated scale filter, use software scale
            return "scale=" + targetW + ":" + targetH;
        }

        // Cross-vendor fallback: download from GPU to CPU, then software scale
        if (decoderIsCuda) {
            return "scale=" + targetW + ":" + targetH;
        } else if (decoderIsQsv) {
            return "scale=" + targetW + ":" + targetH;
        } else if (decoderIsVaapi) {
            return "scale=" + targetW + ":" + targetH;
        } else if (decoderIsAmf) {
            return "scale=" + targetW + ":" + targetH;
        } else if (decoderIsVideoToolbox) {
            return "scale=" + targetW + ":" + targetH;
        } else if (decoderIsD3d11va) {
            return "scale=" + targetW + ":" + targetH;
        } else if (decoderIsDxva2) {
            return "scale=" + targetW + ":" + targetH;
        }

        // Software decode path
        return "scale=" + targetW + ":" + targetH;
    }

    /**
     * Builds a GPU format-conversion filter that outputs nv12 without using
     * hwdownload. hwdownload + format=nv12 fails for 10-bit P010 sources
     * because FFmpeg propagates format=nv12 backwards to hwdownload's output
     * pad, but hwdownload can only output the native GPU surface format.
     *
     * Instead, use a vendor-matched scale filter with -2:-2 (no-op scale)
     * and :format=nv12. Scale filters WITH explicit dimensions perform the
     * format conversion entirely on the GPU, bypassing hwdownload.
     *
     * Returns null when no vendor-matched GPU filter is available (e.g.
     * d3d11va/dxva2/videotoolbox) — callers fall back to hwdownload.
     */
    private String buildFormatFilter(String hardwareDecoder, String videoEncoder, String resolution) {
        if (hardwareDecoder == null || videoEncoder == null) return null;

        int w = 1920, h = 1080;
        try {
            if (resolution != null && resolution.contains("x")) {
                String[] p = resolution.split("x");
                w = Integer.parseInt(p[0]);
                h = Integer.parseInt(p[1]);
            }
        } catch (Exception e) {
            LOG.debug("Unparseable resolution '{}', defaulting format to 1920x1080: {}", resolution, e.getMessage());
        }

        boolean decoderIsCuda = hardwareDecoder.contains("cuvid");
        boolean encoderIsNvenc = videoEncoder.contains("nvenc");
        boolean decoderIsQsv = hardwareDecoder.contains("qsv");
        boolean encoderIsQsv = videoEncoder.contains("qsv");
        boolean decoderIsVaapi = hardwareDecoder.contains("vaapi");
        boolean encoderIsVaapi = videoEncoder.contains("vaapi");
        boolean decoderIsAmf = hardwareDecoder.contains("amf");
        boolean encoderIsAmf = videoEncoder.contains("amf");

        if (decoderIsCuda && encoderIsNvenc)
            return "scale_cuda=" + w + ":" + h + ":format=nv12";
        if (decoderIsQsv && encoderIsQsv)
            // GPU-side format conversion; hwdownload fails on 10-bit P010 surfaces.
            return "scale_qsv=" + w + ":" + h + ":format=nv12";
        if (decoderIsVaapi && encoderIsVaapi)
            return "scale_vaapi=" + w + ":" + h + ":format=nv12";
        if (decoderIsAmf && encoderIsAmf)
            return "vpp_amf=w=" + w + ":h=" + h + ":format=nv12";

        return null;
    }

    private static boolean isTenBitProfile(String profile) {
        return profile != null && profile.contains("10");
    }

    /**
     * Upload filter for VAAPI-encode-from-software-decode: converts to a
     * VAAPI-compatible format in software, then uploads to the render node.
     * 10-bit sources targeting HEVC keep p010le end-to-end (with main10 set
     * by the caller); everything else normalizes to nv12 since 8-bit-only
     * encoders (h264_vaapi) reject 10-bit surfaces.
     */
    private String buildVaapiUploadFilter(String videoEncoder, int qualityHeight, String resolution, String videoProfile) {
        boolean keepTenBit = videoEncoder != null && videoEncoder.contains("hevc") && isTenBitProfile(videoProfile);
        String pixFmt = keepTenBit ? "p010le" : "nv12";
        String filter = "format=" + pixFmt + "|vaapi,hwupload";
        if (qualityHeight > 0) {
            int w = 1920, h = 1080;
            try {
                if (resolution != null && resolution.contains("x")) {
                    String[] p = resolution.split("x");
                    w = Integer.parseInt(p[0]);
                    h = Integer.parseInt(p[1]);
                }
            } catch (Exception e) {
                LOG.debug("Unparseable resolution '{}', defaulting vaapi upload to 1920x1080: {}", resolution, e.getMessage());
            }
            // Never upscale — matches buildScaleFilter semantics.
            if (h > 0 && qualityHeight < h) {
                double aspect = (double) w / h;
                int targetH = qualityHeight;
                int targetW = (int) Math.round(targetH * aspect);
                if (targetW % 2 != 0) targetW--;
                if (targetH % 2 != 0) targetH--;
                filter += ",scale_vaapi=" + targetW + ":" + targetH + ":format=" + pixFmt;
            }
        }
        return filter;
    }

    public boolean isIOSClient(String userAgent) {
        if (userAgent == null || userAgent.isBlank()) {
            return false;
        }
        String ua = userAgent.toLowerCase(Locale.ROOT);
        return ua.contains("iphone") || ua.contains("ipad") || ua.contains("ipod");
    }

    public boolean isMacOSSafari(String userAgent) {
        if (userAgent == null || userAgent.isBlank()) {
            return false;
        }
        String ua = userAgent.toLowerCase(Locale.ROOT);
        return ua.contains("macintosh") && ua.contains("safari") &&
               !ua.contains("chrome") && !ua.contains("firefox") && !ua.contains("edg");
    }

    public boolean needsHEVCTag(String userAgent) {
        return isIOSClient(userAgent) || isMacOSSafari(userAgent);
    }

    /**
     * Chromium on Windows (Chrome, Edge, Brave, Opera). These builds report
     * HEVC MSE support whenever the OS HEVC codec is present, but actual
     * hardware decode depends on the GPU/driver and the stream's Main 10
     * profile/level. A false positive leaves the player on a black screen,
     * so this family is always served H.264 for HEVC sources.
     */
    public boolean isWindowsChromium(String userAgent) {
        if (userAgent == null || userAgent.isBlank()) {
            return false;
        }
        String ua = userAgent.toLowerCase(Locale.ROOT);
        if (!ua.contains("windows") || ua.contains("firefox")) {
            return false;
        }
        return ua.contains("chrome") || ua.contains("chromium") || ua.contains("edg/")
                || ua.contains("opr/");
    }

    public boolean isTranscodeNeededForWeb(Video video, String userAgent) {
        return isTranscodeNeededForWeb(video, userAgent, false);
    }

    /**
     * @param clientProvenHevc true only when the client proved Main 10 MSE
     *                         playback (?nativeHevc=1 after a Main 10 probe).
     *                         UA sniffing alone never proves it.
     */
    public boolean isTranscodeNeededForWeb(Video video, String userAgent, boolean clientProvenHevc) {
        if (video.videoCodec == null) {
            return true;
        }
        String codec = video.videoCodec.toLowerCase(Locale.ROOT);
        // Cache key versioned ("v7") so decisions made by the previous logic
        // (v6: never trusted a Windows Chromium HEVC proof) don't survive within a
        // running session.
        String cacheKey = "v7|" + clientProvenHevc + "|" + video.id + "|" + video.videoCodec + "|" + video.audioCodec + "|" + (userAgent != null ? userAgent.hashCode() : "null");
        
        Boolean cached = transcodeNeededCache.get(cacheKey);
        if (cached != null) {
            return cached;
        }
        
        boolean result;
        // Audio codec is intentionally NOT part of this decision. Browsers handle
        // non-native audio (EAC3/AC3/DTS/TrueHD) via the stream path, which copies
        // the video and transcodes only the audio to AAC — a full video re-encode
        // is never required for an audio-codec mismatch. FLAC/Opus/Vorbis/PCM are
        // natively decodable by all modern browsers.
        if (codec.contains("h264") || codec.contains("avc")) {
            result = false;
        } else if (codec.contains("hevc") || codec.contains("h265")) {
            if (userAgent != null) {
                String ua = userAgent.toLowerCase(Locale.ROOT);

                if (ua.contains("windows") && !ua.contains("firefox")) {
                    // Chromium/Edge on Windows: copy HEVC only when the client proved
                    // it. The old proof (canPlayType / MSE.isTypeSupported) said yes
                    // on machines whose GPU/driver could not decode Main 10, leaving a
                    // black player, so this used to transcode unconditionally. The
                    // client now proves it with mediaCapabilities.decodingInfo():
                    // HEVC Main 10 4K, supported AND power-efficient (hardware), which
                    // Chromium only reports when its GPU decoder handles that profile.
                    // A client whose copy still fails escalates to forceTranscode and
                    // stops advertising HEVC (remembered in the browser).
                    result = !clientProvenHevc;
                } else if (ua.contains("macintosh") && (ua.contains("safari") || ua.contains("chrome"))) {
                    result = false;  // macOS native VideoToolbox
                } else if (isIOSClient(userAgent)) {
                    result = false;  // iOS native VideoToolbox
                } else {
                    result = true;   // Firefox-on-Windows, Linux/Android: HEVC unreliable — transcode
                }
            } else {
                result = true;
            }
        } else if (codec.contains("vp9") || codec.contains("av1") || codec.contains("av01")) {
            // VP9/AV1 decode natively on desktop browsers, but iOS Safari has no
            // VP9/AV1 decoder — an iPhone/iPad needs a transcoded H.264 stream.
            // iPad Safari in "Request Desktop Website" mode sends a Macintosh-style
            // UA without "iPad"; when "iPad" IS present (mobile mode, third-party
            // browsers) isIOSClient catches it. The desktop-mode case is
            // indistinguishable from real macOS Safari in the UA and falls through
            // to no-transcode.
            result = isIOSClient(userAgent);
        } else {
            result = true;
        }
        
        if (transcodeNeededCache.size() > 10000) transcodeNeededCache.clear();
        transcodeNeededCache.put(cacheKey, result);
        return result;
    }

    /**
     * Resolves the video codec this request should receive: {@link #CODEC_COPY}
     * when the source is directly playable at the requested quality, otherwise
     * the best codec the device proved it can decode <em>and</em> the server can
     * encode in hardware.
     *
     * <p>Policy (Option A — capability-driven, progressive streaming):
     * <ul>
     *   <li>HEVC output is only chosen when the source is already HEVC/AV1
     *       (preserve the family; never up-convert H.264 to HEVC) and a usable
     *       hardware HEVC encoder exists.</li>
     *   <li>Software HEVC (libx265) is never used for live streaming — it
     *       cannot keep up in real time; the caller falls back to H.264.</li>
     *   <li>{@code forceTranscode} (client escalation after a playback
     *       failure) always resolves to H.264, the most universally decodable
     *       codec.</li>
     * </ul>
     *
     * @param clientCodecs capabilities the client proved (see
     *                     {@link #parseClientCodecs(String)}); empty means a
     *                     legacy client with no declared capabilities
     */
    public String resolveOutputCodec(Video video, String userAgent, java.util.Set<String> clientCodecs,
                                     int qualityHeight, boolean forceTranscode) {
        java.util.Set<String> codecs = clientCodecs != null ? clientCodecs : java.util.Set.of();
        boolean clientHevc = clientSupportsHevc(codecs, userAgent);

        String source = video != null && video.videoCodec != null
                ? video.videoCodec.toLowerCase(Locale.ROOT) : "";
        boolean sourceHevc = source.contains("hevc") || source.contains("h265");
        boolean sourceAv1 = source.contains("av1") || source.contains("av01");

        boolean codecNeedsTranscode = isTranscodeNeededForWeb(video, userAgent, clientHevc);
        // The client's own AV1 probe is stronger evidence than the UA table,
        // which only knows that iOS has no AV1 decoder.
        if (sourceAv1 && codecs.contains("av1")) {
            codecNeedsTranscode = false;
        }

        int sourceHeight = parseSourceHeight(video != null ? video.resolution : null);
        boolean downscale = qualityHeight > 0 && sourceHeight > 0 && qualityHeight < sourceHeight;

        if (!forceTranscode && !codecNeedsTranscode && !downscale) {
            return CODEC_COPY;
        }
        if (forceTranscode) {
            LOG.info("Output codec for video {}: h264 (forced escalation; client already failed a stream)",
                    video != null ? video.id : null);
            return CODEC_H264;
        }
        // Never transcode *to* HEVC for Windows Chromium: the decoder probe is
        // unreliable there, and an HEVC output the client cannot decode is the
        // exact black-player failure this policy avoids. H.264 is universal.
        if ((sourceHevc || sourceAv1) && clientHevc && !isWindowsChromium(userAgent)
                && discoveryService.hasHardwareEncoder(CODEC_HEVC)) {
            LOG.info("Output codec for video {}: hevc (source={}, client HEVC proven, hardware encoder available)",
                    video != null ? video.id : null, video != null ? video.videoCodec : null);
            return CODEC_HEVC;
        }
        LOG.info("Output codec for video {}: h264 (source={}, clientHevc={}, hwHevc={})",
                video != null ? video.id : null, video != null ? video.videoCodec : null,
                clientHevc, discoveryService.hasHardwareEncoder(CODEC_HEVC));
        return CODEC_H264;
    }

    /**
     * Whether the client can decode HEVC. A non-empty capability set is
     * authoritative (the browser probed MSE itself). With no declared
     * capabilities only Apple-native playback is trusted, which is the one
     * case where HEVC decode is guaranteed.
     */
    private boolean clientSupportsHevc(java.util.Set<String> clientCodecs, String userAgent) {
        if (clientCodecs != null && !clientCodecs.isEmpty()) {
            return clientCodecs.contains(CODEC_HEVC) || clientCodecs.contains("h265");
        }
        return isIOSClient(userAgent) || isMacOSSafari(userAgent);
    }

    public void streamRemuxedMKV(Video video, File videoFile, double startSeconds, String userAgent, OutputStream output, int audioTrackIndex, int qualityHeight) throws IOException {
        streamRemuxedMKV(video, videoFile, startSeconds, userAgent, output, audioTrackIndex, qualityHeight, null, null);
    }

    public void streamRemuxedMKV(Video video, File videoFile, double startSeconds, String userAgent, OutputStream output, int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile) throws IOException {
        streamRemuxedMKV(video, videoFile, startSeconds, userAgent, output, audioTrackIndex, qualityHeight, cacheFile, null);
    }

    /**
     * @param outputCodec resolved target codec ({@code copy}/{@code h264}/{@code hevc}).
     *                    When null the service resolves it itself from the UA and
     *                    the requested quality. Callers that already resolved it
     *                    (VideoStreamResource) must pass it so the segment cache
     *                    key and the actual encoder agree.
     */
    public void streamRemuxedMKV(Video video, File videoFile, double startSeconds, String userAgent,
                                 OutputStream output, int audioTrackIndex, int qualityHeight,
                                 java.nio.file.Path cacheFile, String outputCodec) throws IOException {
        streamRemuxedMKV(video, videoFile, startSeconds, userAgent, output, audioTrackIndex, qualityHeight,
                cacheFile, outputCodec, null);
    }

    /**
     * @param audioCodecsParam the client's declared audio capabilities
     *                         ({@code ?audioCodecs=ac3,eac3}); null for legacy
     *                         clients, empty for "supports none of the gated
     *                         codecs". See {@link #canCopyAudioForClient(Video, String, String)}.
     */
    public void streamRemuxedMKV(Video video, File videoFile, double startSeconds, String userAgent,
                                 OutputStream output, int audioTrackIndex, int qualityHeight,
                                 java.nio.file.Path cacheFile, String outputCodec, String audioCodecsParam) throws IOException {
        if (!videoFile.exists() || !videoFile.canRead()) {
            throw new IOException("Video file not found or not readable: " + videoFile.getName());
        }
        LOG.info("Starting transcoding for {} (size: {} bytes)", videoFile.getName(), videoFile.length());

        String ffmpegPath = discoveryService.findFFmpegExecutable();
        if (ffmpegPath == null) {
            throw new IOException("FFmpeg not found");
        }

        if (video.videoCodec == null || video.audioCodec == null) {
            videoService.probeVideoMetadata(video);
        }

        boolean isIOS = isIOSClient(userAgent);
        boolean isMacSafari = isMacOSSafari(userAgent);
        boolean needsAppleHvc1Tag = needsHEVCTag(userAgent);
        LOG.info("Client request - iOS: {}, macOS Safari: {}, User-Agent: {}", isIOS, isMacSafari, userAgent);

        // The output codec is the single source of truth for "transcode or not":
        // it already folds in codec playability, the client's HEVC proof, the
        // quality downscale and the forceTranscode escalation. Re-deriving it
        // here from the UA alone is what used to drop ?nativeHevc=1/forceTranscode
        // on the background writer thread.
        String resolvedCodec = outputCodec != null && !outputCodec.isBlank()
                ? outputCodec
                : resolveOutputCodec(video, userAgent, java.util.Set.of(), qualityHeight, false);
        boolean needsVideoTranscode = !CODEC_COPY.equals(resolvedCodec);

        if (needsVideoTranscode) {
            LOG.info("Transcoding video for {} (source codec: {}, target: {})",
                    videoFile.getName(), video.videoCodec, resolvedCodec);
        }

        boolean canCopyAudio = canCopyAudioForClient(video, userAgent, audioCodecsParam);

        // Permanent audio fix: when the video stream is served as a pure remux but the
        // audio must be re-encoded on EVERY request, schedule a background job that
        // remuxes the file once so future streams can -c:a copy (non-blocking here).
        if (!needsVideoTranscode && !canCopyAudio) {
            try {
                videoConversionService.startAudioRemuxIfNeeded(video.id);
            } catch (Exception e) {
                LOG.warn("Failed to schedule audio remux for {}: {}", videoFile.getName(), e.getMessage());
            }
        }

        LOG.info("[STREAM] videoId={} remux path direct={} startSeconds={} codec={}", video.id,
                !needsVideoTranscode && startSeconds == 0, startSeconds, resolvedCodec);

        streamViaFFmpeg(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode, canCopyAudio,
                needsAppleHvc1Tag, output, audioTrackIndex, qualityHeight, cacheFile, resolvedCodec);
    }

    private static final int AVERROR_EOF = -40;
    private static final int EPIPE = -32;
    private static final int MAX_RETRIES = 5;
    private static final long RETRY_DELAY_MS = 2000;

    /**
     * Tracks how many bytes a single ffmpeg attempt wrote to the HTTP response.
     * If a failed attempt already sent media data, a retry would append a SECOND
     * independent stream (new moov + SPS/PPS from a different encoder) into the
     * same response, which players reject as corrupt content (Firefox:
     * H264ChangeMonitor "Invalid H264 content"). Only zero-byte failures may retry.
     */
    private static final class CountingOutputStream extends OutputStream {
        private final OutputStream delegate;
        private long count;

        CountingOutputStream(OutputStream delegate) {
            this.delegate = delegate;
        }

        @Override
        public void write(int b) throws IOException {
            delegate.write(b);
            count++;
        }

        @Override
        public void write(byte[] b, int off, int len) throws IOException {
            delegate.write(b, off, len);
            count += len;
        }

        @Override
        public void write(byte[] b) throws IOException {
            delegate.write(b);
            count += b.length;
        }

        @Override
        public void flush() throws IOException {
            delegate.flush();
        }

        @Override
        public void close() throws IOException {
            delegate.close();
        }

        long getCount() {
            return count;
        }
    }

    private void streamViaFFmpeg(Video video, File videoFile, String ffmpegPath, double startSeconds,
                                  boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag, OutputStream output, int audioTrackIndex, int qualityHeight) throws IOException {
        streamViaFFmpeg(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode, canCopyAudio, needsAppleHvc1Tag, output, audioTrackIndex, qualityHeight, null, null);
    }

    private void streamViaFFmpeg(Video video, File videoFile, String ffmpegPath, double startSeconds,
                                  boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag, OutputStream output, int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile) throws IOException {
        streamViaFFmpeg(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode, canCopyAudio, needsAppleHvc1Tag, output, audioTrackIndex, qualityHeight, cacheFile, null);
    }

    private void streamViaFFmpeg(Video video, File videoFile, String ffmpegPath, double startSeconds,
                                  boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag, OutputStream output, int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile, String outputCodec) throws IOException {
        StringBuilder errorOutput = new StringBuilder();
        int exitCode =0;
        
        boolean useHardware = isHardwareAccelerationEnabled();
        // Hardware failure drops to libx264. It must also drop the target codec
        // to H.264: libx265 cannot sustain real-time streaming, and re-requesting
        // HEVC from a broken GPU would just fail again.
        String effectiveCodec = outputCodec != null && !outputCodec.isBlank() ? outputCodec : CODEC_H264;
        
        for (int attempt =0; attempt <= MAX_RETRIES; attempt++) {
            transcodeAttemptCount.incrementAndGet();
            if (attempt > 0) {
                transcodeRetryCount.incrementAndGet();
            }
            errorOutput.setLength(0);

            CountingOutputStream attemptOutput = new CountingOutputStream(output);
            exitCode = runFFmpeg(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode, canCopyAudio, needsAppleHvc1Tag, useHardware, attemptOutput, errorOutput, audioTrackIndex, qualityHeight, cacheFile, effectiveCodec);
            
            if (exitCode == 0 || exitCode == EPIPE) {
                return;
            }
            String errors = errorOutput.toString();

            // A failed attempt that already wrote media bytes has consumed the response:
            // retrying would append a second independent stream into it, which players
            // reject as corrupt. Only zero-byte failures may fall back / retry.
            if (attemptOutput.getCount() > 0) {
                LOG.warn("FFmpeg attempt {} for {} failed (code {}) after writing {} bytes; aborting to avoid appending a second stream",
                         attempt + 1, videoFile.getName(), exitCode, attemptOutput.getCount());
                break;
            }

            if (isStreamMappingError(errors, exitCode)) {
                LOG.warn("FFmpeg stream mapping failed for {} (exit {}): {}; mapping error is not a hardware/codec failure — not retrying hardware fallback", videoFile.getName(), exitCode, errors.split("\n")[0].trim());
                break;
            }

            if (exitCode == 137) {
                transcodeOomCount.incrementAndGet();
                LOG.error("FFmpeg was killed (exit code 137 = SIGKILL) for {}. This is likely an Out Of Memory condition. Consider reducing concurrent transcodes or adding swap.", videoFile.getName());
                if (useHardware) {
                    LOG.warn("OOM occurred with hardware acceleration for {}, falling back to software with tighter memory limits", videoFile.getName());
                    transcodeHwFallbackCount.incrementAndGet();
                    useHardware = false;
                    effectiveCodec = CODEC_H264;
                    continue;
                }
                break;
            }

            if (exitCode == 1 && (errors.contains("Broken pipe") || errors.contains("broken pipe"))) {
                LOG.debug("Client disconnected from {} (broken pipe)", videoFile.getName());
                return;
            }
            if (useHardware && (errors.contains("No capable devices found") || 
                                errors.contains("nvenc") || errors.contains("amf") || errors.contains("qsv") || 
                                errors.contains("vaapi") || errors.contains("videotoolbox") || errors.contains("driver") || 
                                errors.contains("Hardware acceleration failed") || errors.contains("cuvid") || 
                                errors.contains("cuda") || errors.contains("GPU") || errors.contains("signal") ||
                                errors.contains("d3d11va") || errors.contains("dxva2") || errors.contains("mf"))) {
                LOG.warn("Hardware acceleration or encoder failed, falling back to software for {}: {}", videoFile.getName(), errors.split("\n")[0]);
                
                // Invalidate the failed encoder
                if (errors.contains("h264_nvenc")) discoveryService.recordEncoderFailure("h264_nvenc");
                else if (errors.contains("hevc_nvenc")) discoveryService.recordEncoderFailure("hevc_nvenc");
                else if (errors.contains("h264_qsv")) discoveryService.recordEncoderFailure("h264_qsv");
                else if (errors.contains("hevc_qsv")) discoveryService.recordEncoderFailure("hevc_qsv");
                else if (errors.contains("h264_amf")) discoveryService.recordEncoderFailure("h264_amf");
                else if (errors.contains("hevc_amf")) discoveryService.recordEncoderFailure("hevc_amf");
                else if (errors.contains("h264_vaapi")) discoveryService.recordEncoderFailure("h264_vaapi");
                else if (errors.contains("hevc_vaapi")) discoveryService.recordEncoderFailure("hevc_vaapi");
                else if (errors.contains("h264_d3d11va")) discoveryService.recordEncoderFailure("h264_d3d11va");
                else if (errors.contains("hevc_d3d11va")) discoveryService.recordEncoderFailure("hevc_d3d11va");
                else if (errors.contains("h264_dxva2")) discoveryService.recordEncoderFailure("h264_dxva2");
                else if (errors.contains("hevc_dxva2")) discoveryService.recordEncoderFailure("hevc_dxva2");
                else if (errors.contains("h264_mf")) discoveryService.recordEncoderFailure("h264_mf");
                else if (errors.contains("hevc_mf")) discoveryService.recordEncoderFailure("hevc_mf");
                
                transcodeHwFallbackCount.incrementAndGet();
                useHardware = false;
                effectiveCodec = CODEC_H264;
                continue;
            }
            
            if (useHardware && exitCode !=0 && exitCode != EPIPE) {
                LOG.warn("FFmpeg exited with code {} while using hardware acceleration for {}, falling back to software", exitCode, videoFile.getName());
                transcodeHwFallbackCount.incrementAndGet();
                useHardware = false;
                effectiveCodec = CODEC_H264;
                continue;
            }
            
            if (attempt < MAX_RETRIES && exitCode == AVERROR_EOF) {
                transcodeEofRetryCount.incrementAndGet();
                LOG.warn("FFmpeg exited with EOF (code {}), retrying in {}ms for {}", exitCode, RETRY_DELAY_MS, videoFile.getName());
                try {
                    Thread.sleep(RETRY_DELAY_MS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    break;
                }
            } else {
                break;
            }
        }
        
        if (exitCode != EPIPE) {
            transcodeFailureCount.incrementAndGet();
            String errorMsg = errorOutput.length() >0 ? errorOutput.toString() : "Unknown error";
            LOG.error("FFmpeg failed with exit code {} for {}. Error output: {}", exitCode, videoFile.getName(), errorMsg);
            throw new IOException("FFmpeg transcoding failed with code " + exitCode + " for " + videoFile.getName());
        }
    }

    private int runFFmpeg(Video video, File videoFile, String ffmpegPath, double startSeconds,
                          boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag,
                          boolean useHardware, OutputStream output, StringBuilder errorOutput, int audioTrackIndex, int qualityHeight) throws IOException {
        return runFFmpeg(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode, canCopyAudio, needsAppleHvc1Tag, useHardware, output, errorOutput, audioTrackIndex, qualityHeight, null, null);
    }

    private int runFFmpeg(Video video, File videoFile, String ffmpegPath, double startSeconds,
                          boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag,
                          boolean useHardware, OutputStream output, StringBuilder errorOutput, int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile) throws IOException {
        return runFFmpeg(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode, canCopyAudio,
                needsAppleHvc1Tag, useHardware, output, errorOutput, audioTrackIndex, qualityHeight, cacheFile, null);
    }

    private int runFFmpeg(Video video, File videoFile, String ffmpegPath, double startSeconds,
                          boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag,
                          boolean useHardware, OutputStream output, StringBuilder errorOutput,
                          int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile,
                          String outputCodec) throws IOException {
        // Permit is held until the process fully exits: the finally below wraps the
        // entire launch + stream (including pb.start()), so a failed launch can never
        // leak one of the pool permits and black out all streaming. The pool instance
        // is captured once here: runFFmpegWithPermit may outlive a live resize, and the
        // release must return to the same pool the permit came from, never the new one.
        if (transcodingDisabled) {
            throw new IOException("Transcoding is disabled in system settings (maxConcurrentTranscodes)");
        }
        java.util.concurrent.Semaphore permit = transcodePermits;
        if (!permit.tryAcquire()) {
            LOG.warn("Transcode permit pool exhausted (available: {}), request for {} queued",
                     permit.availablePermits(), videoFile.getName());
            try {
                if (!permit.tryAcquire(30, TimeUnit.SECONDS)) {
                    throw new IOException("Timed out waiting for transcode permit after 30s for " + videoFile.getName());
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IOException("Interrupted while waiting for transcode permit", e);
            }
            LOG.info("Acquired transcode permit for {} after waiting (available: {})",
                     videoFile.getName(), permit.availablePermits());
        } else {
            LOG.debug("Acquired transcode permit for {} (available: {})",
                      videoFile.getName(), permit.availablePermits());
        }
        try {
            return runFFmpegWithPermit(video, videoFile, ffmpegPath, startSeconds, needsVideoTranscode,
                                       canCopyAudio, needsAppleHvc1Tag, useHardware, output, errorOutput,
                                       audioTrackIndex, qualityHeight, cacheFile, outputCodec);
        } finally {
            permit.release();
            LOG.debug("Released transcode permit for {} (available: {})",
                      videoFile.getName(), permit.availablePermits());
        }
    }

    private int runFFmpegWithPermit(Video video, File videoFile, String ffmpegPath, double startSeconds,
                                    boolean needsVideoTranscode, boolean canCopyAudio, boolean needsAppleHvc1Tag,
                                    boolean useHardware, OutputStream output, StringBuilder errorOutput,
                                    int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile,
                                    String outputCodec) throws IOException {
        // Skip-restart guard: a cache file that already carries its .done marker is a
        // complete, servable segment. Restarting the transcode would truncate (or
        // append-into) a finished segment that streamFromSegment is serving — the request
        // is satisfied by the existing file. Normalize the sidecar (startSegment may have
        // just rewritten it as GROWING) and exit as a clean no-op (permit is released by
        // the caller's finally).
        if (cacheFile != null && isCacheFileComplete(cacheFile)) {
            LOG.info("Skipping transcode restart for {}: segment already complete", cacheFile.getFileName());
            segmentCacheService.completeSegment(cacheFile);
            return 0;
        }

        // Resume detection: a non-empty cache file with at least one intact fragment
        // means a previous transcode for this segment position was killed or superseded
        // mid-write (client disconnect / EPIPE / latest-seek-wins / zombie restart).
        // Reuse the file instead of truncating: trim the half-written tail, seek the
        // encoder past the existing timeline, and have the pump append the new fragments
        // with their per-track tfdt shifted so the merged file stays one continuous
        // timeline. A file with no intact fragment is garbage — fall through and
        // truncate it with a fresh open (resumingSegment stays false).
        boolean resumingSegment = false;
        double resumeDeltaSeconds = 0.0;
        Map<Integer, Integer> resumeTrackTimescales = Map.of();
        if (cacheFile != null && Files.exists(cacheFile) && Files.size(cacheFile) > 0) {
            FragmentedMp4Seeker.FragmentInfo resumeInfo = FragmentedMp4Seeker.lastFragmentInfo(cacheFile);
            if (resumeInfo != null) {
                resumingSegment = true;
                resumeDeltaSeconds = resumeInfo.endTimeSeconds();
                resumeTrackTimescales = FragmentedMp4Seeker.readTrackTimescales(cacheFile);
                trimPartialTrailingFragment(cacheFile);
            }
        }

        String requestedCodec = outputCodec != null && !outputCodec.isBlank() ? outputCodec : CODEC_H264;
        String hardwareEncoder = useHardware ? discoveryService.detectHardwareEncoder(requestedCodec) : null;
        String hardwareDecoder = useHardware ? discoveryService.getHardwareDecoder(video.videoCodec) : null;
        
        boolean isHardwareEncoder = useHardware && hardwareEncoder != null
                && (hardwareEncoder.startsWith("h264") || hardwareEncoder.startsWith("hevc"));
        
        String videoEncoder;
        String preset = "ultrafast";
        if (needsVideoTranscode) {
            if (isHardwareEncoder) {
                videoEncoder = hardwareEncoder;
                if (hardwareEncoder.contains("nvenc")) {
                    preset = "fast";
                } else if (hardwareEncoder.contains("amf")) {
                    preset = "speed";
                } else if (hardwareEncoder.contains("qsv") || hardwareEncoder.contains("videotoolbox")) {
                    preset = "fast";
                } else {
                    preset = "medium";
                }
            } else {
                if (CODEC_HEVC.equals(requestedCodec)) {
                    // Live streaming never falls back to libx265: software HEVC is
                    // slower than real time, so the stream would starve. H.264 is
                    // the only safe software fallback.
                    LOG.warn("No usable HEVC hardware encoder for {} — falling back to software H.264", videoFile.getName());
                }
                videoEncoder = "libx264";
            }
        } else {
            videoEncoder = "copy";
        }

        // VAAPI-encode-from-software-decode upload path: when the encoder is
        // VAAPI but no VAAPI decoder was selected, the encoder would receive
        // system-memory frames and die in filter init (exit 218). Route frames
        // through the VAAPI device via hwupload instead; with no usable render
        // node, fall back to software encoding rather than emitting a command
        // that cannot work.
        String vaapiUploadDevice = null;
        boolean vaapiUpload = useHardware && needsVideoTranscode
                && videoEncoder != null && videoEncoder.contains("vaapi")
                && (hardwareDecoder == null || !hardwareDecoder.contains("vaapi"));
        if (vaapiUpload) {
            vaapiUploadDevice = discoveryService.getBestVaaPiDevicePath();
            if (vaapiUploadDevice == null) {
                LOG.warn("No VAAPI render node for {} — falling back to software encoder", videoFile.getName());
                // Never libx265: live streaming must stay real-time.
                videoEncoder = "libx264";
                vaapiUpload = false;
            } else {
                LOG.info("VAAPI upload path for {}: sw decode -> {} via {}", videoFile.getName(), videoEncoder, vaapiUploadDevice);
            }
        }

        // The request-level codec tag is the single cache-key partition: the
        // caller (VideoStreamResource) computed the segment name from it, so it
        // must not drift to a different value here. A hardware fallback to
        // H.264 is logged above; HEVC-capable clients can still decode it.
        String effectiveCodecTag = needsVideoTranscode ? requestedCodec : CODEC_COPY;

        List<String> command = new ArrayList<>();
        command.add(ffmpegPath);
        
        // Configure hardware decoder with zero-copy output format when encoder matches vendor.
        // Multi-GPU: one capability-filtered lease per stream; AV1 jobs match only
        // AV1-capable GPUs, other codecs balance by live load. Null lease = software path.
        GpuScheduler.GpuLease gpuLease = null;
        if (useHardware && hardwareDecoder != null && needsVideoTranscode
                && videoEncoder != null && !videoEncoder.equals("copy") && !videoEncoder.startsWith("libx")) {
            gpuLease = gpuScheduler.acquire(video.videoCodec, videoEncoder);
        }
        if (useHardware && hardwareDecoder != null && needsVideoTranscode) {
            LOG.info("Using hardware-accelerated decoding: {} for codec: {}", hardwareDecoder, video.videoCodec);
            if (hardwareDecoder.contains("cuvid")) {
                command.add("-hwaccel"); command.add("cuda");
                if (videoEncoder.contains("nvenc")) {
                    command.add("-hwaccel_output_format"); command.add("cuda");
                }
                String index = gpuLease != null && gpuLease.gpu().deviceIndex() >= 0
                    ? String.valueOf(gpuLease.gpu().deviceIndex())
                    : discoveryService.getBestNvidiaDeviceIndex();
                if (index != null) {
                    command.add("-hwaccel_device"); command.add(index);
                }
            } else if (hardwareDecoder.contains("videotoolbox")) {
                command.add("-hwaccel"); command.add("videotoolbox");
            } else if (hardwareDecoder.contains("qsv")) {
                command.add("-hwaccel"); command.add("qsv");
                if (videoEncoder.contains("qsv")) {
                    command.add("-hwaccel_output_format"); command.add("qsv");
                }
                String device = gpuLease != null && gpuLease.gpu().devicePath() != null
                    ? gpuLease.gpu().devicePath()
                    : discoveryService.getBestQsvDevicePath();
                if (device != null) {
                    command.add("-qsv_device"); command.add(device);
                }
            } else if (hardwareDecoder.contains("vaapi")) {
                command.add("-hwaccel"); command.add("vaapi");
                if (videoEncoder.contains("vaapi")) {
                    command.add("-hwaccel_output_format"); command.add("vaapi");
                }
                String device = gpuLease != null && gpuLease.gpu().devicePath() != null
                    ? gpuLease.gpu().devicePath()
                    : discoveryService.getBestVaaPiDevicePath();
                if (device != null) {
                    command.add("-hwaccel_device"); command.add(device);
                }
            } else if (hardwareDecoder.contains("amf")) {
                command.add("-hwaccel"); command.add("amf");
                if (videoEncoder.contains("amf")) {
                    command.add("-hwaccel_output_format"); command.add("amf");
                }
                GpuDetectionService.GpuInfo amfGpu = gpuLease != null
                    ? gpuLease.gpu()
                    : discoveryService.getBestAmfGpu();
                if (amfGpu != null && amfGpu.deviceIndex() >= 0) {
                    command.add("-hwaccel_device"); command.add(String.valueOf(amfGpu.deviceIndex()));
                }
            } else if (hardwareDecoder.contains("d3d11va")) {
                command.add("-hwaccel"); command.add("d3d11va");
                if (videoEncoder != null && videoEncoder.contains("d3d11va")) {
                    command.add("-hwaccel_output_format"); command.add("d3d11");
                }
            } else if (hardwareDecoder.contains("dxva2")) {
                command.add("-hwaccel"); command.add("dxva2");
            }
        }

        // VAAPI upload path (sw decode -> VAAPI encode): declare the render
        // node before -i so the hwupload filter below has a device to use.
        if (vaapiUpload && vaapiUploadDevice != null) {
            command.add("-va_device"); command.add(vaapiUploadDevice);
        }

        // True when decode frames stay on the device (-hwaccel_output_format matched
        // the encoder vendor): no auto-inserted SOFTWARE filter may touch them, so a
        // bare -pix_fmt would crash with "Impossible to convert ... src: cuda".
        boolean hwFramesOnDevice = useHardware && hardwareDecoder != null && needsVideoTranscode
                && ((hardwareDecoder.contains("cuvid") && videoEncoder.contains("nvenc"))
                    || (hardwareDecoder.contains("qsv") && videoEncoder.contains("qsv"))
                    || (hardwareDecoder.contains("vaapi") && videoEncoder.contains("vaapi"))
                    || (hardwareDecoder.contains("amf") && videoEncoder.contains("amf"))
                    || (hardwareDecoder.contains("d3d11va") && videoEncoder != null && videoEncoder.contains("d3d11va")));

        command.add("-v"); command.add("error");
        command.add("-hide_banner");
        command.add("-progress"); command.add("pipe:2");
        command.add("-nostats");

        // Seek before -i for both copy and transcode modes so both A/V streams
        // are demuxed from the same keyframe position. With copy mode, seeking
        // after -i produces a PTS gap (video starts at the keyframe before the
        // seek point while audio starts exactly at the seek point), causing the
        // browser to freeze the first video frame while audio continues playing.
        // When resuming, seek past the already-written fragment span so the CONTENT (not
        // just the timestamps) picks up where the killed transcode stopped. The transcode
        // key and segment identity keep the segment's base startSeconds — a resume is
        // still the same segment position.
        double seekSeconds = resumingSegment ? startSeconds + resumeDeltaSeconds : startSeconds;
        if (seekSeconds > 0) {
            command.add("-ss");
            command.add(String.format(Locale.ROOT, "%.3f", seekSeconds));
        }
        command.add("-i"); command.add(videoFile.getAbsolutePath());

        command.add("-map"); command.add("0:v:0");
        int effectiveAudioSelector = resolveAudioTrackSelector(video, audioTrackIndex);
        if (effectiveAudioSelector >= 0) {
            command.add("-map"); command.add("0:a:" + effectiveAudioSelector);
            LOG.info("Mapping specific audio track by index: 0:a:{} (raw param {} resolved for video {})", effectiveAudioSelector, audioTrackIndex, video.id);
        } else {
            if (audioTrackIndex >= 0) {
                LOG.warn("Falling back to default audio mapping 0:a:0? for video {} (raw audioTrack {} unresolvable)", video.id, audioTrackIndex);
            }
            command.add("-map"); command.add("0:a:0?");
        }

        if (needsVideoTranscode) {
            LOG.info("Transcoding video for {} (source codec: {}, encoder: {})", videoFile.getName(), video.videoCodec, videoEncoder);
            command.add("-c:v"); command.add(videoEncoder);
            if (!videoEncoder.equals("copy")) {
                if (videoEncoder.contains("amf")) {
                    // AMF's -preset and -quality are the same option ("encoding
                    // quality preset"); passing "-preset speed -quality quality"
                    // just let the later one win. Keep the value that applied.
                    command.add("-usage"); command.add("transcoding");
                    command.add("-quality"); command.add("quality");
                } else if (videoEncoder.contains("vaapi") || videoEncoder.contains("videotoolbox")) {
                    // VAAPI and VideoToolbox encoders have no -preset option
                    // (FFmpeg ignores it); quality is set below.
                } else {
                    command.add("-preset"); command.add(preset);
                }
                
                if (videoEncoder.contains("nvenc")) {
                    command.add("-rc"); command.add("vbr");
                    command.add("-cq"); command.add("23");
                    if (needsAppleHvc1Tag && videoEncoder.contains("h264")) {
                        command.add("-profile:v"); command.add("high");
                    }
                } else if (videoEncoder.contains("amf")) {
                    // AMF uses -quality and -usage, not -rc/-cq
                } else if (videoEncoder.contains("qsv")) {
                    command.add("-global_quality"); command.add("23");
                } else if (videoEncoder.contains("videotoolbox")) {
                    command.add("-quality"); command.add("70");
                } else if (videoEncoder.contains("vaapi")) {
                    command.add("-rc_mode"); command.add("CQP");
                    command.add("-qp"); command.add("23");
                    if (videoEncoder.contains("hevc") && isTenBitProfile(video.videoProfile)) {
                        command.add("-profile:v"); command.add("main10");
                    }
                } else {
                    command.add("-crf"); command.add("23");
                }

                // Apple players require the hvc1 sample entry for HEVC in MP4;
                // encoded HEVC defaults to hev1 (copy mode retags further below).
                if (videoEncoder.contains("hevc")) {
                    command.add("-tag:v"); command.add("hvc1");
                }
                
                if (videoEncoder.equals("libx264")) {
                    command.add("-pix_fmt"); command.add("yuv420p");
                    command.add("-tune"); command.add("zerolatency");
            } else if (vaapiUpload) {
                command.add("-vf"); command.add(buildVaapiUploadFilter(videoEncoder, qualityHeight, video.resolution, video.videoProfile));
            } else if (videoEncoder.contains("h264")) {
                // H.264 hardware encoders accept 8-bit only; force nv12 so
                // 10-bit sources (x265/AV1 Main10) convert deterministically.
                boolean addedGpuFmtFilter = false;
                if (hwFramesOnDevice && buildScaleFilter(hardwareDecoder, videoEncoder, qualityHeight, video.resolution) == null) {
                    String fmtFilter = buildFormatFilter(hardwareDecoder, videoEncoder, video.resolution);
                    if (fmtFilter != null) {
                        command.add("-vf"); command.add(fmtFilter);
                        addedGpuFmtFilter = true;
                    } else {
                        command.add("-vf"); command.add("hwdownload");
                        addedGpuFmtFilter = true;
                    }
                }
                // Never a software pixel format on frames that stay on the GPU:
                // when a downscale is requested, the vendor scale filter below
                // (scale_cuda/qsv/vaapi/amf ...:format=nv12) does the conversion,
                // and a bare -pix_fmt fails with "Impossible to convert ... cuda".
                if (HlsService.shouldWriteSoftwarePixFmt(addedGpuFmtFilter, hwFramesOnDevice)) {
                    command.add("-pix_fmt"); command.add("nv12");
                }
            }
                // The VAAPI upload branch above already emits a single -vf
                // (hwupload [+ scale_vaapi]); a second -vf would discard it.
                if (qualityHeight > 0 && !vaapiUpload) {
                    String scaleFilter = buildScaleFilter(hardwareDecoder, videoEncoder, qualityHeight, video.resolution);
                    if (scaleFilter != null) {
                        command.add("-vf"); command.add(scaleFilter);
                    }
                }
                if (needsAppleHvc1Tag && videoEncoder.equals("libx264")) {
                    command.add("-profile:v"); command.add("high");
                }
            }
        } else {
            LOG.info("Remuxing video for {} (source codec: {})", videoFile.getName(), video.videoCodec);
            boolean isCopy = videoEncoder != null && videoEncoder.equals("copy");
            command.add("-c:v"); command.add(isCopy ? "copy" : "libx264");
            // Always retag copied HEVC as hvc1. Some Windows Chromium builds
            // advertise HEVC MSE support for hvc1 only; a hev1 sample entry is
            // then rejected at playback even though the bytes are decodable.
            // hvc1 is also what Apple players require, so it is safe everywhere.
            if (isCopy && video.videoCodec != null && video.videoCodec.toLowerCase(Locale.ROOT).contains("hevc")) {
                command.add("-tag:v"); command.add("hvc1");
            }
        }

        // Which audio track will actually be mapped? Copy it when it is AAC stereo
        // and the client can decode it. Re-encoding AAC makes ffmpeg's native
        // encoder emit a 5-byte AudioSpecificConfig containing the SBR sync
        // extension (xx xx 56 e5 00); Windows Media Foundation (Firefox) treats
        // that as HE-AAC and plays it with audible crackling, while Chromium's
        // own decoder ignores it. A copied track keeps the source's plain 2-byte
        // ASC, which every decoder agrees on.
        AudioTrack selectedAudio = findAudioTrackBySelector(video, effectiveAudioSelector);
        boolean transcodeAudio = needsVideoTranscode || effectiveAudioSelector >= 0 || !canCopyAudio;
        if (transcodeAudio && selectedAudio != null) {
            LOG.info("Audio track {} ({}, {}ch) will be re-encoded for {}",
                    selectedAudio.id, selectedAudio.codec, selectedAudio.channels, videoFile.getName());
        }

        // When a specific audio track is selected, transcode to AAC for web compatibility
        // (the selected track may have a different codec than the default track).
        //
        // NOTE: do not "optimise" this to -c:a copy on seeks. With -ss before -i the
        // video is trimmed accurately while a copied audio track keeps the keyframe
        // it was seeked to, so audio ends up ~1-3s ahead of the picture (measured:
        // video start 2.991s, audio 0.000s). Re-encoding trims both equally.
        if (transcodeAudio) {
            LOG.info("Transcoding audio for {} (selected track, ensuring AAC)", videoFile.getName());
            // Intentional stereo downmix for universal web playback: <video> elements
            // across all browsers expect stereo; multi-channel AAC would play silence
            // or cause channel-mapping errors in most players.
            command.addAll(List.of(
                "-c:a", "aac",
                "-b:a", "192k",
                "-ac", "2"
            ));
        } else {
            String copiedCodec = selectedAudio != null && selectedAudio.codec != null
                    ? selectedAudio.codec : video.audioCodec;
            LOG.info("Copying audio for {} (selected codec: {})", videoFile.getName(), copiedCodec);
            command.add("-c:a"); command.add("copy");
            if (copiedCodec != null && copiedCodec.toLowerCase(Locale.ROOT).contains("aac")) {
                command.add("-bsf:a"); command.add("aac_adtstoasc");
            }
        }

        if (seekSeconds > 0) {
            command.add("-async"); command.add("1");
            command.add("-fps_mode"); command.add("vfr");
            // Inert for tfdt on ffmpeg 8.x: the offset is added to pkt->dts/pts
            // in mux.c::write_packet BEFORE movenc, so it cancels inside
            // mov_write_tfdt_tag's `cluster[0].dts - start_dts`. Kept to align
            // mvhd/mdhd durations with the absolute seek position.
            command.add("-output_ts_offset"); command.add(String.format(Locale.ROOT, "%.3f", seekSeconds));
        }

        // Flush each packet to the pipe immediately. (+nobuffer and +discardcorrupt
        // were listed here too, but they are demuxer flags: as output options they
        // never applied.)
        command.add("-fflags"); command.add("+flush_packets");
        command.add("-flags"); command.add("low_delay");
        command.add("-max_delay"); command.add("0");
        command.add("-muxdelay"); command.add("0");

        // delay_moov (not empty_moov): with -ss + non-zero first dts, empty_moov
        // freezes moov (incl. avcC) at header time before libx264 has emitted
        // real SPS/PPS. The stale avcC makes Firefox's H264ChangeMonitor reject
        // the first sample ("Invalid H264 content", NS_ERROR_DOM_MEDIA_FATAL_ERR).
        // delay_moov writes moov at first-fragment flush so avcC always matches.
        String movflags = "frag_keyframe+delay_moov+default_base_moof";
        
        command.add("-sn");
        command.add("-f"); command.add("mp4");
        command.add("-movflags"); command.add(movflags);
        command.add("-g"); command.add("48");
        command.add("-avoid_negative_ts"); command.add("make_zero");
        
        command.add("-ignore_unknown");
        // Must precede the output: after pipe:1 FFmpeg ignored it ("Trailing
        // option(s) found in the command: may be ignored").
        command.add("-max_muxing_queue_size"); command.add("1024");
        command.add("pipe:1");

        // HDR source to 8-bit H.264: tone-map on the GPU when the hardware and
        // FFmpeg build allow it, else on the CPU at no more than 1080p (real time).
        command = new ArrayList<>(hdrToneMapService.toneMapIfNeeded(command, videoFile.getAbsolutePath(),
                useHardware && needsVideoTranscode ? hardwareDecoder : null, videoEncoder,
                video.resolution, qualityHeight, true));

        String ffmpegAudioMode = transcodeAudio ? "aac" : "copy";
        LOG.info("[FFMPEG] videoId={} hw={} decoder={} encoder={} audio={} scale={}",
            video.id, useHardware, hardwareDecoder, videoEncoder, ffmpegAudioMode,
            qualityHeight > 0 ? String.valueOf(qualityHeight) : "none");

        LOG.info("FFmpeg command for {} (AppleHvc1Tag={}): {}", videoFile.getName(), needsAppleHvc1Tag, String.join(" ", command));

        // Probe the output stream after GPU detection (~6 s) but before launching
        // FFmpeg.  If the client disconnected during detection, starting FFmpeg would
        // waste a full transcode cycle that the watchdog can only kill after the
        // segment reader grace period.  A flush on a closed socket throws immediately.
        try {
            output.flush();
        } catch (IOException clientGone) {
            LOG.debug("Client disconnected during GPU detection for {}, skipping FFmpeg launch", videoFile.getName());
            return EPIPE;
        }

        ProcessBuilder pb = new ProcessBuilder(command);
        Process process = pb.start();
        if (gpuLease != null) {
            final GpuScheduler.GpuLease leaseToRelease = gpuLease;
            process.onExit().thenRun(() -> gpuScheduler.release(leaseToRelease));
        }
        
        String processKey = (cacheFile != null ? cacheFile.getFileName().toString() : "live-" + video.id) + "-" + System.nanoTime();
        activeProcesses.put(processKey, process);
        processLastOutput.put(processKey, System.currentTimeMillis());
        videoProcessKeys.computeIfAbsent(video.id, k -> java.util.concurrent.ConcurrentHashMap.newKeySet()).add(processKey);

        // Track this transcode in activeTranscodes under the transcode key (not the
        // per-process key) so releaseTranscode/waitForFile/isTranscodeFinished find it.
        // Live streams have no temp file and are skipped — cleanupTranscode requires a
        // non-null tempFile.
        String transcodeKey = cacheFile != null
                ? buildTranscodeKey(video.id, startSeconds, audioTrackIndex, qualityHeight, effectiveCodecTag)
                : null;
        if (transcodeKey != null) {
            // Always create a fresh ActiveTranscode so each writer gets its own
            // completed/failed state — the previous writer's terminal flags must
            // never leak into the new writer's lifecycle (shared-object poisoning).
            activeTranscodes.compute(transcodeKey, (k, existing) -> {
                return new ActiveTranscode(transcodeKey, process, cacheFile, effectiveCodecTag);
            });
        }
        final ActiveTranscode progressTarget = transcodeKey != null ? activeTranscodes.get(transcodeKey) : null;

        Thread errorLogger = new Thread(() -> {
            try (java.util.Scanner sc = new java.util.Scanner(process.getErrorStream())) {
                while (sc.hasNextLine()) {
                    String line = sc.nextLine();
                    String progressKey = progressKey(line);
                    if (progressKey != null) {
                        if (progressTarget != null) {
                            progressTarget.progress.put(progressKey,
                                    line.substring(progressKey.length() + 1).trim());
                        }
                        continue; // never let -progress lines accumulate in errorOutput
                    }
                    errorOutput.append(line).append("\n");
                    if (needsAppleHvc1Tag) {
                        LOG.info("FFmpeg stderr: {}", line);
                    } else {
                        LOG.debug("FFmpeg: {}", line);
                    }
                }
            } catch (Exception e) {
                LOG.warn("Error reading FFmpeg stderr for {}: {}", videoFile.getName(), e.getMessage());
            }
        });
        errorLogger.setDaemon(true);
        errorLogger.setUncaughtExceptionHandler((t, e) -> LOG.error("Uncaught exception in errorLogger thread for {}: {}", videoFile.getName(), e.getMessage()));
        errorLogger.start();

        boolean clientDisconnected = false;
        boolean watchdogStarted = false;
        // Proactively start the segment reader watchdog for background writers
        // (nullOutputStream) that never detect client disconnect. The watchdog's
        // readerEverAttached guard ensures the kill countdown only begins after
        // a reader has actually attached and detached.
        if (cacheFile != null) {
            watchdogStarted = true;
            startSegmentReaderWatchdog(cacheFile, process);
        }
        OutputStream fileOut;
        if (cacheFile == null) {
            fileOut = null;
        } else if (resumingSegment) {
            // Resume-aware open: APPEND to the existing fragment chain — never truncate a
            // segment whose earlier fragments readers may be serving right now. The hoisted
            // resume detection already trimmed the partial trailing box left by the kill.
            LOG.info("Resuming transcode into existing segment {} ({} bytes, continuing at +{:.3f}s)",
                     cacheFile.getFileName(), Files.size(cacheFile), resumeDeltaSeconds);
            try {
                fileOut = Files.newOutputStream(cacheFile,
                        java.nio.file.StandardOpenOption.WRITE, java.nio.file.StandardOpenOption.APPEND);
            } catch (IOException e) {
                process.destroyForcibly();
                throw e;
            }
        } else {
            try {
                fileOut = Files.newOutputStream(cacheFile);
            } catch (IOException e) {
                process.destroyForcibly();
                throw e;
            }
        }
        // ffmpeg restarts with a fresh init (ftyp/moov) and a 0-based timeline; the appender
        // drops the duplicate init and shifts each appended fragment's per-track tfdt by
        // resumeDeltaSeconds so the merged file stays one continuous, monotonic timeline.
        FragmentedMp4Seeker.FragmentAppender resumeAppender = (fileOut != null && resumingSegment)
                ? new FragmentedMp4Seeker.FragmentAppender(fileOut, resumeDeltaSeconds, resumeTrackTimescales)
                : null;
        try (InputStream is = process.getInputStream()) {
            byte[] buffer = new byte[1024 * 1024];
            int read;
            while ((read = is.read(buffer)) != -1) {
                try {
                    if (!clientDisconnected) {
                        output.write(buffer,0, read);
                    }
                    if (resumeAppender != null) {
                        resumeAppender.write(buffer, 0, read);
                    } else if (fileOut != null) {
                        fileOut.write(buffer, 0, read);
                    }
                    processLastOutput.put(processKey, System.currentTimeMillis());
                } catch (IOException e) {
                    LOG.debug("Client disconnected for {}", videoFile.getName());
                    clientDisconnected = true;
                    if (cacheFile == null) {
                        // Live stream (no segment to persist): kill ffmpeg.
                        if (fileOut != null) {
                            try { fileOut.close(); } catch (IOException ignored) {}
                        }
                        process.destroyForcibly();
                        break;
                    }
                    // Segment-backed: keep writing the segment and let the watchdog stop
                    // the transcode once no reader is attached for a grace period. Never
                    // kill on the disconnect itself — a concurrent request may already be
                    // reading this segment (it registers as a reader at the top of
                    // streamFromSegment), and killing would truncate it under them.
                    if (!watchdogStarted) {
                        watchdogStarted = true;
                        startSegmentReaderWatchdog(cacheFile, process);
                    }
                }
            }
        } finally {
            if (resumeAppender != null) {
                try { resumeAppender.finish(); } catch (IOException ignored) {}
            }
            if (fileOut != null) {
                try { fileOut.close(); } catch (IOException ignored) {}
            }
            try {
                errorLogger.join(5000);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            try {
                int code = process.waitFor();
                boolean superseded = processKey != null && supersededProcessKeys.contains(processKey);
                boolean zombieKilled = processKey != null && zombieRestartProcessKeys.contains(processKey);
                try {
                    if (clientDisconnected) {
                        LOG.debug("Client disconnected, killed ffmpeg for {}", videoFile.getName());
                    } else if (code == EPIPE) {
                        LOG.debug("FFmpeg pipe closed (client disconnected) for {}", videoFile.getName());
                    } else if (superseded) {
                        LOG.debug("Superseded transcode {} killed by latest-seek-wins for {}", processKey, videoFile.getName());
                    } else if (zombieKilled) {
                        LOG.debug("Zombie writer {} killed by streaming loop for {}", processKey, videoFile.getName());
                    } else {
                        String errors = errorOutput.toString();
                        if (!errors.isEmpty()) {
                            LOG.info("FFmpeg exited with code {} for {}. Error output: {}", code, videoFile.getName(), errors);
                        } else {
                            LOG.info("FFmpeg exited with code {} for {}", code, videoFile.getName());
                        }
                    }
                    // Completion semantics: only a clean exit (code 0) records the
                    // segment as complete. A killed transcode (client disconnect,
                    // EPIPE, intentional supersede, zombie kill) keeps its valid
                    // prefix on disk WITHOUT the completion marker — the resume
                    // detector in runFFmpegWithPermit grows it on the next request.
                    // Marking a killed writer's partial file complete freezes a
                    // stub: the skip-restart guard serves it forever and range
                    // requests past its end get 416 in a loop. Only a genuine
                    // non-zero failure deletes the file.
                    boolean killedWriter = clientDisconnected || code == EPIPE || superseded;
                    if (cacheFile != null) {
                        if (code == 0) {
                            segmentCacheService.completeSegment(cacheFile);
                            if (Files.exists(cacheFile)) {
                                writeCompletedMarker(cacheFile);
                            }
                        } else if (zombieKilled || killedWriter) {
                            trimPartialTrailingFragment(cacheFile);
                            LOG.info("Killed writer {} (code {}, superseded={}); segment {} kept for resume (no completion marker)",
                                     processKey, code, superseded, cacheFile.getFileName());
                        } else {
                            deleteCacheFile(cacheFile);
                        }
                    }
                    if (transcodeKey != null) {
                        ActiveTranscode at = activeTranscodes.get(transcodeKey);
                        if (at != null) {
                            at.lastAccessed = System.currentTimeMillis();
                            if (code == 0) {
                                at.completed = true;
                            } else if (!clientDisconnected && code != EPIPE && !superseded && !zombieKilled) {
                                at.failed = true;
                            }
                        }
                    }
                    return clientDisconnected ? EPIPE : code;
                } finally {
                    supersededProcessKeys.remove(processKey);
                    zombieRestartProcessKeys.remove(processKey);
                }
            } catch (InterruptedException e) {
                if (process.isAlive()) {
                    process.destroyForcibly();
                }
                if (cacheFile != null) {
                    deleteCacheFile(cacheFile);
                }
                if (transcodeKey != null) {
                    ActiveTranscode at = activeTranscodes.get(transcodeKey);
                    if (at != null) {
                        at.failed = true;
                    }
                }
                return -1;
            } finally {
                activeProcesses.remove(processKey);
                processLastOutput.remove(processKey);
                java.util.Set<String> keys = videoProcessKeys.get(video.id);
                if (keys != null) {
                    keys.remove(processKey);
                    if (keys.isEmpty()) videoProcessKeys.remove(video.id);
                }
            }
        }
    }
    
    // === Temp-file transcode management for MKV streaming ===

    public static boolean isAppleClient(String userAgent) {
        if (userAgent == null) return false;
        String ua = userAgent.toLowerCase();
        return ua.contains("ipad") || ua.contains("iphone") || ua.contains("ipod")
            || (ua.contains("safari") && ua.contains("applewebkit") && !ua.contains("chrome") && !ua.contains("android"));
    }

    private String buildTranscodeKey(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight) {
        return buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, null);
    }

    /**
     * Transcode lifecycle key. The output codec is part of the identity: two
     * devices streaming the same video at the same position with different
     * target codecs must not share an ActiveTranscode entry (one would see the
     * other's failure/completion state and be served the wrong bytes).
     */
    private String buildTranscodeKey(Long videoId, double startSeconds, int audioTrackIndex,
                                     int qualityHeight, String codecTag) {
        String base = videoId + "|" + String.format(Locale.ROOT, "%.3f", startSeconds)
                + "|" + audioTrackIndex + "|" + qualityHeight;
        return (codecTag == null || codecTag.isEmpty()) ? base : base + "|" + codecTag;
    }

    private Path getTempDir() throws IOException {
        try {
            String libraryPath = settingsService.getOrCreateSettings().getVideoLibraryPath();
            if (libraryPath != null && !libraryPath.isEmpty()) {
                Path dir = Paths.get(libraryPath, "mp4");
                Files.createDirectories(dir);
                return dir;
            }
        } catch (Exception e) {
            LOG.warn("Failed to resolve video library path, falling back to temp dir: {}", e.getMessage());
        }
        Path dir = Paths.get(System.getProperty("java.io.tmpdir"), "jmedia-mp4");
        if (!Files.exists(dir)) {
            Files.createDirectories(dir);
        }
        return dir;
    }

    /** Path to the completion marker file for a transcode temp file.
     *  Existence of this file means FFmpeg exited successfully (exit code 0).
     *  Absence means the file is from a crashed/partial transcode.
     */
    private static Path completedMarkerPath(Path tempFile) {
        return tempFile.resolveSibling(tempFile.getFileName().toString() + ".done");
    }

    private void writeCompletedMarker(Path cacheFile) {
        try {
            java.nio.file.Files.write(completedMarkerPath(cacheFile), new byte[0]);
        } catch (IOException e) {
            LOG.warn("Failed to write completion marker for {}: {}", cacheFile, e.getMessage());
        }
    }

    public boolean isCacheFileComplete(Path cacheFile) {
        return cacheFile != null && java.nio.file.Files.exists(completedMarkerPath(cacheFile));
    }

    public boolean isCacheBeingWritten(Path cacheFile) {
        if (cacheFile == null) return false;
        String prefix = cacheFile.getFileName().toString() + "-";
        return activeProcesses.keySet().stream().anyMatch(k -> k.startsWith(prefix));
    }

    /**
     * Kills and unregisters every writer process registered for {@code cacheFile}
     * that has stopped producing data — a "zombie": the activeProcesses entry makes
     * {@link #isCacheBeingWritten} report it as active, but the process is hung or
     * died without cleanup and the segment file has stopped growing. Affected
     * writers' completion handlers are flagged so their finally keeps the segment
     * for a resume instead of deleting it, and skips the .done marker (which would
     * make the resume path bail as "segment already complete"). Callers then
     * restart the transcode — runFFmpegWithPermit's resume detection appends the
     * new fragments into the same file. Returns the number of writers unregistered.
     */
    public int zombieKillWriters(Path cacheFile) {
        if (cacheFile == null) return 0;
        String prefix = cacheFile.getFileName().toString() + "-";
        int killed = 0;
        for (String processKey : activeProcesses.keySet()) {
            if (!processKey.startsWith(prefix)) continue;
            Process proc = activeProcesses.get(processKey);
            if (proc == null) continue;
            zombieRestartProcessKeys.add(processKey);
            killed++;
            if (proc.isAlive()) {
                LOG.warn("Killing zombie writer {} (segment {} stopped growing)", processKey, cacheFile.getFileName());
                proc.destroyForcibly();
            }
            try {
                // Reap before returning so the restart (which appends into the same
                // file) cannot race the killed writer's still-open handle.
                boolean reaped = proc.waitFor(5, TimeUnit.SECONDS);
                if (!reaped) {
                    LOG.warn("Zombie writer {} did not exit within 5 s of destroyForcibly; restart-append may race", processKey);
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            activeProcesses.remove(processKey);
            processLastOutput.remove(processKey);
            supersededProcessKeys.remove(processKey);
        }
        // The killed writer's finally trims too, but trim here as well so the
        // restart thread (which sleeps a settle delay before launching) sees a
        // clean tail to append after.
        trimPartialTrailingFragment(cacheFile);
        return killed;
    }

    public boolean deleteCacheFile(Path cacheFile) {
        if (cacheFile == null) return false;
        try {
            boolean deleted = java.nio.file.Files.deleteIfExists(cacheFile);
            java.nio.file.Files.deleteIfExists(completedMarkerPath(cacheFile));
            // Segment sidecar convention: same path + ".json".
            java.nio.file.Files.deleteIfExists(Paths.get(cacheFile.toString() + ".json"));
            return deleted;
        } catch (IOException e) {
            LOG.warn("Failed to delete cache file {}: {}", cacheFile, e.getMessage());
            return false;
        }
    }

    /**
     * Trim a half-written trailing moof+mdat from a cache file produced by a
     * killed transcode (client disconnect / EPIPE / supersede). FFmpeg killed
     * mid-write leaves a moof whose mdat isn't fully on disk, and serving that
     * fragment makes Firefox reject the stream ("H264ChangeMonitor: Invalid
     * H264 content") because the sample table points at missing mdat bytes.
     * No-op for a complete file.
     */
    private void trimPartialTrailingFragment(Path cacheFile) {
        if (cacheFile == null) return;
        try {
            if (!Files.exists(cacheFile)) return;
            if (segmentCacheService.getActiveReaderCount(cacheFile) > 0) {
                LOG.debug("Skipping trim of {} — active readers present", cacheFile.getFileName());
                return;
            }
            long completeLen = FragmentedMp4Seeker.completeLength(cacheFile);
            long actualLen = Files.size(cacheFile);
            if (completeLen < actualLen) {
                LOG.info("Truncating segment {} from {}B to {}B (transcode was killed leaving a partial last fragment)",
                        cacheFile.getFileName(), actualLen, completeLen);
                try (java.io.RandomAccessFile raf = new java.io.RandomAccessFile(cacheFile.toFile(), "rw")) {
                    raf.setLength(completeLen);
                }
            }
        } catch (IOException e) {
            LOG.warn("Failed to trim partial trailing fragment from {}: {}",
                    cacheFile.getFileName(), e.getMessage());
        }
    }

    /**
     * Blocks until the file exists and has at least neededBytes, or until a timeout or the process fails.
     * If transcodeKey params are provided, also checks whether the transcode has completed or failed
     * to fail fast instead of waiting the full timeout.
     */
    public void waitForFile(Path file, long neededBytes, Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight) throws IOException {
        waitForFile(file, neededBytes, videoId, startSeconds, audioTrackIndex, qualityHeight, null);
    }

    /** Codec-aware form: the target codec is part of the transcode identity, so a
     *  wait on an HEVC stream must not observe the H.264 stream's failure state. */
    public void waitForFile(Path file, long neededBytes, Long videoId, double startSeconds,
                            int audioTrackIndex, int qualityHeight, String codecTag) throws IOException {
        String key = videoId != null ? buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag) : null;
        long deadline = System.currentTimeMillis() + TRANSCODE_START_TIMEOUT_MS;
        boolean everExisted = false;
        long vanishedSince = 0;

        while (System.currentTimeMillis() < deadline) {
            if (key != null) {
                ActiveTranscode at = activeTranscodes.get(key);
                if (at != null && at.failed) {
                    throw new IOException("Transcode failed while waiting for transcode data");
                }
            }

            if (Files.exists(file)) {
                everExisted = true;
                vanishedSince = 0;
                long size = Files.size(file);
                if (size >= neededBytes) {
                    return;
                }
                // Marked complete (.done) => the file will never grow again (clean EOF
                // or a killed-but-kept segment). Return below neededBytes so the caller
                // serves what exists instead of spinning the 90s timeout into a 503.
                if (isCacheFileComplete(file)) {
                    return;
                }
                if (key != null) {
                    ActiveTranscode at = activeTranscodes.get(key);
                    if (at != null && at.completed) {
                        throw new IOException("Transcode completed but file has only " + size + " bytes (needed " + neededBytes + ")");
                    }
                }
            } else if (everExisted) {
                // Writer deleted the temp file (client abort or error). Allow a short grace for a
                // software-fallback retry to re-create it, then fail fast instead of a full timeout.
                if (vanishedSince == 0) {
                    vanishedSince = System.currentTimeMillis();
                } else if (System.currentTimeMillis() - vanishedSince > TRANSCODE_FILE_REMOVED_GRACE_MS) {
                    throw new IOException("Transcode temp file was removed while waiting for data");
                }
            }

            try {
                Thread.sleep(100);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IOException("Interrupted while waiting for transcode data", e);
            }
        }

        throw new IOException("Timeout waiting for transcode file to reach " + neededBytes + " bytes (waited " + TRANSCODE_START_TIMEOUT_MS + "ms)");
    }

    /**
     * Checks whether a transcode has finished (completed or failed).
     * Returns true if no transcode exists for this key (treated as finished).
     */
    public boolean isTranscodeFinished(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, boolean isAppleClient) {
        return isTranscodeFinished(videoId, startSeconds, audioTrackIndex, qualityHeight, isAppleClient, null);
    }

    public boolean isTranscodeFinished(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight,
                                       boolean isAppleClient, String codecTag) {
        String key = buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag);
        ActiveTranscode at = activeTranscodes.get(key);
        if (at == null) return true;
        return at.completed || at.failed;
    }

    /**
     * Checks whether a transcode has failed.
     * Returns false if no transcode exists or if it completed successfully.
     */
    public boolean isTranscodeFailed(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, boolean isAppleClient) {
        return isTranscodeFailed(videoId, startSeconds, audioTrackIndex, qualityHeight, isAppleClient, null);
    }

    public boolean isTranscodeFailed(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight,
                                     boolean isAppleClient, String codecTag) {
        String key = buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag);
        ActiveTranscode at = activeTranscodes.get(key);
        return at != null && at.failed;
    }

    /**
     * Checks whether a transcode has a discontinuity (restarted encoder).
     * Returns true if the transcode was restarted and the discontinuity flag is set.
     */
    public boolean hasTranscodeDiscontinuity(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, boolean isAppleClient) {
        return hasTranscodeDiscontinuity(videoId, startSeconds, audioTrackIndex, qualityHeight, isAppleClient, null);
    }

    public boolean hasTranscodeDiscontinuity(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight,
                                             boolean isAppleClient, String codecTag) {
        String key = buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag);
        ActiveTranscode at = activeTranscodes.get(key);
        if (at == null) return false;
        boolean result = at.discontinuityDetected.getAndSet(false);
        return result;
    }

    /**
     * Blocks until the transcode process completes (or fails), or a timeout expires.
     * Uses the same timeout as {@link #waitForFile}.
     */
    public void waitForTranscodeCompletion(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, boolean isAppleClient) throws IOException {
        waitForTranscodeCompletion(videoId, startSeconds, audioTrackIndex, qualityHeight, isAppleClient, null);
    }

    public void waitForTranscodeCompletion(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight,
                                           boolean isAppleClient, String codecTag) throws IOException {
        String key = buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag);
        long deadline = System.currentTimeMillis() + TRANSCODE_START_TIMEOUT_MS;
        while (System.currentTimeMillis() < deadline) {
            ActiveTranscode at = activeTranscodes.get(key);
            if (at == null) {
                return;
            }
            if (at.completed || at.failed) {
                return;
            }
            try {
                Thread.sleep(100);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new IOException("Interrupted while waiting for transcode completion", e);
            }
        }
        throw new IOException("Timeout waiting for transcode to complete (waited " + TRANSCODE_START_TIMEOUT_MS + "ms)");
    }

    public void releaseTranscode(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, boolean isAppleClient) {
        releaseTranscode(videoId, startSeconds, audioTrackIndex, qualityHeight, isAppleClient, null);
    }

    public void releaseTranscode(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight,
                                 boolean isAppleClient, String codecTag) {
        String key = buildTranscodeKey(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag);
        releaseTranscode(key);
    }

    /**
     * Kills any in-flight FFmpeg process for the same video other than the one
     * serving the requested session. During drag-seeks the client abandons the
     * previous ?start= stream, but its FFmpeg process can keep running until it
     * exits, holding a pool permit and exhausting the pool for the new request.
     * Latest-seek-wins: destroy the stale process so its permit is released and
     * the new transcode never queues.
     */
    public void releaseStaleTranscodesForVideo(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, java.nio.file.Path sourcePath) {
        releaseStaleTranscodesForVideo(videoId, startSeconds, audioTrackIndex, qualityHeight, sourcePath, null);
    }

    public void releaseStaleTranscodesForVideo(Long videoId, double startSeconds, int audioTrackIndex,
                                               int qualityHeight, java.nio.file.Path sourcePath, String codecTag) {
        java.util.Set<String> keys = videoProcessKeys.get(videoId);
        if (keys == null || keys.isEmpty()) return;
        // Segment this request will actually be served from, if any. A seek that lands
        // inside a growing segment must NOT kill that segment's writer: the request is
        // served from it, and the writer is what keeps it growing past the seek point.
        SegmentCacheService.SegmentCoverage coverage = sourcePath != null
                ? segmentCacheService.findCoveringSegment(videoId, startSeconds, audioTrackIndex, qualityHeight, sourcePath, codecTag)
                : null;
        // The coverage-segment protection below only applies while this request is genuinely
        // served from that segment. A seek target FAR past the segment's written frontier is
        // NOT served from it — the stream path skips the wait and starts a fresh transcode at
        // the seek point (VideoStreamResource.streamRemuxedMKV). In that case the old writer
        // is superseded: keeping it alive would waste a permit + CPU transcribing content the
        // user has skipped past, so it must be killed like any other stale process.
        boolean coverageProtectsWriter = false;
        if (coverage != null) {
            double writtenFrontier = coverage.startSeconds;
            try {
                writtenFrontier = coverage.startSeconds + FragmentedMp4Seeker.endTimeSeconds(coverage.file);
            } catch (java.io.IOException e) {
                LOG.warn("Failed to read written frontier of segment {}: {}", coverage.file, e.getMessage());
            }
            coverageProtectsWriter = startSeconds - writtenFrontier <= FAR_SEEK_AHEAD_SECONDS;
        }
        String keepProcessPrefix = getCacheFilePath(videoId, startSeconds, audioTrackIndex, qualityHeight, codecTag).getFileName().toString();
        for (String processKey : keys) {
            if (processKey.startsWith(keepProcessPrefix)) {
                continue;
            }
            Process proc = activeProcesses.get(processKey);
            if (proc == null || !proc.isAlive()) {
                continue;
            }
            // Never kill a transcode whose segment another client is reading —
            // it keeps growing and serves them; overlap is resolved at concat.
            java.nio.file.Path segmentFile = segmentFileForProcessKey(processKey);
            if (segmentCacheService.getActiveReaderCount(segmentFile) > 0) {
                LOG.debug("Skipping kill of superseded transcode {}, segment {} has active readers",
                        processKey, segmentFile != null ? segmentFile.getFileName() : "?");
                continue;
            }
            // The reader-count guard above can't catch the seeking request itself (it has
            // not acquired its reader yet), so also skip killing the writer of the exact
            // segment this request will read — otherwise the segment freezes at the kill
            // point and waitForFile spins to timeout while the player dies. Only applies
            // when the request will truly be served from that segment (not a far seek).
            if (coverageProtectsWriter && coverage != null && segmentFile != null
                    && coverage.file.toAbsolutePath().normalize().equals(segmentFile.toAbsolutePath().normalize())) {
                LOG.debug("Skipping kill of superseded transcode {}, segment {} covers new request start={}s",
                        processKey, segmentFile.getFileName(), startSeconds);
                continue;
            }
            supersededProcessKeys.add(processKey);
            LOG.info("Killing superseded transcode {} for video {} (new request start={}s)", processKey, videoId, startSeconds);
            proc.destroyForcibly();
        }
    }

    /** Resolves the segment file a process key writes to, or null when the key
     *  is not a segment-backed transcode ("live-*" keys have no cache file).
     *  Process keys are `<segmentFileName>-<nanoTime>` (see runFFmpeg). */
    private java.nio.file.Path segmentFileForProcessKey(String processKey) {
        int dash = processKey.lastIndexOf("-");
        if (dash <= 0) {
            return null;
        }
        String segmentName = processKey.substring(0, dash);
        if (!segmentName.startsWith("cache-") || !segmentName.endsWith(".mp4")) {
            return null;
        }
        try {
            return getTempDir().resolve(segmentName);
        } catch (IOException e) {
            LOG.warn("Failed to resolve temp dir for process key {}: {}", processKey, e.getMessage());
            return null;
        }
    }

    private void releaseTranscode(String key) {
        ActiveTranscode at = activeTranscodes.get(key);
        if (at == null) return;

        int remaining = at.refCount.decrementAndGet();
        at.lastAccessed = System.currentTimeMillis();

        if (remaining <= 0) {
            at.cleanupFuture = cleanupExecutor.schedule(() -> {
                ActiveTranscode toClean = activeTranscodes.get(key);
                if (toClean == null) return;
                if (toClean.refCount.get() > 0) return;
                // Add grace period: if failed/restarted within last 2 minutes, reschedule cleanup
                if (toClean.failed && (System.currentTimeMillis() - toClean.lastAccessed < 120000L)) {
                    LOG.debug("Transcode {} was recently failed/restarted, rescheduling cleanup.", key);
                    toClean.cleanupFuture = cleanupExecutor.schedule(() -> cleanupTranscode(toClean), TRANSCODE_IDLE_TTL_MS, TimeUnit.MILLISECONDS);
                } else {
                    cleanupTranscode(toClean);
                }
            }, TRANSCODE_IDLE_TTL_MS, TimeUnit.MILLISECONDS);
        }
    }

    /**
     * Watches a segment-backed transcode whose HTTP client disconnected. The transcode
     * keeps writing the segment so any concurrently-reading request stays alive, but a
     * transcode nobody reads anymore must not run to EOF for an entire movie: once the
     * segment has had zero readers for the grace period the writer is stopped. When the
     * reader (re)attaches, the kill is cancelled.
     */
    private void startSegmentReaderWatchdog(java.nio.file.Path segmentFile, Process process) {
        Thread t = new Thread(() -> {
            long emptySince = 0;
            boolean readerEverAttached = false;
            try {
                while (true) {
                    Thread.sleep(READER_WATCHDOG_POLL_MS);
                    if (!process.isAlive()) {
                        return; // writer finished on its own — nothing to do
                    }
                    if (segmentCacheService.getActiveReaderCount(segmentFile) > 0) {
                        emptySince = 0;
                        readerEverAttached = true;
                        continue;
                    }
                    // Only start the kill countdown after a reader has attached and
                    // then detached. Background writers that no one ever reads are
                    // left alone — they finish naturally or are cleaned up by the
                    // transcode idle TTL.
                    if (!readerEverAttached) {
                        continue;
                    }
                    if (emptySince == 0) {
                        emptySince = System.currentTimeMillis();
                    } else if (System.currentTimeMillis() - emptySince > SEGMENT_READER_KILL_GRACE_MS) {
                        LOG.info("Segment {} has had no readers for {}ms — stopping background transcode",
                                 segmentFile.getFileName(), SEGMENT_READER_KILL_GRACE_MS);
                        process.destroyForcibly();
                        return;
                    }
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }, "segment-reader-watchdog");
        t.setDaemon(true);
        t.start();
    }

    private void cleanupTranscode(ActiveTranscode at) {
        LOG.info("Cleaning up transcode for key {} (temp file: {})", at.key, at.tempFile);
        activeTranscodes.remove(at.key);
        if (at.process != null && at.process.isAlive()) {
            at.process.destroyForcibly();
        }
        Path markerPath = completedMarkerPath(at.tempFile);
        try {
            // A segment that completed (has its .done marker) is a valid cache file owned by
            // SegmentCacheService — keep it, only drop the in-memory transcode entry. Only
            // orphaned partial temp files (no marker) are deleted here.
            if (Files.exists(markerPath)) {
                LOG.debug("Keeping completed cache segment {} during transcode cleanup", at.tempFile.getFileName());
                return;
            }
            if (Files.exists(at.tempFile)) {
                Files.delete(at.tempFile);
            }
            if (Files.exists(markerPath)) {
                Files.delete(markerPath);
            }
        } catch (IOException e) {
            LOG.warn("Failed to delete temp file or marker for {}: {}", at.tempFile, e.getMessage());
        }
    }

    // === End temp-file transcode management ===

    /** Legacy 4-arg form: no codec partition (pre-capability cache identity).
     *  Callers that know the target codec must use the 5-arg form. */
    public java.nio.file.Path getCacheFilePath(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight) {
        return getCacheFilePath(videoId, startSeconds, audioTrackIndex, qualityHeight, null);
    }

    public java.nio.file.Path getCacheFilePath(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight, String codecTag) {
        int absHash = safeAbsHash(cacheKey(videoId, audioTrackIndex, qualityHeight, codecTag));
        String fileName = "cache-" + absHash + "-" + String.format(Locale.ROOT, "%.3f", startSeconds) + ".mp4";
        try {
            return getTempDir().resolve(fileName);
        } catch (IOException e) {
            return java.nio.file.Paths.get(System.getProperty("java.io.tmpdir"), "jmedia-mp4", fileName);
        }
    }

    /**
     * Returns true if any FFmpeg process is currently running
     * (live streaming OR temp-file transcoding).
     * Used by AnalysisWorker to avoid CPU contention with audio analysis.
     */
    public boolean isAnyTranscodingActive() {
        return activeProcesses.values().stream().anyMatch(Process::isAlive);
    }

    /**
     * Returns true when any FFmpeg process is currently running for the given
     * video (live streaming OR temp-file transcoding). Used by
     * VideoConversionService to defer a completed conversion's destructive
     * finalize (old-file deletion + DB path swap) while the video is actively
     * streaming — swapping the path mid-playback would switch serving mode
     * under the player and manifest as playback restarting from 0.
     */
    public boolean hasActiveTranscodesForVideo(Long videoId) {
        java.util.Set<String> keys = videoProcessKeys.get(videoId);
        if (keys == null || keys.isEmpty()) return false;
        return keys.stream()
                .map(activeProcesses::get)
                .filter(java.util.Objects::nonNull)
                .anyMatch(Process::isAlive);
    }

    /**
     * Returns the count of currently running FFmpeg processes.
     */
    public int getActiveTranscodeCount() {
        return (int) activeProcesses.values().stream().filter(Process::isAlive).count();
    }

    @PreDestroy
    public void stopAllTranscoding() {
        cacheCleanupExecutor.shutdownNow();
        activeProcesses.values().forEach(p -> {
            if (p.isAlive()) p.destroyForcibly();
        });
        activeProcesses.clear();
        processLastOutput.clear();

        activeTranscodes.values().forEach(this::cleanupTranscode);
        activeTranscodes.clear();
        cleanupExecutor.shutdownNow();
    }

    static final java.util.List<String> PROGRESS_KEYS = java.util.List.of(
            "speed", "fps", "bitrate", "out_time_ms", "out_time_us", "out_time",
            "frame", "total_size", "dup_frames", "drop_frames");

    /** Key of an FFmpeg {@code -progress} line, or null for a normal stderr line. */
    static String progressKey(String line) {
        for (String key : PROGRESS_KEYS) {
            if (line.startsWith(key + "=")) {
                return key;
            }
        }
        return null;
    }

    public Map<String, Long> getStats() {
        Map<String, Long> stats = new java.util.HashMap<>();
        stats.put("attemptCount", transcodeAttemptCount.get());
        stats.put("failureCount", transcodeFailureCount.get());
        stats.put("oomCount", transcodeOomCount.get());
        stats.put("eofRetryCount", transcodeEofRetryCount.get());
        stats.put("hwFallbackCount", transcodeHwFallbackCount.get());
        stats.put("retryCount", transcodeRetryCount.get());
        stats.put("activeTranscodes", (long) activeTranscodes.size());
        stats.put("activeProcesses", (long) activeProcesses.values().stream().filter(Process::isAlive).count());
        return stats;
    }

    /**
     * Per-transcode details for the activity board. Keys are
     * {@code videoId|audioTrack|qualityHeight|codec}; the route has no profile
     * information, so the board can show server load but not attribute it.
     */
    public java.util.List<java.util.Map<String, Object>> snapshotActive() {
        java.util.List<java.util.Map<String, Object>> out = new java.util.ArrayList<>();
        for (Map.Entry<String, ActiveTranscode> entry : activeTranscodes.entrySet()) {
            ActiveTranscode t = entry.getValue();
            if (t == null) continue;
            java.util.Map<String, Object> m = new java.util.LinkedHashMap<>();
            m.put("key", entry.getKey());
            m.put("codec", t.codecTag);
            m.put("failed", t.failed);
            m.put("completed", t.completed);
            m.put("lastAccessed", t.lastAccessed);
            m.put("refCount", t.refCount.get());
            m.put("alive", t.process != null && t.process.isAlive());
            m.put("speed", t.progress.get("speed"));
            m.put("fps", t.progress.get("fps"));
            m.put("bitrate", t.progress.get("bitrate"));
            m.put("outTimeMs", t.progress.get("out_time_ms"));
            String[] parts = entry.getKey().split("\\|");
            if (parts.length >= 3) {
                try {
                    m.put("videoId", Long.parseLong(parts[0]));
                    m.put("audioTrack", Integer.parseInt(parts[1]));
                    m.put("qualityHeight", Integer.parseInt(parts[2]));
                } catch (NumberFormatException e) {
                    LOG.debug("Could not parse transcode key {}", entry.getKey(), e);
                }
            }
            out.add(m);
        }
        return out;
    }

    // === Gap transcode (SegmentCacheService backfill) ===

    /**
     * Transcodes the missing [gapStartSeconds, gapStartSeconds + gapDurationSeconds)
     * span of a video into a fragmented-MP4 temp file, mirroring the streaming
     * pipeline's codec decisions (same hw-accel / encoder / quality cap / audio
     * mode) so the produced segment is concatenable with its neighbors.
     *
     * <p>Differences from streaming: {@code -ss} before {@code -i},
     * {@code -t <duration>} and {@code -output_ts_offset <gapStart>}; output goes
     * only to a temp file (no HTTP pipe). Runs on the dedicated gapExecutor.
     *
     * @return the temp file on success (exit 0 and non-empty), or null on failure
     *         (input invalid, FFmpeg missing, non-zero exit, stall).
     */
    public Path runGapTranscode(Video video, File videoFile, double gapStartSeconds,
                                double gapDurationSeconds, int audioTrackIndex, int qualityHeight) {
        // Legacy form: no resolved codec available, so mirror the pre-capability
        // decision (H.264 when the source needs transcoding, otherwise copy).
        String legacyCodec = (video != null && gapNeedsVideoTranscode(video, qualityHeight))
                ? CODEC_H264 : CODEC_COPY;
        return runGapTranscode(video, videoFile, gapStartSeconds, gapDurationSeconds,
                audioTrackIndex, qualityHeight, legacyCodec);
    }

    /**
     * @param outputCodec target codec of the chain this gap belongs to
     *                    ({@code copy}/{@code h264}/{@code hevc}). Must match the
     *                    neighbouring segments or the produced fragment cannot be
     *                    concatenated with them (fillGap's param gate rejects it).
     */
    public Path runGapTranscode(Video video, File videoFile, double gapStartSeconds,
                                double gapDurationSeconds, int audioTrackIndex, int qualityHeight,
                                String outputCodec) {
        if (video == null || videoFile == null || !videoFile.exists() || !videoFile.canRead()) {
            LOG.warn("Gap transcode aborted: invalid input (video={}, file={})",
                    video != null ? video.id : null, videoFile != null ? videoFile.getName() : "null");
            return null;
        }
        if (gapDurationSeconds <= 0) {
            LOG.debug("Gap transcode skipped: non-positive duration {}", gapDurationSeconds);
            return null;
        }
        String codecTag = (outputCodec == null || outputCodec.isBlank()) ? CODEC_H264 : outputCodec;
        String ffmpegPath = discoveryService.findFFmpegExecutable();
        if (ffmpegPath == null) {
            LOG.warn("Gap transcode skipped: FFmpeg not found");
            return null;
        }
        if (video.videoCodec == null || video.audioCodec == null) {
            try {
                videoService.probeVideoMetadata(video);
            } catch (Exception e) {
                LOG.warn("Could not probe metadata for gap transcode of {}: {}", video.id, e.getMessage());
            }
        }
        Path tempFile;
        try {
            tempFile = getTempDir().resolve(gapTempFileName(video.id, audioTrackIndex, qualityHeight, gapStartSeconds, codecTag));
        } catch (IOException e) {
            LOG.warn("Gap transcode aborted: cannot resolve temp dir: {}", e.getMessage());
            return null;
        }
        // Hardware attempt first (mirrors the streaming pipeline's fallback):
        // a broken GPU encoder must not leave a permanent hole in the segment
        // chain — that hole is what made seeking past the gap restart playback.
        boolean useHardware = isHardwareAccelerationEnabled();
        Path result = runGapAttempt(ffmpegPath, videoFile, tempFile, video,
                gapStartSeconds, gapDurationSeconds, audioTrackIndex, qualityHeight, useHardware, codecTag);
        if (result != null || !useHardware) {
            return result;
        }
        LOG.warn("Gap transcode for {} failed with hardware acceleration, retrying with software encoder", videoFile.getName());
        String encoder = discoveryService.detectHardwareEncoder(codecTag);
        if (encoder != null && !encoder.startsWith("libx")) {
            discoveryService.recordEncoderFailure(encoder);
        }
        transcodeHwFallbackCount.incrementAndGet();
        // Software retry is always H.264: libx265 cannot keep up in real time, and
        // a gap whose params don't match its neighbours is discarded by fillGap
        // anyway (safe failure instead of a corrupt chain).
        return runGapAttempt(ffmpegPath, videoFile, tempFile, video,
                gapStartSeconds, gapDurationSeconds, audioTrackIndex, qualityHeight, false, CODEC_H264);
    }

    private Path runGapAttempt(String ffmpegPath, File videoFile, Path tempFile, Video video,
                               double gapStartSeconds, double gapDurationSeconds,
                               int audioTrackIndex, int qualityHeight, boolean useHardware,
                               String outputCodec) {
        String gapHwEncoder = useHardware ? discoveryService.detectHardwareEncoder(outputCodec) : "libx264";
        GpuScheduler.GpuLease gapLease = null;
        if (useHardware && gapHwEncoder != null && !gapHwEncoder.startsWith("libx")) {
            gapLease = gpuScheduler.acquire(video.videoCodec, gapHwEncoder);
        }
        List<String> command = buildGapFfmpegCommand(ffmpegPath, videoFile, tempFile, video,
                gapStartSeconds, gapDurationSeconds, audioTrackIndex, qualityHeight, useHardware, gapLease,
                outputCodec);
        final GpuScheduler.GpuLease gapLeaseToRelease = gapLease;
        Future<Path> future = gapExecutor.submit(() -> runGapProcess(command, tempFile, videoFile, gapStartSeconds));
        try {
            return future.get(60, TimeUnit.SECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return null;
        } catch (ExecutionException e) {
            LOG.warn("Gap transcode for {} failed: {}", videoFile.getName(),
                    e.getCause() != null ? e.getCause().getMessage() : e.getMessage());
            return null;
        } catch (TimeoutException e) {
            LOG.warn("Gap transcode for {} timed out after 60s, cancelling", videoFile.getName());
            future.cancel(true);
            return null;
        } finally {
            if (gapLeaseToRelease != null) {
                gpuScheduler.release(gapLeaseToRelease);
            }
        }
    }

    /** Temp file name matching the segment naming scheme so a completed gap can
     *  be moved into the chain directly:
     *  cache-&lt;absHash(videoId|audio|quality|codec)&gt;-&lt;%.3f gapStart&gt;.mp4.tmp. */
    private String gapTempFileName(Long videoId, int audioTrackIndex, int qualityHeight, double gapStartSeconds, String codecTag) {
        return "cache-" + safeAbsHash(cacheKey(videoId, audioTrackIndex, qualityHeight, codecTag)) + "-"
                + String.format(Locale.ROOT, "%.3f", gapStartSeconds) + ".mp4.tmp";
    }

    /** Mirrors the streaming pipeline's video/audio codec decisions for the gap
     *  span; -ss/-t/-output_ts_offset are the only structural differences.
     *  useHardware=false (software fallback after a HW failure) yields a plain
     *  libx264 command with no hwaccel flags. */
    private List<String> buildGapFfmpegCommand(String ffmpegPath, File videoFile, Path tempFile, Video video,
                                               double gapStartSeconds, double gapDurationSeconds,
                                               int audioTrackIndex, int qualityHeight, boolean useHardware,
                                               GpuScheduler.GpuLease gpuLease, String outputCodec) {
        String requestedCodec = (outputCodec == null || outputCodec.isBlank()) ? CODEC_H264 : outputCodec;
        boolean needsVideoTranscode = !CODEC_COPY.equals(requestedCodec);
        String hardwareEncoder = useHardware ? discoveryService.detectHardwareEncoder(requestedCodec) : null;
        String hardwareDecoder = useHardware ? discoveryService.getHardwareDecoder(video.videoCodec) : null;
        boolean isHardwareEncoder = useHardware && hardwareEncoder != null
                && (hardwareEncoder.startsWith("h264") || hardwareEncoder.startsWith("hevc"));

        boolean canCopyAudio = canCopyAudio(video);

        String videoEncoder;
        String preset = "ultrafast";
        if (needsVideoTranscode) {
            if (isHardwareEncoder) {
                videoEncoder = hardwareEncoder;
                if (hardwareEncoder.contains("nvenc")) {
                    preset = "fast";
                } else if (hardwareEncoder.contains("amf")) {
                    preset = "speed";
                } else if (hardwareEncoder.contains("qsv") || hardwareEncoder.contains("videotoolbox")) {
                    preset = "fast";
                } else {
                    preset = "medium";
                }
            } else {
                if (CODEC_HEVC.equals(requestedCodec)) {
                    // Never libx265 for gap fill either: a software HEVC segment is
                    // slower than real time and cannot be produced inside the gap
                    // executor's 60s budget.
                    LOG.warn("No usable HEVC hardware encoder for gap fill of {} — falling back to software H.264",
                            videoFile.getName());
                }
                videoEncoder = "libx264";
            }
        } else {
            videoEncoder = "copy";
        }

        // VAAPI-encode-from-software-decode upload path (mirrors the streaming
        // pipeline above): without it a VAAPI encoder fed system-memory frames
        // dies in filter init (exit 218).
        String vaapiUploadDevice = null;
        boolean vaapiUpload = useHardware && needsVideoTranscode
                && videoEncoder != null && videoEncoder.contains("vaapi")
                && (hardwareDecoder == null || !hardwareDecoder.contains("vaapi"));
        if (vaapiUpload) {
            vaapiUploadDevice = discoveryService.getBestVaaPiDevicePath();
            if (vaapiUploadDevice == null) {
                LOG.warn("No VAAPI render node for gap fill of {} — falling back to software encoder", videoFile.getName());
                // Never libx265: live streaming must stay real-time.
                videoEncoder = "libx264";
                vaapiUpload = false;
            } else {
                LOG.info("VAAPI upload path for gap fill of {}: sw decode -> {} via {}", videoFile.getName(), videoEncoder, vaapiUploadDevice);
            }
        }

        List<String> command = new ArrayList<>();
        command.add(ffmpegPath);

        if (useHardware && hardwareDecoder != null && needsVideoTranscode) {
            if (hardwareDecoder.contains("cuvid")) {
                command.add("-hwaccel"); command.add("cuda");
                if (videoEncoder.contains("nvenc")) {
                    command.add("-hwaccel_output_format"); command.add("cuda");
                }
                String index = gpuLease != null && gpuLease.gpu().deviceIndex() >= 0
                    ? String.valueOf(gpuLease.gpu().deviceIndex())
                    : discoveryService.getBestNvidiaDeviceIndex();
                if (index != null) {
                    command.add("-hwaccel_device"); command.add(index);
                }
            } else if (hardwareDecoder.contains("videotoolbox")) {
                command.add("-hwaccel"); command.add("videotoolbox");
            } else if (hardwareDecoder.contains("qsv")) {
                command.add("-hwaccel"); command.add("qsv");
                if (videoEncoder.contains("qsv")) {
                    command.add("-hwaccel_output_format"); command.add("qsv");
                }
                String device = gpuLease != null && gpuLease.gpu().devicePath() != null
                    ? gpuLease.gpu().devicePath()
                    : discoveryService.getBestQsvDevicePath();
                if (device != null) {
                    command.add("-qsv_device"); command.add(device);
                }
            } else if (hardwareDecoder.contains("vaapi")) {
                command.add("-hwaccel"); command.add("vaapi");
                if (videoEncoder.contains("vaapi")) {
                    command.add("-hwaccel_output_format"); command.add("vaapi");
                }
                String device = gpuLease != null && gpuLease.gpu().devicePath() != null
                    ? gpuLease.gpu().devicePath()
                    : discoveryService.getBestVaaPiDevicePath();
                if (device != null) {
                    command.add("-hwaccel_device"); command.add(device);
                }
            } else if (hardwareDecoder.contains("amf")) {
                command.add("-hwaccel"); command.add("amf");
                if (videoEncoder.contains("amf")) {
                    command.add("-hwaccel_output_format"); command.add("amf");
                }
                GpuDetectionService.GpuInfo amfGpu = gpuLease != null
                    ? gpuLease.gpu()
                    : discoveryService.getBestAmfGpu();
                if (amfGpu != null && amfGpu.deviceIndex() >= 0) {
                    command.add("-hwaccel_device"); command.add(String.valueOf(amfGpu.deviceIndex()));
                }
            } else if (hardwareDecoder.contains("d3d11va")) {
                command.add("-hwaccel"); command.add("d3d11va");
                if (videoEncoder != null && videoEncoder.contains("d3d11va")) {
                    command.add("-hwaccel_output_format"); command.add("d3d11");
                }
            } else if (hardwareDecoder.contains("dxva2")) {
                command.add("-hwaccel"); command.add("dxva2");
            }
        }
        if (vaapiUpload && vaapiUploadDevice != null) {
            command.add("-va_device"); command.add(vaapiUploadDevice);
        }

        // True when decode frames stay on the device (-hwaccel_output_format matched
        // the encoder vendor): no auto-inserted SOFTWARE filter may touch them, so a
        // bare -pix_fmt would crash with "Impossible to convert ... src: cuda".
        boolean hwFramesOnDevice = useHardware && hardwareDecoder != null && needsVideoTranscode
                && ((hardwareDecoder.contains("cuvid") && videoEncoder.contains("nvenc"))
                    || (hardwareDecoder.contains("qsv") && videoEncoder.contains("qsv"))
                    || (hardwareDecoder.contains("vaapi") && videoEncoder.contains("vaapi"))
                    || (hardwareDecoder.contains("amf") && videoEncoder.contains("amf"))
                    || (hardwareDecoder.contains("d3d11va") && videoEncoder != null && videoEncoder.contains("d3d11va")));

        command.add("-v"); command.add("error");
        command.add("-hide_banner");
        command.add("-stats");

        command.add("-ss"); command.add(String.format(Locale.ROOT, "%.3f", gapStartSeconds));
        command.add("-i"); command.add(videoFile.getAbsolutePath());

        command.add("-map"); command.add("0:v:0");
        int gapEffectiveAudio = resolveAudioTrackSelector(video, audioTrackIndex);
        if (gapEffectiveAudio >= 0) {
            command.add("-map"); command.add("0:a:" + gapEffectiveAudio);
            LOG.info("Gap mapping specific audio track by index: 0:a:{} (raw {} for video {})", gapEffectiveAudio, audioTrackIndex, video.id);
        } else {
            if (audioTrackIndex >= 0) {
                LOG.warn("Gap falling back to default audio 0:a:0? for video {} (raw audioTrack {} unresolvable)", video.id, audioTrackIndex);
            }
            command.add("-map"); command.add("0:a:0?");
        }

        if (needsVideoTranscode) {
            command.add("-c:v"); command.add(videoEncoder);
            if (videoEncoder.contains("amf")) {
                command.add("-preset"); command.add("speed");
                command.add("-usage"); command.add("transcoding");
                command.add("-quality"); command.add("quality");
            } else if (!videoEncoder.equals("copy") && !videoEncoder.contains("vaapi")) {
                command.add("-preset"); command.add(preset);
            }
            if (videoEncoder.contains("nvenc")) {
                command.add("-rc"); command.add("vbr");
                command.add("-cq"); command.add("23");
            } else if (videoEncoder.contains("qsv")) {
                command.add("-global_quality"); command.add("23");
            } else if (videoEncoder.contains("videotoolbox")) {
                command.add("-quality"); command.add("70");
            } else if (videoEncoder.contains("vaapi")) {
                command.add("-rc_mode"); command.add("CQP");
                command.add("-qp"); command.add("23");
                if (videoEncoder.contains("hevc") && isTenBitProfile(video.videoProfile)) {
                    command.add("-profile:v"); command.add("main10");
                }
            } else {
                command.add("-crf"); command.add("23");
            }
            // Apple players require the hvc1 sample entry for HEVC in MP4; a gap
            // segment must carry the same tag as its neighbours or concat fails.
            if (videoEncoder.contains("hevc")) {
                command.add("-tag:v"); command.add("hvc1");
            }
            if (videoEncoder.equals("libx264")) {
                command.add("-pix_fmt"); command.add("yuv420p");
                command.add("-tune"); command.add("zerolatency");
            } else if (vaapiUpload) {
                command.add("-vf"); command.add(buildVaapiUploadFilter(videoEncoder, qualityHeight, video.resolution, video.videoProfile));
            } else if (videoEncoder.contains("h264")) {
                boolean addedGpuFmtFilter = false;
                if (hwFramesOnDevice && buildScaleFilter(hardwareDecoder, videoEncoder, qualityHeight, video.resolution) == null) {
                    String fmtFilter = buildFormatFilter(hardwareDecoder, videoEncoder, video.resolution);
                    if (fmtFilter != null) {
                        command.add("-vf"); command.add(fmtFilter);
                        addedGpuFmtFilter = true;
                    } else {
                        command.add("-vf"); command.add("hwdownload");
                        addedGpuFmtFilter = true;
                    }
                }
                if (HlsService.shouldWriteSoftwarePixFmt(addedGpuFmtFilter, hwFramesOnDevice)) {
                    command.add("-pix_fmt"); command.add("nv12");
                }
            }
            if (qualityHeight > 0 && !vaapiUpload) {
                String scaleFilter = buildScaleFilter(hardwareDecoder, videoEncoder, qualityHeight, video.resolution);
                if (scaleFilter != null) {
                    command.add("-vf"); command.add(scaleFilter);
                }
            }
        } else {
            command.add("-c:v"); command.add("copy");
        }

        boolean transcodeAudio = needsVideoTranscode || gapEffectiveAudio >= 0 || !canCopyAudio;
        if (transcodeAudio) {
            // Intentional stereo downmix — matches the streaming pipeline for
            // universal web <video> playback (see streamViaFFmpeg -ac 2 comment).
            command.addAll(List.of("-c:a", "aac", "-b:a", "192k", "-ac", "2"));
        } else {
            command.add("-c:a"); command.add("copy");
            if (video.audioCodec != null && video.audioCodec.equalsIgnoreCase("aac")) {
                command.add("-bsf:a"); command.add("aac_adtstoasc");
            }
        }

        command.add("-sn");
        command.add("-t"); command.add(String.format(Locale.ROOT, "%.3f", gapDurationSeconds));
        command.add("-output_ts_offset"); command.add(String.format(Locale.ROOT, "%.3f", gapStartSeconds));
        command.add("-f"); command.add("mp4");
        // delay_moov not empty_moov — see mainline remux command for rationale
        // (Firefox H264ChangeMonitor rejects stale-avcC first samples on seek).
        command.add("-movflags"); command.add("frag_keyframe+delay_moov+default_base_moof");
        command.add("-g"); command.add("48");
        command.add("-avoid_negative_ts"); command.add("make_zero");
        command.add("-ignore_unknown");
        command.add("-max_muxing_queue_size"); command.add("1024");
        command.add("-y");
        command.add(tempFile.toAbsolutePath().toString());

        // Must tone-map exactly like the main stream or the gap would look different.
        command = new ArrayList<>(hdrToneMapService.toneMapIfNeeded(command, videoFile.getAbsolutePath(),
                useHardware && needsVideoTranscode ? hardwareDecoder : null, videoEncoder,
                video.resolution, qualityHeight, true));

        LOG.info("[GAP] videoId={} start={}s duration={}s hw={} decoder={} encoder={} audio={}",
                video.id, gapStartSeconds, gapDurationSeconds, useHardware, hardwareDecoder,
                videoEncoder, transcodeAudio ? "aac" : "copy");
        LOG.info("Gap FFmpeg command: {}", String.join(" ", command));
        return command;
    }

    /** Legacy gap decision (no resolved output codec available): transcode when
     *  the source codec is not web-compatible or a real downscale is requested.
     *  Callers with a resolved codec (the normal path) pass it explicitly. */
    private boolean gapNeedsVideoTranscode(Video video, int qualityHeight) {
        boolean codecNeedsTranscode = !isWebCompatibleVideoCodec(video.videoCodec);
        int sourceHeight = parseSourceHeight(video.resolution);
        return codecNeedsTranscode
                || (qualityHeight > 0 && sourceHeight > 0 && qualityHeight < sourceHeight);
    }

    private static boolean isWebCompatibleVideoCodec(String codec) {
        if (codec == null) {
            return false;
        }
        String c = codec.toLowerCase(Locale.ROOT);
        return c.contains("h264") || c.contains("avc");
    }

    /** Runs one gap ffmpeg process to completion on the gapExecutor thread.
     *  Kills it if no stderr output arrives for TRANSCODE_STALL_TTL_MS. */
    private Path runGapProcess(List<String> command, Path tempFile, File videoFile, double gapStartSeconds) {
        final StringBuilder errorOutput = new StringBuilder();
        final java.util.concurrent.atomic.AtomicLong lastProgressNs = new java.util.concurrent.atomic.AtomicLong(System.nanoTime());
        String processKey = tempFile.getFileName().toString() + "-" + System.nanoTime();
        Process process = null;
        try {
            ProcessBuilder pb = new ProcessBuilder(command);
            process = pb.start();
            final Process running = process;
            activeGapProcesses.put(processKey, running);

            Thread errorLogger = new Thread(() -> {
                try (Scanner sc = new Scanner(running.getErrorStream())) {
                    while (sc.hasNextLine()) {
                        String line = sc.nextLine();
                        errorOutput.append(line).append("\n");
                        lastProgressNs.set(System.nanoTime());
                        LOG.debug("Gap FFmpeg: {}", line);
                    }
                } catch (Exception e) {
                    LOG.warn("Error reading gap FFmpeg stderr for {}: {}", videoFile.getName(), e.getMessage());
                }
            });
            errorLogger.setDaemon(true);
            errorLogger.start();

            while (true) {
                boolean finished;
                try {
                    finished = process.waitFor(30, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    if (process != null && process.isAlive()) {
                        process.destroyForcibly();
                    }
                    Thread.currentThread().interrupt();
                    return null;
                }
                if (finished) {
                    break;
                }
                long idleMs = (System.nanoTime() - lastProgressNs.get()) / 1_000_000L;
                if (idleMs > TRANSCODE_STALL_TTL_MS) {
                    LOG.warn("Gap transcode for {} stalled (no output for {} ms), killing",
                            videoFile.getName(), TRANSCODE_STALL_TTL_MS);
                    process.destroyForcibly();
                    try {
                        process.waitFor(10, TimeUnit.SECONDS);
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    }
                    return null;
                }
            }
            int exitCode = process.exitValue();
            try {
                errorLogger.join(2000);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            if (exitCode == 0 && Files.exists(tempFile) && Files.size(tempFile) > 0) {
                LOG.info("Gap transcode complete: {} (start={}s)", tempFile.getFileName(), gapStartSeconds);
                return tempFile;
            }
            LOG.warn("Gap transcode for {} failed (exit {}): {}", videoFile.getName(), exitCode,
                    errorOutput.length() > 300 ? errorOutput.substring(0, 300) : errorOutput);
            try {
                Files.deleteIfExists(tempFile);
            } catch (IOException e) {
                LOG.warn("Could not delete failed gap temp {}: {}", tempFile, e.getMessage());
            }
            return null;
        } catch (IOException e) {
            LOG.warn("Failed to start gap transcode for {}: {}", videoFile.getName(), e.getMessage());
            if (process != null && process.isAlive()) {
                process.destroyForcibly();
            }
            try {
                Files.deleteIfExists(tempFile);
            } catch (IOException ex) {
                LOG.warn("Could not delete gap temp {} after launch failure: {}", tempFile, ex.getMessage());
            }
            return null;
        } finally {
            activeGapProcesses.remove(processKey);
        }
    }

    void onShutdown(@jakarta.enterprise.event.Observes io.quarkus.runtime.ShutdownEvent event) {
        activeGapProcesses.values().forEach(p -> {
            if (p.isAlive()) p.destroyForcibly();
        });
        activeGapProcesses.clear();
        gapExecutor.shutdownNow();
    }
}
