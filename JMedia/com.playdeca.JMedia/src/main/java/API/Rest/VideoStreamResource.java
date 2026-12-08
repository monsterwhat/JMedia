package API.Rest;

import Models.Video.Video;
import Services.ProgressivePlaybackRegistry;
import Services.SegmentCacheService;
import Services.SettingsService;
import Services.TranscodingService;
import Services.VideoConversionService;
import Services.VideoService;
import Utils.FragmentedMp4Seeker;
import Utils.IpResolutionUtils;
import io.vertx.core.http.HttpServerRequest;
import jakarta.inject.Inject;
import jakarta.ws.rs.DefaultValue;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.HeaderParam;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.Produces;
import jakarta.ws.rs.QueryParam;
import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.core.Context;
import jakarta.ws.rs.core.MediaType;
import jakarta.ws.rs.core.Response;
import jakarta.ws.rs.core.StreamingOutput;
import java.io.File;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

@Path("/api/video")

public class VideoStreamResource {

    private static final Logger LOG = LoggerFactory.getLogger(VideoStreamResource.class);
    private static final int DEFAULT_QUALITY_HEIGHT = 720;

    // Zombie writer recovery: a segment's writer that stays registered as active
    // but whose file stops growing for this long is hung or died without cleanup.
    // The stream kills it and restarts the transcode, which resume-appends.
    private static final long ZOMBIE_NO_GROWTH_MS = 20_000;
    // Delay before the zombie-restart transcode launches, letting the killed
    // writer's finally trim the partial tail before the resume path re-opens
    // the file for append.
    private static final long ZOMBIE_RESTART_SETTLE_MS = 750;
    // How long to keep waiting for a fragment after its writer has unregistered
    // (killed as a zombie, swept, or died) before giving up. Covers the
    // zombie-restart window: kill -> settle -> relaunch -> first write. Longer than
    // ZOMBIE_RESTART_SETTLE_MS so a legitimately restarting writer isn't abandoned;
    // much shorter than the 30s wait deadline so a truly dead writer fails fast.
    private static final long WRITER_GONE_GRACE_MS = 5_000;

    // A seek target this far (in seconds) PAST a growing segment's written frontier
    // is not worth waiting on the segment to reach: the encoder is too far behind
    // (common on slow-encoder servers — CPU/iGPU transcoding near real-time), so
    // waitForTimeCovered would burn its full timeout then fall through anyway.
    // Instead, skip the wait and start a fresh transcode at the seek point right
    // away (latest-seek-wins). Targets within this window are close enough that
    // waiting is the efficient path.
    private static final double FAR_SEEK_AHEAD_SECONDS = 15.0;

    /** How many times one response may relaunch a segment's writer before giving up. */
    private static final int MAX_WRITER_RELAUNCHES = 3;

    // How long a request waits for a segment's writer to register before answering
    // 503 + Retry-After. Registration happens after the transcode permit is granted
    // and ffmpeg has started (GPU probe included), so this covers the normal startup
    // path comfortably while failing fast when the only permit is still held by the
    // writer this seek superseded. waitForFile's own 90s deadline is far too long: a
    // <video> element turns the resulting late 500 into an unrecoverable media error.
    private static final long WRITER_REGISTRATION_DEADLINE_MS = 15_000L;

    // Suppress per-range-request spam: log hot-path stream events once per session.
    private static final long STREAM_SESSION_GAP_MS = 120_000;
    private static final int STREAM_LOG_MAX_ENTRIES = 4096;
    private static final Map<String, Long> STREAM_LAST_REQUEST = new ConcurrentHashMap<>();

    // Unreadable-file failure cache: videoId -> StreamFailure. Once ffprobe proves
    // a file has no readable video stream (e.g. a partial download missing its
    // moov atom), repeated stream requests short-circuit here instead of re-probing
    // metadata and spawning a doomed FFmpeg transcode for every retry.
    private static final long STREAM_FAILURE_TTL_MS = 5 * 60_000L;
    private static final Map<Long, StreamFailure> STREAM_FAILURES = new ConcurrentHashMap<>();

    // D4: shared restart-in-flight flags keyed by tempFile name, so concurrent streaming
    // requests for the same segment see each other's zombie-restart state. Without this,
    // a per-request AtomicBoolean lets thread B break early when thread A's zombie-kill
    // clears beingWritten — thread B never sees the restart in flight and truncates.
    private static final ConcurrentHashMap<String, java.util.concurrent.atomic.AtomicBoolean> RESTART_IN_FLIGHT = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<String, java.util.concurrent.atomic.AtomicInteger> RESTART_GENERATION = new ConcurrentHashMap<>();

    // Writer launches that have started but are not registered with TranscodingService
    // yet: registration happens only after the transcode permit is granted and ffmpeg
    // has started, so two requests that both check "no writer" in that window would
    // otherwise launch two writers into one segment. Interleaved moof/mdat boxes make
    // the stream undecodable (Firefox reports MediaError code 3 after a single frame).
    private static final ConcurrentHashMap<String, java.util.concurrent.atomic.AtomicInteger> LAUNCH_IN_FLIGHT = new ConcurrentHashMap<>();

    // Segment writer lock map: keyed by absolute path string so concurrent requests
    // for the same segment use the same lock even if Path object identity differs.
    private static final ConcurrentHashMap<String, Object> segmentLocks = new ConcurrentHashMap<>();

    private static String launchKey(java.nio.file.Path cacheFile) {
        return cacheFile.toAbsolutePath().normalize().toString();
    }

    /** True while a writer launch for this segment has started but not registered yet. */
    private static boolean launchInFlight(java.nio.file.Path cacheFile) {
        if (cacheFile == null) return false;
        java.util.concurrent.atomic.AtomicInteger count = LAUNCH_IN_FLIGHT.get(launchKey(cacheFile));
        return count != null && count.get() > 0;
    }

    /** A registered writer exists, or a launch for one is still starting up. */
    private boolean isWriterActive(java.nio.file.Path cacheFile) {
        return transcodingService.isCacheBeingWritten(cacheFile) || launchInFlight(cacheFile);
    }

    private static void markLaunchStarted(String key) {
        LAUNCH_IN_FLIGHT.computeIfAbsent(key, k -> new java.util.concurrent.atomic.AtomicInteger())
                .incrementAndGet();
    }

    private static void markLaunchFinished(String key) {
        LAUNCH_IN_FLIGHT.computeIfPresent(key,
                (k, count) -> count.decrementAndGet() <= 0 ? null : count);
    }

    /** A cached unreadable-file failure: expires, and is invalidated when the file changes. */
    private static final class StreamFailure {
        final long expiresAt;
        final long fileSize;
        final long fileMtime;

        StreamFailure(long expiresAt, long fileSize, long fileMtime) {
            this.expiresAt = expiresAt;
            this.fileSize = fileSize;
            this.fileMtime = fileMtime;
        }
    }

    /** True while a cached failure still applies to this exact file. */
    private boolean isStreamFailureCached(Long videoId, File videoFile) {
        StreamFailure failure = STREAM_FAILURES.get(videoId);
        if (failure == null) {
            return false;
        }
        if (System.currentTimeMillis() >= failure.expiresAt
                || failure.fileSize != videoFile.length()
                || failure.fileMtime != videoFile.lastModified()) {
            // Expired, or the file changed on disk (download completed) — re-evaluate.
            STREAM_FAILURES.remove(videoId);
            return false;
        }
        return true;
    }

    private void cacheStreamFailure(Long videoId, File videoFile) {
        STREAM_FAILURES.put(videoId, new StreamFailure(
                System.currentTimeMillis() + STREAM_FAILURE_TTL_MS,
                videoFile.length(), videoFile.lastModified()));
        if (STREAM_FAILURES.size() > STREAM_LOG_MAX_ENTRIES) {
            long cutoff = System.currentTimeMillis() - STREAM_FAILURE_TTL_MS;
            STREAM_FAILURES.entrySet().removeIf(e -> e.getValue().expiresAt < cutoff);
        }
    }

    @Inject
    TranscodingService transcodingService;

    @Inject
    Services.SegmentCacheService segmentCacheService;

    @Inject
    VideoService videoService;

    @Inject
    SettingsService settingsService;

    @Inject
    Services.VideoConversionService videoConversionService;

    @Inject
    Services.KeyframeIndexService keyframeIndexService;

    @Inject
    ProgressivePlaybackRegistry progressivePlaybackRegistry;

    @Inject
    HttpServerRequest vertxRequest;

    /** Client IP for the activity board; a resolution failure must never break streaming. */
    private String resolveClientIp(ContainerRequestContext requestContext) {
        try {
            return IpResolutionUtils.getClientIp(requestContext, vertxRequest);
        } catch (RuntimeException e) {
            LOG.debug("Could not resolve client IP for a video stream: {}", e.toString());
            return null;
        }
    }

    private String getMimeType(String filename) {
        if (filename == null) return "video/mp4";
        String lower = filename.toLowerCase(java.util.Locale.ROOT);
        if (lower.endsWith(".mp4")) return "video/mp4";
        if (lower.endsWith(".mkv")) return "video/x-matroska";
        if (lower.endsWith(".webm")) return "video/webm";
        if (lower.endsWith(".mov")) return "video/quicktime";
        if (lower.endsWith(".avi")) return "video/x-msvideo";
        if (lower.endsWith(".wmv")) return "video/x-ms-wmv";
        if (lower.endsWith(".flv")) return "video/x-flv";
        if (lower.endsWith(".m4v")) return "video/x-m4v";
        if (lower.endsWith(".ts")) return "video/mp2t";
        return "video/mp4";
    }

    /**
     * True for containers a browser can demux from a raw progressive response.
     * MKV, AVI, WMV and FLV must go through the remux/transcode path even when
     * the file happens to have its index at the front.
     */
    static boolean isDirectPlayableContainer(String filename) {
        if (filename == null) return false;
        String lower = filename.toLowerCase(java.util.Locale.ROOT);
        return lower.endsWith(".mp4") || lower.endsWith(".m4v") || lower.endsWith(".mov");
    }

    /**
     * MIME type for a raw progressive stream. The player URL always ends in
     * .mp4, and Chromium treats the legacy {@code video/x-m4v} and
     * {@code video/quicktime} names as H.264/AAC-only: serving HEVC or AV1
     * under them makes Chrome reject a file it can actually decode. MP4, M4V
     * and MOV are all ISO base media here, so they are all served as
     * {@code video/mp4}. The download endpoint keeps the original type.
     */
    static String getStreamMimeType(String filename) {
        if (filename == null) return "video/mp4";
        String lower = filename.toLowerCase(java.util.Locale.ROOT);
        if (lower.endsWith(".mp4") || lower.endsWith(".m4v") || lower.endsWith(".mov")) return "video/mp4";
        if (lower.endsWith(".webm")) return "video/webm";
        return "video/mp4";
    }

    private String streamSessionKey(Long videoId, double startSeconds, int audioTrackIndex, int qualityHeight) {
        return videoId + "|" + String.format(java.util.Locale.ROOT, "%.3f", startSeconds) + "|" + audioTrackIndex + "|" + qualityHeight;
    }

