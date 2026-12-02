package Services;

import Models.Video.AudioTrack;
import Models.Video.SubtitleTrack;
import Models.Video.Video;
import jakarta.annotation.PostConstruct;
import jakarta.annotation.PreDestroy;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.transaction.Transactional;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.io.*;
import java.nio.file.DirectoryStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;
import java.util.Collections;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

@ApplicationScoped
public class HlsService {

    private static final Logger LOG = LoggerFactory.getLogger(HlsService.class);
    private static final String VIDEO_VARIANT = "video_stream";
    private static final boolean USE_FMP4_HLS = true;
    private static final int MAX_ACTIVE_SESSIONS = 8;
    private static final int HW_ENCODER_MAX_RETRIES = 3;

    /**
     * ISO 639-2 (bibliographic) â†’ ISO 639-1 (2-letter) for the SUBTITLES LANGUAGE attribute.
     */
    private static final Map<String, String> ISO_639_2_TO_1 = Map.ofEntries(
        Map.entry("aar", "aa"), Map.entry("abk", "ab"), Map.entry("afr", "af"),
        Map.entry("amh", "am"), Map.entry("ara", "ar"), Map.entry("arg", "an"),
        Map.entry("asm", "as"), Map.entry("ava", "av"), Map.entry("ave", "ae"),
        Map.entry("aym", "ay"), Map.entry("aze", "az"), Map.entry("bak", "ba"),
        Map.entry("bam", "bm"), Map.entry("bel", "be"), Map.entry("ben", "bn"),
        Map.entry("bis", "bi"), Map.entry("bod", "bo"), Map.entry("bos", "bs"),
        Map.entry("bre", "br"), Map.entry("bul", "bg"), Map.entry("cat", "ca"),
        Map.entry("ces", "cs"), Map.entry("cha", "ch"), Map.entry("che", "ce"),
        Map.entry("chu", "cu"), Map.entry("chv", "cv"), Map.entry("cor", "kw"),
        Map.entry("cos", "co"), Map.entry("cre", "cr"), Map.entry("cym", "cy"),
        Map.entry("dan", "da"), Map.entry("deu", "de"), Map.entry("div", "dv"),
        Map.entry("dzo", "dz"), Map.entry("ell", "el"), Map.entry("eng", "en"),
        Map.entry("epo", "eo"), Map.entry("est", "et"), Map.entry("eus", "eu"),
        Map.entry("ewe", "ee"), Map.entry("fao", "fo"), Map.entry("fas", "fa"),
        Map.entry("fij", "fj"), Map.entry("fin", "fi"), Map.entry("fra", "fr"),
        Map.entry("fry", "fy"), Map.entry("ful", "ff"), Map.entry("gla", "gd"),
        Map.entry("gle", "ga"), Map.entry("glg", "gl"), Map.entry("glv", "gv"),
        Map.entry("grn", "gn"), Map.entry("guj", "gu"), Map.entry("hat", "ht"),
        Map.entry("hau", "ha"), Map.entry("heb", "he"), Map.entry("her", "hz"),
        Map.entry("hin", "hi"), Map.entry("hmo", "ho"), Map.entry("hrv", "hr"),
        Map.entry("hun", "hu"), Map.entry("hye", "hy"), Map.entry("ibo", "ig"),
        Map.entry("ido", "io"), Map.entry("iii", "ii"), Map.entry("iku", "iu"),
        Map.entry("ile", "ie"), Map.entry("ina", "ia"), Map.entry("ind", "id"),
        Map.entry("ipk", "ik"), Map.entry("isl", "is"), Map.entry("ita", "it"),
        Map.entry("jav", "jv"), Map.entry("jpn", "ja"), Map.entry("kal", "kl"),
        Map.entry("kan", "kn"), Map.entry("kas", "ks"), Map.entry("kat", "ka"),
        Map.entry("kau", "kr"), Map.entry("kaz", "kk"), Map.entry("khm", "km"),
        Map.entry("kik", "ki"), Map.entry("kin", "rw"), Map.entry("kir", "ky"),
        Map.entry("kom", "kv"), Map.entry("kon", "kg"), Map.entry("kor", "ko"),
        Map.entry("kua", "kj"), Map.entry("kur", "ku"), Map.entry("lao", "lo"),
        Map.entry("lat", "la"), Map.entry("lav", "lv"), Map.entry("lim", "li"),
        Map.entry("lin", "ln"), Map.entry("lit", "lt"), Map.entry("ltz", "lb"),
        Map.entry("lub", "lu"), Map.entry("lug", "lg"), Map.entry("mah", "mh"),
        Map.entry("mal", "ml"), Map.entry("mar", "mr"), Map.entry("mkd", "mk"),
        Map.entry("mlg", "mg"), Map.entry("mlt", "mt"), Map.entry("mon", "mn"),
        Map.entry("mri", "mi"), Map.entry("msa", "ms"), Map.entry("mya", "my"),
        Map.entry("nau", "na"), Map.entry("nav", "nv"), Map.entry("nbl", "nr"),
        Map.entry("nde", "nd"), Map.entry("ndo", "ng"), Map.entry("nep", "ne"),
        Map.entry("nld", "nl"), Map.entry("nno", "nn"), Map.entry("nob", "nb"),
        Map.entry("nor", "no"), Map.entry("nya", "ny"), Map.entry("oci", "oc"),
        Map.entry("oji", "oj"), Map.entry("ori", "or"), Map.entry("orm", "om"),
        Map.entry("oss", "os"), Map.entry("pan", "pa"), Map.entry("pli", "pi"),
        Map.entry("pol", "pl"), Map.entry("por", "pt"), Map.entry("pus", "ps"),
        Map.entry("que", "qu"), Map.entry("roh", "rm"), Map.entry("ron", "ro"),
        Map.entry("run", "rn"), Map.entry("rus", "ru"), Map.entry("sag", "sg"),
        Map.entry("san", "sa"), Map.entry("sin", "si"), Map.entry("slk", "sk"),
        Map.entry("slv", "sl"), Map.entry("sme", "se"), Map.entry("smo", "sm"),
        Map.entry("sna", "sn"), Map.entry("snd", "sd"), Map.entry("som", "so"),
        Map.entry("sot", "st"), Map.entry("spa", "es"), Map.entry("sqi", "sq"),
        Map.entry("srd", "sc"), Map.entry("srp", "sr"), Map.entry("ssw", "ss"),
        Map.entry("sun", "su"), Map.entry("swa", "sw"), Map.entry("swe", "sv"),
        Map.entry("tah", "ty"), Map.entry("tam", "ta"), Map.entry("tat", "tt"),
        Map.entry("tel", "te"), Map.entry("tgk", "tg"), Map.entry("tgl", "tl"),
        Map.entry("tha", "th"), Map.entry("tir", "ti"), Map.entry("ton", "to"),
        Map.entry("tsn", "tn"), Map.entry("tso", "ts"), Map.entry("tuk", "tk"),
        Map.entry("tur", "tr"), Map.entry("twi", "tw"), Map.entry("uig", "ug"),
        Map.entry("ukr", "uk"), Map.entry("urd", "ur"), Map.entry("uzb", "uz"),
        Map.entry("ven", "ve"), Map.entry("vie", "vi"), Map.entry("vol", "vo"),
        Map.entry("wln", "wa"), Map.entry("wol", "wo"), Map.entry("xho", "xh"),
        Map.entry("yid", "yi"), Map.entry("yor", "yo"), Map.entry("zha", "za"),
        Map.entry("zul", "zu"),
        // Legacy / alternate bibliographic codes still seen in ffprobe tags
        Map.entry("alb", "sq"), Map.entry("arm", "hy"), Map.entry("baq", "eu"),
        Map.entry("bur", "my"), Map.entry("chi", "zh"), Map.entry("cze", "cs"),
        Map.entry("dut", "nl"), Map.entry("fre", "fr"), Map.entry("geo", "ka"),
        Map.entry("ger", "de"), Map.entry("gre", "el"), Map.entry("ice", "is"),
        Map.entry("mac", "mk"), Map.entry("mao", "mi"), Map.entry("may", "ms"),
        Map.entry("per", "fa"), Map.entry("rum", "ro"), Map.entry("slo", "sk"),
        Map.entry("tib", "bo"), Map.entry("wel", "cy"),
        // JMedia-specific codes
        Map.entry("spl", "es")
    );

    private static class VariantConfig {
        final String name;
        final int height;
        final int bandwidth;
        final boolean useHardware;
        /** Actual video codec this variant's playlist declares and FFmpeg produces
         *  ({@code copy}/{@code h264}). */
        final String outputCodec;

        VariantConfig(String name, int height, int bandwidth, boolean useHardware) {
            this(name, height, bandwidth, useHardware, TranscodingService.CODEC_COPY);
        }

        VariantConfig(String name, int height, int bandwidth, boolean useHardware, String outputCodec) {
            this.name = name;
            this.height = height;
            this.bandwidth = bandwidth;
            this.useHardware = useHardware;
            this.outputCodec = outputCodec;
        }
    }

    private List<VariantConfig> determineVariants(Video video, int qualityHeight, String outputCodec) {
        int sourceHeight = 1080;
        try {
            if (video.resolution != null && video.resolution.contains("x")) {
                sourceHeight = Integer.parseInt(video.resolution.split("x")[1]);
            }
        } catch (Exception ignored) {}

        if (qualityHeight > 0) {
            int h = Math.min(qualityHeight, sourceHeight);
            return Collections.singletonList(new VariantConfig(VIDEO_VARIANT, h, 3000000, true, outputCodec));
        }

        // Default: remux natively when the client proved it can decode the source
        // codec AND every stream is directly compatible (H.264/HEVC video +
        // copyable audio) so Apple TV-class clients get progressive-like start
        // times with subtitles; otherwise cap at 720p and transcode. Higher
        // qualities are only used when explicitly selected.
        if (TranscodingService.CODEC_COPY.equals(outputCodec) && isCopyEligibleVideo(video)) {
            return Collections.singletonList(new VariantConfig(VIDEO_VARIANT, sourceHeight, 8000000, true, outputCodec));
        }
        int defaultHeight = Math.min(720, sourceHeight);
        return Collections.singletonList(new VariantConfig(VIDEO_VARIANT, defaultHeight, 1000000, true, outputCodec));
    }

    /**
     * Copy eligibility on the {@code Video} entity, mirroring
     * {@link #isEligibleForCopyMode(HlsSession, VariantConfig)} minus the variant-height
     * check (the caller sets the variant to the source height when this returns true).
     * Incompatible codecs (AV1/VP9 video, PCM/FLAC/TrueHD audio, â€¦) return false and
     * keep the 720p transcode path.
     */
    private boolean isCopyEligibleVideo(Video video) {
        if (video == null || video.videoCodec == null) return false;
        String lower = video.videoCodec.toLowerCase();
        boolean isH264 = lower.contains("h264") || lower.contains("avc");
        boolean isHevc = lower.contains("hevc") || lower.contains("h265");
        if (!isH264 && !isHevc) return false;
        if (video.audioTracks != null) {
            for (AudioTrack track : video.audioTracks) {
                if (!isCopyableCodec(track.codec)) return false;
            }
        }
        return true;
    }

    @Inject VideoService videoService;
    @Inject SettingsService settingsService;
    @Inject FFmpegDiscoveryService ffmpegDiscoveryService;
    @Inject GpuScheduler gpuScheduler;
    @Inject XtreamSessionService xtreamSessionService;
    @Inject SubtitleTrackService subtitleTrackService;
    @Inject PgsOcrService pgsOcrService;
    @Inject TranscodingService transcodingService;
    @Inject KeyframeIndexService keyframeIndexService;
    @Inject HdrToneMapService hdrToneMapService;

    private final Map<String, HlsSession> activeSessions = new ConcurrentHashMap<>();
    private Path hlsBasePath;

    public HlsSession createSession(Long videoId, double startSeconds, Long profileId, String deviceToken) throws IOException {
        return createSession(videoId, startSeconds, profileId, null, null, deviceToken, null, null);
    }

    public HlsSession createSession(Long videoId, double startSeconds, Long profileId, Integer preferredAudioTrackIndex, String deviceToken) throws IOException {
        return createSession(videoId, startSeconds, profileId, preferredAudioTrackIndex, null, deviceToken, null, null);
    }

    public HlsSession createSession(Long videoId, double startSeconds, Long profileId, Integer preferredAudioTrackIndex, Integer qualityHeight, String deviceToken) throws IOException {
        return createSession(videoId, startSeconds, profileId, preferredAudioTrackIndex, qualityHeight, deviceToken, null, null);
    }

    /**
     * @param codecsParam client capability payload ({@code ?codecs=hevc,av1}); null/blank
     *                    for legacy clients, whose HEVC support is inferred from the UA
     * @param userAgent   used only to infer capabilities when {@code codecsParam} is empty
     */
    @Transactional
    public HlsSession createSession(Long videoId, double startSeconds, Long profileId, Integer preferredAudioTrackIndex,
                                    Integer qualityHeight, String deviceToken, String codecsParam, String userAgent) throws IOException {
        return createSession(videoId, startSeconds, profileId, preferredAudioTrackIndex, qualityHeight,
                deviceToken, codecsParam, userAgent, null);
    }

    /**
     * @param audioCodecsParam client audio capability payload
     *                         ({@code ?audioCodecs=ac3,eac3}); null for legacy
     *                         clients, empty for "supports none". AC-3/E-AC-3
     *                         copy mode is disabled unless the client proved it
     *                         can decode them.
     */
    @Transactional
    public HlsSession createSession(Long videoId, double startSeconds, Long profileId, Integer preferredAudioTrackIndex,
                                    Integer qualityHeight, String deviceToken, String codecsParam, String userAgent,
                                    String audioCodecsParam) throws IOException {
        return createSessionInternal(videoId, startSeconds, profileId, preferredAudioTrackIndex, qualityHeight,
                deviceToken, codecsParam, userAgent, audioCodecsParam, null);
    }

    /**
     * Server-side Xtream session. The Xtream path already authenticated the
     * client's credentials; its HLS sub-requests carry only the session id, so
     * the session records that it is an Xtream session and may be read without
     * a JMedia cookie. The REST create endpoint never sets this flag, so a web
     * caller cannot opt into the cookie-less branch.
     *
     * No @Transactional: this path historically ran outside a transaction (the
     * old 6-arg overload self-invoked the annotated method), and the reads here
     * span the video unit only. Wrapping it would risk enlisting two
     * persistence units in one transaction.
     */
    public HlsSession createXtreamSession(Long videoId, double startSeconds, String deviceToken,
                                          String xtreamSessionId) throws IOException {
        return createSessionInternal(videoId, startSeconds, null, null, null, deviceToken, null, null, null,
                xtreamSessionId);
    }