    private boolean shouldLogStreamStart(String sessionKey) {
        long now = System.currentTimeMillis();
        Long last = STREAM_LAST_REQUEST.put(sessionKey, now);
        boolean firstOrNewSession = last == null || now - last > STREAM_SESSION_GAP_MS;
        if (STREAM_LAST_REQUEST.size() > STREAM_LOG_MAX_ENTRIES) {
            long cutoff = now - 30 * 60_000L;
            STREAM_LAST_REQUEST.entrySet().removeIf(e -> e.getValue() < cutoff);
        }
        return firstOrNewSession;
    }

    /**
     * True when this request is answered with the raw file (Range requests,
     * ?start= ignored) instead of a remux/transcode that starts at ?start=.
     * Shared by streamVideo and streamMode so the two can never disagree.
     *
     * <p>A raw file serve cannot transcode the audio track, so it is only taken
     * when the client can decode the container's audio too (e.g. AC-3/E-AC-3 on
     * machines without the OS Dolby codec), and when no specific audio track or
     * quality is requested.
     */
    private boolean servesRawFile(Models.Video.Video video, File videoFile, String userAgent,
                                  boolean isFastStart, boolean transcodeNeeded, int qualityHeight,
                                  int audioTrackIndex, String audioCodecsParam) {
        if (qualityHeight > 0 || !isFastStart || transcodeNeeded || audioTrackIndex >= 0) {
            return false;
        }
        if (!isDirectPlayableContainer(videoFile != null ? videoFile.getName() : null)) {
            return false;
        }
        if (parseSourceHeight(video.resolution) <= 0) {
            return false;
        }
        return transcodingService.canCopyAudioForClient(video, userAgent, audioCodecsParam);
    }

    /**
     * How /stream/{id}.mp4 would answer these parameters, without streaming:
     * {@code {"mode":"direct"}} for the raw file, {@code {"mode":"stream"}} for
     * a remux/transcode. The player seeks a raw file itself (the browser fetches
     * the bytes by Range) and every other stream through a ?start= reload; it
     * cannot read the response headers of its own media element, so it asks here.
     */
    @GET
    @Path("/stream/{videoId:[0-9]+}/mode")
    @Produces(MediaType.APPLICATION_JSON)
    public Response streamMode(@PathParam("videoId") Long videoId,
                               @HeaderParam("User-Agent") String userAgent,
                               @QueryParam("audioTrack") @DefaultValue("-1") int audioTrackIndex,
                               @QueryParam("quality") @DefaultValue("0") int qualityHeight,
                               @QueryParam("nativeHevc") String nativeHevcParam,
                               @QueryParam("nativeAv1") String nativeAv1Param,
                               @QueryParam("forceTranscode") String forceTranscodeParam,
                               @QueryParam("codecs") String codecsParam,
                               @QueryParam("audioCodecs") String audioCodecsParam) {
        if (videoId == null || videoId <= 0) {
            return Response.status(Response.Status.BAD_REQUEST).build();
        }
        Models.Video.Video video = Models.Video.Video.findById(videoId);
        if (video == null || video.path == null) {
            return Response.status(Response.Status.NOT_FOUND).build();
        }
        String videoLibraryPath = settingsService.getOrCreateSettings().getVideoLibraryPath();
        java.nio.file.Path basePath = java.nio.file.Paths.get(video.path);
        java.nio.file.Path filePath = basePath.isAbsolute() || videoLibraryPath == null
                ? basePath : java.nio.file.Paths.get(videoLibraryPath, video.path);
        File videoFile = filePath.toFile();
        if (!videoFile.isFile() || video.videoCodec == null) {
            return Response.ok("{\"mode\":\"stream\"}").build();
        }
        java.util.Set<String> clientCodecs = new java.util.LinkedHashSet<>(
                TranscodingService.parseClientCodecs(codecsParam));
        if (isTruthy(nativeHevcParam)) clientCodecs.add(TranscodingService.CODEC_HEVC);
        if (isTruthy(nativeAv1Param)) clientCodecs.add("av1");
        boolean isFastStart = !videoFile.getName().toLowerCase().endsWith(".mkv") && hasFastStart(videoFile);
        String outputCodec = transcodingService.resolveOutputCodec(
                video, userAgent, clientCodecs, qualityHeight, isTruthy(forceTranscodeParam));
        boolean transcodeNeeded = !TranscodingService.CODEC_COPY.equals(outputCodec);
        boolean raw = servesRawFile(video, videoFile, userAgent, isFastStart, transcodeNeeded, qualityHeight,
                audioTrackIndex, audioCodecsParam);
        return Response.ok(raw ? "{\"mode\":\"direct\"}" : "{\"mode\":\"stream\"}").build();
    }

    @GET
    @Path("/stream/{videoId:[0-9]+}.mp4")
    public Response streamVideo(@PathParam("videoId") Long videoId, 
                               @HeaderParam("Range") String rangeHeader,
                               @HeaderParam("User-Agent") String userAgent,
                               @QueryParam("start") @DefaultValue("0") double requestedStart,
                               @QueryParam("audioTrack") @DefaultValue("-1") int audioTrackIndex,
                               @QueryParam("quality") @DefaultValue("0") int qualityHeight,
                                @QueryParam("trace") String traceId,
                                @QueryParam("profileId") Long profileId,
                                @QueryParam("nativeHevc") String nativeHevcParam,
                                @QueryParam("nativeAv1") String nativeAv1Param,
                                @QueryParam("forceTranscode") String forceTranscodeParam,
                                @QueryParam("codecs") String codecsParam,
                                @QueryParam("audioCodecs") String audioCodecsParam,
                                @Context ContainerRequestContext requestContext) {
        if (videoId == null || videoId <= 0) {
            return Response.status(Response.Status.BAD_REQUEST).entity("Invalid video ID").build();
        }
        // The web player has historically sent ?forceTranscode=1 / ?nativeHevc=1.
        // JAX-RS binds "1" to a boolean as false (Boolean.valueOf), so accept the
        // numeric and textual truthy forms explicitly.
        boolean nativeHevc = isTruthy(nativeHevcParam);
        boolean nativeAv1 = isTruthy(nativeAv1Param);
        boolean forceTranscode = isTruthy(forceTranscodeParam);

        // Complete a conversion finalize deferred while the video was streaming
        // — must run BEFORE findById so the path resolves to the converted file.
        videoConversionService.finalizePendingIfIdle(videoId);

        Models.Video.Video video = Models.Video.Video.findById(videoId);
        if (video == null) {
            return Response.status(Response.Status.NOT_FOUND).build();
        }

        String videoLibraryPath = settingsService.getOrCreateSettings().getVideoLibraryPath();
        if (videoLibraryPath == null || videoLibraryPath.isBlank()) {
            LOG.error("Video library path is not configured.");
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR).entity("Video library path not configured.").build();
        }

        java.nio.file.Path baseFilePath = java.nio.file.Paths.get(video.path);
        final java.nio.file.Path filePath = baseFilePath.isAbsolute()
                ? baseFilePath : java.nio.file.Paths.get(videoLibraryPath, video.path);

        File videoFile = filePath.toFile();

        if (!videoFile.exists() || !videoFile.isFile()) {
            LOG.warn("Video file not found: {}", filePath);
            return Response.status(Response.Status.NOT_FOUND).build();
        }

        // Fast-fail: a previous request proved this file unreadable (e.g. a partial
        // download missing its moov atom). Short-circuit repeated identical requests
        // instead of re-probing and spawning a doomed FFmpeg transcode each time.
        if (isStreamFailureCached(videoId, videoFile)) {
            LOG.warn("[STREAM] videoId={} file={} short-circuited (cached unreadable-file failure)", videoId, videoFile.getName());
            return Response.status(422)
                    .entity("Video file is unreadable or still downloading").build();
        }

        String filename = videoFile.getName().toLowerCase();
        boolean isMKV = filename.endsWith(".mkv");

        // A copy-mode stream cannot cut mid-GOP: asking ffmpeg for N starts it at the
        // previous keyframe K and the normalised output then begins at content K.
        // Snap the request to that keyframe here so the media, the segment cache key
        // and the subtitle shift (SubtitleAPI uses the same service) all agree.
        final double startSeconds = keyframeIndexService.snapToKeyframe(filePath, requestedStart);

        if (traceId != null && !traceId.isBlank()) LOG.info("[trace:{}] streamVideo called: videoId={} start={}s audioTrack={} quality={} range={} isMKV={}", traceId, videoId, startSeconds, audioTrackIndex, qualityHeight, rangeHeader != null ? rangeHeader.substring(0, Math.min(50, rangeHeader.length())) : "none", isMKV);

        // Ensure we have metadata to make an informed transcoding decision
        if (video.videoCodec == null || video.audioCodec == null) {
            videoService.probeVideoMetadata(video);
        }

        // The file exists but ffprobe found no video stream — unreadable/corrupt
        // file (e.g. a partial *.tmp.mp4 download with no moov atom). Fail fast and
        // cache the failure so the retry storm short-circuits at the top instead of
        // forcing a transcode of an undecodable input.
        if (video.videoCodec == null) {
            cacheStreamFailure(videoId, videoFile);
            LOG.warn("[STREAM] videoId={} file={} has no readable video stream (unreadable/partial file); returning 422", videoId, videoFile.getName());
            return Response.status(422)
                    .entity("Video file is unreadable or still downloading").build();
        }

        // Device capabilities: the modern client probes MSE and sends ?codecs=hevc,av1.
        // Legacy clients only send ?nativeHevc=1 / ?nativeAv1=1, so fold those flags
        // into the same set — one capability model for the whole stream path.
        java.util.Set<String> clientCodecs = new java.util.LinkedHashSet<>(
                TranscodingService.parseClientCodecs(codecsParam));
        if (nativeHevc) {
            clientCodecs.add(TranscodingService.CODEC_HEVC);
        }
        if (nativeAv1) {
            clientCodecs.add("av1");
        }

        // Default quality cap: when no explicit quality is requested, limit to
        // 720p maximum.  Higher resolutions are only used when the user
        // explicitly selects them from the quality menu.
        boolean isFastStart = !isMKV && hasFastStart(videoFile);
        // The output codec is the single source of truth for "transcode or not":
        // it folds in codec playability, the client's proven capabilities, the
        // quality downscale and the forceTranscode escalation. Everything below
        // (cache key, ETag, encoder) is derived from it, so the segment a client
        // reads is always the one its device can actually decode.
        String outputCodec = transcodingService.resolveOutputCodec(
                video, userAgent, clientCodecs, qualityHeight, forceTranscode);
        boolean transcodeNeeded = !TranscodingService.CODEC_COPY.equals(outputCodec);
        if (forceTranscode) {
            LOG.info("[STREAM] videoId={} forcing transcode (client escalation after playback failure)", videoId);
        }
        // Identity for the activity board: the player sends its profile id, the
        // socket keys the row. Only used for diagnostics, never for access control.
        String clientIp = resolveClientIp(requestContext);