    private HlsSession createSessionInternal(Long videoId, double startSeconds, Long profileId,
                                             Integer preferredAudioTrackIndex, Integer qualityHeight,
                                             String deviceToken, String codecsParam, String userAgent,
                                             String audioCodecsParam, String xtreamSessionId) throws IOException {
        String safeDeviceToken = (deviceToken != null && !deviceToken.isBlank()) ? deviceToken : "unknown";
        // Include profileId so different profiles never share a key; append a
        // random nonce so two anonymous clients playing the same video cannot collide.
        String profilePart = profileId != null ? String.valueOf(profileId) : "anon";
        // Full 128-bit nonce: the session id travels in HLS playlist/segment URLs
        // and is the read capability for Xtream clients, so 32 bits was too
        // little. The vid-{videoId}-{device}-{profile}-{nonce} shape is kept.
        String nonce = UUID.randomUUID().toString().replace("-", "");
        String sessionId = "vid-" + videoId + "-" + safeDeviceToken + "-" + profilePart + "-" + nonce;

        // The random nonce keeps the sessionId unique (Xtream/external clients depend on the
        // vid-{videoId}-{device}-{profile}-{nonce} format), so a plain map lookup can never find
        // a prior session. Instead, deterministically scan for an existing session for the same
        // video+device+profile and destroy it first â€” otherwise every re-create spawns a duplicate
        // transcode and orphans the previous FFmpeg process. The scan happens below, once the
        // output codec is known, so a device whose capabilities changed also gets a fresh session.

        Video video = videoService.findById(videoId);
        if (video == null) throw new IOException("Video not found: " + videoId);

        // Re-sync subtitle tracks before snapshotting them into the HLS session so IPTV/Xtream
        // clients playing the master playlist see freshly discovered subtitles (external sidecars,
        // AI-generated, Subs/ subfolders). Discovery is best-effort: if it fails, keep whatever was
        // already persisted and stream on â€” never block session creation on subtitle discovery.
        if (video.path != null && !video.path.isBlank()) {
            try {
                subtitleTrackService.refreshSubtitleTracks(video);
            } catch (Exception e) {
                LOG.warn("Subtitle discovery failed for video {} ({}); continuing with persisted subtitle tracks", videoId, video.title, e);
            }
        }

        Path sessionDir = getHlsBasePath().resolve(sessionId).toAbsolutePath();
        Files.createDirectories(sessionDir);
        cleanupSessionDirectory(sessionDir);
        List<AudioTrack> audioTracks = video.audioTracks != null ? new ArrayList<>(video.audioTracks) : new ArrayList<>();
        List<SubtitleTrack> subtitleTracks = video.subtitleTracks != null ? new ArrayList<>(video.subtitleTracks) : new ArrayList<>();
        HlsSession session = new HlsSession(sessionId, video, audioTracks, subtitleTracks, sessionDir, startSeconds);
        session.deviceToken = safeDeviceToken;
        session.profileId = profileId;
        session.xtreamSessionId = xtreamSessionId;

        // Capability-driven output codec: the session only copies the source when
        // the client proved it can decode it; otherwise it transcodes to H.264.
        // HEVC is deliberately never an HLS *transcode* target: a hardware-HEVC
        // failure would silently fall back to software H.264 while the master
        // playlist still declared hvc1, so the declared CODECS would lie. HEVC is
        // served by copy only (the source is already HEVC and Apple decodes it).
        java.util.Set<String> clientCodecs = TranscodingService.parseClientCodecs(codecsParam);
        String resolvedCodec = transcodingService.resolveOutputCodec(
                video, userAgent, clientCodecs, qualityHeight != null ? qualityHeight : 0, false);
        String outputCodec = TranscodingService.CODEC_HEVC.equals(resolvedCodec)
                ? TranscodingService.CODEC_H264
                : resolvedCodec;
        session.outputCodec = outputCodec;
        // A copy-mode encoder starts on the keyframe at or before the request,
        // not on the request itself. Report that real origin so the clock and
        // subtitles line up (the GOP distance is the classic "subs are a second
        // out" offset, and it changes on every seek).
        session.effectiveStartSeconds = resolveEffectiveStart(video, startSeconds, outputCodec);
        session.audioCodecsParam = audioCodecsParam;
        session.userAgent = userAgent;
        LOG.info("HLS session {} output codec: {} (source {}, client codecs {}, client audio codecs {}, ua={})",
                sessionId, outputCodec, video.videoCodec, clientCodecs, audioCodecsParam, userAgent);

        // Destroy a previous session for the same video/device/profile/codec so a
        // re-create never spawns a duplicate transcode or orphans an FFmpeg process.
        HlsSession existing = findSessionByVideoDeviceProfile(videoId, safeDeviceToken, profileId, outputCodec);
        if (existing != null) {
            LOG.info("Destroying existing HLS session {} for same video/device/profile/codec re-creation", existing.sessionId);
            endXtreamLinkedSession(existing, "disconnected");
            destroySession(existing.sessionId);
        }
        
        if (qualityHeight != null && qualityHeight > 0) {
            session.qualityHeight = qualityHeight;
            LOG.info("HLS session created with quality height: {}p", qualityHeight);
        }
        
        // Set preferred audio track if specified
        if (preferredAudioTrackIndex != null && preferredAudioTrackIndex >= 0) {
            session.setPreferredAudioTrackIndex(preferredAudioTrackIndex);
            LOG.info("HLS session created with preferred audio track index: {}", preferredAudioTrackIndex);
        } else {
            // No explicit track requested: fall back to the stored preference
            // (defaultAudioTrackId, else best match for the preferred language)
            // so clients that persist a choice via /audio-preference get it
            // without rebuilding the session. Explicit param always wins.
            try {
                Long effectiveId = videoService.getEffectiveDefaultAudioTrackId(video);
                if (effectiveId != null) {
                    for (Models.Video.AudioTrack track : audioTracks) {
                        if (track != null && effectiveId.equals(track.id)
                                && track.trackIndex != null && track.trackIndex >= 0) {
                            session.setPreferredAudioTrackIndex(track.trackIndex);
                            LOG.info("HLS session using stored audio preference: track id {} (index {})",
                                    effectiveId, track.trackIndex);
                            break;
                        }
                    }
                }
            } catch (Exception e) {
                LOG.warn("Stored audio preference lookup failed for video {}: {}; continuing with default",
                        videoId, e.getMessage());
            }
        }
        
        // Evict oldest session if at capacity so a new request is never rejected
        if (activeSessions.size() >= MAX_ACTIVE_SESSIONS) {
            String oldestKey = null;
            long oldestTime = Long.MAX_VALUE;
            for (Map.Entry<String, HlsSession> e : activeSessions.entrySet()) {
                if (e.getValue().createdAt < oldestTime) {
                    oldestTime = e.getValue().createdAt;
                    oldestKey = e.getKey();
                }
            }
            if (oldestKey != null) {
                LOG.info("Evicting oldest HLS session {} to make room (cap={})", oldestKey, MAX_ACTIVE_SESSIONS);
                destroySession(oldestKey);
            }
        }

        int qh = (qualityHeight != null && qualityHeight > 0) ? qualityHeight : 0;
        List<VariantConfig> variants = determineVariants(video, qh, outputCodec);
        session.variants = variants;

        activeSessions.put(sessionId, session);

        for (VariantConfig variant : variants) {
            startVariantEncoder(session, variant, profileId);
        }
        return session;
    }

    /** Live session for access checks and for the activity snapshot. */
    public HlsSession getSession(String sessionId) {
        return sessionId != null ? activeSessions.get(sessionId) : null;
    }

    /**
     * Read-only snapshot of the live HLS sessions for the activity board. Basic
     * video columns only: {@code HlsSession.video} is a detached entity and its
     * LAZY track collections must never be touched here.
     */
    public java.util.List<java.util.Map<String, Object>> snapshotSessions() {
        long now = System.currentTimeMillis();
        java.util.List<java.util.Map<String, Object>> out = new java.util.ArrayList<>();
        for (HlsSession s : new java.util.ArrayList<>(activeSessions.values())) {
            if (s == null) continue;
            java.util.Map<String, Object> m = new java.util.LinkedHashMap<>();
            m.put("sessionId", s.sessionId);
            m.put("profileId", s.profileId);
            m.put("xtreamSessionId", s.xtreamSessionId);
            m.put("deviceToken", s.deviceToken);
            m.put("state", s.state != null ? s.state.name() : null);
            m.put("outputCodec", s.outputCodec);
            m.put("qualityHeight", s.qualityHeight);
            m.put("startSeconds", s.effectiveStartSeconds);
            m.put("createdAt", s.createdAt);
            m.put("lastAccessed", s.lastAccessed);
            m.put("stale", now - s.lastAccessed > 60_000L);
            m.put("encoders", s.activeEncoderCount());
            java.util.Map<String, String> progress = null;
            int progressHeight = -1;
            for (java.util.Map.Entry<String, java.util.Map<String, String>> e : s.encoderProgress.entrySet()) {
                java.util.Map<String, String> p = e.getValue();
                if (p == null || p.get("speed") == null) continue;
                int height = 0;
                if (s.variants != null) {
                    for (VariantConfig v : s.variants) {
                        if (v.name != null && v.name.equals(e.getKey())) {
                            height = v.height;
                            break;
                        }
                    }
                }
                if (progress == null || height > progressHeight) {
                    progress = p;
                    progressHeight = height;
                }
            }
            if (progress != null) {
                m.put("speed", progress.get("speed"));
                m.put("fps", progress.get("fps"));
                m.put("bitrate", progress.get("bitrate"));
                m.put("outTimeMs", progress.get("out_time_ms"));
            }
            if (s.variants != null && !s.variants.isEmpty()) {
                VariantConfig v = s.variants.get(0);
                m.put("outputHeight", v.height);
                m.put("outputBandwidth", v.bandwidth);
                m.put("outputCodec", v.outputCodec);
            }
            if (s.video != null) {
                m.put("videoId", s.video.id);
                m.put("title", s.video.title);
                m.put("seriesTitle", s.video.seriesTitle);
                m.put("seasonNumber", s.video.seasonNumber);
                m.put("episodeNumber", s.video.episodeNumber);
                m.put("sourceResolution", s.video.resolution);
                m.put("sourceBitrate", s.video.bitrate);
                m.put("sourceSize", s.video.size);
                m.put("sourceVideoCodec", s.video.videoCodec);
                m.put("sourceAudioCodec", s.video.audioCodec);
                m.put("durationSeconds", s.video.duration != null ? s.video.duration / 1000.0 : 0.0);
            }
            out.add(m);
        }
        return out;
    }

    private HlsSession findSessionByVideoDeviceProfile(Long videoId, String deviceToken, Long profileId) {
        for (HlsSession session : activeSessions.values()) {
            if (matchesVideoDeviceProfile(session, videoId, deviceToken, profileId)) {
                return session;
            }
        }
        return null;
    }

    /** Same-video/device/profile lookup, now also codec-qualified: a re-created
     *  session for a device whose capabilities changed (e.g. an updated browser
     *  that now proves HEVC) must not inherit the previous session's variants. */
    private HlsSession findSessionByVideoDeviceProfile(Long videoId, String deviceToken, Long profileId,
                                                       String outputCodec) {
        for (HlsSession session : activeSessions.values()) {
            if (matchesVideoDeviceProfile(session, videoId, deviceToken, profileId, outputCodec)) {
                return session;
            }
        }
        return null;
    }

    private boolean matchesVideoDeviceProfile(HlsSession session, Long videoId, String deviceToken, Long profileId) {
        return matchesVideoDeviceProfile(session, videoId, deviceToken, profileId, null);
    }

    private boolean matchesVideoDeviceProfile(HlsSession session, Long videoId, String deviceToken, Long profileId,
                                              String outputCodec) {
        if (session == null || session.video == null || videoId == null) return false;
        if (!videoId.equals(session.video.id)) return false;
        String sessionDevice = session.deviceToken != null ? session.deviceToken : "unknown";
        if (!sessionDevice.equals(deviceToken)) return false;
        Long sessionProfile = session.profileId != null ? session.profileId : -1L;
        Long targetProfile = profileId != null ? profileId : -1L;
        if (!sessionProfile.equals(targetProfile)) return false;
        // null = legacy caller: match on identity only, as before.
        return outputCodec == null || outputCodec.equals(session.outputCodec);
    }

    private void startVariantEncoder(HlsSession session, VariantConfig variant, Long profileId) {
        if (!variant.useHardware) {
            try {
                launchAndMonitorVariantEncoder(session, variant, profileId, false);
            } catch (IOException e) {
                LOG.error("Failed to start SW encoder for session {} variant {}: {}", session.sessionId, variant.name, e.getMessage());
            }
            return;
        }
        startHwEncoder(session, variant, profileId);
    }

    private void launchAndMonitorVariantEncoder(HlsSession session, VariantConfig variant, Long profileId, boolean useHardware) throws IOException {
        Process process = startVariantEncoderProcess(session, variant, profileId, useHardware);
        // Register and monitor immediately. startEncoderMonitor owns the early-exit
        // handling (retry with backoff, hardwareâ†’software fallback) and normal
        // completion (finalize). The old 2s sleep serialized this work onto the
        // session-creation request for no benefit.
        session.addProcess(variant.name, process);
        startEncoderMonitor(session, variant, profileId, process, useHardware);
        LOG.info("Started HLS encoder for session {} variant {} ({}acceleration)", session.sessionId, variant.name, useHardware ? "HW " : "software ");
    }

    // â”€â”€ HW encoder: clean restart with background retry loop â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

    private void startHwEncoder(HlsSession session, VariantConfig variant, Long profileId) {
        if (session.stopped) return;
        String vName = variant.name;
        LOG.info("Starting HW encoder for session {} variant {}", session.sessionId, vName);

        cleanVariantFiles(session, vName);

        try {
            Process process = startVariantEncoderProcess(session, variant, profileId, true);
            // Register and monitor immediately. The monitor already handles an
            // early exit (crash â†’ retry/fallback, code 0 â†’ finalize). Blocking the
            // session-creation request here for 2s only delayed the client's first
            // playlist fetch; the encoder runs in the background either way.
            session.addProcess(vName, process);
            startHwMonitor(session, variant, profileId, process);
        } catch (IOException e) {
            LOG.error("Failed to start HW encoder for {}: {}", vName, e.getMessage());
            scheduleHwRetry(session, variant, profileId);
        }
    }

    private void fallBackToSoftwareEncoder(HlsSession session, VariantConfig variant, Long profileId) {
        LOG.warn("Falling back to software encoder for session {} variant {}", session.sessionId, variant.name);
        cleanVariantFiles(session, variant.name);
        try {
            launchAndMonitorVariantEncoder(session, variant, profileId, false);
        } catch (IOException e) {
            session.state = SessionState.FAILED;
            LOG.error("Failed to start software encoder for session {} variant {}: {}", session.sessionId, variant.name, e.getMessage());
        }
    }

    private String truncateForLog(String s) {
        if (s == null) return "";
        String t = s.trim();
        return t.length() > 500 ? t.substring(0, 500) + "..." : t;
    }

    private void endXtreamLinkedSession(HlsSession session, String reason) {
        if (session != null && session.deviceToken != null) {
            xtreamSessionService.endByDeviceToken(session.deviceToken, reason);
        }
    }

    /** Appends #EXT-X-ENDLIST so HLS clients stop at the end of a completed stream. */
    private void finalizePlaylist(HlsSession session, String variantName) {
        // Encoder exited 0: the variant is a complete, valid VOD â€” all segments
        // on disk, playlist ended. Mark it so cleanup keeps serving files while
        // the client is still reading instead of deleting them as "abandoned".
        session.completedNormally = true;
        try {
            Path playlistFile = session.sessionDir.resolve(variantName + ".m3u8");
            if (!Files.exists(playlistFile)) {
                return;
            }
            String content = Files.readString(playlistFile);
            if (!content.contains("#EXT-X-ENDLIST")) {
                Files.writeString(playlistFile, content + "#EXT-X-ENDLIST\n");
                LOG.info("Finalized HLS playlist for session {} variant {} (#EXT-X-ENDLIST added)", session.sessionId, variantName);
            }
        } catch (IOException e) {
            LOG.warn("Failed to finalize playlist for session {} variant {}: {}", session.sessionId, variantName, e.getMessage());
        }
        // A clean EOF means the Xtream stream finished; endSession is idempotent so
        // multiple variants calling this are harmless.
        endXtreamLinkedSession(session, "completed");
    }

    private void startHwMonitor(HlsSession session, VariantConfig variant, Long profileId, Process process) {
        String vName = variant.name;
        Thread monitor = new Thread(() -> {
            try (BufferedReader reader = new BufferedReader(new InputStreamReader(process.getInputStream()))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    LOG.debug("[ffmpeg {}] {}", vName, line);
                }
            } catch (IOException e) {
                LOG.warn("Error reading ffmpeg output for {}: {}", vName, e.getMessage());
            }
            try {
                process.waitFor();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            int exitCode = process.exitValue();
            session.removeProcess(vName);
            session.lastRestartTimes.put(vName, System.currentTimeMillis());

            // Exit code 0 means the encoder finished the whole stream (VOD
            // end-of-file): finalize the playlist and stop â€” do NOT restart.
            if (exitCode == 0) {
                LOG.info("HLS encoder {} for session {} finished normally, stream complete", vName, session.sessionId);
                finalizePlaylist(session, vName);
                return;
            }

            int attempt = session.getRestartCount(vName) + 1;
            session.incrementRestartCount(vName);
            if (attempt >= HW_ENCODER_MAX_RETRIES) {
                LOG.warn("HW encoder {} exited (code {}), {} consecutive failures, falling back to software", vName, exitCode, attempt);
                fallBackToSoftwareEncoder(session, variant, profileId);
            } else {
                LOG.warn("HW encoder {} exited (code {}), will retry in 10s (attempt {}/{})", vName, exitCode, attempt, HW_ENCODER_MAX_RETRIES);
                scheduleHwRetry(session, variant, profileId);
            }
        });
        monitor.setDaemon(true);
        monitor.start();
    }

    private void scheduleHwRetry(HlsSession session, VariantConfig variant, Long profileId) {
        if (session.stopped) return;
        session.lastRestartTimes.put(variant.name, System.currentTimeMillis());
        hwRetryExecutor.schedule(() -> {
            if (session.stopped) return;
            startHwEncoder(session, variant, profileId);
        }, 10, TimeUnit.SECONDS);
    }

    private void cleanVariantFiles(HlsSession session, String variantName) {
        Path dir = session.sessionDir;
        if (!Files.exists(dir)) return;
        try (DirectoryStream<Path> stream = Files.newDirectoryStream(dir, variantName + "_*.m4s")) {
            for (Path entry : stream) {
                Files.deleteIfExists(entry);
            }
        } catch (IOException e) {
            LOG.warn("Failed to clean segment files for {}: {}", variantName, e.getMessage());
        }
        try (DirectoryStream<Path> stream = Files.newDirectoryStream(dir, variantName + "_*.ts")) {
            for (Path entry : stream) {
                Files.deleteIfExists(entry);
            }
        } catch (IOException e) {
            LOG.warn("Failed to clean TS segment files for {}: {}", variantName, e.getMessage());
        }
        try {
            Files.deleteIfExists(dir.resolve(variantName + "_init.mp4"));
        } catch (IOException e) {
            LOG.warn("Failed to clean init file for {}: {}", variantName, e.getMessage());
        }
        try {
            Files.deleteIfExists(dir.resolve(variantName + ".m3u8"));
        } catch (IOException e) {
            LOG.warn("Failed to clean playlist for {}: {}", variantName, e.getMessage());
        }
    }

    private Process startVariantEncoderProcess(HlsSession session, VariantConfig variant, Long profileId, boolean useHardware) throws IOException {
        String resolvedPath = resolveVideoPath(session.video.path);
        String ffmpegPath = ffmpegDiscoveryService.findFFmpegExecutable();
        if (ffmpegPath == null) {
            throw new IOException("FFmpeg executable not found");
        }

        // Determine encoder first to match decoder output format. The family is
        // the variant's actual output codec: asking for an HEVC encoder when the
        // playlist declares H.264 (or vice versa) breaks the declared CODECS.
        String hwEncoder = "libx264";
        if (useHardware) {
            String family = TranscodingService.CODEC_HEVC.equals(variant.outputCodec)
                    ? TranscodingService.CODEC_HEVC : TranscodingService.CODEC_H264;
            String detected = ffmpegDiscoveryService.detectHardwareEncoder(family);
            if (detected != null) {
                hwEncoder = detected;
            } else if (TranscodingService.CODEC_HEVC.equals(family)) {
                LOG.warn("No hardware HEVC encoder for HLS variant {} â€” software HEVC is never used for live encoding",
                        variant.name);
            }
        }

        // â”€â”€ Fast path: direct-stream copy for compatible H.264+AAC/AC3 sources â”€â”€
        if (isEligibleForCopyMode(session, variant)) {
            List<String> copyCommand = new ArrayList<>();
            copyCommand.add(ffmpegPath);
            copyCommand.add("-v"); copyCommand.add("error");
            copyCommand.add("-hide_banner");
            copyCommand.add("-ss"); copyCommand.add(startAtArg(session.startSeconds));
            copyCommand.add("-i"); copyCommand.add(resolvedPath);
            copyCommand.add("-map"); copyCommand.add("0:v:0");
            copyCommand.add("-c:v"); copyCommand.add("copy");
            // Apple players require the hvc1 sample entry for HEVC in fMP4
            // (many library files are hev1-tagged); never tag H.264 as hvc1.
            String copyVideoCodec = session.video != null ? session.video.videoCodec : null;
            if (copyVideoCodec != null) {
                String copyLower = copyVideoCodec.toLowerCase();
                if (copyLower.contains("hevc") || copyLower.contains("h265")) {
                    copyCommand.add("-tag:v"); copyCommand.add("hvc1");
                }
            }
            if (session.audioTracks.isEmpty()) {
                copyCommand.add("-map"); copyCommand.add("0:a?");
            } else if (session.audioTracks.size() == 1) {
                // trackIndex is ffprobe's global stream index; 0:a:N is audio-relative and fails when audio isn't stream 0
                copyCommand.add("-map"); copyCommand.add("0:" + session.audioTracks.get(0).trackIndex);
            } else {
                copyCommand.add("-map"); copyCommand.add("0:a?");
            }
            // Video is always copied here; audio is copied only when this client
            // can decode every track (AC-3/E-AC-3 are gated on the client probe).
            // Otherwise re-encode just the audio to AAC to keep the video copy cheap.
            boolean copyAllAudio = true;
            if (!session.audioTracks.isEmpty()) {
                for (AudioTrack track : session.audioTracks) {
                    if (!isCopyableAudioForSession(session, track.codec)) {
                        copyAllAudio = false;
                        break;
                    }
                }
            }
            copyCommand.add("-c:a"); copyCommand.add(copyAllAudio ? "copy" : "aac");
            if (!copyAllAudio) {
                copyCommand.add("-b:a"); copyCommand.add("128k");
                copyCommand.add("-ac"); copyCommand.add("2");
            }
            copyCommand.add("-f"); copyCommand.add("hls");
            copyCommand.add("-hls_time"); copyCommand.add("6");
            copyCommand.add("-hls_list_size"); copyCommand.add("0");
            if (USE_FMP4_HLS) {
                // No split_by_time: with -c:v copy, time splits cut mid-GOP and serve
                // dependent segments (the master declares INDEPENDENT-SEGMENTS).
                copyCommand.add("-hls_flags"); copyCommand.add("append_list+omit_endlist");
                copyCommand.add("-hls_segment_type"); copyCommand.add("fmp4");
                copyCommand.add("-hls_fmp4_init_filename"); copyCommand.add(variant.name + "_init.mp4");
                copyCommand.add("-hls_segment_filename");
                copyCommand.add(variant.name + "_%04d.m4s");
            } else {
                copyCommand.add("-hls_flags"); copyCommand.add("append_list+omit_endlist");
                copyCommand.add("-hls_segment_filename");
                copyCommand.add(variant.name + "_%05d.ts");
            }
            copyCommand.add(variant.name + ".m3u8");

            String copyAudioCodec = session.audioTracks.isEmpty() ? "none" : session.audioTracks.get(0).codec;
            LOG.info("[HLS] session={} variant={} encoder=copy height={} hw=false audio={}({})",
                session.sessionId, variant.name, variant.height,
                copyAllAudio ? "copy" : "aac", copyAudioCodec);
            if (copyAllAudio && copyAudioCodec != null && !copyAudioCodec.toLowerCase().contains("aac")) {
                LOG.warn("[HLS] session={} master declares AAC but copies non-AAC audio {}; hls.js/MSE will reject it",
                    session.sessionId, copyAudioCodec);
            }
            LOG.info("Starting HLS copy-mode encoder for session {} variant {}: {}", session.sessionId, variant.name, String.join(" ", copyCommand));

            ProcessBuilder pb = new ProcessBuilder(copyCommand);
            pb.directory(session.sessionDir.toFile());
            pb.redirectErrorStream(true);
            // Copy mode still needs the per-track WebVTT segmenters for the SUBTITLES renditions.
            createSubtitleStreams(session);
            return pb.start();
        }

        List<String> command = new ArrayList<>();
        command.add(ffmpegPath);
        // Global: emit machine-readable progress (speed/fps/bitrate) on stderr.
        // Must precede the output; options after the last output are rejected.
        command.add("-progress"); command.add("pipe:2");
        command.add("-nostats");

        // HW decoding (must be placed before -i)
        // Multi-GPU: acquire one capability-filtered lease per variant encoder.
        // AV1 jobs only match AV1-capable GPUs (e.g. Arc A380 over older iGPU);
        // H.264 jobs balance across all capable GPUs by live load.
        String hwDecoder = null;
        GpuScheduler.GpuLease gpuLease = null;
        if (useHardware) {
            hwDecoder = ffmpegDiscoveryService.getHardwareDecoder(session.video.videoCodec);
            if (hwDecoder != null && !"libx264".equals(hwEncoder)) {
                gpuLease = gpuScheduler.acquire(session.video.videoCodec, hwEncoder);
            }
            if (hwDecoder != null) {
                LOG.info("Using hardware-accelerated decoding: {} for codec: {}", hwDecoder, session.video.videoCodec);
                if (hwDecoder.contains("cuvid")) {
                    command.add("-hwaccel"); command.add("cuda");
                    if (hwEncoder.contains("nvenc")) {
                        command.add("-hwaccel_output_format"); command.add("cuda");
                    }
                    String index = gpuLease != null && gpuLease.gpu().deviceIndex() >= 0
                        ? String.valueOf(gpuLease.gpu().deviceIndex())
                        : ffmpegDiscoveryService.getBestNvidiaDeviceIndex();
                    if (index != null) {
                        command.add("-hwaccel_device"); command.add(index);
                    }
                } else if (hwDecoder.contains("videotoolbox")) {
                    command.add("-hwaccel"); command.add("videotoolbox");
                } else if (hwDecoder.contains("qsv")) {
                    command.add("-hwaccel"); command.add("qsv");
                    if (hwEncoder.contains("qsv")) {
                        command.add("-hwaccel_output_format"); command.add("qsv");
                    }
                    String device = gpuLease != null && gpuLease.gpu().devicePath() != null
                        ? gpuLease.gpu().devicePath()
                        : ffmpegDiscoveryService.getBestQsvDevicePath();
                    if (device != null) {
                        command.add("-qsv_device"); command.add(device);
                    }
                } else if (hwDecoder.contains("vaapi")) {
                    command.add("-hwaccel"); command.add("vaapi");
                    if (hwEncoder.contains("vaapi")) {
                        command.add("-hwaccel_output_format"); command.add("vaapi");
                    }
                    String device = gpuLease != null && gpuLease.gpu().devicePath() != null
                        ? gpuLease.gpu().devicePath()
                        : ffmpegDiscoveryService.getBestVaaPiDevicePath();
                    if (device != null) {
                        command.add("-hwaccel_device"); command.add(device);
                    }
                } else if (hwDecoder.contains("amf")) {
                    command.add("-hwaccel"); command.add("amf");
                    if (hwEncoder.contains("amf")) {
                        command.add("-hwaccel_output_format"); command.add("amf");
                    }
                    GpuDetectionService.GpuInfo amfGpu = gpuLease != null
                        ? gpuLease.gpu()
                        : ffmpegDiscoveryService.getBestAmfGpu();
                    if (amfGpu != null && amfGpu.deviceIndex() >= 0) {
                        command.add("-hwaccel_device"); command.add(String.valueOf(amfGpu.deviceIndex()));
                    }
                } else if (hwDecoder.contains("d3d11va")) {
                    command.add("-hwaccel"); command.add("d3d11va");
                    if (hwEncoder != null && hwEncoder.contains("d3d11va")) {
                        command.add("-hwaccel_output_format"); command.add("d3d11");
                    }
                } else if (hwDecoder.contains("dxva2")) {
                    command.add("-hwaccel"); command.add("dxva2");
                }
            }
        }

        // True when decode frames stay on the device (-hwaccel_output_format matched
        // the encoder vendor): no auto-inserted SOFTWARE filter may touch them, so a
        // bare -pix_fmt would crash with "Impossible to convert ... src: cuda".
        boolean hwFramesOnDevice = useHardware && hwDecoder != null
                && ((hwDecoder.contains("cuvid") && hwEncoder.contains("nvenc"))
                    || (hwDecoder.contains("qsv") && hwEncoder.contains("qsv"))
                    || (hwDecoder.contains("vaapi") && hwEncoder.contains("vaapi"))
                    || (hwDecoder.contains("amf") && hwEncoder.contains("amf"))
                    || (hwDecoder.contains("d3d11va") && hwEncoder != null && hwEncoder.contains("d3d11va")));

        // Always start HLS encoding from the beginning of the file.
        // The player handles seeking to the correct position natively (via HLS seek).
        // Starting from an offset produces a sub-clip which causes bufferSeekOverHole errors
        // and confuses the player with mismatched stream duration vs real duration.
        command.add("-ss");
        command.add(startAtArg(session.startSeconds));
        command.add("-i");
        command.add(resolvedPath);

        // Audio handling
        if (session.audioTracks.isEmpty()) {
            command.add("-map");
            command.add("0:a?");
            command.add("-c:a");
            command.add("aac");
            command.add("-b:a");
            command.add("128k");
            command.add("-ac");
            command.add("2");
        } else if (session.audioTracks.size() == 1) {
            AudioTrack track = session.audioTracks.get(0);
            command.add("-map");
            command.add("0:" + track.trackIndex);
            command.add("-c:a");
            if (isCopyableAudioForSession(session, track.codec)) {
                command.add("copy");
            } else {
                command.add("aac");
                command.add("-b:a");
                command.add("128k");
                command.add("-ac");
                command.add("2");
            }
        } else {
            command.add("-an");
            createAudioStreams(session);
        }

        // Subtitle renditions always run as separate WebVTT processes: tvOS
        // cannot select TS-embedded subtitles and only supports separate
        // WebVTT, so unlike audio there is no single-track mux-in case.
        createSubtitleStreams(session);

        // Video encoding
        command.add("-map");
        command.add("0:v:0");
        command.add("-c:v");

        // VAAPI/QSV encoders cannot consume software-decoded frames: they need an
        // initialized hardware device plus an explicit hwupload filter chain, which this
        // command builder does not construct for the SW-decode path (software scale +
        // -pix_fmt fails with "Impossible to convert ...", exit 218, 3x10s retries, then
        // SW fallback anyway). Skip the doomed HW attempt and go straight to software.
        boolean hwEncoderNeedsDeviceFrames = hwEncoder.contains("vaapi") || hwEncoder.contains("qsv");
        boolean hwPipelineViable = !"libx264".equals(hwEncoder)
                && (!hwEncoderNeedsDeviceFrames || hwDecoder != null);
        if (useHardware && hwEncoderNeedsDeviceFrames && hwDecoder == null) {
            LOG.info("Skipping HW encoder {} for session {}: SW decode cannot feed {} without hwupload, using software encoding directly",
                hwEncoder, session.sessionId, hwEncoder);
        }
        if (useHardware && hwPipelineViable) {
            LOG.info("Using hardware encoder for HLS: {}", hwEncoder);
            command.add(hwEncoder);
            if (hwEncoder.contains("amf")) {
                // -preset and -quality are the same AMF option; the later one
                // won, so keep only the value that applied.
                command.add("-usage"); command.add("transcoding");
                command.add("-quality"); command.add("quality");
            } else if (hwEncoder.contains("nvenc") || hwEncoder.contains("qsv")) {
                // VAAPI and VideoToolbox have no -preset option.
                command.add("-preset"); command.add("fast");
            }
            if (hwEncoder.contains("nvenc")) {
                command.add("-rc"); command.add("vbr");
                command.add("-cq"); command.add("23");
            } else if (hwEncoder.contains("amf")) {
                // AMF uses -quality and -usage, not -rc/-cq
            } else if (hwEncoder.contains("qsv")) {
                command.add("-global_quality"); command.add("23");
            } else if (hwEncoder.contains("videotoolbox")) {
                command.add("-quality"); command.add("70");
            } else if (hwEncoder.contains("vaapi")) {
                command.add("-rc_mode"); command.add("CQP");
                command.add("-qp"); command.add("23");
            }
            // Apple players require the hvc1 sample entry for HEVC in fMP4.
            if (hwEncoder.contains("hevc")) {
                command.add("-tag:v"); command.add("hvc1");
            }
            if (hwEncoder.equals("libx264")) {
                command.add("-pix_fmt"); command.add("yuv420p");
            } else if (hwEncoder.contains("h264")) {
                boolean addedGpuFmtFilter = false;
                if (hwFramesOnDevice && buildScaleFilter(hwDecoder, hwEncoder, variant.height, session.video.resolution) == null) {
                    String fmtFilter = buildFormatFilter(hwDecoder, hwEncoder, session.video.resolution);
                    if (fmtFilter != null) {
                        command.add("-vf"); command.add(fmtFilter);
                        addedGpuFmtFilter = true;
                    } else {
                        command.add("-vf"); command.add("hwdownload");
                        addedGpuFmtFilter = true;
                    }
                }
                // Never set a software pixel format on hardware frames: it forces an
                // auto-inserted swscale after the vendor filter and fails with
                // "Impossible to convert between ... qsv -> yuv420p". The vendor
                // scale/format filter below performs P010 -> NV12 on the GPU.
                if (shouldWriteSoftwarePixFmt(addedGpuFmtFilter, hwFramesOnDevice)) {
                    command.add("-pix_fmt"); command.add("nv12");
                }
            }
        } else {
            command.add("libx264");
            command.add("-preset"); command.add("ultrafast");
            command.add("-crf"); command.add("23");
            command.add("-pix_fmt"); command.add("yuv420p");
        }

        // Scale video to variant height (preserving aspect ratio, no upscaling)
        if (variant.height > 0) {
            int sourceH = 1080;
            try {
                if (session.video.resolution != null && session.video.resolution.contains("x")) {
                    sourceH = Integer.parseInt(session.video.resolution.split("x")[1]);
                }
            } catch (Exception ignored) {}
            // Hardware frames must always go through the vendor filter so the
            // decoder's native format (P010 for 10-bit HEVC) is converted to the
            // encoder's NV12 input. When no downscale is needed, use the source
            // height purely for that format conversion.
            boolean wantScale = variant.height < sourceH;
            if (shouldUseVendorFormatFilter(wantScale, hwFramesOnDevice)) {
                int filterHeight = wantScale ? variant.height : sourceH;
                String scaleFilter = buildScaleFilter(hwDecoder, hwEncoder, filterHeight, session.video.resolution);
                if (scaleFilter != null) {
                    command.add("-vf");
                    command.add(scaleFilter);
                }
            }
        }

        // Force an IDR every segment duration so time-based splits land on keyframes
        // and every segment is independently decodable (see copy path note above).
        command.add("-force_key_frames"); command.add("expr:gte(t,n_forced*6)");
        // NVENC, QSV and AMF turn forced keyframes into plain I-frames unless
        // told otherwise, so segments did not start on an IDR even though the
        // master playlist declares INDEPENDENT-SEGMENTS.
        command.addAll(forcedIdrArgs(useHardware && hwPipelineViable ? hwEncoder : "libx264"));

        // HLS output args
        command.add("-f"); command.add("hls");
        command.add("-hls_time"); command.add("6");
        command.add("-hls_list_size"); command.add("0");
        if (USE_FMP4_HLS) {
            command.add("-hls_flags"); command.add("append_list+omit_endlist+split_by_time");
            command.add("-hls_segment_type"); command.add("fmp4");
            command.add("-hls_fmp4_init_filename"); command.add(variant.name + "_init.mp4");
            command.add("-hls_segment_filename");
            command.add(variant.name + "_%04d.m4s");
        } else {
            command.add("-hls_flags"); command.add("append_list+omit_endlist+split_by_time");
            command.add("-hls_segment_filename");
            command.add(variant.name + "_%05d.ts");
        }
        command.add(variant.name + ".m3u8");
        
        String hlsEncoder = useHardware && !"libx264".equals(hwEncoder) ? hwEncoder : "libx264";
        String audioCodec = session.audioTracks.isEmpty() ? "none" : session.audioTracks.get(0).codec;
        String audioMode = (audioCodec != null && audioCodec.toLowerCase().contains("aac")) ? "copy" : "aac";
        LOG.info("[HLS] session={} variant={} encoder={} height={} hw={} audio={}({})",
            session.sessionId, variant.name, hlsEncoder, variant.height, useHardware, audioMode, audioCodec);
        if ("copy".equals(audioMode) && audioCodec != null && !audioCodec.toLowerCase().contains("aac")) {
            LOG.warn("[HLS] session={} master declares AAC but copies non-AAC audio {}; hls.js/MSE will reject it",
                session.sessionId, audioCodec);
        }

        // HDR source to 8-bit H.264: tone-map on the GPU when possible (vpp_qsv on
        // Intel, tonemap_vaapi, libplacebo/OpenCL), else on the CPU at <= 1080p.
        boolean hwUsed = useHardware && hwPipelineViable;
        command = new ArrayList<>(hdrToneMapService.toneMapIfNeeded(command, resolvedPath,
                hwUsed ? hwDecoder : null, hwUsed ? hwEncoder : "libx264",
                session.video.resolution, variant.height, true));

        LOG.info("Starting HLS encoder for session {} variant {}: {}", session.sessionId, variant.name, String.join(" ", command));

        ProcessBuilder pb = new ProcessBuilder(command);
        pb.directory(session.sessionDir.toFile());
        pb.redirectErrorStream(true);
        Process started = pb.start();
        if (gpuLease != null) {
            final GpuScheduler.GpuLease leaseToRelease = gpuLease;
            started.onExit().thenRun(() -> gpuScheduler.release(leaseToRelease));
        }
        return started;
    }