        if (qualityHeight <= 0) {
            int sourceHeight = parseSourceHeight(video.resolution);
            if (servesRawFile(video, videoFile, userAgent, isFastStart, transcodeNeeded, qualityHeight,
                    audioTrackIndex, audioCodecsParam)) {
                // Faststart + natively playable codec → serve directly at source
                // resolution. No re-encoding to downscale is CPU-intensive and
                // counterproductive: transcoded H.264 at 720p often uses more
                // bandwidth than source HEVC at 1080p. BUT only when no specific
                // audio track is requested — streamDirectFile serves the raw file
                // and would play the file's default audio stream regardless of
                // ?audioTrack=.
                if (shouldLogStreamStart(streamSessionKey(videoId, startSeconds, audioTrackIndex, qualityHeight))) {
                    LOG.info("[STREAM] videoId={} file={} codec={}/{} path=direct-faststart res={}",
                        videoId, videoFile.getName(), video.videoCodec, video.audioCodec, video.resolution);
                }
                String directPlaybackKey = progressivePlaybackRegistry.begin(
                        profileId, videoId, TranscodingService.CODEC_COPY, sourceHeight, userAgent, clientIp);
                return streamDirectFile(videoFile, rangeHeader, traceId, directPlaybackKey);
            }
            // Never downscale: serve at the source resolution whether the codec is
            // natively supported (remux/-c copy) or needs a web-compatible transcode.
            // A lower quality is only used when the client explicitly requests one.
            if (sourceHeight > 0) {
                qualityHeight = sourceHeight;
            } else {
                // Resolution unknown — fall back to the default cap.
                qualityHeight = DEFAULT_QUALITY_HEIGHT;
            }
            // Re-resolve with the final quality (a downscale forces a transcode).
            outputCodec = transcodingService.resolveOutputCodec(
                    video, userAgent, clientCodecs, qualityHeight, forceTranscode);
            transcodeNeeded = !TranscodingService.CODEC_COPY.equals(outputCodec);
        }