    private void startEncoderMonitor(HlsSession session, VariantConfig variant, Long profileId, Process process, boolean useHardware) {
        String vName = variant.name;
        Thread monitor = new Thread(() -> {
            Process currentProcess = process;
            boolean currentUseHardware = useHardware;

            while (true) {
                try {
                    StringBuilder output = new StringBuilder();
                    try (BufferedReader reader = new BufferedReader(new InputStreamReader(currentProcess.getInputStream()))) {
                        String line;
                        while ((line = reader.readLine()) != null) {
                            String progressKey = TranscodingService.progressKey(line);
                            if (progressKey != null) {
                                session.encoderProgress
                                        .computeIfAbsent(vName, k -> new java.util.concurrent.ConcurrentHashMap<>())
                                        .put(progressKey, line.substring(progressKey.length() + 1).trim());
                                continue;
                            }
                            output.append(line).append('\n');
                            LOG.debug("[ffmpeg {}] {}", vName, line);

                            if (isRealTimeFatalError(line)) {
                                output.append("[Fatal HW error] ").append(line.trim()).append('\n');
                                LOG.warn("Fatal encoder error detected for {}: {}", vName, line.trim());
                                currentProcess.destroyForcibly();
                                break;
                            }
                        }
                    }

                    currentProcess.waitFor();
                    int exitCode = currentProcess.exitValue();

                    if (session.stopped) {
                        LOG.debug("HLS session {} stopped, not retrying encoder {}", session.sessionId, vName);
                        break;
                    }

                    if (exitCode == 0) {
                        LOG.info("HLS encoder {} for session {} finished normally, stream complete", vName, session.sessionId);
                        // Encoder completed normally â€” finalize playlist and do NOT retry
                        finalizePlaylist(session, vName);
                        break;
                    }

                    int attempt = session.getRestartCount(vName);
                    long backoffMs = Math.min(5000 * (1L << Math.min(attempt, 5)), 60000L); // 5s, 10s, 20s, 40s, 60s max

                    LOG.warn("HLS encoder {} died (exit {}, retry {}/âˆž), restarting in {}ms", vName, exitCode, attempt + 1, backoffMs);
                    session.removeProcess(vName);
                    session.lastRestartTimes.put(vName, System.currentTimeMillis());

                    long restartDeadline = System.currentTimeMillis() + backoffMs;
                    while (System.currentTimeMillis() < restartDeadline) {
                        try {
                            Thread.sleep(500);
                        } catch (InterruptedException ie) {
                            Thread.currentThread().interrupt();
                            break;
                        }
                    }

                    // Fall back to software after the first hardware failure
                    if (currentUseHardware && isHardwareError(output.toString())) {
                        LOG.warn("HLS encoder {} failed with hardware error, switching to software", vName);
                        currentUseHardware = false;
                    }

                    // Clean old segments before restarting to prevent sequence overlap
                    cleanVariantFiles(session, vName);

                    try {
                        currentProcess = startVariantEncoderProcess(session, variant, profileId, currentUseHardware);
                        session.addProcess(vName, currentProcess);
                        session.incrementRestartCount(vName);
                        LOG.info("Restarted HLS encoder {} ({})", vName, currentUseHardware ? "HW" : "SW");

                        // Monitor loop will read the new process's output on next iteration
                    } catch (IOException e) {
                        LOG.error("Failed to restart HLS encoder {}: {}", vName, e.getMessage());
                        break;
                    }

                    // Continue loop to monitor the new process
                } catch (IOException e) {
                    LOG.warn("Error monitoring HLS encoder {}: {}", vName, e.getMessage());
                    break;
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    break;
                }
            }
        });
        monitor.setDaemon(true);
        monitor.start();
    }

    private String extractEncoderFromProcess(Process process) {
        try {
            String info = process.info().commandLine().orElse("");
            if (info.contains("h264_nvenc")) return "h264_nvenc";
            if (info.contains("hevc_nvenc")) return "hevc_nvenc";
            if (info.contains("h264_qsv")) return "h264_qsv";
            if (info.contains("hevc_qsv")) return "hevc_qsv";
            if (info.contains("h264_amf")) return "h264_amf";
            if (info.contains("hevc_amf")) return "hevc_amf";
            if (info.contains("h264_vaapi")) return "h264_vaapi";
            if (info.contains("hevc_vaapi")) return "hevc_vaapi";
        } catch (Exception ignored) {}
        return null;
    }

    private boolean isHardwareError(String output) {
        if (output == null || output.isEmpty()) return false;
        String lower = output.toLowerCase();
        return lower.contains("nvenc") || lower.contains("amf") || lower.contains("qsv") ||
               lower.contains("vaapi") || lower.contains("videotoolbox") || lower.contains("cuvid") ||
               lower.contains("cuda") || lower.contains("gpu") || lower.contains("driver") ||
               lower.contains("hardware acceleration failed");
    }

    private boolean isRealTimeFatalError(String line) {
        if (line == null) return false;
        String lower = line.toLowerCase();
        return lower.contains("no capable devices found") ||
               lower.contains("failed (exit=-542398533)") ||
               lower.contains("mfxstatus") ||
               lower.contains("cannot open mfx") ||
               lower.contains("hwaccel failed") ||
               lower.contains("device failed");
    }

    private String readProcessOutput(Process process) {
        try (InputStream is = process.getInputStream()) {
            return new String(is.readAllBytes());
        } catch (IOException e) {
            return "";
        }
    }

    private void createAudioStreams(HlsSession session) {
        String resolvedPath = resolveVideoPath(session.video.path);
        for (AudioTrack track : session.audioTracks) {
            try {
                String audioName = "audio_" + track.trackIndex;
                List<String> command = new ArrayList<>();
                command.add(ffmpegDiscoveryService.findFFmpegExecutable());
                // Audio encoder always starts from 0 (same as video â€” HLS seek is handled natively)
                command.add("-ss");
                command.add(startAtArg(session.startSeconds));
                command.add("-i");
                command.add(resolvedPath);
                command.add("-map");
                command.add("0:" + track.trackIndex);
                command.add("-c:a");
                // Same rule as the single-track and copy-mode paths: the master
                // declares AAC, so only AAC is copied. isCopyableCodec also let
                // AC-3/E-AC-3/DTS through, which hls.js/MSE then rejects.
                if (isCopyableAudioForSession(session, track.codec)) {
                    command.add("copy");
                } else {
                    command.add("aac");
                    command.add("-b:a");
                    command.add("128k");
                    command.add("-ac");
                    command.add("2");
                }
                command.add("-f");
                command.add("hls");
                command.add("-hls_time");
                command.add("4");
                command.add("-hls_list_size");
                command.add("0");
                command.add("-hls_flags");
                command.add("append_list+omit_endlist+split_by_time");
                command.add("-hls_segment_type");
                command.add("fmp4");
                command.add("-hls_fmp4_init_filename");
                command.add(audioName + "_init.mp4");
                command.add("-hls_segment_filename");
                command.add(audioName + "_%04d.m4s");
                command.add(audioName + ".m3u8");
                ProcessBuilder pb = new ProcessBuilder(command);
                pb.directory(session.sessionDir.toFile());
                pb.redirectErrorStream(true);
                Process process = pb.start();
                session.addProcess(audioName, process);
                session.audioPlaylistNames.add(audioName);
                new Thread(() -> {
                    try (BufferedReader reader = new BufferedReader(new InputStreamReader(process.getInputStream()))) {
                        String line;
                        while ((line = reader.readLine()) != null) {
                            LOG.debug("[ffmpeg {}] {}", audioName, line);
                        }
                    } catch (IOException e) {
                        LOG.warn("Error reading ffmpeg output: {}", e.getMessage());
                    }
                }).start();
                new Thread(() -> {
                    try {
                        int exitCode = process.waitFor();
                        if (exitCode != 0) {
                            LOG.warn("Audio encoder for track {} exited with code {}", track.trackIndex, exitCode);
                        }
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    }
                }, "audio-monitor-" + audioName).start();
                LOG.info("Started audio stream {} for session {}", audioName, session.sessionId);
            } catch (Exception e) {
                LOG.error("Failed to start audio stream for track {}", track.trackIndex, e);
            }
        }
    }

    private void createSubtitleStreams(HlsSession session) {
        List<SubtitleTrack> servable = servableSubtitleTracks(session);
        if (servable.isEmpty()) {
            return;
        }
        String resolvedPath = resolveVideoPath(session.video.path);
        int n = 0;
        for (SubtitleTrack track : servable) {
            String subName = subtitlePlaylistName(n++);
            String inputPath = resolvedPath;
            String mapSpec = "0:" + track.trackIndex;
            if (track.trackIndex == null) {
                // Sidecar / Parakeet AI tracks store fullPath; older rows may hold it relative
                // to the library root, so resolve before handing it to ffmpeg.
                inputPath = resolveVideoPath(track.fullPath);
                mapSpec = "0:0";
            }
            // PGS bitmap tracks cannot be converted to WebVTT by ffmpeg directly: resolve the
            // OCR'd WebVTT (PgsOcrService, cached per track) and segment that file instead.
            if (isPgsTrack(track)) {
                try {
                    String vtt = pgsOcrService.getOrCreateWebVTT(track);
                    Path vttSource = session.sessionDir.resolve("pgs_src_" + subName + ".vtt");
                    Files.writeString(vttSource, vtt);
                    inputPath = vttSource.toString();
                    mapSpec = "0:0";
                } catch (Exception e) {
                    LOG.error("PGS OCR failed for track {} in session {}: {}", track.trackIndex, session.sessionId, e.getMessage());
                    continue;
                }
            }
            try {
                List<String> command = new ArrayList<>();
                command.add(ffmpegDiscoveryService.findFFmpegExecutable());
                // Start at the session's seek origin so the subtitle timeline matches
                // the video/audio encoders (which also start there).
                command.add("-ss");
                command.add(startAtArg(session.startSeconds));
                command.add("-i");
                command.add(inputPath);
                command.add("-map");
                command.add(mapSpec);
                command.add("-c:s");
                command.add("webvtt");
                command.add("-f");
                command.add("segment");
                command.add("-segment_time");
                command.add("4");
                command.add("-segment_list_size");
                command.add("0");
                command.add("-segment_list_type");
                command.add("m3u8");
                command.add("-segment_format");
                command.add("webvtt");
                command.add("-segment_list");
                command.add(subName + ".m3u8");
                command.add(subName + "_%04d.vtt");
                ProcessBuilder pb = new ProcessBuilder(command);
                pb.directory(session.sessionDir.toFile());
                pb.redirectErrorStream(true);
                Process process = pb.start();
                session.addProcess(subName, process);
                final String subLabel = subName;
                final Integer subTrackIndex = track.trackIndex;
                new Thread(() -> {
                    try (BufferedReader reader = new BufferedReader(new InputStreamReader(process.getInputStream()))) {
                        String line;
                        while ((line = reader.readLine()) != null) {
                            LOG.debug("[ffmpeg {}] {}", subLabel, line);
                        }
                    } catch (IOException e) {
                        LOG.warn("Error reading ffmpeg output: {}", e.getMessage());
                    }
                }).start();
                new Thread(() -> {
                    try {
                        int exitCode = process.waitFor();
                        if (exitCode != 0) {
                            LOG.warn("Subtitle encoder for track {} exited with code {}", subTrackIndex, exitCode);
                        }
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    }
                }, "subtitle-monitor-" + subName).start();
                LOG.info("Started subtitle stream {} for session {}", subName, session.sessionId);
            } catch (Exception e) {
                LOG.error("Failed to start subtitle stream for session {}", session.sessionId, e);
            }
        }
    }

    private List<SubtitleTrack> servableSubtitleTracks(HlsSession session) {
        List<SubtitleTrack> result = new ArrayList<>();
        if (session.subtitleTracks == null) {
            return result;
        }
        for (SubtitleTrack track : session.subtitleTracks) {
            if (track == null) {
                continue;
            }
            boolean hasSource = track.trackIndex != null || (track.fullPath != null && !track.fullPath.isBlank());
            if (!hasSource) {
                LOG.warn("Skipping subtitle track with no stream index or file for session {}", session.sessionId);
                continue;
            }
            // PGS bitmap tracks are servable: PgsOcrService converts them to WebVTT and
            // createSubtitleStreams segments that VTT. Nothing is burned into the video.
            if (isPgsTrack(track)) {
                result.add(track);
                continue;
            }
            // External sidecar / AI-generated / NLLB tracks carry a text format but no codec
            // (ffprobe only reports codecs for embedded streams); embedded text tracks carry a
            // codec. Accept either so every text track is exposed to IPTV clients.
            if (!isTextSubtitleCodec(track.codec) && !isTextSubtitleFormat(track.format)) {
                LOG.warn("Skipping non-text subtitle track {} (codec={}, format={}) for session {}: bitmap subs cannot convert to WebVTT",
                        track.trackIndex, track.codec, track.format, session.sessionId);
                continue;
            }
            result.add(track);
        }
        return result;
    }

    private static String subtitlePlaylistName(int index) {
        return "sub_" + index;
    }

    private boolean isTextSubtitleCodec(String codec) {
        if (codec == null) return false;
        String c = codec.toLowerCase(java.util.Locale.ROOT);
        return c.contains("subrip") || c.contains("srt") || c.contains("ass") || c.contains("ssa")
                || c.contains("mov_text") || c.contains("webvtt") || c.equals("vtt") || c.contains("ttml");
    }

    private boolean isTextSubtitleFormat(String format) {
        if (format == null) return false;
        String f = format.toLowerCase(java.util.Locale.ROOT);
        return f.equals("srt") || f.equals("vtt") || f.equals("ass") || f.equals("ssa") || f.equals("subrip");
    }

    private boolean isPgsTrack(SubtitleTrack track) {
        return PgsOcrService.isPgsCodec(track.codec) || "pgs".equals(track.format);
    }

    private static String normalizeLanguageCode(String languageCode) {
        if (languageCode == null || languageCode.isBlank()) {
            return "und";
        }
        String code = languageCode.trim().toLowerCase(java.util.Locale.ROOT);
        int dash = code.indexOf('-');
        if (dash > 0) {
            code = code.substring(0, dash);
        }
        if (code.length() == 2) {
            return code;
        }
        if (code.length() == 3) {
            String mapped = ISO_639_2_TO_1.get(code);
            return mapped != null ? mapped : "und";
        }
        return "und";
    }

    private boolean isCopyableCodec(String codec) {
        if (codec == null) return false;
        String lower = codec.toLowerCase();
        return lower.contains("aac") || lower.contains("mp3")
            || lower.contains("ac3") || lower.contains("eac3") || lower.contains("ec-3")
            || lower.contains("dts") || lower.contains("dca");
    }

    /**
     * Copyable for this particular client. AC-3/E-AC-3 are only copied when
     * the session's client proved it can decode them; otherwise the HLS command
     * transcodes that track to AAC.
     */
    private boolean isCopyableAudioForSession(HlsSession session, String codec) {
        if (codec == null) return false;
        // The HLS master playlist declares AAC (mp4a.40.2). Copying AC-3/E-AC-3/
        // DTS into the segments would make that declaration a lie and hls.js/MSE
        // rejects the audio samples. HLS therefore always transcodes non-AAC audio
        // to AAC; the direct (non-HLS) path still uses the client-aware copy rule.
        return codec.toLowerCase().contains("aac");
    }

    private boolean isEligibleForCopyMode(HlsSession session, VariantConfig variant) {
        // Copy mode only when the session resolved to copy, i.e. the client proved
        // it can decode the source codec. This is what keeps a Chrome client from
        // being handed an HEVC remux it cannot play.
        if (!TranscodingService.CODEC_COPY.equals(session.outputCodec)) return false;
        if (!TranscodingService.CODEC_COPY.equals(variant.outputCodec)) return false;
        // Video codec must be H.264 or HEVC for copy-mode eligibility
        String codec = session.video.videoCodec;
        if (codec == null) return false;
        String lower = codec.toLowerCase();
        boolean isH264 = lower.contains("h264") || lower.contains("avc");
        boolean isHevc = lower.contains("hevc") || lower.contains("h265");
        if (!isH264 && !isHevc) return false;

        // Audio does not block video copy: the copy command transcodes any
        // track this client cannot decode (AC-3/E-AC-3) to AAC.

        // No downscale needed â€” variant height must be >= source height
        if (variant.height > 0 && session.video.resolution != null && session.video.resolution.contains("x")) {
            try {
                int sourceH = Integer.parseInt(session.video.resolution.split("x")[1]);
                if (variant.height < sourceH) return false;
            } catch (Exception e) {
                return false;
            }
        }

        return true;
    }

    /**
     * Builds the scale filter string based on decoder and encoder vendor matching.
     * Uses vendor-matched zero-copy pipelines where possible, falls back to CPU.
     */
    /**
     * A software pixel format must never be written when frames stay on the GPU:
     * it forces an auto-inserted swscale after the vendor filter and fails with
     * "Impossible to convert between ... qsv -> yuv420p". The vendor filter
     * performs the P010 -> NV12 conversion instead.
     */
    /**
     * Encoder option that makes {@code -force_key_frames} emit IDR frames.
     * libx264, VAAPI and VideoToolbox already do; NVENC spells it
     * {@code -forced-idr}, QSV and AMF {@code -forced_idr}.
     */
    static List<String> forcedIdrArgs(String encoder) {
        if (encoder == null) return List.of();
        if (encoder.contains("nvenc")) return List.of("-forced-idr", "1");
        if (encoder.contains("qsv") || encoder.contains("amf")) return List.of("-forced_idr", "1");
        return List.of();
    }

    static boolean shouldWriteSoftwarePixFmt(boolean addedGpuFmtFilter, boolean hwFramesOnDevice) {
        return !addedGpuFmtFilter && !hwFramesOnDevice;
    }

    /**
     * Hardware-frame pipelines always need the vendor format filter, even when
     * no downscale is needed: 10-bit sources arrive as P010 and 8-bit H.264
     * encoders require NV12.
     */
    static boolean shouldUseVendorFormatFilter(boolean wantScale, boolean hwFramesOnDevice) {
        return wantScale || hwFramesOnDevice;
    }

    private String buildScaleFilter(String hardwareDecoder, String videoEncoder, int qualityHeight, String resolution) {
        if (qualityHeight <= 0) return null;
        
        int w = 1920, h = 1080;
        try {
            if (resolution != null && resolution.contains("x")) {
                String[] p = resolution.split("x");
                w = Integer.parseInt(p[0]);
                h = Integer.parseInt(p[1]);
            }
        } catch (Exception ignored) {}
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

        boolean encoderIsNvenc = videoEncoder != null && videoEncoder.contains("nvenc");
        boolean encoderIsQsv = videoEncoder != null && videoEncoder.contains("qsv");
        boolean encoderIsVaapi = videoEncoder != null && videoEncoder.contains("vaapi");
        boolean encoderIsAmf = videoEncoder != null && videoEncoder.contains("amf");
        boolean encoderIsVideoToolbox = videoEncoder != null && videoEncoder.contains("videotoolbox");

        // Vendor-matched zero-copy pipelines
        if (decoderIsCuda && encoderIsNvenc) {
            return "scale_cuda=" + targetW + ":" + targetH + ":format=nv12";
        } else if (decoderIsQsv && encoderIsQsv) {
            // Convert to nv12 on the GPU (VPP) and hand qsv frames straight to
            // h264_qsv. hwdownload cannot do it: the surface format follows the
            // source (P010 for 10-bit HEVC), and "hwdownload,format=nv12" then
            // fails with "Invalid output format nv12 for hwframe download",
            // killing the encoder before a single segment is written.
            return "scale_qsv=" + targetW + ":" + targetH + ":format=nv12";
        } else if (decoderIsVaapi && encoderIsVaapi) {
            return "scale_vaapi=" + targetW + ":" + targetH + ":format=nv12";
        } else if (decoderIsAmf && encoderIsAmf) {
            return "vpp_amf=w=" + targetW + ":h=" + targetH + ":format=nv12";
        } else if (decoderIsVideoToolbox && encoderIsVideoToolbox) {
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
        }

        // Software decode path
        return "scale=" + targetW + ":" + targetH;
    }