        if (shouldLogStreamStart(streamSessionKey(videoId, startSeconds, audioTrackIndex, qualityHeight))) {
            LOG.info("[STREAM] videoId={} file={} codec={}/{} path=fragmented-mp4 isMKV={} transcodeNeeded={} outputCodec={} quality={}",
                videoId, videoFile.getName(), video.videoCodec, video.audioCodec, isMKV,
                transcodeNeeded, outputCodec, qualityHeight);
        }
        // Latest-seek-wins: a drag-seek abandons the previous ?start= stream, but its
        // FFmpeg process can keep running until it exits, holding a transcode permit.
        // Kill superseded transcodes for this video so the new request never queues
        // behind a stale process (permits exhausted during rapid seeks).
        transcodingService.releaseStaleTranscodesForVideo(videoId, startSeconds, audioTrackIndex, qualityHeight, filePath, outputCodec);
        String playbackKey = progressivePlaybackRegistry.begin(
                profileId, videoId, outputCodec, qualityHeight, userAgent, clientIp);
        return streamRemuxedMKV(video, videoFile, startSeconds, userAgent, rangeHeader, audioTrackIndex, qualityHeight, traceId, outputCodec, audioCodecsParam, playbackKey);
    }

    private Response streamRemuxedMKV(Models.Video.Video video, File videoFile, double startSeconds, String userAgent, String rangeHeader, int audioTrackIndex, int qualityHeight, String traceId, String outputCodec, String audioCodecsParam, String playbackKey) {
        final Long videoId = video.id;
        if (traceId != null && !traceId.isBlank()) LOG.info("[trace:{}] streamRemuxedMKV: videoId={} start={}s", traceId, videoId, startSeconds);

        // Pre-compute a stable estimated final size so that EVERY Content-Range response
        // reports the same total. Safari (and other clients) reject the stream if the total
        // changes between the probe (bytes=0-1) and subsequent range requests. Since we use
        // -c:v copy (video is bit-identical), the output size ≈ source size. 10% headroom
        // covers the audio re-encode (src audio → AAC 192k, often smaller than DTS/FLAC).
        final long estimatedFinalSize = (long)(videoFile.length() * 1.10);

        // iOS Safari sends a bytes=0-0 or bytes=0-1 probe to validate range support and
        // discover the total file size before it requests the real init segment.  Respond
        // immediately with an empty 206 so Safari never tries to parse partial MP4 data.
        // The empty body is intentional: the transcode hasn't produced usable fMP4 bytes
        // yet, but the 206 + Content-Range headers confirm that ranges are supported and
        // reveal the (estimated) total size.  Safari then follows up with a proper range
        // request (e.g. bytes 0-65535) by which time the transcode will have data ready.
        //
        // Match the EXACT probe only. A startsWith("bytes=0-1") check also matched real
        // requests such as "bytes=0-131071" and answered them with Content-Length: 0,
        // which left Chrome with no init segment (black player, "preparing video").
        // The empty-206 probe response is for iOS Safari ONLY. Chromium's media
        // stack also opens with Range: bytes=0-1; answering that with an empty
        // body leaves Chrome with no init segment (readyState 0, "preparing
        // your video" forever). Non-Safari clients must receive the real bytes.
        boolean tinyRangeProbe = rangeHeader != null
                && rangeHeader.trim().matches("(?i)bytes=0-[01]")
                && transcodingService.isIOSClient(userAgent);
        if (tinyRangeProbe) {
            // Safari rejects changing totals: probe reports the same total + ETag the follow-up
            // range request will use — the segment's byte-relative total when one covers the seek.
            Services.SegmentCacheService.SegmentCoverage probeCoverage = segmentCacheService
                    .findCoveringSegment(videoId, startSeconds, audioTrackIndex, qualityHeight, videoFile.toPath(), outputCodec);
            long probeTotal = estimatedFinalSize;
            String etag = Integer.toHexString((video.id + "|" + String.format(java.util.Locale.ROOT, "%.3f", startSeconds) + "|" + audioTrackIndex + "|" + qualityHeight + "|" + outputCodec).hashCode());
            if (probeCoverage != null) {
                etag = Integer.toHexString((probeCoverage.file.getFileName().toString() + "|" + String.format(java.util.Locale.ROOT, "%.3f", probeCoverage.startSeconds)).hashCode());
                // Same effective-offset rule as the serve path: a segment whose head is
                // at the seek point is served from byte 0, so the probe total must match
                // (Safari rejects changing totals between the probe and the range request).
                Long effectiveOffset = probeCoverage.byteOffset;
                if (effectiveOffset != null && startSeconds - probeCoverage.startSeconds < 0.5) {
                    effectiveOffset = 0L;
                }
                if (effectiveOffset != null) {
                    try {
                        // Match the serve path: mid-segment serves prefix the init segment, so the
                        // probe total must include it too (Safari rejects changing totals).
                        long probeInit = 0;
                        if (effectiveOffset > 0) {
                            probeInit = FragmentedMp4Seeker.firstFragmentOffset(probeCoverage.file);
                            if (probeInit > effectiveOffset) probeInit = effectiveOffset;
                        }
                        probeTotal = Math.max(1L, probeInit + (java.nio.file.Files.size(probeCoverage.file) - effectiveOffset));
                    } catch (IOException e) {
                        LOG.debug("Failed to size segment {} for Safari probe: {}", probeCoverage.file, e.getMessage());
                    }
                }
            }
            LOG.info("[trace:{}] iOS Safari bytes=0-1 probe for videoId={}, returning empty 206 (total={})", traceId != null ? traceId : "-", videoId, probeTotal);
            return Response.status(Response.Status.PARTIAL_CONTENT)
                    .header("Content-Type", "video/mp4")
                    .header("Content-Range", "bytes 0-1/" + probeTotal)
                    .header("Content-Length", "0")
                    .header("Accept-Ranges", "bytes")
                    .header("ETag", etag)
                    .header("Cache-Control", "no-cache")
                    .build();
        }

        // Segment-aware coverage lookup: if a segment chain covers the requested time, serve from
        // the segment at the byte offset of the fragment containing the seek point. findCoveringSegment
        // also purges stale chains internally (source-file change detected via sidecar identity).
        java.nio.file.Path sourcePath = videoFile.toPath();
        Services.SegmentCacheService.SegmentCoverage coverage = segmentCacheService
                .findCoveringSegment(videoId, startSeconds, audioTrackIndex, qualityHeight, sourcePath, outputCodec);
        if (coverage != null) {
            Long off = coverage.byteOffset;
            if (off == null && startSeconds - coverage.startSeconds < 0.5) {
                // Request starts exactly at the segment head, so the first fragment is
                // already on disk. Skip the "wait for coverage" path below: on a growing
                // segment it burns its 10 s timeout (and measured ~22 s to first byte),
                // which is long enough for Chrome to give up before any data arrives.
                off = 0L;
            }
            if (off == null) {
                // Target lies beyond the segment's written end (still growing): wait for the
                // fragment containing the seek point, then re-probe. But if the target is FAR
                // past the segment's written frontier, the encoder is too far behind to catch
                // up within the wait timeout (common on slow-encoder servers — CPU/iGPU near
                // real-time). Waiting would burn the full 10s then fall through anyway, which
                // reads as "skip forward doesn't work". Skip the wait and start a fresh
                // transcode at the seek point immediately (latest-seek-wins).
                boolean waitForGrow = false;
                double writtenFrontier = coverage.startSeconds;
                try {
                    writtenFrontier = coverage.startSeconds + FragmentedMp4Seeker.endTimeSeconds(coverage.file);
                    waitForGrow = startSeconds - writtenFrontier <= FAR_SEEK_AHEAD_SECONDS;
                } catch (IOException e) {
                    LOG.debug("Failed to read written frontier of segment {}: {}", coverage.file, e.getMessage());
                    waitForGrow = false;
                }
                if (waitForGrow && segmentCacheService.waitForTimeCovered(coverage.file, startSeconds, 10_000L)) {
                    try {
                        // Segments are 0-based relative; convert the video-absolute target.
                        double relTarget = Math.max(0.0, startSeconds - coverage.startSeconds);
                        off = FragmentedMp4Seeker.byteOffsetForTime(coverage.file, relTarget);
                    } catch (IOException e) {
                        LOG.warn("Failed to re-probe segment {} for time {}s: {}", coverage.file, startSeconds, e.getMessage());
                        off = null;
                    }
                } else {
                    if (waitForGrow) {
                        LOG.info("Segment {} did not cover time {}s within timeout; falling back to direct transcode",
                                 coverage.file.getFileName(), startSeconds);
                    } else {
                        LOG.info("Segment {} far behind seek target {}s (written frontier {}s); starting fresh transcode",
                                 coverage.file.getFileName(), startSeconds,
                                 String.format(java.util.Locale.ROOT, "%.1f", writtenFrontier));
                    }
                }
            }
            if (off != null) {
                // Serve from byte 0 when the seek target sits at the segment's head: the
                // transcode created this segment from byte 0 (moov + fragments), so the
                // browser-visible total equals the file size — the same coordinate view
                // the initial raw-path response used. Only mid-segment seeks need the
                // fragment offset (baseOffset > 0). Segments carry a 0-based relative
                // timeline (tfdt starts at 0), so lookups convert to relative first.
                if (startSeconds - coverage.startSeconds < 0.5) {
                    off = 0L;
                }
                if (shouldLogStreamStart(streamSessionKey(videoId, startSeconds, audioTrackIndex, qualityHeight) + "|segment")) {
                    LOG.info("Serving from segment {} (start={}s, baseOffset={}) for video {} (start={}s)",
                             coverage.file.getFileName(), coverage.startSeconds, off, videoId, startSeconds);
                }
                // Touch the segment mtime so the LRU tier keeps it fresh.
                try {
                    java.nio.file.Files.setLastModifiedTime(coverage.file, java.nio.file.attribute.FileTime.fromMillis(System.currentTimeMillis()));
                } catch (IOException e) {
                    LOG.debug("Failed to refresh mtime of segment {}: {}", coverage.file, e.getMessage());
                }
                // A "growing" sidecar reports coverage for any time, including past the
                // bytes actually written. If its writer is dead (superseded seek, zombie
                // sweep), serving it here walks the client to that prefix and the response
                // ends there. Relaunch first so the resume-append keeps it growing.
                if (coverage.isGrowing()) {
                    ensureSegmentWriter(video, videoFile, coverage.file, coverage.startSeconds,
                            userAgent, audioTrackIndex, qualityHeight, outputCodec, audioCodecsParam,
                            "range request hit a growing segment");
                }
                // The element timeline is the SEGMENT's, not the request's: a segment that
                // started at 5.406s puts content C at element time C-5.406, and the browser
                // starts at the fragment's tfdt (measured: start_time 1579.6 for a seek to
                // 1591.9). X-Stream-Origin tells the player the content time of element 0
                // so its clock and subtitle offset use the real origin.
                return streamFromSegment(video, videoFile, coverage.file, startSeconds, rangeHeader, audioTrackIndex, qualityHeight, traceId, userAgent, estimatedFinalSize, off, coverage.startSeconds, true, outputCodec, audioCodecsParam, playbackKey);
            }
        }

        // Temporary path: instead of blocking with 409 CONVERTING and forcing an
        // in-place conversion of the source file, serve the stream on-the-fly.
        // TranscodingService performs the codec conversion (video → target codec,
        // audio → AAC) live and caches the result in the temp dir; the original
        // MKV/MP4 source file is never modified.
        if (!TranscodingService.CODEC_COPY.equals(outputCodec)) {
            LOG.info("[STREAM] videoId={} codec not playable by this client — serving on-the-fly transcode to {} (source file untouched)", videoId, outputCodec);
        }

        if (traceId != null && !traceId.isBlank()) LOG.info("[trace:{}] Falling back to direct remux for video {}", traceId, videoId);
        LOG.debug("Fallback direct remux stream for video {} (start={}s, audio={})",
                  videoId, startSeconds, audioTrackIndex >= 0 ? audioTrackIndex : "default");
        return streamRemuxedMKVDirect(video, videoFile, startSeconds, userAgent, audioTrackIndex, qualityHeight, traceId, rangeHeader, outputCodec, audioCodecsParam, playbackKey);
    }

    private Response streamRemuxedMKVDirect(Models.Video.Video video, File videoFile, double startSeconds, String userAgent, int audioTrackIndex, int qualityHeight, String traceId, String rangeHeader, String outputCodec, String audioCodecsParam, String playbackKey) {
        final Long videoId = video.id;
        if (traceId != null && !traceId.isBlank()) LOG.info("[trace:{}] streamRemuxedMKVDirect: videoId={} start={}s", traceId, videoId, startSeconds);
        // Create (or reuse) the growing segment file + sidecar; the transcode writes into it.
        java.nio.file.Path cacheFile = segmentCacheService.startSegment(videoId, startSeconds, audioTrackIndex, qualityHeight, videoFile.toPath(), outputCodec);
        if (cacheFile == null) {
            LOG.error("Failed to create segment for video {} at {}s", videoId, startSeconds);
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR).build();
        }

        // The transcode runs in the background writing ONLY to the segment file. The browser
        // is served from that file via streamFromSegment (write-ahead wait + 206/Content-Range),
        // the same path every subsequent range request uses. Firefox's MoofParser cannot decode
        // a raw growing pipe (empty_moov + default_base_moof, no write-ahead): a moof is read
        // before its mdat has been written, so sample ranges are garbage -> "Invalid H264 content".
        // Chrome tolerates the raw pipe; Firefox does not, so the first request must not stream it.
        final long estimatedFinalSize = (long) (videoFile.length() * 1.10);
        // Prevent dual-writer race: two concurrent requests for the same ?start= would both
        // launch FFmpeg writers into the same cache file, interleaving moof+mdat and corrupting
        // output. Skip the launch when a writer is already active for this exact cache file.
        Object lock = segmentLocks.computeIfAbsent(
                cacheFile.toAbsolutePath().normalize().toString(), k -> new Object());
        synchronized (lock) {
            if (!isWriterActive(cacheFile)) {
                launchSegmentWriter("direct-transcode-" + videoId, null, null,
                        video, videoFile, startSeconds, userAgent, audioTrackIndex, qualityHeight, cacheFile, outputCodec, audioCodecsParam);
            }
        }

        return streamFromSegment(video, videoFile, cacheFile, startSeconds, rangeHeader, audioTrackIndex, qualityHeight, traceId, userAgent, estimatedFinalSize, 0L, startSeconds, false, outputCodec, audioCodecsParam, playbackKey);
    }

    /**
     * Content time (seconds) of element time 0 for a range response. At a segment head it
     * is the segment start; for a mid-segment serve it is the decode time of the fragment
     * the response begins at (segments carry a 0-based timeline, so add the segment start).
     * Falls back to the requested position when the fragment cannot be parsed.
     */
    private double resolveOriginSeconds(java.nio.file.Path segmentFile, double startSeconds,
                                        double segmentStart, long baseOffset) {
        if (baseOffset <= 0) {
            return segmentStart;
        }
        try {
            double rel = Utils.FragmentedMp4Seeker.fragmentTimeAt(segmentFile, baseOffset);
            if (rel >= 0) {
                return segmentStart + rel;
            }
        } catch (IOException e) {
            LOG.debug("Could not resolve fragment time at offset {} in {}: {}",
                    baseOffset, segmentFile.getFileName(), e.getMessage());
        }
        return startSeconds;
    }

    private Response streamFromSegment(Models.Video.Video video, File videoFile, java.nio.file.Path tempFile, double startSeconds,
                                       String rangeHeader, int audioTrackIndex, int qualityHeight, String traceId, String userAgent,
                                       long estimatedFinalSize, long baseOffset, double segmentStart, boolean isSegment,
                                       String outputCodec, String audioCodecsParam, String playbackKey) {
        final Long videoId = video.id;
        if (traceId != null && !traceId.isBlank()) LOG.info("[trace:{}] streamFromSegment: videoId={} start={}s segmentStart={}s baseOffset={} range={}", traceId, videoId, startSeconds, segmentStart, baseOffset, rangeHeader != null ? rangeHeader.substring(0, Math.min(50, rangeHeader.length())) : "none");

        // Register as a reader immediately, before any wait: the segment's writer
        // transcode must never be killed (disconnect handler / supersede guard) while
        // this request is in flight, even during the waitForFile window. Released on
        // every exit path below, and by the StreamingOutput's finally for the normal
        // stream (the async body outlives this method call).
        segmentCacheService.acquireReader(tempFile);

        // Fast-fail: if the segment's writer transcode has failed, return 503 instead of waiting 90s.
        // Also delete the dead segment's partial file so the client's retry falls through to a fresh
        // transcode (which clears the failed flag) instead of 503-ing again.
        if (transcodingService.isTranscodeFailed(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec)) {
            LOG.warn("Transcode for segment {} already failed for video {} (segmentStart={}s, audio={}, quality={}, codec={}), returning 503",
                     tempFile.getFileName(), videoId, segmentStart, audioTrackIndex, qualityHeight, outputCodec);
            transcodingService.releaseTranscode(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec);
            transcodingService.deleteCacheFile(tempFile);
            segmentCacheService.releaseReader(tempFile);
            return Response.status(Response.Status.SERVICE_UNAVAILABLE).build();
        }

        long fileLength;
        // A fresh far-seek segment exists (startSegment created it) before its writer
        // does: registration only happens after the transcode permit is granted and
        // ffmpeg has started. If the writer this seek superseded still holds the only
        // permit, nobody will ever write this file and waitForFile below spins its
        // full 90s deadline into a bare 500. Relaunch now when no writer is active,
        // then fail fast (503 + Retry-After) instead of blocking for 90s, so the
        // player can retry - by then the abandoned reader is gone and the retry's
        // supersede pass frees the permit.
        if (!transcodingService.isCacheFileComplete(tempFile)
                && !transcodingService.isCacheBeingWritten(tempFile)) {
            // A fresh segment legitimately has no registered writer for a few seconds:
            // the transcode thread registers only after the permit and ffmpeg startup.
            // Wait for that BEFORE relaunching - relaunching immediately launched a
            // second ffmpeg for the same segment while the first was still starting,
            // and two writers into one file produce a stream the browser cannot parse.
            long writerDeadline = System.currentTimeMillis() + WRITER_REGISTRATION_DEADLINE_MS;
            while (!transcodingService.isCacheBeingWritten(tempFile)
                    && !transcodingService.isCacheFileComplete(tempFile)
                    && System.currentTimeMillis() < writerDeadline) {
                try {
                    Thread.sleep(100);
                } catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                    break;
                }
            }
            if (!transcodingService.isCacheBeingWritten(tempFile)
                    && !transcodingService.isCacheFileComplete(tempFile)) {
                // Do NOT relaunch here. The original launch may simply still be queued
                // behind the transcode-permit semaphore (it registers only after
                // ffmpeg starts), and a second writer into the same segment produces
                // a stream the browser cannot parse. Fail fast instead; the client's
                // retry lands after the queued launch has registered or after the
                // superseded writer released its permit.
                long currentSize = 0;
                try {
                    currentSize = Files.size(tempFile);
                } catch (IOException ioe) {
                    LOG.debug("Could not read size of unwritten segment {}: {}", tempFile.getFileName(), ioe.getMessage());
                }
                LOG.warn("No transcode writer for segment {} of video {} after {}ms - returning 503 so the client retries",
                        tempFile.getFileName(), videoId, WRITER_REGISTRATION_DEADLINE_MS);
                segmentCacheService.releaseReader(tempFile);
                return Response.status(Response.Status.SERVICE_UNAVAILABLE)
                        .header("Retry-After", "1")
                        .header("Accept-Ranges", "bytes")
                        .header("Content-Type", "video/mp4")
                        .header("Content-Range", "bytes */" + Math.max(0, currentSize))
                        .header("X-Stream-Origin", String.format(java.util.Locale.ROOT, "%.3f", segmentStart))
                        .build();
            }
        }

        try {
            transcodingService.waitForFile(tempFile, 65536, videoId, segmentStart, audioTrackIndex, qualityHeight, outputCodec);
            fileLength = Files.size(tempFile);
        } catch (IOException e) {
            LOG.error("Cannot get size of temp file for video {}: {}", videoId, e.getMessage());
            long currentSize = 0;
            try {
                currentSize = Files.size(tempFile);
            } catch (IOException sizeEx) {
                LOG.debug("Could not read size of temp file {} after wait failure: {}", tempFile.getFileName(), sizeEx.getMessage());
            }
            segmentCacheService.releaseReader(tempFile);
            // 503 + range metadata, not a bare 500: a segment that never reached its
            // first fragment is transient (permit contention / ffmpeg start failure)
            // and the media stack needs the range headers to retry cleanly.
            return Response.status(Response.Status.SERVICE_UNAVAILABLE)
                    .header("Retry-After", "1")
                    .header("Accept-Ranges", "bytes")
                    .header("Content-Type", "video/mp4")
                    .header("Content-Range", "bytes */" + Math.max(0, currentSize))
                    .header("X-Stream-Origin", String.format(java.util.Locale.ROOT, "%.3f", segmentStart))
                    .build();
        }

        // Mid-segment serves (baseOffset > 0) must prepend the file's init segment (ftyp + moov,
        // bytes [0, initLen)) so the browser can parse track metadata — a bare moof makes Firefox
        // fail metadata parsing (NS_ERROR_DOM_MEDIA_METADATA_ERR). The browser-visible stream is
        // then [init][payload from baseOffset], so browser byte B maps to file byte
        // (B < initLen ? B : baseOffset + (B - initLen)), and the visible total is
        // initLen + (fileSize - baseOffset). When baseOffset == 0 the file already starts with the
        // init segment, so no prefix is added and the total stays the plain file size.
        long initLen = 0;
        // Firefox (Media Foundation) misreads ffmpeg's SBR-flagged AAC config; clear
        // it before this segment is served, even while it is still being written.
        segmentCacheService.ensureAacConfigNormalized(tempFile);
        if (baseOffset > 0) {
            try {
                initLen = FragmentedMp4Seeker.firstFragmentOffset(tempFile);
            } catch (IOException e) {
                LOG.warn("Cannot determine init segment length for {} (attempt 1): {}", tempFile.getFileName(), e.getMessage());
                // D6 fix: retry once — file may be in a transitional write state. If it still
                // fails, refuse to serve corrupt data (bare moof without ftyp+moov causes
                // Firefox NS_ERROR_DOM_MEDIA_METADATA_ERR). A clean 503 is better than a corrupt 206.
                try {
                    Thread.sleep(500);
                    initLen = FragmentedMp4Seeker.firstFragmentOffset(tempFile);
                } catch (IOException | InterruptedException e2) {
                    LOG.error("Cannot read init segment for {} after retry — refusing to serve corrupt stream: {}",
                              tempFile.getFileName(), e2 instanceof IOException ? e2.getMessage() : "interrupted");
                    segmentCacheService.releaseReader(tempFile);
                    return Response.status(Response.Status.SERVICE_UNAVAILABLE)
                            .entity("Cannot read segment init data")
                            .build();
                }
            }
            if (initLen > baseOffset) {
                // Seek landed inside the header region: prefixing [0, baseOffset) and serving from
                // baseOffset reproduces the whole file from byte 0 — always parseable.
                initLen = baseOffset;
            }
        }
        long browserTotal = Math.max(0, initLen + (fileLength - baseOffset));

        long start = 0;
        long end = browserTotal - 1;
        // An open-ended range (bytes=N- or bytes=N): the client asks for everything
        // from N onward. On a growing segment this enables continuous streaming past
        // the current safe total (see growStream), instead of clamping to today's
        // bytes and forcing a per-fragment re-request loop.
        boolean openEndedRange = false;

        if (rangeHeader != null && rangeHeader.startsWith("bytes=")) {
            try {
                String rangeValue = rangeHeader.substring(6).trim();
                if (rangeValue.startsWith("-")) {
                    long suffix = Long.parseLong(rangeValue.substring(1));
                    start = Math.max(0, browserTotal - suffix);
                    end = browserTotal - 1;
                } else {
                    String[] parts = rangeValue.split("-", -1);
                    start = Long.parseLong(parts[0].trim());
                    if (parts.length > 1 && !parts[1].trim().isEmpty()) {
                        end = Long.parseLong(parts[1].trim());
                    } else {
                        openEndedRange = true;
                        // Open-ended (bytes=N- or bytes=N): on a still-growing segment
                        // extend the end to the stable estimated size so the response
                        // can flow past today's bytes; a completed segment's end is its
                        // actual total. If the estimate cannot cover the start, fall back
                        // to the current total (a later continuation will re-sync).
                        if (transcodingService.isCacheFileComplete(tempFile) || estimatedFinalSize <= start) {
                            end = browserTotal - 1;
                        } else {
                            end = estimatedFinalSize - 1;
                        }
                    }
                }
            } catch (Exception e) {
                LOG.warn("Invalid Range header '{}': {}", rangeHeader, e.getMessage());
                start = 0;
                end = browserTotal - 1;
            }
        }

        // A client sends a trailing continuation (bytes=<size>-) once the stream ends.
        // On a COMPLETE segment the file never grows, so a start at/past the
        // browser-visible total is unsatisfiable: answer 416 immediately with the final
        // total. Waiting out waitForFile (then 503) makes Firefox treat the stream as
        // failed and restart playback from byte 0; a 416 is the RFC-correct "no more
        // data" EOF signal and plays as a clean end of stream.
        if (transcodingService.isCacheFileComplete(tempFile) && start >= browserTotal) {
            LOG.info("Client requested bytes {} >= total {} on completed segment {} — returning 416",
                     start, browserTotal, tempFile.getFileName());
            transcodingService.releaseTranscode(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec);
            segmentCacheService.releaseReader(tempFile);
            return Response.status(Response.Status.REQUESTED_RANGE_NOT_SATISFIABLE)
                    .header("Content-Range", "bytes */" + browserTotal)
                    .header("Content-Length", "0")
                    .header("Accept-Ranges", "bytes")
                    .header("Content-Type", "video/mp4")
                    .build();
        }

        // Validate range bounds — for streaming files, do NOT reset start=0.
        // That would send Safari duplicate data from byte 0 and freeze playback.
        // Save original end before clamping so waitForFile uses the correct target.
        long originalEnd = end;
        if (end >= browserTotal && start < browserTotal) {
            end = browserTotal - 1;
        }
        if (start > end) {
            // Requested range starts past current EOF — preserve original end
            // as the wait target so waitForFile blocks until data is produced.
            end = originalEnd;
        }

        String etag;
        if (isSegment) {
            // D3 fix: segment-served ETag uses the same formula as the probe path
            // (probeCoverage.file.name + startSeconds) so the client sees one ETag
            // for both the bytes=0-1 probe and the follow-up range request.
            etag = Integer.toHexString((tempFile.getFileName().toString() + "|" + String.format(java.util.Locale.ROOT, "%.3f", segmentStart)).hashCode());
        } else {
            // Non-segment (direct/legacy) path — keep the legacy ETag, codec-qualified
            // so an HEVC and an H.264 variant of the same request never share a validator.
            etag = Integer.toHexString((video.id + "|" + String.format(java.util.Locale.ROOT, "%.3f", startSeconds) + "|" + audioTrackIndex + "|" + qualityHeight + "|" + outputCodec).hashCode());
        }

        LOG.debug("Stream: range {}-{} (len={}) for video {} (etag={})", start, end, end - start + 1, videoId, etag);

        // Wait for the requested range to be available before sending headers.
        // Add a 1MB write-ahead margin for growing segments so Firefox never reads a
        // moof atom whose referenced mdat data hasn't been written yet. The grow target
        // is file-relative: map the browser coordinate back to the file byte it lives at.
        try {
            boolean xcodeFinished = transcodingService.isCacheFileComplete(tempFile);
            // For a growing segment, wait only until the requested START byte exists —
            // the streaming loop below feeds the rest incrementally as the transcode
            // produces it. Waiting on `end` makes every range response block until the
            // segment physically grows to that byte, so playback stalls behind the
            // transcode ("won't play until it finishes"). A finished segment is served
            // whole, so waiting on `end` is then a no-op.
            long targetByte = xcodeFinished ? end : start;
            long waitTarget = (targetByte < initLen)
                    ? targetByte + 1
                    : baseOffset + (targetByte - initLen) + 1;
            if (!xcodeFinished) waitTarget += 1024 * 1024;
            // Cap wait target: the streaming loop reads incrementally as the transcode
            // produces data, so we only need enough to start reading. Without this cap,
            // requesting the full file (bytes 0-2.5GB) would block for 90s waiting on a
            // file that's still being transcoded.
            if (!xcodeFinished) {
                waitTarget = Math.min(waitTarget, fileLength + 5 * 1024 * 1024);
            }
            transcodingService.waitForFile(tempFile, waitTarget, videoId, segmentStart, audioTrackIndex, qualityHeight, outputCodec);
        } catch (IOException e) {
            LOG.error("Timeout waiting for requested byte range {}-{} for video {}: {}", start, end, videoId, e.getMessage());
            transcodingService.releaseTranscode(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec);
            long currentSize;
            try {
                currentSize = Files.size(tempFile);
            } catch (IOException ex) {
                currentSize = 0;
            }
            // If the segment's writer died while we waited, its partial file is poison — the next
            // request would 503 again. Delete it so the client's retry falls through to a fresh
            // transcode (which clears the failed flag). A live but slow transcode is left untouched.
            if (transcodingService.isTranscodeFailed(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec)) {
                LOG.info("Transcode failed for video {} (segmentStart={}s) while waiting for range {}-{} — deleting stale segment {}",
                         videoId, segmentStart, start, end, tempFile.getFileName());
                transcodingService.deleteCacheFile(tempFile);
            }
            segmentCacheService.releaseReader(tempFile);
            return Response.status(Response.Status.SERVICE_UNAVAILABLE)
                    .header("Content-Range", "bytes */" + Math.max(0, initLen + (currentSize - baseOffset)))
                    .build();
        }

        boolean transcodeFinished = transcodingService.isCacheFileComplete(tempFile);
        // Open-ended range on a still-growing segment: stream continuously past the
        // current safe total (up to the stable estimated size), chunked — no
        // Content-Length — so the client's continuation stays on one connection
        // instead of re-requesting every fragment. Requires the estimate to cover
        // the requested start; otherwise it degrades to the bounded convention.
        boolean growStream = openEndedRange && !transcodeFinished && estimatedFinalSize > start;
        // Writer relaunches this one response is allowed to trigger (see ensureSegmentWriter).
        final java.util.concurrent.atomic.AtomicInteger relaunches = new java.util.concurrent.atomic.AtomicInteger();
        long currentFileSize;
        try {
            if (transcodeFinished) {
                currentFileSize = Files.size(tempFile);
            } else {
                // The transcode writes moof+mdat incrementally, so the trailing box is often
                // partial. Firefox's MoofParser rejects a stream whose sample table points at
                // mdat bytes that aren't on disk ("H264ChangeMonitor: Invalid H264 content"),
                // so never serve past the last fully-written box. Wait (bounded) for the
                // fragment containing the requested byte to be complete, then clamp to it.
                long startFileByte = baseOffset + Math.max(0, start - initLen);
                long deadline = System.currentTimeMillis() + 30_000L;
                long writerGoneSince = 0;
                long noGrowthSince = 0;
                long lastComplete = -1;
                boolean restartPending = false;
                long complete;
                while (true) {
                    complete = FragmentedMp4Seeker.completeLength(tempFile);
                    if (complete > startFileByte) {
                        break;
                    }
                    if (System.currentTimeMillis() > deadline) {
                        throw new IOException("Timeout waiting for fragment containing byte " + startFileByte);
                    }
                    boolean beingWritten = isWriterActive(tempFile);
                    if (beingWritten) {
                        // The writer (original or restart) is registered and working again.
                        writerGoneSince = 0;
                        restartPending = false;
                        // Track growth so a stalled zombie is killed + restarted
                        // (mirroring the streaming loop) instead of burning the deadline.
                        if (complete > lastComplete) {
                            lastComplete = complete;
                            noGrowthSince = 0;
                        } else if (noGrowthSince == 0) {
                            noGrowthSince = System.currentTimeMillis();
                        } else if (System.currentTimeMillis() - noGrowthSince > ZOMBIE_NO_GROWTH_MS) {
                            LOG.warn("Segment writer for video {} stalled (no growth for {}ms) while waiting for fragment — killing zombie and restarting transcode (segmentStart={}s)",
                                     videoId, ZOMBIE_NO_GROWTH_MS, segmentStart);
                            int killed = transcodingService.zombieKillWriters(tempFile);
                            if (killed > 0) {
                                // Only the killer restarts; concurrent detectors skip.
                                // The relaunch blocks on a permit + ffmpeg startup, so
                                // disarm the writer-gone fail-fast until it registers.
                                restartPending = true;
                                launchSegmentWriter("zombie-restart-" + videoId,
                                        () -> Thread.sleep(ZOMBIE_RESTART_SETTLE_MS),
                                        null,
                                        video, videoFile, segmentStart, userAgent, audioTrackIndex, qualityHeight,
                                        tempFile, outputCodec, audioCodecsParam);
                            }
                            noGrowthSince = 0;
                        }
                    } else {
                        // Writer unregistered (killed as zombie, swept, or died). If our
                        // own restart is pending, keep waiting for it to register (the
                        // 30s deadline still bounds the wait). Otherwise the fragment
                        // will never complete — tolerate a brief restart window, then
                        // fail fast instead of burning the whole deadline.
                        noGrowthSince = 0;
                        lastComplete = complete;
                        if (!restartPending) {
                            if (writerGoneSince == 0) {
                                writerGoneSince = System.currentTimeMillis();
                            } else if (System.currentTimeMillis() - writerGoneSince > WRITER_GONE_GRACE_MS) {
                                // The prefix on disk is valid and resumable — relaunch a writer
                                // onto it instead of failing the request with a 503 (which makes
                                // the browser restart the media from byte 0). Only give up once
                                // the relaunch budget for this response is spent.
                                if (relaunches.get() < MAX_WRITER_RELAUNCHES
                                        && ensureSegmentWriter(video, videoFile, tempFile, segmentStart,
                                                userAgent, audioTrackIndex, qualityHeight, outputCodec, audioCodecsParam,
                                                "writer gone before response headers")) {
                                    relaunches.incrementAndGet();
                                    writerGoneSince = 0;
                                } else {
                                    throw new IOException("Writer gone for segment " + tempFile.getFileName()
                                            + ", fragment containing byte " + startFileByte + " will never complete");
                                }
                            }
                        }
                    }
                    try {
                        Thread.sleep(100);
                    } catch (InterruptedException ie) {
                        Thread.currentThread().interrupt();
                        throw new IOException("Interrupted waiting for fragment", ie);
                    }
                }
                currentFileSize = complete;
            }
        } catch (IOException e) {
            LOG.error("Segment {} not ready for range {}-{} for video {}: {}", tempFile.getFileName(), start, end, videoId, e.getMessage());
            segmentCacheService.releaseReader(tempFile);
            return Response.status(Response.Status.SERVICE_UNAVAILABLE)
                    .header("Content-Range", "bytes */" + Math.max(0, initLen + (fileLength - baseOffset)))
                    .build();
        }
        long currentBrowserTotal = Math.max(0, initLen + (currentFileSize - baseOffset));

        // Content-Length: only up to what the file actually has after waitForFile
        long contentLength;
        if (start < currentBrowserTotal) {
            long adjustedEnd = Math.min(end, currentBrowserTotal - 1);
            contentLength = adjustedEnd - start + 1;
        } else {
            contentLength = 0;
        }

        // Check for discontinuity
        boolean hasDiscontinuity = transcodingService.hasTranscodeDiscontinuity(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec);

        final long finalStart = start;
        final long finalEnd = end;
        final long finalBaseOffset = baseOffset;
        final long finalInitLen = initLen;

        StreamingOutput streamingOutput = output -> {
            // The reader was acquired at method entry; release it only when this async
            // body finishes (the stream outlives the method call), so the merge pass
            // never deletes the segment mid-serve.
            String segmentKey = null;
            try {
                try (RandomAccessFile raf = new RandomAccessFile(tempFile.toFile(), "r")) {
                    byte[] buffer = new byte[65536];
                    // For range requests, send exactly the requested range.
                    // For non-range (segment still growing), send until the writer finishes.
                    // For growStream (open-ended range on a growing segment), send past the
                    // current safe total up to the stable estimated size so the client's
                    // continuation stays on this connection until the writer finishes.
                    long remaining;
                    if (growStream) {
                        remaining = Math.max(0, estimatedFinalSize - finalStart);
                    } else {
                        remaining = (rangeHeader != null || transcodeFinished) ? contentLength : Long.MAX_VALUE;
                    }

                    // Region 1: init segment prefix (browser bytes [0, finalInitLen) == file bytes).
                    // Only served when the request starts inside it; the moov is written first, so
                    // these bytes exist as soon as the file does.
                    long headerEnd = Math.min(finalInitLen - 1, finalEnd);
                    if (finalStart <= headerEnd) {
                        raf.seek(finalStart);
                        long headerBytes = headerEnd - finalStart + 1;
                        while (headerBytes > 0 && remaining > 0) {
                            int readSize = (int) Math.min(buffer.length, headerBytes);
                            if (remaining != Long.MAX_VALUE) readSize = (int) Math.min(readSize, remaining);
                            int read = raf.read(buffer, 0, readSize);
                            if (read <= 0) break;
                            output.write(buffer, 0, read);
                            progressivePlaybackRegistry.recordBytes(playbackKey, read);
                            headerBytes -= read;
                            if (remaining != Long.MAX_VALUE) remaining -= read;
                        }
                    }

                    // Region 2: payload from baseOffset. Browser byte B >= finalInitLen lives at
                    // file byte (finalBaseOffset + (B - finalInitLen)).
                    long payloadStart = Math.max(finalStart, finalInitLen);
                    if (remaining > 0 && payloadStart <= finalEnd) {
                        raf.seek(finalBaseOffset + (payloadStart - finalInitLen));
                        // D4 fix: shared restart coordination across concurrent requests for the same
                        // segment tempFile, so thread B sees thread A's restart-in-flight flag.
                        segmentKey = tempFile.getFileName().toString();
                        java.util.concurrent.atomic.AtomicBoolean restartInFlight = RESTART_IN_FLIGHT.computeIfAbsent(segmentKey, k -> new java.util.concurrent.atomic.AtomicBoolean(false));
                        java.util.concurrent.atomic.AtomicInteger restartGeneration = RESTART_GENERATION.computeIfAbsent(segmentKey, k -> new java.util.concurrent.atomic.AtomicInteger());
                        long noGrowthSince = 0;
                        while (remaining > 0) {
                            int readSize = (remaining == Long.MAX_VALUE) ? buffer.length : (int) Math.min(buffer.length, remaining);
                            // D1 fix: in growStream mode, cap readSize to the last complete
                            // fragment boundary so the loop never serves partial moof+mdat bytes
                            // that Firefox's MoofParser rejects as "Invalid H264 content".
                            if (growStream) {
                                long safeBoundary = FragmentedMp4Seeker.completeLength(tempFile);
                                long safeRemaining = Math.max(0, safeBoundary - finalStart);
                                long served = (estimatedFinalSize - finalStart) - remaining;
                                long safeRead = Math.max(0, safeRemaining - served);
                                readSize = (int) Math.min(readSize, safeRead);
                            }
                            int read;
                            if (readSize > 0) {
                                read = raf.read(buffer, 0, readSize);
                            } else {
                                // D1: all safe data served — simulate EOF to trigger wait/retry
                                read = -1;
                            }
                            if (read == -1) {
                                // Check if the segment's writer is done — no more data will come.
                                boolean cacheComplete = transcodingService.isCacheFileComplete(tempFile);
                                if (cacheComplete) {
                                    LOG.debug("Segment writer finished, stopping stream for video {}", videoId);
                                    break;
                                }
                                boolean beingWritten = isWriterActive(tempFile);
                                if (!beingWritten && !restartInFlight.get()) {
                                    // Writer gone but the segment is not complete. Ending the body
                                    // here truncates the media mid-file, and the browser answers a
                                    // truncated stream by re-requesting from byte 0 — the visible
                                    // "playback restarts when it catches up with the transcode".
                                    // Resume the writer onto the valid prefix instead.
                                    if (relaunches.get() < MAX_WRITER_RELAUNCHES
                                            && ensureSegmentWriter(video, videoFile, tempFile, segmentStart,
                                                    userAgent, audioTrackIndex, qualityHeight, outputCodec, audioCodecsParam,
                                                    "reader reached the written prefix")) {
                                        relaunches.incrementAndGet();
                                        noGrowthSince = 0;
                                        try {
                                            Thread.sleep(200);
                                        } catch (InterruptedException ie) {
                                            Thread.currentThread().interrupt();
                                            break;
                                        }
                                        continue;
                                    }
                                    // No relaunch happened: either the budget is spent, the file is
                                    // gone/complete, or a writer registered while we were deciding
                                    // (the direct path can launch one concurrently). Wait for that
                                    // writer instead of ending the body.
                                    if (isWriterActive(tempFile)) {
                                        noGrowthSince = 0;
                                        try {
                                            Thread.sleep(200);
                                        } catch (InterruptedException ie) {
                                            Thread.currentThread().interrupt();
                                            break;
                                        }
                                        continue;
                                    }
                                    LOG.warn("Segment {} has no writer and could not be relaunched ({} attempt(s)) — ending stream for video {}",
                                             tempFile.getFileName(), relaunches.get(), videoId);
                                    break;
                                }
                                if (!beingWritten) {
                                    // Restart in flight but its writer has not registered yet — keep waiting.
                                    noGrowthSince = 0;
                                } else if (noGrowthSince == 0) {
                                    noGrowthSince = System.currentTimeMillis();
                                } else if (System.currentTimeMillis() - noGrowthSince > ZOMBIE_NO_GROWTH_MS) {
                                    // Writer registered but the segment has not grown for the threshold:
                                    // hung or died without cleanup. Kill it (keeping the file for a resume)
                                    // and relaunch — runFFmpegWithPermit's resume detection appends into
                                    // this same file, so the client stream continues seamlessly.
                                    LOG.warn("Segment writer for video {} stalled (no growth for {}ms) — killing zombie and restarting transcode (segmentStart={}s)",
                                             videoId, ZOMBIE_NO_GROWTH_MS, segmentStart);
                                    int killed = transcodingService.zombieKillWriters(tempFile);
                                    if (killed > 0) {
                                        // Only the killer restarts; concurrent detectors skip,
                                        // so one zombie never spawns two restarts.
                                        int generation = restartGeneration.incrementAndGet();
                                        restartInFlight.set(true);
                                        restartSegmentWriter(video, videoFile, tempFile, segmentStart, userAgent,
                                                audioTrackIndex, qualityHeight, restartInFlight, restartGeneration, generation, outputCodec, audioCodecsParam);
                                    }
                                    noGrowthSince = 0;
                                }
                                try {
                                    Thread.sleep(200);
                                } catch (InterruptedException ie) {
                                    Thread.currentThread().interrupt();
                                    break;
                                }
                                continue;
                            }
                            output.write(buffer, 0, read);
                            progressivePlaybackRegistry.recordBytes(playbackKey, read);
                            noGrowthSince = 0;
                            if (remaining != Long.MAX_VALUE) remaining -= read;
                        }
                    }
                }
            } catch (IOException e) {
                if (!isClientDisconnect(e)) {
                    LOG.error("Streaming error for segment file of video {}: {}", videoId, e.getMessage());
                }
            } finally {
                segmentCacheService.releaseReader(tempFile);
                transcodingService.releaseTranscode(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec);
                if (segmentKey != null) {
                    RESTART_IN_FLIGHT.remove(segmentKey);
                    RESTART_GENERATION.remove(segmentKey);
                }
            }
        };

        // Cache policy: immutable once fully transcoded, no-cache while still growing
        String cacheControl = transcodeFinished
                ? "public, max-age=31536000, immutable"
                : "no-cache";
        Response.ResponseBuilder responseBuilder = Response.status(rangeHeader != null ? Response.Status.PARTIAL_CONTENT : Response.Status.OK)
                .entity(streamingOutput)
                .header("Accept-Ranges", "bytes")
                .header("Content-Type", "video/mp4")
                .header("Cache-Control", cacheControl)
                // Content time of element time 0. Segments carry their own 0-based
                // timeline, so a seek served from the middle of a segment starts the
                // browser deep into the file (measured start_time 1579.6 for a seek to
                // 1591.9). The player reads this to set its clock and the subtitle
                // offset to where the picture actually begins.
                //
                // For a mid-segment serve (baseOffset > 0) element 0 is NOT the
                // segment head: the response starts at the fragment containing the
                // requested time. Reporting segmentStart there told the player the
                // content began at 0, so a far seek into a still-growing segment
                // rewound the clock and picture to 0:00. Derive the fragment's real
                // decode time; fall back to the requested position when unreadable.
                .header("X-Stream-Origin", String.format(java.util.Locale.ROOT, "%.3f",
                        resolveOriginSeconds(tempFile, startSeconds, segmentStart, baseOffset)))
                .header("ETag", "\"" + etag + "\"");

        boolean isRangeRequest = rangeHeader != null;
        // growStream has no settled length (open-ended range on a still-growing segment)
        // and streams chunked until the estimate is exhausted — omit Content-Length so
        // the client reads until EOF instead of failing on a premature size.
        if (transcodeFinished || (isRangeRequest && !growStream)) {
            responseBuilder.header("Content-Length", contentLength);
        }

        if (isRangeRequest) {
            if (transcodeFinished) {
                long responseEnd = Math.min(finalEnd, currentBrowserTotal - 1);
                // The growing phase advertises an ESTIMATE (source size * 1.10) as the
                // total. When the encoder finishes, that estimate is often larger than
                // the real output, so keeping it told the browser to wait for bytes that
                // never exist: Chrome played to the actual end, asked for the phantom
                // tail, stalled, and the player retried from the start. Report the real
                // final size instead; a one-time total correction is far better than an
                // unabortable wait.
                long finishedTotal = currentBrowserTotal;
                responseBuilder.header("Content-Range", "bytes " + finalStart + "-" + responseEnd + "/" + finishedTotal);
            } else {
                // Report a STABLE total (the estimated final size) so Firefox's media cache
                // sees one consistent resource while the segment grows. A total that grows on
                // every request makes Firefox's MoofParser compute sample ranges against a
                // changing resource size → garbage samples → "Invalid H264 content". This is
                // the same convention the Safari probe already uses. Never report less than
                // what currently exists so the requested end stays satisfiable.
                long reportedSize = Math.max(Math.max(currentBrowserTotal, finalEnd + 1), estimatedFinalSize);
                responseBuilder.header("Content-Range", "bytes " + finalStart + "-" + Math.min(finalEnd, reportedSize - 1) + "/" + reportedSize);
            }
        }

        if (hasDiscontinuity) {
            responseBuilder.header("X-Stream-Discontinuity", "true");
        }

        return responseBuilder.build();
    }

    /**
     * Launches the segment-writing transcode on a shared daemon thread. Used by the
     * initial direct transcode, the streaming-loop zombie restart, and the wait-loop
     * relaunch — all three need the same lifecycle: an optional pre-transcode action
     * (settle delay), the remux into the segment file, error handling that tolerates
     * client disconnects, an optional post-transcode action (generation guard), and a
     * guaranteed releaseTranscode. Runs on a daemon thread because the launch can
     * block on a transcode permit and FFmpeg startup, which must never stall the
     * streaming loop. Pre/post actions may throw checked exceptions (e.g. the settle
     * sleep); an interrupted pre-action skips the transcode and still runs cleanup.
     */
    @FunctionalInterface
    private interface SegmentWriterAction {
        void run() throws Exception;
    }

    private void launchSegmentWriter(String threadName, SegmentWriterAction preLaunch, SegmentWriterAction postLaunch,
                                     Models.Video.Video video, File videoFile, double segmentStart, String userAgent,
                                     int audioTrackIndex, int qualityHeight, java.nio.file.Path cacheFile,
                                     String outputCodec, String audioCodecsParam) {
        final Long videoId = video.id;
        final String cacheKey = launchKey(cacheFile);
        // Mark the launch before the thread starts: registration with the transcoder
        // happens much later (permit + ffmpeg startup), and readers checking in that
        // window must wait for this writer instead of starting a second one.
        markLaunchStarted(cacheKey);
        Thread writerThread = new Thread(() -> {
            try {
                if (preLaunch != null) {
                    preLaunch.run();
                }
                transcodingService.streamRemuxedMKV(video, videoFile, segmentStart, userAgent,
                        java.io.OutputStream.nullOutputStream(), audioTrackIndex, qualityHeight, cacheFile, outputCodec, audioCodecsParam);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            } catch (IOException e) {
                if (!isClientDisconnect(e)) {
                    LOG.error("Background transcode for video {} failed: {}", videoId, e.getMessage());
                }
            } catch (Exception e) {
                LOG.error("Segment writer for video {} aborted before transcode: {}", videoId, e.getMessage());
            } finally {
                if (postLaunch != null) {
                    try {
                        postLaunch.run();
                    } catch (Exception e) {
                        LOG.warn("Segment writer cleanup for video {} failed: {}", videoId, e.getMessage());
                    }
                }
                try {
                    transcodingService.releaseTranscode(videoId, segmentStart, audioTrackIndex, qualityHeight, false, outputCodec);
                } finally {
                    markLaunchFinished(cacheKey);
                }
            }
        }, threadName);
        writerThread.setDaemon(true);
        try {
            writerThread.start();
        } catch (RuntimeException | Error e) {
            markLaunchFinished(cacheKey);
            throw e;
        }
    }

    /**
     * Relaunches the transcode for a segment whose writer was killed as a zombie
     * (registered as active but no longer growing the file). Reuses the original
     * userAgent so codec decisions (transcode vs remux, hvc1 tagging) match what the
     * segment already contains. The settle delay before the resume transcode lets the
     * killed writer's finally trim the partial tail; the resume path then appends into
     * this same file, so the client stream continues seamlessly. Clears restartInFlight
     * only when no newer restart was spawned (generation guard).
     */
    private void restartSegmentWriter(Models.Video.Video video, File videoFile, java.nio.file.Path cacheFile,
                                      double segmentStart, String userAgent, int audioTrackIndex, int qualityHeight,
                                      java.util.concurrent.atomic.AtomicBoolean restartInFlight,
                                      java.util.concurrent.atomic.AtomicInteger restartGeneration, int generation,
                                      String outputCodec, String audioCodecsParam) {
        launchSegmentWriter("zombie-restart-" + video.id,
                () -> Thread.sleep(ZOMBIE_RESTART_SETTLE_MS),
                () -> {
                    if (restartGeneration.get() == generation) {
                        restartInFlight.set(false);
                    }
                },
                video, videoFile, segmentStart, userAgent, audioTrackIndex, qualityHeight, cacheFile, outputCodec, audioCodecsParam);
    }

    /**
     * Ensures a growing segment still has a writer, relaunching one that resumes into
     * the same file when it does not.
     *
     * <p>A writer killed by a supersede, a zombie sweep or a disconnect deliberately
     * leaves its valid fragment prefix on disk without the {@code .done} marker:
     * {@code runFFmpegWithPermit} then trims the partial tail and appends new
     * fragments with a shifted timeline, so the merged file stays continuous. That
     * only happens if a writer is started again — and a reader that merely caught up
     * with the prefix started none. It ended its response there instead, and a
     * browser answers a media stream that stops mid-file by re-requesting from byte
     * 0, which is what "playback restarts when it reaches the end of the converted
     * part" looks like on screen.
     *
     * <p>Coordination is the same as the zombie path: one shared in-flight flag per
     * segment plus the segment lock, so concurrent readers and requests cannot launch
     * two writers into one file.
     *
     * @return true when a relaunch was started (or one is already in flight) and the
     *         caller should keep waiting for data
     */
    private boolean ensureSegmentWriter(Models.Video.Video video, File videoFile, java.nio.file.Path cacheFile,
                                        double segmentStart, String userAgent, int audioTrackIndex,
                                        int qualityHeight, String outputCodec, String audioCodecsParam, String reason) {
        if (cacheFile == null || !Files.exists(cacheFile)) {
            return false;
        }
        if (transcodingService.isCacheFileComplete(cacheFile)) {
            return false;
        }
        if (launchInFlight(cacheFile)) {
            // A launch is already starting up (initial or restart); keep waiting for it
            // rather than starting a second writer into the same segment.
            return true;
        }
        if (transcodingService.isCacheBeingWritten(cacheFile)) {
            return false;
        }
        String segmentKey = cacheFile.getFileName().toString();
        java.util.concurrent.atomic.AtomicBoolean restartInFlight =
                RESTART_IN_FLIGHT.computeIfAbsent(segmentKey, k -> new java.util.concurrent.atomic.AtomicBoolean(false));
        if (!restartInFlight.compareAndSet(false, true)) {
            // Another reader already relaunched this segment; wait for it to register.
            return true;
        }
        java.util.concurrent.atomic.AtomicInteger restartGeneration =
                RESTART_GENERATION.computeIfAbsent(segmentKey, k -> new java.util.concurrent.atomic.AtomicInteger());
        int generation = restartGeneration.incrementAndGet();
        Object lock = segmentLocks.computeIfAbsent(
                cacheFile.toAbsolutePath().normalize().toString(), k -> new Object());
        synchronized (lock) {
            if (launchInFlight(cacheFile)) {
                // A launch started while we waited for the lock — let it register.
                return true;
            }
            if (transcodingService.isCacheBeingWritten(cacheFile)) {
                // A writer registered while we waited for the lock — nothing to do.
                if (restartGeneration.get() == generation) {
                    restartInFlight.set(false);
                }
                return false;
            }
            LOG.info("Segment {} has no writer while serving video {} ({}), relaunching from {}s to resume its prefix",
                    cacheFile.getFileName(), video.id, reason, segmentStart);
            restartSegmentWriter(video, videoFile, cacheFile, segmentStart, userAgent,
                    audioTrackIndex, qualityHeight, restartInFlight, restartGeneration, generation, outputCodec, audioCodecsParam);
        }
        return true;
    }

    private Response streamFromTempFile(Models.Video.Video video, File videoFile, java.nio.file.Path tempFile, double startSeconds,
                                        String rangeHeader, int audioTrackIndex, int qualityHeight, String traceId, long estimatedFinalSize) {
        return streamFromSegment(video, videoFile, tempFile, startSeconds, rangeHeader, audioTrackIndex, qualityHeight, traceId, null, estimatedFinalSize, 0, startSeconds, false, TranscodingService.CODEC_H264, null, null);
    }

    /**
     * Parses the video height from a resolution string (e.g. "1920x1080" → 1080).
     * Returns 0 if the resolution is unknown or unparseable.
     */
    /** Accepts the numeric and textual truthy forms used by older/newer clients. */
    private static boolean isTruthy(String value) {
        if (value == null) return false;
        String s = value.trim().toLowerCase(java.util.Locale.ROOT);
        return s.equals("1") || s.equals("true") || s.equals("yes") || s.equals("on");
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

    private boolean hasFastStart(File videoFile) {
        final int HEADER_SIZE = 65536;
        try (RandomAccessFile raf = new RandomAccessFile(videoFile, "r")) {
            byte[] header = new byte[HEADER_SIZE];
            int read = raf.read(header);
            if (read < 8) return false;

            int offset = 0;
            while (offset + 8 <= read) {
                int boxSize = ((header[offset] & 0xFF) << 24)
                            | ((header[offset + 1] & 0xFF) << 16)
                            | ((header[offset + 2] & 0xFF) << 8)
                            | (header[offset + 3] & 0xFF);

                // ISO 14496-12: size=0 means box extends to end of file
                if (boxSize == 0) break;
                // ISO 14496-12: size=1 means 64-bit extended size follows
                if (boxSize == 1) {
                    if (offset + 16 > read) break;
                    offset += 16;
                    continue;
                }
                if (boxSize < 8) return false;

                String boxType = new String(header, offset + 4, 4, StandardCharsets.US_ASCII);
                if ("moov".equals(boxType)) return true;
                if ("mdat".equals(boxType)) return false;

                offset += boxSize;
            }
        } catch (IOException e) {
            LOG.warn("hasFastStart check failed for {}: {}", videoFile.getName(), e.getMessage());
        }
        return false;
    }

    private Response streamDirectFile(File videoFile, String rangeHeader, String traceId, String playbackKey) {
        if (traceId != null && !traceId.isBlank()) LOG.info("[trace:{}] streamDirectFile: file={} range={}", traceId, videoFile.getName(), rangeHeader != null ? rangeHeader.substring(0, Math.min(50, rangeHeader.length())) : "none");
        long fileLength = videoFile.length();
        long start = 0;
        long end = fileLength - 1;

        if (rangeHeader != null && rangeHeader.startsWith("bytes=")) {
            try {
                String rangeValue = rangeHeader.substring(6).trim();
                if (rangeValue.startsWith("-")) {
                    // Suffix range: bytes=-500 (last 500 bytes)
                    long suffix = Long.parseLong(rangeValue.substring(1));
                    start = Math.max(0, fileLength - suffix);
                    end = fileLength - 1;
                } else {
                    String[] parts = rangeValue.split("-", -1);
                    start = Long.parseLong(parts[0].trim());
                    if (parts.length > 1 && !parts[1].trim().isEmpty()) {
                        end = Long.parseLong(parts[1].trim());
                    } else {
                        end = fileLength - 1;
                    }
                }

                if (end >= fileLength) end = fileLength - 1;
                if (start > end) {
                    return Response.status(Response.Status.REQUESTED_RANGE_NOT_SATISFIABLE)
                            .header("Content-Range", "bytes */" + fileLength)
                            .header("Content-Length", "0")
                    .header("Accept-Ranges", "bytes")
                    .header("Content-Type", getStreamMimeType(videoFile.getName()))
                    .build();
                }
            } catch (Exception e) {
                LOG.warn("Invalid Range header '{}': {}", rangeHeader, e.getMessage());
                start = 0;
                end = fileLength - 1;
            }
        }

        if (start >= fileLength) {
            return Response.status(Response.Status.REQUESTED_RANGE_NOT_SATISFIABLE)
                    .header("Content-Range", "bytes */" + fileLength)
                    .build();
        }

        long contentLength = end - start + 1;
        final long finalStart = start;
        final long finalContentLength = contentLength;
        final String mimeType = getStreamMimeType(videoFile.getName());

        StreamingOutput streamingOutput = output -> {
            try (RandomAccessFile raf = new RandomAccessFile(videoFile, "r")) {
                raf.seek(finalStart);
                byte[] buffer = new byte[65536];
                long remaining = finalContentLength;
                while (remaining > 0) {
                    int read = raf.read(buffer, 0, (int) Math.min(buffer.length, remaining));
                    if (read == -1) break;
                    output.write(buffer, 0, read);
                    progressivePlaybackRegistry.recordBytes(playbackKey, read);
                    remaining -= read;
                }
            } catch (IOException e) {
                if (!isClientDisconnect(e)) {
                    LOG.error("Streaming error for {}: {}", videoFile.getAbsolutePath(), e.getMessage());
                }
            }
        };

        Response.ResponseBuilder responseBuilder = Response.status(rangeHeader != null ? Response.Status.PARTIAL_CONTENT : Response.Status.OK)
                .entity(streamingOutput)
                .header("Accept-Ranges", "bytes")
                .header("Content-Type", mimeType)
                .header("Content-Length", contentLength)
                .header("Cache-Control", "public, max-age=86400, immutable");

        if (rangeHeader != null) {
            responseBuilder.header("Content-Range", "bytes " + start + "-" + end + "/" + fileLength);
        }

        return responseBuilder.build();
    }

    @GET
    @Path("/download/{videoId:[0-9]+}")
    public Response downloadVideoFile(@PathParam("videoId") Long videoId,
                                     @HeaderParam("Range") String rangeHeader) {
        if (videoId == null || videoId <= 0) {
            return Response.status(Response.Status.BAD_REQUEST).entity("Invalid video ID").build();
        }
        Models.Video.Video video = Models.Video.Video.findById(videoId);
        if (video == null) {
            return Response.status(Response.Status.NOT_FOUND).build();
        }
        String videoLibraryPath = settingsService.getOrCreateSettings().getVideoLibraryPath();
        if (videoLibraryPath == null || videoLibraryPath.isBlank()) {
            LOG.error("Video library path is not configured.");
            return Response.status(Response.Status.INTERNAL_SERVER_ERROR).entity("Video library path not configured.").build();
        }
        java.nio.file.Path baseFilePath = java.nio.file.Paths.get(video.path);
        final java.nio.file.Path filePath = baseFilePath.isAbsolute()
                ? baseFilePath : java.nio.file.Paths.get(videoLibraryPath, video.path);
        File videoFile = filePath.toFile();
        if (!videoFile.exists() || !videoFile.isFile()) {
            LOG.warn("Video file not found for download: {}", filePath);
            return Response.status(Response.Status.NOT_FOUND).build();
        }
        long fileLength = videoFile.length();
        long start = 0;
        long end = fileLength - 1;
        boolean isRangeRequest = rangeHeader != null && rangeHeader.startsWith("bytes=");
        if (isRangeRequest) {
            try {
                String rangeValue = rangeHeader.substring(6).trim();
                if (rangeValue.startsWith("-")) {
                    long suffix = Long.parseLong(rangeValue.substring(1));
                    start = Math.max(0, fileLength - suffix);
                    end = fileLength - 1;
                } else {
                    String[] parts = rangeValue.split("-", -1);
                    start = Long.parseLong(parts[0].trim());
                    if (parts.length > 1 && !parts[1].trim().isEmpty()) {
                        end = Long.parseLong(parts[1].trim());
                    } else {
                        end = fileLength - 1;
                    }
                }
                if (end >= fileLength) end = fileLength - 1;
                if (start > end) {
                    return Response.status(Response.Status.REQUESTED_RANGE_NOT_SATISFIABLE)
                            .header("Content-Range", "bytes */" + fileLength)
                            .header("Content-Length", "0")
                            .header("Accept-Ranges", "bytes")
                            .header("Content-Type", getMimeType(videoFile.getName()))
                            .build();
                }
            } catch (Exception e) {
                LOG.warn("Invalid Range header '{}' for download: {}", rangeHeader, e.getMessage());
                start = 0;
                end = fileLength - 1;
            }
        }
        if (start >= fileLength) {
            return Response.status(Response.Status.REQUESTED_RANGE_NOT_SATISFIABLE)
                    .header("Content-Range", "bytes */" + fileLength)
                    .build();
        }
        long contentLength = end - start + 1;
        final long finalStart = start;
        final long finalContentLength = contentLength;
        final String mimeType = getMimeType(videoFile.getName());
        String rawName = videoFile.getName();
        String safeFilename = rawName.replace("\"", "");
        String encodedFilename = java.net.URLEncoder.encode(safeFilename, StandardCharsets.UTF_8).replace("+", "%20");
        String contentDisposition = "attachment; filename=\"" + safeFilename + "\"; filename*=UTF-8''" + encodedFilename;
        LOG.info("[DOWNLOAD] videoId={} file={} range={} length={}", videoId, safeFilename, rangeHeader != null ? rangeHeader : "full", fileLength);
        StreamingOutput streamingOutput = output -> {
            try (RandomAccessFile raf = new RandomAccessFile(videoFile, "r")) {
                raf.seek(finalStart);
                byte[] buffer = new byte[65536];
                long remaining = finalContentLength;
                while (remaining > 0) {
                    int read = raf.read(buffer, 0, (int) Math.min(buffer.length, remaining));
                    if (read == -1) break;
                    output.write(buffer, 0, read);
                    remaining -= read;
                }
            } catch (IOException e) {
                if (!isClientDisconnect(e)) {
                    LOG.error("Download streaming error for {}: {}", videoFile.getAbsolutePath(), e.getMessage());
                }
            }
        };
        Response.ResponseBuilder rb = Response.status(isRangeRequest ? Response.Status.PARTIAL_CONTENT : Response.Status.OK)
                .entity(streamingOutput)
                .header("Accept-Ranges", "bytes")
                .header("Content-Type", mimeType)
                .header("Content-Length", contentLength)
                .header("Content-Disposition", contentDisposition)
                .header("Cache-Control", "private, max-age=0, must-revalidate");
        if (isRangeRequest) {
            rb.header("Content-Range", "bytes " + start + "-" + end + "/" + fileLength);
        }
        return rb.build();
    }

    private boolean isClientDisconnect(Throwable e) {
        if (e == null) return false;
        String msg = e.getMessage();
        if (msg != null) {
            String lowerMsg = msg.toLowerCase();
            if (lowerMsg.contains("broken pipe") || lowerMsg.contains("connection reset") || lowerMsg.contains("connection aborted") || lowerMsg.contains("stream closed") || lowerMsg.contains("connection has been closed") || lowerMsg.contains("failed to write")) {
                return true;
            }
        }
        return isClientDisconnect(e.getCause());
    }
}