    private String buildFormatFilter(String hardwareDecoder, String videoEncoder, String resolution) {
        if (hardwareDecoder == null || videoEncoder == null) return null;

        int w = 1920, h = 1080;
        try {
            if (resolution != null && resolution.contains("x")) {
                String[] p = resolution.split("x");
                w = Integer.parseInt(p[0]);
                h = Integer.parseInt(p[1]);
            }
        } catch (Exception ignored) {}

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

    /**
     * RFC 6381 CODECS attribute for the master playlist. Must describe what the
     * encoder <em>actually produces</em>, not what the source contains: a
     * transcoded HEVC source is announced as H.264, otherwise hls.js rejects the
     * variant with a codec-support error.
     *
     * @param outputCodec session output codec ({@code copy}/{@code h264})
     * @param outputHeight variant height the encoder targets (0 = unknown)
     */
    String deriveCodecsString(Video video, String outputCodec, int outputHeight) {
        return deriveCodecsString(video, outputCodec, outputHeight, null);
    }

    /**
     * RFC 6381 CODECS attribute for the master playlist.
     *
     * @param source authoritative stream facts read from the bitstream, or
     *               {@code null} when ffprobe could not be consulted
     */
    String deriveCodecsString(Video video, String outputCodec, int outputHeight, SourceVideoInfo source) {
        String videoCodecStr;
        String audioCodecStr = "mp4a.40.2";

        if (TranscodingService.CODEC_COPY.equals(outputCodec)) {
            // Pass-through: describe the source bitstream, not the encoder target.
            videoCodecStr = "avc1.64001F";
            if (video != null && video.videoCodec != null) {
                String vc = video.videoCodec.toLowerCase(Locale.ROOT);
                if (vc.contains("hevc") || vc.contains("h265")) {
                    videoCodecStr = deriveHvcCodec(video, source);
                } else if (vc.contains("h264") || vc.contains("avc")) {
                    videoCodecStr = deriveAvc1Codec(video, source);
                }
            }
            if (video != null && video.audioCodec != null) {
                String ac = video.audioCodec.toLowerCase(Locale.ROOT);
                if (ac.contains("mp3")) {
                    audioCodecStr = "mp4a.40.34";
                }
            }
            return videoCodecStr + "," + audioCodecStr;
        }

        // Transcode: video is H.264 High profile, audio is always AAC-LC.
        // The output aspect and frame rate come from the bitstream when known:
        // database metadata can be missing (profile/frameRate null) on rows
        // scanned before those fields were populated.
        String sourceResolution = video != null ? video.resolution : null;
        if (source != null && source.width != null && source.height != null
                && source.width > 0 && source.height > 0) {
            sourceResolution = source.width + "x" + source.height;
        }
        int height = outputHeight > 0 ? outputHeight : parseResolutionHeight(sourceResolution);
        int width = deriveOutputWidth(sourceResolution, height);
        double fps = source != null && source.fps > 0 ? source.fps : effectiveFps(video);
        return deriveAvc1ForDimensions(width, height, fps) + "," + audioCodecStr;
    }

    /** Authoritative video parameters read from the source bitstream. */
    static final class SourceVideoInfo {
        final String profile;
        final Integer level;
        final Integer width;
        final Integer height;
        final double fps;

        SourceVideoInfo(String profile, Integer level, Integer width, Integer height, double fps) {
            this.profile = profile;
            this.level = level;
            this.width = width;
            this.height = height;
            this.fps = fps;
        }
    }

    /**
     * Reads profile/level/dimensions/frame rate from the source bitstream.
     *
     * <p>Copy mode hands the source bytes through unchanged, so the master
     * CODECS must describe the bitstream. Stored metadata is not authoritative:
     * a row scanned before these fields were populated can still have
     * {@code videoProfile == null} and {@code frameRate == 0}, which would
     * mis-declare a Main 10 stream as Main. ffprobe is the source of truth.
     */
    private SourceVideoInfo probeSourceVideo(Video video) {
        if (video == null || video.path == null || video.path.isBlank()) {
            return null;
        }
        String ffprobe = ffmpegDiscoveryService != null
                ? ffmpegDiscoveryService.findFFprobeExecutable() : null;
        if (ffprobe == null || ffprobe.isBlank()) {
            LOG.warn("ffprobe not available; falling back to stored metadata for video {}", video.id);
            return null;
        }
        String sourcePath = resolveVideoPath(video.path);
        Process process = null;
        try {
            ProcessBuilder pb = new ProcessBuilder(ffprobe,
                    "-v", "error",
                    "-select_streams", "v:0",
                    "-show_entries", "stream=profile,level,width,height,r_frame_rate",
                    "-of", "default=nw=1",
                    sourcePath);
            pb.redirectErrorStream(true);
            process = pb.start();
            Map<String, String> values = new HashMap<>();
            try (BufferedReader reader = new BufferedReader(
                    new InputStreamReader(process.getInputStream()))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    int eq = line.indexOf('=');
                    if (eq > 0) {
                        values.put(line.substring(0, eq).trim(), line.substring(eq + 1).trim());
                    }
                }
            }
            if (!process.waitFor(15, TimeUnit.SECONDS)) {
                LOG.warn("ffprobe timed out reading stream parameters for video {}", video.id);
                return null;
            }
            if (process.exitValue() != 0) {
                LOG.warn("ffprobe exited {} reading stream parameters for video {}",
                        process.exitValue(), video.id);
                return null;
            }
            SourceVideoInfo info = new SourceVideoInfo(
                    values.get("profile"),
                    parseOptionalInt(values.get("level")),
                    parseOptionalInt(values.get("width")),
                    parseOptionalInt(values.get("height")),
                    parseFrameRate(values.get("r_frame_rate")));
            LOG.debug("Probed source video {}: profile={}, level={}, {}x{}, fps={}",
                    video.id, info.profile, info.level, info.width, info.height, info.fps);
            return info;
        } catch (Exception e) {
            LOG.warn("Source probe failed for video {}", video.id, e);
            return null;
        } finally {
            if (process != null && process.isAlive()) {
                process.destroyForcibly();
            }
        }
    }

    /**
     * Copy-mode HLS starts at the keyframe at or before the requested position.
     * Returns the real content origin so the client's clock and subtitle offset
     * match the picture; transcode (or no seek) returns the request unchanged.
     */
    private double resolveEffectiveStart(Video video, double startSeconds, String outputCodec) {
        if (startSeconds <= 0.5 || !TranscodingService.CODEC_COPY.equals(outputCodec)) {
            return startSeconds;
        }
        if (video == null || video.path == null || video.path.isBlank()) {
            return startSeconds;
        }
        try {
            Path source = Path.of(video.path);
            if (!source.isAbsolute()) {
                String library = settingsService.getOrCreateSettings().getVideoLibraryPath();
                if (library == null || library.isBlank()) {
                    return startSeconds;
                }
                source = Path.of(library, video.path);
            }
            double snapped = keyframeIndexService.snapToKeyframe(source, startSeconds);
            if (Math.abs(snapped - startSeconds) >= 0.05) {
                LOG.info("HLS copy start adjusted to keyframe {}s (requested {}s)",
                        String.format(java.util.Locale.ROOT, "%.3f", snapped),
                        String.format(java.util.Locale.ROOT, "%.3f", startSeconds));
            }
            return snapped;
        } catch (RuntimeException e) {
            LOG.warn("Could not resolve keyframe start for video {}: {}", video.id, e.getMessage());
            return startSeconds;
        }
    }

    /**
     * ffmpeg {@code -ss} argument for the session's seek origin. Encoders used to
     * hardcode 0, which made every HLS seek restart the whole session at 0:00 and
     * then clamp the player to the first encoded segment window.
     */
    private static String startAtArg(double startSeconds) {
        double safe = Double.isFinite(startSeconds) ? Math.max(0.0, startSeconds) : 0.0;
        return String.format(java.util.Locale.ROOT, "%.3f", safe);
    }

    private static Integer parseOptionalInt(String value) {
        if (value == null || value.isBlank()) {
            return null;
        }
        try {
            return Integer.parseInt(value.trim());
        } catch (NumberFormatException e) {
            LOG.debug("Ignoring non-numeric ffprobe value '{}'", value);
            return null;
        }
    }

    private static double parseFrameRate(String value) {
        if (value == null || value.isBlank()) {
            return 0;
        }
        try {
            int slash = value.indexOf('/');
            if (slash > 0) {
                double num = Double.parseDouble(value.substring(0, slash).trim());
                double den = Double.parseDouble(value.substring(slash + 1).trim());
                return den > 0 ? num / den : 0;
            }
            return Double.parseDouble(value.trim());
        } catch (NumberFormatException e) {
            LOG.debug("Ignoring non-numeric ffprobe frame rate '{}'", value);
            return 0;
        }
    }

    // H.264 level table (High profile): idc, max frame size (MBs), max MB/s.
    // The level must cover the actual output dimensions, not just the height:
    // 1728x720 exceeds level 3.1 even though it is "720p", and hls.js rejects
    // a manifest whose declared level is too low.
    private static final String[] LEVEL_IDC = {"1E", "1F", "20", "28", "2A", "32", "33", "34", "3C"};
    private static final long[] LEVEL_MAX_FS = {1620, 3600, 5120, 8192, 8704, 22080, 36864, 36864, 139264};
    private static final long[] LEVEL_MAX_MBPS = {40500, 108000, 216000, 245760, 522240, 589824, 983040, 2073600, 4177920};

    /** avc1.PPCCLL for H.264 High profile at a level that covers the frame. */
    private static String deriveAvc1ForDimensions(int width, int height, double fps) {
        return "avc1.6400" + deriveAvcLevelIdc(width, height, fps);
    }

    /** Source frame rate, or 30 fps when unknown. */
    private static double effectiveFps(Video video) {
        if (video != null && video.frameRate != null && video.frameRate > 0) {
            return video.frameRate;
        }
        return 30.0;
    }

    /** Lowest level whose frame-size and macroblock-rate limits cover the output. */
    static String deriveAvcLevelIdc(int width, int height, double fps) {
        int w = Math.max(16, width);
        int h = Math.max(16, height);
        long mbFrame = (long) ((w + 15) / 16) * ((h + 15) / 16);
        long mbRate = Math.round(mbFrame * fps);
        for (int i = 0; i < LEVEL_IDC.length; i++) {
            if (mbFrame <= LEVEL_MAX_FS[i] && mbRate <= LEVEL_MAX_MBPS[i]) {
                return LEVEL_IDC[i];
            }
        }
        return LEVEL_IDC[LEVEL_IDC.length - 1];
    }

    private static int parseResolutionHeight(String resolution) {
        if (resolution == null || !resolution.contains("x")) {
            return 0;
        }
        try {
            return Integer.parseInt(resolution.split("x")[1]);
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    /** Output width at {@code height}, preserving the source aspect (16:9 fallback). */
    private static int deriveOutputWidth(String resolution, int height) {
        int targetHeight = height > 0 ? height : 1080;
        int srcW = 16, srcH = 9;
        try {
            if (resolution != null && resolution.contains("x")) {
                String[] parts = resolution.split("x");
                srcW = Integer.parseInt(parts[0]);
                srcH = Integer.parseInt(parts[1]);
            }
        } catch (Exception ignored) {}
        if (srcW <= 0 || srcH <= 0) { srcW = 16; srcH = 9; }
        int width = (int) Math.round(targetHeight * (double) srcW / srcH);
        if (width % 2 != 0) width--;
        return Math.max(2, width);
    }

    private String deriveAvc1Codec(Video video, SourceVideoInfo source) {
        String profileName = source != null && source.profile != null ? source.profile
                : (video != null ? video.videoProfile : null);
        String profile = "6400"; // High
        if (profileName != null) {
            String vp = profileName.toLowerCase(Locale.ROOT);
            if (vp.contains("baseline")) {
                profile = "4200";
            } else if (vp.contains("main") && !vp.contains("high")) {
                profile = "4D00";
            }
        }

        int levelIdc;
        if (source != null && source.level != null && source.level > 0) {
            // Copied bitstream: its own level_idc is authoritative.
            levelIdc = source.level;
        } else {
            String resolution = video != null ? video.resolution : null;
            int height = parseResolutionHeight(resolution);
            int width = deriveOutputWidth(resolution, height > 0 ? height : 1080);
            double fps = source != null && source.fps > 0 ? source.fps : effectiveFps(video);
            levelIdc = Integer.parseInt(
                    deriveAvcLevelIdc(width, height > 0 ? height : 1080, fps), 16);
        }
        return "avc1." + profile + String.format(Locale.ROOT, "%02X", levelIdc);
    }

    /**
     * hvc1 codec string describing the copied bitstream: its real profile
     * (Main/Main 10/Main Still) and its own general_level_idc. Falling back to
     * a derived level only when the bitstream did not report one.
     */
    private String deriveHvcCodec(Video video, SourceVideoInfo source) {
        String profileName = source != null && source.profile != null ? source.profile
                : (video != null ? video.videoProfile : null);
        String profile = "1"; // Main
        if (profileName != null) {
            String vp = profileName.toLowerCase(Locale.ROOT);
            if (vp.contains("10")) profile = "2";         // Main 10
            else if (vp.contains("still")) profile = "3";  // Main Still Picture
        }
        int level = source != null && source.level != null && source.level > 0
                ? source.level : 0;
        if (level <= 0) {
            level = deriveHvcLevel(video, source);
        }
        return "hvc1." + profile + ".4.L" + level + ".B0";
    }

    /** Lowest HEVC level whose luma picture size and sample rate cover width x height x fps. */
    private int deriveHvcLevel(Video video, SourceVideoInfo source) {
        int w = 1920, h = 1080;
        if (source != null && source.width != null && source.height != null
                && source.width > 0 && source.height > 0) {
            w = source.width;
            h = source.height;
        } else {
            String resolution = video != null ? video.resolution : null;
            try {
                if (resolution != null && resolution.contains("x")) {
                    String[] parts = resolution.split("x");
                    w = Integer.parseInt(parts[0]);
                    h = Integer.parseInt(parts[1]);
                }
            } catch (NumberFormatException e) {
                LOG.debug("Could not parse resolution '{}' for HEVC level; using {}x{}",
                        resolution, w, h);
            }
        }
        double fps = source != null && source.fps > 0 ? source.fps : effectiveFps(video);
        long samples = (long) w * h;
        long rate = Math.round(samples * fps);
        // {level_idc, max luma picture size, max luma sample rate}
        long[][] levels = {
                {30, 36864L, 552960L},
                {60, 122880L, 3686400L},
                {63, 245760L, 7372800L},
                {90, 552960L, 16588800L},
                {93, 983040L, 33177600L},
                {120, 2228224L, 66846720L},
                {123, 2228224L, 133693440L},
                {150, 8912896L, 267386880L},
                {153, 8912896L, 534773760L},
                {156, 8912896L, 1069547520L},
                {180, 35651584L, 1069547520L},
                {183, 35651584L, 2139095040L},
                {186, 35651584L, 4278190080L}
        };
        for (long[] level : levels) {
            if (samples <= level[1] && rate <= level[2]) {
                return (int) level[0];
            }
        }
        return 186;
    }

    /** HLS FRAME-RATE is a decimal-floating-point: 24 -> "24.0", 23.976 -> "23.976". */
    static String formatFrameRate(double fps) {
        if (fps <= 0) {
            return "30.0";
        }
        double rounded = Math.round(fps * 1000.0) / 1000.0;
        if (Math.abs(rounded - Math.rint(rounded)) < 0.0005) {
            return (long) Math.rint(rounded) + ".0";
        }
        return String.format(Locale.ROOT, "%.3f", rounded);
    }

    private String deriveResolutionString(Video video) {
        if (video != null && video.resolution != null && !video.resolution.isBlank()) {
            return video.resolution;
        }
        return "1280x720";
    }

    private String resolveVideoPath(String videoPath) {
        java.nio.file.Path vPath = java.nio.file.Paths.get(videoPath);
        if (vPath.isAbsolute()) {
            return vPath.toString();
        }
        try {
            String libraryPath = settingsService.getOrCreateSettings().getVideoLibraryPath();
            if (libraryPath != null && !libraryPath.isEmpty()) {
                return java.nio.file.Paths.get(libraryPath, videoPath).toString();
            }
        } catch (Exception e) {
            LOG.warn("Could not resolve video library path for {}: {}", videoPath, e.getMessage());
        }
        return videoPath;
    }

    /** Lazily probes (and caches) the source bitstream parameters for a session. */
    private SourceVideoInfo sourceVideoInfo(HlsSession session) {
        if (!session.sourceInfoProbed) {
            synchronized (session) {
                if (!session.sourceInfoProbed) {
                    session.sourceInfo = probeSourceVideo(session.video);
                    session.sourceInfoProbed = true;
                }
            }
        }
        return session.sourceInfo;
    }

    public String getMasterPlaylist(String sessionId) {
        HlsSession session = activeSessions.get(sessionId);
        if (session == null) return null;
        session.markAccessed();
        StringBuilder sb = new StringBuilder();
        sb.append("#EXTM3U\n");
        sb.append("#EXT-X-VERSION:").append(USE_FMP4_HLS ? 7 : 3).append("\n");
        sb.append("#EXT-X-INDEPENDENT-SEGMENTS\n");
        int masterVariantHeight = session.variants != null && !session.variants.isEmpty()
                ? session.variants.get(0).height : 0;
        SourceVideoInfo source = sourceVideoInfo(session);
        String codecs = deriveCodecsString(session.video, session.outputCodec, masterVariantHeight, source);
        // Evidence for client-side codec rejections (manifestIncompatibleCodecsError):
        // record exactly what this session advertised, once per session.
        if (!session.masterCodecsLogged) {
            session.masterCodecsLogged = true;
            LOG.info("HLS master {} declares CODECS=\"{}\" (outputCodec={}, variantHeight={}, sourceProfile={}, sourceLevel={}, ua={})",
                    sessionId, codecs, session.outputCodec, masterVariantHeight,
                    source != null ? source.profile : null,
                    source != null ? source.level : null,
                    session.userAgent);
        }
        double fps = source != null && source.fps > 0
                ? source.fps
                : (session.video.frameRate != null && session.video.frameRate > 0
                        ? session.video.frameRate : 30);
        String frameRate = formatFrameRate(fps);
        List<SubtitleTrack> servableSubs = servableSubtitleTracks(session);
        String subsAttr = servableSubs.isEmpty() ? "" : ",SUBTITLES=\"subs\"";
        
        if (session.audioTracks.size() > 1) {
            Integer preferredIndex = session.getPreferredAudioTrackIndex();
            for (int i = 0; i < session.audioTracks.size(); i++) {
                AudioTrack track = session.audioTracks.get(i);
                String audioName = "audio_" + track.trackIndex;
                boolean preferred = preferredIndex != null && preferredIndex >= 0
                        && preferredIndex.equals(track.trackIndex);
                boolean isDefault = preferred || track.isDefault;
                if (preferred) {
                    LOG.info("Marking preferred audio track {} (index {}) as DEFAULT in master playlist for session {}", track.displayName, track.trackIndex, session.sessionId);
                }
                sb.append("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"" + track.displayName + "\",LANGUAGE=\"" + (track.languageCode != null ? track.languageCode : "und") + "\",AUTOSELECT=" + (isDefault ? "YES" : "NO") + ",DEFAULT=" + (isDefault ? "YES" : "NO") + ",URI=\"/api/hls/playlist/" + session.sessionId + "/" + audioName + ".m3u8\"\n");
            }
        }

        if (!servableSubs.isEmpty()) {
            int subIndex = 0;
            for (SubtitleTrack track : servableSubs) {
                String subName = subtitlePlaylistName(subIndex++);
                String lang = normalizeLanguageCode(track.languageCode);
                String name = (track.displayName != null && !track.displayName.isBlank()) ? track.displayName
                        : ((track.languageName != null && !track.languageName.isBlank()) ? track.languageName : "Subtitle " + subIndex);
                name = name.replace("\"", "'");
                sb.append("#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"" + name + "\",LANGUAGE=\"" + lang
                        + "\",AUTOSELECT=" + (track.isDefault ? "YES" : "NO")
                        + ",DEFAULT=" + (track.isDefault ? "YES" : "NO")
                        + ",FORCED=" + (track.isForced ? "YES" : "NO")
                        + ",URI=\"/api/hls/playlist/" + session.sessionId + "/" + subName + ".m3u8\"\n");
            }
        }
        
        List<VariantConfig> variants = session.variants;
        if (variants == null || variants.isEmpty()) {
            String resolution = (source != null && source.width != null && source.height != null
                    && source.width > 0 && source.height > 0)
                    ? source.width + "x" + source.height
                    : deriveResolutionString(session.video);
            if (session.audioTracks.size() > 1) {
                sb.append("#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=" + resolution + ",CODECS=\"" + codecs + "\",AUDIO=\"audio\"" + subsAttr + ",FRAME-RATE=" + frameRate + "\n");
            } else {
                sb.append("#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=" + resolution + ",CODECS=\"" + codecs + "\"" + subsAttr + ",FRAME-RATE=" + frameRate + "\n");
            }
            sb.append("/api/hls/playlist/" + session.sessionId + "/" + VIDEO_VARIANT + ".m3u8\n");
        } else {
            int w = 1920, h = 1080;
            if (source != null && source.width != null && source.height != null
                    && source.width > 0 && source.height > 0) {
                w = source.width;
                h = source.height;
            } else {
                try {
                    if (session.video.resolution != null && session.video.resolution.contains("x")) {
                        String[] p = session.video.resolution.split("x");
                        w = Integer.parseInt(p[0]);
                        h = Integer.parseInt(p[1]);
                    }
                } catch (NumberFormatException e) {
                    LOG.debug("Could not parse resolution '{}' for master playlist; using {}x{}",
                            session.video.resolution, w, h);
                }
            }
            double aspect = (double) w / h;
            
            for (VariantConfig v : variants) {
                int vW = (int) Math.round(v.height * aspect);
                if (vW % 2 != 0) vW--;
                int vH = v.height;
                if (vH % 2 != 0) vH--;
                String audioAttr = (session.audioTracks.size() > 1) ? ",AUDIO=\"audio\"" : "";
                sb.append("#EXT-X-STREAM-INF:BANDWIDTH=" + v.bandwidth + ",RESOLUTION=" + vW + "x" + vH + ",CODECS=\"" + codecs + "\"" + audioAttr + subsAttr + ",FRAME-RATE=" + frameRate + "\n");
                sb.append("/api/hls/playlist/" + session.sessionId + "/" + v.name + ".m3u8\n");
            }
        }
        return sb.toString();
    }

    public String getMediaPlaylist(String sessionId, String variantName) {
        HlsSession session = activeSessions.get(sessionId);
        if (session == null) return null;
        session.markAccessed();
        Path playlistFile = session.sessionDir.resolve(variantName + ".m3u8");
        if (!Files.exists(playlistFile)) {
            return buildPartialPlaylist(session, variantName, Collections.emptySet());
        }
        try {
            String content = Files.readString(playlistFile);
            content = rewriteRelativeSegmentPaths(content, session.sessionId, variantName);
            content = ensureEventPlaylistType(content);
            if (!content.contains("#EXT-X-ENDLIST")) {
                Set<String> alreadyListed = parseSegmentNames(content);
                String partial = buildPartialPlaylist(session, variantName, alreadyListed);
                if (!partial.isEmpty()) {
                    return ensureEventPlaylistType(mergePlaylistContent(content, partial));
                }
                return content;
            }
            return content;
        } catch (IOException e) {
            LOG.warn("Error reading playlist {}: {}", playlistFile, e.getMessage());
            return buildPartialPlaylist(session, variantName, Collections.emptySet());
        }
    }

    /**
     * Joins the encoder-written playlist with locally appended segments.
     *
     * <p>Structural invariant: every line of the result is complete. The rewrite
     * step drops the file's trailing newline ({@code String.split} discards it),
     * so a naive concatenation glues the last segment URI to the first
     * {@code #EXTINF} ({@code ...m4s#EXTINF:...}) and hls.js rejects every
     * refresh with {@code levelParsingError}.
     */
    static String mergePlaylistContent(String content, String partial) {
        if (content == null || content.isEmpty()) {
            return partial;
        }
        if (partial == null || partial.isEmpty()) {
            return content;
        }
        return content.endsWith("\n") ? content + partial : content + "\n" + partial;
    }

    private Set<String> parseSegmentNames(String playlist) {
        Set<String> names = new HashSet<>();
        for (String line : playlist.split("\n")) {
            String trimmed = line.trim();
            if ((trimmed.endsWith(".ts") || trimmed.endsWith(".m4s") || trimmed.endsWith(".vtt")) && !trimmed.startsWith("#")) {
                String name = trimmed.contains("/") ?
                    trimmed.substring(trimmed.lastIndexOf('/') + 1) : trimmed;
                names.add(name);
            }
        }
        return names;
    }

    private String rewriteRelativeSegmentPaths(String playlist, String sessionId, String variantName) {
        String prefix = "/api/hls/media/" + sessionId + "/" + variantName + "/";
        String[] lines = playlist.split("\n");
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < lines.length; i++) {
            String trimmed = lines[i].trim();
            if ((trimmed.endsWith(".ts") || trimmed.endsWith(".m4s") || trimmed.endsWith(".vtt")) && !trimmed.startsWith("/") && !trimmed.startsWith("#")) {
                sb.append(prefix).append(trimmed);
                } else if (trimmed.startsWith("#EXT-X-MAP:URI=\"")) {
                    int idx = trimmed.indexOf("\"", 16);
                    if (idx != -1) {
                        String uri = trimmed.substring(16, idx);
                        int lastSlash = Math.max(uri.lastIndexOf('\\'), uri.lastIndexOf('/'));
                        String filename = uri.substring(lastSlash + 1);
                        sb.append("#EXT-X-MAP:URI=\"").append(prefix).append(filename).append("\"");
                    } else {
                        sb.append(lines[i]);
                    }
            } else {
                sb.append(lines[i]);
            }
            if (i < lines.length - 1) sb.append("\n");
        }
        return sb.toString();
    }

    /**
     * Mark a growing local-library playlist as an EVENT, not a live stream.
     * Without this, hls.js treats the growing VOD playlist as live, applies
     * liveSyncDurationCount, and starts at the encoder's latest segment instead
     * of at 0:00.
     */
    private static String ensureEventPlaylistType(String content) {
        if (content == null || content.contains("#EXT-X-PLAYLIST-TYPE:")) return content;
        int version = content.indexOf("#EXT-X-VERSION:");
        if (version >= 0) {
            int lineEnd = content.indexOf('\n', version);
            if (lineEnd >= 0) {
                return content.substring(0, lineEnd + 1)
                        + "#EXT-X-PLAYLIST-TYPE:EVENT\n"
                        + content.substring(lineEnd + 1);
            }
        }
        return "#EXT-X-PLAYLIST-TYPE:EVENT\n" + content;
    }

    private String buildPartialPlaylist(HlsSession session, String variantName, Set<String> alreadyListed) {
        StringBuilder sb = new StringBuilder();

        String segmentExt = variantName.startsWith("sub_") ? ".vtt" : (USE_FMP4_HLS ? ".m4s" : ".ts");
        File[] segments = session.sessionDir.toFile().listFiles(
            (dir, name) -> name.startsWith(variantName + "_") && name.endsWith(segmentExt)
        );

        if (segments == null || segments.length == 0) {
            LOG.debug("No segments found for {} in {}", variantName, session.sessionDir);
            if (alreadyListed.isEmpty()) {
                sb.append("#EXTM3U\n");
                sb.append("#EXT-X-VERSION:").append(USE_FMP4_HLS ? 7 : 3).append("\n");
                sb.append("#EXT-X-INDEPENDENT-SEGMENTS\n");
                sb.append("#EXT-X-PLAYLIST-TYPE:EVENT\n");
                sb.append("#EXT-X-TARGETDURATION:6\n");
                sb.append("#EXT-X-MEDIA-SEQUENCE:0\n");
            }
            return sb.toString();
        }

        Arrays.sort(segments, Comparator.comparing(File::getName));

        // Parse EXTINF durations from FFmpeg playlist if it exists
        Map<String, Double> segmentDurations = parseSegmentDurations(session, variantName);
        double targetDuration = 6.0;
        if (!segmentDurations.isEmpty()) {
            targetDuration = segmentDurations.values().stream().max(Double::compare).orElse(6.0);
        }

        boolean standalone = alreadyListed.isEmpty();
        if (standalone) {
            sb.append("#EXTM3U\n");
            sb.append("#EXT-X-VERSION:").append(USE_FMP4_HLS ? 7 : 3).append("\n");
            sb.append("#EXT-X-INDEPENDENT-SEGMENTS\n");
            sb.append("#EXT-X-PLAYLIST-TYPE:EVENT\n");
            sb.append("#EXT-X-TARGETDURATION:").append((int)Math.ceil(targetDuration)).append("\n");
            if (USE_FMP4_HLS && !variantName.startsWith("sub_")) {
                // Must match the encoder's -hls_fmp4_init_filename ({variant}_init.mp4);
                // a wrong name 404s the init segment and hls.js aborts the variant.
                sb.append("#EXT-X-MAP:URI=\"/api/hls/media/" + session.sessionId + "/" + variantName + "/" + variantName + "_init.mp4\"\n");
            }
            sb.append("#EXT-X-MEDIA-SEQUENCE:").append(parseSegmentNumber(segments[0].getName())).append("\n");
            if (session.lastRestartTimes.containsKey(variantName) && 
                (System.currentTimeMillis() - session.lastRestartTimes.get(variantName)) < 120000) {
                sb.append("#EXT-X-DISCONTINUITY\n");
            }
        }

        for (File seg : segments) {
            String segName = seg.getName();
            if (alreadyListed.contains(segName)) continue;
            double duration = segmentDurations.getOrDefault(segName, targetDuration);
            sb.append(String.format("#EXTINF:%.3f,\n", duration));
            sb.append("/api/hls/media/" + session.sessionId + "/" + variantName + "/" + segName).append("\n");
        }

        return sb.toString();
    }

    private Map<String, Double> parseSegmentDurations(HlsSession session, String variantName) {
        Map<String, Double> durations = new HashMap<>();
        Path playlistFile = session.sessionDir.resolve(variantName + ".m3u8");
        if (!Files.exists(playlistFile)) {
            return durations;
        }
        try {
            List<String> lines = Files.readAllLines(playlistFile);
            String lastSegmentName = null;
            for (int i = 0; i < lines.size(); i++) {
                String line = lines.get(i).trim();
                if (line.startsWith("#EXTINF:")) {
                    try {
                        String durationStr = line.substring(8, line.indexOf(',')).trim();
                        double duration = Double.parseDouble(durationStr);
                        // Next non-empty, non-comment line should be the segment
                        for (int j = i + 1; j < lines.size(); j++) {
                            String segLine = lines.get(j).trim();
                            if (!segLine.isEmpty() && !segLine.startsWith("#")) {
                                String segName = segLine.contains("/") ? 
                                    segLine.substring(segLine.lastIndexOf('/') + 1) : segLine;
                                durations.put(segName, duration);
                                break;
                            }
                        }
                    } catch (Exception ignored) {}
                }
            }
        } catch (IOException e) {
            LOG.warn("Failed to parse segment durations from {}: {}", playlistFile, e.getMessage());
        }
        return durations;
    }

    private int parseSegmentNumber(String filename) {
        try {
            String numPart = filename.replaceAll(".*_(\\d+)\\.(ts|m4s)", "$1");
            return Integer.parseInt(numPart);
        } catch (Exception e) {
            return 0;
        }
    }

    public File getSegment(String sessionId, String variantName, String segmentName) {
        HlsSession session = activeSessions.get(sessionId);
        if (session == null) return null;
        session.markAccessed();
        File segment = session.sessionDir.resolve(segmentName).toFile();
        return segment.exists() ? segment : null;
    }

    public Path getSegmentPath(String sessionId, String variantName, String segmentName) {
        HlsSession session = activeSessions.get(sessionId);
        if (session == null) return null;
        session.markAccessed();
        return session.sessionDir.resolve(segmentName);
    }

    // Apple players require X-TIMESTAMP-MAP in HLS WebVTT to sync cues to the
    // media timeline, but ffmpeg never emits it â€” without the header, enabling
    // subtitles stalls playback. Cues use absolute media timestamps from 0 and
    // the variant starts at 0, so LOCAL 00:00 maps to MPEGTS 0.
    private static final String VTT_TIMESTAMP_MAP = "X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0";

    public java.io.File getVttSegmentFile(String sessionId, String variantName, String segmentName) {
        Path p = getSegmentPath(sessionId, variantName, segmentName);
        if (p == null || !Files.exists(p)) return null;
        ensureTimestampMap(p);
        return p.toFile();
    }

    private void ensureTimestampMap(Path vtt) {
        try {
            String content = Files.readString(vtt);
            if (!content.startsWith("WEBVTT") || content.contains("X-TIMESTAMP-MAP")) return;
            int nl = content.indexOf('\n');
            String fixed = content.substring(0, nl + 1) + VTT_TIMESTAMP_MAP + "\n" + content.substring(nl + 1);
            Path tmp = vtt.resolveSibling(vtt.getFileName() + ".tmp");
            Files.writeString(tmp, fixed);
            Files.move(tmp, vtt, java.nio.file.StandardCopyOption.ATOMIC_MOVE, java.nio.file.StandardCopyOption.REPLACE_EXISTING);
        } catch (IOException e) {
            LOG.debug("Could not inject X-TIMESTAMP-MAP into {}: {}", vtt.getFileName(), e.getMessage());
        }
    }

    public Path getInitSegmentPath(String sessionId, String variantName) {
        HlsSession session = activeSessions.get(sessionId);
        if (session == null) return null;
        session.markAccessed();
        return session.sessionDir.resolve(variantName + "_init.mp4");
    }

    private synchronized Path getHlsBasePath() {
        if (hlsBasePath == null) {
            try {
                String libraryPath = settingsService.getOrCreateSettings().getVideoLibraryPath();
                if (libraryPath != null && !libraryPath.isEmpty()) {
                    hlsBasePath = java.nio.file.Paths.get(libraryPath, "hls").toAbsolutePath();
                } else {
                    hlsBasePath = Path.of(System.getProperty("user.dir")).resolve("sessions").resolve("hls").toAbsolutePath();
                }
                Files.createDirectories(hlsBasePath);
            } catch (IOException e) {
                hlsBasePath = Path.of(System.getProperty("java.io.tmpdir"), "jmedia-hls").toAbsolutePath();
            }
        }
        return hlsBasePath;
    }

    public void destroySession(String sessionId) {
        HlsSession session = activeSessions.remove(sessionId);
        if (session != null) {
            session.stop();
            endXtreamLinkedSession(session, "disconnected");
            try {
                if (session.sessionDir != null) {
                    deleteDirectory(session.sessionDir);
                }
            } catch (Exception e) {
                LOG.warn("Failed to delete HLS session directory {}: {}", session.sessionDir, e.getMessage());
            }
            LOG.info("Destroyed HLS session {}", sessionId);
        }
    }

    private void deleteDirectory(Path dir) {
        if (dir == null || !Files.exists(dir)) return;
        try (java.util.stream.Stream<Path> walk = Files.walk(dir)) {
            walk.sorted(java.util.Comparator.reverseOrder())
                .forEach(p -> {
                    try { Files.deleteIfExists(p); } catch (IOException ignored) {}
                });
        } catch (IOException e) {
            LOG.warn("Failed to delete directory {}: {}", dir, e.getMessage());
        }
    }

    private static final long SESSION_IDLE_TTL_MS = 60 * 1000L; // 60s â€” stop segment generation ~1 min after the player closes
    /** Explicit startup window; a STARTING session is not reaped before this deadline. */
    private static final long SESSION_STARTUP_DEADLINE_MS = 30 * 1000L;

    /** Session lifecycle: cleanup may only reap ACTIVE (dead/idle) or FAILED sessions. */
    public enum SessionState { STARTING, ACTIVE, FAILED }

    private final ScheduledExecutorService hwRetryExecutor = Executors.newSingleThreadScheduledExecutor(r -> {
        Thread t = new Thread(r, "hls-hw-retry");
        t.setDaemon(true);
        return t;
    });
    private final ScheduledExecutorService sessionCleanupExecutor = Executors.newSingleThreadScheduledExecutor(r -> {
        Thread t = new Thread(r, "hls-session-cleanup");
        t.setDaemon(true);
        return t;
    });

    @PostConstruct
    public void init() {
        sessionCleanupExecutor.scheduleAtFixedRate(this::cleanupAbandonedSessions, 20, 20, TimeUnit.SECONDS);
        LOG.info("HlsService initialized with periodic session cleanup (TTL: {} min)", SESSION_IDLE_TTL_MS / 60000);
    }

    @PreDestroy
    public void shutdown() {
        hwRetryExecutor.shutdownNow();
        sessionCleanupExecutor.shutdownNow();
        activeSessions.values().forEach(s -> {
            endXtreamLinkedSession(s, "disconnected");
            s.stop();
        });
        activeSessions.clear();
        LOG.info("HlsService shutdown complete");
    }

    private void cleanupAbandonedSessions() {
        long now = System.currentTimeMillis();
        List<String> toRemove = new ArrayList<>();
        
        for (Map.Entry<String, HlsSession> entry : activeSessions.entrySet()) {
            HlsSession session = entry.getValue();
            boolean recentlyRestarted = session.lastRestartTimes.values().stream().anyMatch(t -> (now - t) < 120000L);
            boolean hasAliveProcess = session.processes.values().stream().anyMatch(Process::isAlive);
            if (shouldReapSession(session.state, session.createdAt, session.lastAccessed,
                    session.completedNormally, hasAliveProcess, recentlyRestarted, now)) {
                LOG.debug("HLS session {} marked for cleanup (state={})", session.sessionId, session.state);
                toRemove.add(entry.getKey());
            }
        }
        
        for (String sessionId : toRemove) {
            HlsSession session = activeSessions.get(sessionId);
            endXtreamLinkedSession(session, "timeout");
            destroySession(sessionId);
        }
        
        if (!toRemove.isEmpty()) {
            LOG.info("Cleaned up {} abandoned HLS sessions", toRemove.size());
        }
    }

    /**
     * Cleanup invariant: a STARTING session is never reaped for "no process yet";
     * only the explicit startup deadline or a FAILED state may remove it. ACTIVE
     * sessions follow the normal dead-process/idle rules.
     */
    static boolean shouldReapSession(SessionState state, long createdAt, long lastAccessed,
                                     boolean completedNormally, boolean hasAliveProcess,
                                     boolean recentlyRestarted, long now) {
        if (state == SessionState.STARTING) {
            return (now - createdAt) >= SESSION_STARTUP_DEADLINE_MS;
        }
        if (state == SessionState.FAILED) {
            return true;
        }
        if (recentlyRestarted) {
            return false;
        }
        if (!hasAliveProcess) {
            return !(completedNormally && (now - lastAccessed) <= SESSION_IDLE_TTL_MS);
        }
        return (now - lastAccessed) > SESSION_IDLE_TTL_MS;
    }

    public static class HlsSession {
        public final String sessionId;
        public final Video video;
        public final List<AudioTrack> audioTracks;
        public final List<SubtitleTrack> subtitleTracks;
        public final Path sessionDir;
        public final double startSeconds;
        /**
         * Content position the encoder really starts from. For copy mode this is
         * the keyframe at or before {@link #startSeconds}; for transcode it is the
         * requested position. Clients must use this for the clock and subtitles.
         */
        public volatile double effectiveStartSeconds;
        public final long createdAt;
        public final List<String> audioPlaylistNames = new java.util.concurrent.CopyOnWriteArrayList<>();
        public volatile long lastAccessed;
        private final Map<String, Process> processes = new ConcurrentHashMap<>();
        private final Map<String, Integer> restartAttempts = new ConcurrentHashMap<>();
        private final Map<String, Long> lastRestartTimes = new ConcurrentHashMap<>();
        private final Map<String, Integer> lastMediaSequences = new ConcurrentHashMap<>();
        /** Latest FFmpeg -progress values per variant (speed, fps, bitrate, out_time...). */
        public final Map<String, Map<String, String>> encoderProgress = new ConcurrentHashMap<>();
        private Integer preferredAudioTrackIndex = null;

        public volatile boolean stopped = false;
        public volatile boolean completedNormally = false;

        /**
         * STARTING sessions have no registered encoder yet and must never be
         * reaped as abandoned; only the explicit startup deadline or a failed
         * encoder may move them out of STARTING.
         */
        public volatile SessionState state = SessionState.STARTING;

        public volatile String deviceToken;

        public Long profileId;

        /**
         * Non-null only when the server-side Xtream stream handler created this
         * session ({@code deviceToken = "xtream:<sessionId>"}). IPTV clients have
         * no JMedia cookie, so these sessions are readable with the session id
         * alone. The REST create endpoint never sets it: a web caller cannot opt
         * into the cookie-less branch via the client-supplied device token.
         */
        public volatile String xtreamSessionId;

        /** Actual video codec this session produces ({@code copy}/{@code h264}). */
        public volatile String outputCodec = TranscodingService.CODEC_COPY;

        /** Client-declared audio capabilities ({@code ?audioCodecs=ac3,eac3}); null = legacy. */
        public volatile String audioCodecsParam;
        /** Request UA, used for the legacy audio-capability fallback. */
        public volatile String userAgent;

        /** True once the master CODECS line has been logged, to keep it one line per session. */
        public volatile boolean masterCodecsLogged = false;

        /** Cached bitstream parameters (copy-mode CODECS); probed once per session. */
        public volatile SourceVideoInfo sourceInfo;
        public volatile boolean sourceInfoProbed = false;

        public int qualityHeight = 0;
        public List<VariantConfig> variants = null;

        public HlsSession(String id, Video v, List<AudioTrack> tracks, List<SubtitleTrack> subs, Path d, double s) {
            sessionId = id;
            video = v;
            audioTracks = tracks;
            subtitleTracks = subs;
            sessionDir = d;
            startSeconds = s;
            effectiveStartSeconds = s;
            createdAt = System.currentTimeMillis();
            lastAccessed = System.currentTimeMillis();
        }

        public void markAccessed() {
            lastAccessed = System.currentTimeMillis();
        }

        public void addProcess(String variantName, Process process) {
            processes.put(variantName, process);
            // First registered encoder: the session is now genuinely active and
            // may be reaped by the normal dead-process/idle rules.
            state = SessionState.ACTIVE;
        }

        public void removeProcess(String variantName) {
            Process p = processes.remove(variantName);
            if (p != null) {
                try { p.destroyForcibly(); } catch (Exception e) {}
            }
        }

        public void stop() {
            stopped = true;
            processes.values().forEach(p -> {
                try { p.destroyForcibly(); } catch (Exception e) {}
            });
            processes.clear();
        }

        /** Number of variant encoders still alive, for the activity board. */
        public int activeEncoderCount() {
            int count = 0;
            for (Process process : processes.values()) {
                if (process != null && process.isAlive()) count++;
            }
            return count;
        }

        public void setPreferredAudioTrackIndex(Integer trackIndex) {
            this.preferredAudioTrackIndex = trackIndex;
        }

        public Integer getPreferredAudioTrackIndex() {
            return preferredAudioTrackIndex;
        }

        public int getRestartCount(String variantName) {
            return restartAttempts.getOrDefault(variantName, 0);
        }

        public void incrementRestartCount(String variantName) {
            restartAttempts.merge(variantName, 1, Integer::sum);
        }
    }

    private void cleanupSessionDirectory(Path sessionDir) {
        try (DirectoryStream<Path> stream = Files.newDirectoryStream(sessionDir, "*.{ts,m4s,m3u8,mp4,vtt}")) {
            for (Path entry : stream) {
                Files.deleteIfExists(entry);
            }
        } catch (IOException e) {
            LOG.warn("Failed to clean old segment files for session {}: {}", sessionDir.getFileName(), e.getMessage());
        }
    }

    public static class SessionInfo {
        public final String sessionId;
        public final String playlistUrl;
        /** Real content origin of the encoder (keyframe-aligned for copy mode). */
        public final double startTime;
        public SessionInfo(String id, String url, double startTime) {
            sessionId = id;
            playlistUrl = url;
            this.startTime = startTime;
        }
    }
}
