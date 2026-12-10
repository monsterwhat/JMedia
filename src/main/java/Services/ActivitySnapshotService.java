package Services;

import API.WS.WebSocketManager;
import Controllers.PlaybackController;
import Models.Settings.Profile;
import Models.Settings.Session;
import Models.Settings.User;
import Models.Settings.XtreamSession;
import Models.Music.Song;
import Models.Video.Video;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Read-only aggregation for the admin activity board.
 *
 * <p>Each source is read through its own short transaction (or from memory);
 * no two persistence units are ever enlisted in one transaction. Nothing here
 * creates playback state: music comes from the in-memory map, video from
 * persisted rows only, HLS/transcodes from their live maps.
 */
@ApplicationScoped
public class ActivitySnapshotService {

    private static final Logger LOG = LoggerFactory.getLogger(ActivitySnapshotService.class);

    @Inject PlaybackController playbackController;
    @Inject ProfileSessionStateService profileSessionStateService;
    @Inject HlsService hlsService;
    @Inject TranscodingService transcodingService;
    @Inject WebSocketManager webSocketManager;
    @Inject SessionService sessionService;
    @Inject XtreamSessionService xtreamSessionService;
    @Inject ProfileService profileService;
    @Inject VideoService videoService;
    @Inject SystemInfoService systemInfoService;
    @Inject NetworkStatsService networkStatsService;
    @Inject ProgressivePlaybackRegistry progressivePlaybackRegistry;
    @Inject LivePlaybackRegistry livePlaybackRegistry;
    @Inject AdminAuditService adminAuditService;

    public Map<String, Object> snapshot() {
        Map<String, Object> root = new LinkedHashMap<>();
        root.put("generatedAt", System.currentTimeMillis());
        root.put("serverBootId", PlaybackController.getServerBootId());

        Map<Long, String> profileNames = loadProfileNames();

        List<Map<String, Object>> hls = hlsService.snapshotSessions();
        Map<Long, List<Map<String, Object>>> hlsByProfile = new HashMap<>();
        Map<String, Map<String, Object>> hlsByXtream = new HashMap<>();
        for (Map<String, Object> h : hls) {
            Long profileId = asLong(h.get("profileId"));
            if (profileId != null) {
                hlsByProfile.computeIfAbsent(profileId, k -> new ArrayList<>()).add(h);
            }
            Object xtreamId = h.get("xtreamSessionId");
            if (xtreamId != null) hlsByXtream.put(String.valueOf(xtreamId), h);
        }

        List<Map<String, Object>> sessions = new ArrayList<>();
        Set<String> consumedHls = new HashSet<>();

        List<Map<String, Object>> progressive = progressivePlaybackRegistry.snapshot();
        Map<String, Map<String, Object>> progressiveByKey = new HashMap<>();
        for (Map<String, Object> playback : progressive) {
            Object playbackKey = playback.get("playbackKey");
            if (playbackKey != null) progressiveByKey.put(String.valueOf(playbackKey), playback);
        }
        Set<String> consumedProgressive = new HashSet<>();

        List<Map<String, Object>> activeTranscodes = transcodingService.snapshotActive();
        Map<Long, Map<String, Object>> transcodesByVideo = indexTranscodes(activeTranscodes);

        appendMusic(sessions, profileNames);
        appendVideo(sessions, profileNames, hlsByProfile, consumedHls, progressiveByKey, consumedProgressive, transcodesByVideo);
        appendHlsWithoutState(sessions, profileNames, hls, consumedHls);
        appendProgressiveWithoutState(sessions, profileNames, progressive, consumedProgressive);
        appendXtream(sessions, hlsByXtream);

        List<Map<String, Object>> livePlaybacks = livePlaybackRegistry.snapshot();
        appendLivePlayback(sessions, livePlaybacks, loadUserNames(livePlaybacks));
        root.put("sessions", sessions);

        List<Map<String, Object>> clients = loadClients(profileNames);
        root.put("clients", clients);

        int playing = 0;
        for (Map<String, Object> s : sessions) {
            if (Boolean.TRUE.equals(s.get("playing"))) playing++;
        }
        Map<String, Object> summary = new LinkedHashMap<>();
        summary.put("playing", playing);
        summary.put("sessions", sessions.size());
        summary.put("clients", clients.size());
        summary.put("transcodes", transcodingService.getActiveTranscodeCount());
        summary.put("streamingKbps", streamingKbps(sessions));
        root.put("summary", summary);

        try {
            root.put("system", systemInfoService.snapshot());
        } catch (RuntimeException e) {
            LOG.warn("Activity: system snapshot failed", e);
            root.put("system", Map.of());
        }

        Map<String, Object> transcoding = new LinkedHashMap<>();
        transcoding.put("stats", transcodingService.getStats());
        transcoding.put("active", activeTranscodes);
        root.put("transcoding", transcoding);
        root.put("audit", adminAuditService.recent());
        root.put("network", networkStatsService.snapshot());

        return root;
    }

    private Map<Long, String> loadProfileNames() {
        Map<Long, String> names = new HashMap<>();
        try {
            for (Profile profile : profileService.findAll()) {
                if (profile != null && profile.id != null) {
                    names.put(profile.id, profile.name);
                }
            }
        } catch (RuntimeException e) {
            LOG.warn("Activity: could not load profile names", e);
        }
        return names;
    }

    private void appendMusic(List<Map<String, Object>> sessions, Map<Long, String> profileNames) {
        try {
            for (Map<String, Object> state : playbackController.snapshotStates()) {
                Long profileId = asLong(state.get("profileId"));
                Map<String, Object> row = new LinkedHashMap<>();
                row.put("key", "music:" + profileId);
                row.put("kind", "music");
                row.put("transport", "music");
                row.put("profileId", profileId);
                row.put("profileName", profileNames.get(profileId));
                row.put("title", state.get("songName"));
                row.put("subtitle", state.get("artistName"));
                row.put("positionSeconds", state.get("currentTime"));
                row.put("durationSeconds", state.get("duration"));
                row.put("playing", state.get("playing"));
                int clients = profileId != null ? webSocketManager.getMusicSessionCount(profileId) : 0;
                row.put("clients", clients);
                row.put("stale", Boolean.TRUE.equals(state.get("playing")) && clients == 0);
                row.put("lastActivity", state.get("lastUpdateTime"));
                row.put("shuffleMode", state.get("shuffleMode"));
                row.put("repeatMode", state.get("repeatMode"));
                row.put("djModeActive", state.get("djModeActive"));
                row.put("cueSize", state.get("cueSize"));
                row.put("cueIndex", state.get("cueIndex"));
                row.put("quality", musicQuality(asLong(state.get("currentSongId"))));
                row.put("songId", asLong(state.get("currentSongId")));
                sessions.add(row);
            }
        } catch (RuntimeException e) {
            LOG.warn("Activity: music snapshot failed", e);
        }
    }

    private void appendVideo(List<Map<String, Object>> sessions, Map<Long, String> profileNames,
                             Map<Long, List<Map<String, Object>>> hlsByProfile,
                             Set<String> consumedHls,
                             Map<String, Map<String, Object>> progressiveByKey,
                             Set<String> consumedProgressive,
                             Map<Long, Map<String, Object>> transcodesByVideo) {
        List<Map<String, Object>> states;
        try {
            states = profileSessionStateService.snapshotStates();
        } catch (RuntimeException e) {
            LOG.warn("Activity: video state snapshot failed", e);
            return;
        }
        for (Map<String, Object> state : states) {
            Long profileId = asLong(state.get("profileId"));
            Long videoId = asLong(state.get("currentVideoId"));
            if (videoId == null) continue;

            Map<String, Object> row = new LinkedHashMap<>();
            row.put("key", "video:" + profileId);
            row.put("kind", "video");
            row.put("videoId", videoId);
            row.put("profileId", profileId);
            row.put("profileName", profileNames.get(profileId));
            row.put("positionSeconds", state.get("currentTime"));
            row.put("playing", state.get("playing"));
            int clients = profileId != null ? webSocketManager.getVideoSessionCount(profileId) : 0;
            row.put("clients", clients);
            row.put("stale", Boolean.TRUE.equals(state.get("playing")) && clients == 0);
            row.put("lastActivity", state.get("lastUpdateTime"));

            Map<String, Object> hlsRow = null;
            List<Map<String, Object>> candidates = profileId != null ? hlsByProfile.get(profileId) : null;
            if (candidates != null) {
                for (Map<String, Object> candidate : candidates) {
                    if (videoId.equals(asLong(candidate.get("videoId")))) {
                        hlsRow = candidate;
                        consumedHls.add(String.valueOf(candidate.get("sessionId")));
                        break;
                    }
                }
            }
            if (hlsRow != null) {
                row.put("transport", "hls");
                row.put("title", hlsRow.get("title"));
                row.put("subtitle", episodeLabel(hlsRow));
                row.put("durationSeconds", hlsRow.get("durationSeconds"));
                row.put("quality", qualityFromHls(hlsRow));
                row.put("sessionId", hlsRow.get("sessionId"));
                row.put("startedAt", hlsRow.get("createdAt"));
                row.put("hlsState", hlsRow.get("state"));
                row.put("encoders", hlsRow.get("encoders"));
                row.put("xtreamSessionId", hlsRow.get("xtreamSessionId"));
                putTranscodeProgress(row, hlsRow.get("speed"), hlsRow.get("fps"), hlsRow.get("bitrate"));
            } else {
                row.put("transport", "progressive");
                Video video = loadVideo(videoId);
                row.put("title", video != null ? video.title : null);
                row.put("subtitle", video != null ? video.seriesTitle : null);
                row.put("durationSeconds",
                        video != null && video.duration != null ? video.duration / 1000.0 : 0.0);
                String playbackKey = progressiveKey(profileId, videoId);
                Map<String, Object> playback = progressiveByKey.get(playbackKey);
                if (playback != null) {
                    consumedProgressive.add(playbackKey);
                    row.put("quality", qualityFromProgressive(video, playback));
                    row.put("ip", playback.get("ip"));
                    row.put("userAgent", playback.get("userAgent"));
                    row.put("transportBytes", playback.get("bytes"));
                    row.put("transportRequests", playback.get("requests"));
                    row.put("startedAt", playback.get("startedAt"));
                    row.put("lastByteAt", playback.get("lastActivity"));
                    boolean active = Boolean.TRUE.equals(playback.get("active"));
                    row.put("transportActive", active);
                    if (active) {
                        // Bytes are still flowing, so a missing socket does not make
                        // this row stale: the media element can outlive its socket.
                        row.put("stale", false);
                    }
                    row.put("lastActivity", later(row.get("lastActivity"), playback.get("lastActivity")));
                } else {
                    row.put("quality", qualityFromVideo(video));
                }
                Map<String, Object> transcode = transcodesByVideo.get(videoId);
                if (transcode != null) {
                    putTranscodeProgress(row, transcode.get("speed"), transcode.get("fps"), transcode.get("bitrate"));
                }
            }
            sessions.add(row);
        }
    }

    private void appendHlsWithoutState(List<Map<String, Object>> sessions, Map<Long, String> profileNames,
                                       List<Map<String, Object>> hls, Set<String> consumedHls) {
        for (Map<String, Object> hlsRow : hls) {
            String sessionId = String.valueOf(hlsRow.get("sessionId"));
            if (consumedHls.contains(sessionId)) continue;
            Long profileId = asLong(hlsRow.get("profileId"));
            if (profileId == null) continue; // Xtream HLS is merged into its Xtream row
            Map<String, Object> row = new LinkedHashMap<>();
            row.put("key", "hls:" + sessionId);
            row.put("kind", "video");
            row.put("videoId", hlsRow.get("videoId"));
            row.put("transport", "hls");
            row.put("profileId", profileId);
            row.put("profileName", profileNames.get(profileId));
            row.put("title", hlsRow.get("title"));
            row.put("subtitle", episodeLabel(hlsRow));
            row.put("positionSeconds", hlsRow.get("startSeconds"));
            row.put("durationSeconds", hlsRow.get("durationSeconds"));
            int encoders = hlsRow.get("encoders") instanceof Number n ? n.intValue() : 0;
            row.put("playing", encoders > 0);
            int clients = webSocketManager.getVideoSessionCount(profileId);
            row.put("clients", clients);
            row.put("stale", encoders > 0 && clients == 0);
            row.put("quality", qualityFromHls(hlsRow));
            row.put("sessionId", hlsRow.get("sessionId"));
            row.put("startedAt", hlsRow.get("createdAt"));
            row.put("lastActivity", hlsRow.get("lastAccessed"));
            row.put("hlsState", hlsRow.get("state"));
            row.put("encoders", encoders);
            row.put("xtreamSessionId", hlsRow.get("xtreamSessionId"));
            putTranscodeProgress(row, hlsRow.get("speed"), hlsRow.get("fps"), hlsRow.get("bitrate"));
            sessions.add(row);
        }
    }

    private void appendXtream(List<Map<String, Object>> sessions,
                              Map<String, Map<String, Object>> hlsByXtream) {
        Map<String, Map<String, Object>> grouped = new LinkedHashMap<>();
        long now = System.currentTimeMillis();
        try {
            for (XtreamSession xs : xtreamSessionService.listRecent(200)) {
                if (xs == null || !xs.active || xs.username == null || xs.type == null) continue;
                String key = xs.username + "|" + xs.type + "|" + xs.streamId;
                Map<String, Object> row = grouped.get(key);
                if (row == null) {
                    row = new LinkedHashMap<>();
                    row.put("key", "xtream:" + key);
                    row.put("kind", "xtream");
                    row.put("transport", "xtream");
                    row.put("username", xs.username);
                    row.put("xtreamType", xs.type);
                    row.put("streamId", xs.streamId);
                    row.put("xtreamSessionId", xs.sessionId);
                    if ("movie".equals(xs.type) || "series".equals(xs.type)) {
                        row.put("videoId", xs.streamId);
                    }
                    row.put("title", xs.title != null && !xs.title.isBlank() ? xs.title : "#" + xs.streamId);
                    row.put("ip", xs.ipAddress);
                    row.put("userAgent", xs.userAgent);
                    row.put("startedAt", xs.startedAt != null ? xs.startedAt.toEpochMilli() : null);
                    row.put("requests", 0);
                    row.put("positionSeconds", null);
                    row.put("durationSeconds", null);
                    row.put("playing", true);
                    row.put("clients", 0);
                    row.put("stale", false);
                    row.put("quality", Map.of());
                    grouped.put(key, row);
                }
                row.put("requests", ((Number) row.get("requests")).intValue() + 1);
                if (xs.lastActivity != null) {
                    long last = xs.lastActivity.toEpochMilli();
                    Object previous = row.get("lastActivity");
                    if (previous == null || last > ((Number) previous).longValue()) {
                        row.put("lastActivity", last);
                    }
                }
                Map<String, Object> hlsRow = hlsByXtream.get(xs.sessionId);
                if (hlsRow != null) {
                    row.put("sessionId", hlsRow.get("sessionId"));
                    row.put("quality", qualityFromHls(hlsRow));
                    row.put("encoders", hlsRow.get("encoders"));
                    if (hlsRow.get("title") != null) row.put("title", hlsRow.get("title"));
                }
            }
        } catch (RuntimeException e) {
            LOG.warn("Activity: Xtream snapshot failed", e);
            return;
        }
        for (Map<String, Object> row : grouped.values()) {
            Object last = row.get("lastActivity");
            long threshold = "live".equals(row.get("xtreamType")) ? 180_000L : 600_000L;
            row.put("stale", last == null || now - ((Number) last).longValue() > threshold);

            // VOD rows know their library item: fill the duration and, when no HLS
            // session supplied a quality, the source the progressive path serves.
            String type = asString(row.get("xtreamType"));
            Long streamId = asLong(row.get("streamId"));
            if (("movie".equals(type) || "series".equals(type)) && streamId != null) {
                Video video = loadVideo(streamId);
                if (video != null) {
                    if (video.duration != null) {
                        row.put("durationSeconds", video.duration / 1000.0);
                    }
                    Object quality = row.get("quality");
                    if (!(quality instanceof Map<?, ?> q) || q.isEmpty()) {
                        row.put("quality", qualityFromXtream(video));
                    }
                }
            }
            sessions.add(row);
        }
    }

    private void appendProgressiveWithoutState(List<Map<String, Object>> sessions, Map<Long, String> profileNames,
                                               List<Map<String, Object>> progressive, Set<String> consumedProgressive) {
        for (Map<String, Object> playback : progressive) {
            String playbackKey = asString(playback.get("playbackKey"));
            if (playbackKey == null || consumedProgressive.contains(playbackKey)) continue;
            Long profileId = asLong(playback.get("profileId"));
            Long videoId = asLong(playback.get("videoId"));
            Video video = videoId != null ? loadVideo(videoId) : null;

            Map<String, Object> row = new LinkedHashMap<>();
            row.put("key", "progressive:" + playbackKey);
            row.put("kind", "video");
            row.put("videoId", videoId);
            row.put("transport", "progressive");
            row.put("profileId", profileId);
            row.put("profileName", profileNames.get(profileId));
            row.put("title", video != null ? video.title : null);
            row.put("subtitle", video != null ? video.seriesTitle : null);
            row.put("durationSeconds", video != null && video.duration != null ? video.duration / 1000.0 : 0.0);
            boolean active = Boolean.TRUE.equals(playback.get("active"));
            row.put("playing", active);
            row.put("transportActive", active);
            int clients = profileId != null ? webSocketManager.getVideoSessionCount(profileId) : 0;
            row.put("clients", clients);
            row.put("stale", active && clients == 0);
            row.put("ip", playback.get("ip"));
            row.put("userAgent", playback.get("userAgent"));
            row.put("transportBytes", playback.get("bytes"));
            row.put("transportRequests", playback.get("requests"));
            row.put("startedAt", playback.get("startedAt"));
            row.put("lastActivity", playback.get("lastActivity"));
            row.put("quality", qualityFromProgressive(video, playback));
            sessions.add(row);
        }
    }

    /**
     * Browser Live TV and external videos proxied by
     * /api/video/external/proxy/stream. There is no persisted session for these,
     * so the row comes entirely from the in-memory live registry.
     */
    private void appendLivePlayback(List<Map<String, Object>> sessions, List<Map<String, Object>> rows,
                                    Map<Long, String> userNames) {
        for (Map<String, Object> playback : rows) {
            String kind = asString(playback.get("kind"));
            Long userId = asLong(playback.get("userId"));
            boolean active = Boolean.TRUE.equals(playback.get("active"));
            Map<String, Object> row = new LinkedHashMap<>();
            row.put("key", "live:" + playback.get("key"));
            row.put("kind", "live".equals(kind) ? "live" : "external");
            row.put("transport", kind);
            row.put("userId", userId);
            row.put("username", userId != null ? userNames.get(userId) : null);
            row.put("title", playback.get("title"));
            row.put("ip", playback.get("ip"));
            row.put("userAgent", playback.get("userAgent"));
            row.put("positionSeconds", null);
            row.put("durationSeconds", null);
            row.put("playing", active);
            row.put("transportActive", active);
            row.put("stale", !active);
            row.put("startedAt", playback.get("startedAt"));
            row.put("lastActivity", playback.get("lastActivity"));
            row.put("transportBytes", playback.get("bytes"));
            row.put("transportRequests", playback.get("requests"));
            row.put("quality", Map.of());
            sessions.add(row);
        }
    }

    /** Usernames for the distinct user ids in live rows (one lookup each, never per request). */
    private Map<Long, String> loadUserNames(List<Map<String, Object>> rows) {
        Map<Long, String> names = new HashMap<>();
        for (Map<String, Object> row : rows) {
            Long userId = asLong(row.get("userId"));
            if (userId != null) names.putIfAbsent(userId, null);
        }
        for (Long userId : new ArrayList<>(names.keySet())) {
            try {
                User user = User.findById(userId);
                if (user != null) names.put(userId, user.getUsername());
            } catch (RuntimeException e) {
                LOG.debug("Activity: could not load user {}: {}", userId, e.toString());
            }
        }
        return names;
    }

    /** Best live transcode per video: alive, highest quality. */
    private static Map<Long, Map<String, Object>> indexTranscodes(List<Map<String, Object>> active) {
        Map<Long, Map<String, Object>> byVideo = new HashMap<>();
        for (Map<String, Object> t : active) {
            Long videoId = asLong(t.get("videoId"));
            if (videoId == null || !Boolean.TRUE.equals(t.get("alive"))) continue;
            int height = t.get("qualityHeight") instanceof Number n ? n.intValue() : 0;
            Map<String, Object> current = byVideo.get(videoId);
            int currentHeight = current != null && current.get("qualityHeight") instanceof Number n ? n.intValue() : -1;
            if (current == null || height > currentHeight) {
                byVideo.put(videoId, t);
            }
        }
        return byVideo;
    }

    private static void putTranscodeProgress(Map<String, Object> row, Object speed, Object fps, Object bitrate) {
        if (speed != null) row.put("transcodeSpeed", speed);
        if (fps != null) row.put("transcodeFps", fps);
        if (bitrate != null) row.put("encodingBitrate", bitrate);
    }

    private static String progressiveKey(Long profileId, Long videoId) {
        return (profileId != null ? profileId : "-") + "|" + videoId;
    }

    /** The newer of two epoch-millisecond values, tolerating nulls. */
    private static Object later(Object first, Object second) {
        Long a = asLong(first);
        Long b = asLong(second);
        if (a == null) return b;
        if (b == null) return a;
        return Math.max(a, b);
    }

    private List<Map<String, Object>> loadClients(Map<Long, String> profileNames) {
        List<Map<String, Object>> clients = new ArrayList<>();
        try {
            for (Session session : sessionService.getAllActiveSessions()) {
                Map<String, Object> row = new LinkedHashMap<>();
                row.put("key", "login:" + session.sessionId);
                row.put("kind", "login");
                row.put("sessionId", session.sessionId);
                row.put("username", session.username);
                row.put("ip", session.ipAddress);
                row.put("device", session.userAgent);
                row.put("createdAt", session.createdAt != null ? session.createdAt.toEpochMilli() : null);
                row.put("lastActivity", session.lastActivity != null ? session.lastActivity.toEpochMilli() : null);
                clients.add(row);
            }
        } catch (RuntimeException e) {
            LOG.warn("Activity: login snapshot failed", e);
        }
        try {
            for (Map<String, Object> socket : webSocketManager.snapshotSessions()) {
                Long profileId = asLong(socket.get("profileId"));
                Map<String, Object> row = new LinkedHashMap<>();
                row.put("key", "ws:" + socket.get("endpoint") + ":" + socket.get("sessionId"));
                row.put("kind", "ws-" + socket.get("endpoint"));
                row.put("username", profileNames.get(profileId));
                row.put("profileId", profileId);
                row.put("ip", socket.get("ip"));
                row.put("device", socket.get("userAgent"));
                row.put("createdAt", socket.get("connectedAt"));
                row.put("lastActivity", socket.get("lastSeen"));
                clients.add(row);
            }
        } catch (RuntimeException e) {
            LOG.warn("Activity: socket snapshot failed", e);
        }
        return clients;
    }

    private Video loadVideo(Long videoId) {
        try {
            return videoService.find(videoId);
        } catch (RuntimeException e) {
            LOG.debug("Activity: could not load video {}: {}", videoId, e.toString());
            return null;
        }
    }

    private static Map<String, Object> musicQuality(Long songId) {
        Map<String, Object> quality = new LinkedHashMap<>();
        if (songId == null) return quality;
        try {
            Song song = Song.findById(songId);
            if (song == null) return quality;
            quality.put("format", song.isFlac() ? "FLAC" : "lossy");
            int duration = song.getDurationSeconds();
            Long size = song.getSize();
            if (size != null && duration > 0) {
                quality.put("kbps", Math.round(size * 8.0 / duration / 1000.0));
            }
            quality.put("measured", false);
        } catch (RuntimeException e) {
            LOG.debug("Activity: could not load song {}: {}", songId, e.toString());
        }
        return quality;
    }

    /** Quality for a progressive playback as actually served, from the transport registry. */
    private static Map<String, Object> qualityFromProgressive(Video video, Map<String, Object> playback) {
        Map<String, Object> quality = new LinkedHashMap<>();
        Object codec = playback.get("outputCodec");
        boolean direct = codec != null && "copy".equalsIgnoreCase(String.valueOf(codec));
        quality.put("decision", direct ? "direct" : "transcode");
        Map<String, Object> source = new LinkedHashMap<>();
        if (video != null) {
            source.put("height", parseHeight(video.resolution));
            source.put("codec", video.videoCodec);
            source.put("kbps", effectiveKbps(video));
            source.put("estimated", estimatedKbps(video));
        }
        quality.put("source", source);
        Map<String, Object> output = new LinkedHashMap<>();
        output.put("height", playback.get("outputHeight"));
        output.put("codec", codec);
        quality.put("output", output);
        return quality;
    }

    private static Map<String, Object> qualityFromVideo(Video video) {
        Map<String, Object> quality = new LinkedHashMap<>();
        if (video == null) return quality;
        quality.put("decision", "unknown");
        Map<String, Object> source = new LinkedHashMap<>();
        source.put("height", parseHeight(video.resolution));
        source.put("codec", video.videoCodec);
        source.put("kbps", effectiveKbps(video));
        source.put("estimated", estimatedKbps(video));
        quality.put("source", source);
        return quality;
    }

    /**
     * Source bitrate from metadata, or an average estimated from file size and
     * duration when the probe never stored one ({@code bitrate} defaults to 0).
     */
    private static Integer effectiveKbps(Video video) {
        if (video == null) return null;
        if (video.bitrate != null && video.bitrate > 0) return video.bitrate;
        long size = video.size != null ? video.size : 0L;
        long durationMs = video.duration != null ? video.duration : 0L;
        if (size > 0 && durationMs > 0) {
            return (int) Math.round(size * 8.0 / (durationMs / 1000.0) / 1000.0);
        }
        return null;
    }

    private static boolean estimatedKbps(Video video) {
        return video != null && (video.bitrate == null || video.bitrate <= 0);
    }

    /** Xtream progressive serves the raw library file, so output == source. */
    private static Map<String, Object> qualityFromXtream(Video video) {
        Map<String, Object> quality = new LinkedHashMap<>();
        quality.put("decision", "direct");
        Integer height = parseHeight(video.resolution);
        Integer kbps = effectiveKbps(video);
        boolean estimated = estimatedKbps(video);
        Map<String, Object> source = new LinkedHashMap<>();
        source.put("height", height);
        source.put("codec", video.videoCodec);
        source.put("kbps", kbps);
        source.put("estimated", estimated);
        quality.put("source", source);
        Map<String, Object> output = new LinkedHashMap<>();
        output.put("height", height);
        output.put("codec", video.videoCodec);
        output.put("kbps", kbps);
        output.put("estimated", estimated);
        quality.put("output", output);
        return quality;
    }

    private static Map<String, Object> qualityFromHls(Map<String, Object> hls) {
        Map<String, Object> quality = new LinkedHashMap<>();
        Object codec = hls.get("outputCodec");
        boolean direct = codec != null && "copy".equalsIgnoreCase(String.valueOf(codec));
        quality.put("decision", direct ? "direct" : "transcode");
        Map<String, Object> source = new LinkedHashMap<>();
        source.put("height", parseHeight(asString(hls.get("sourceResolution"))));
        source.put("codec", hls.get("sourceVideoCodec"));
        long sourceKbps = hls.get("sourceBitrate") instanceof Number n ? n.longValue() : 0L;
        boolean estimated = false;
        if (sourceKbps <= 0) {
            long size = hls.get("sourceSize") instanceof Number n ? n.longValue() : 0L;
            double duration = hls.get("durationSeconds") instanceof Number n ? n.doubleValue() : 0.0;
            if (size > 0 && duration > 0) {
                sourceKbps = Math.round(size * 8.0 / duration / 1000.0);
                estimated = true;
            }
        }
        source.put("kbps", sourceKbps > 0 ? sourceKbps : null);
        source.put("estimated", estimated);
        quality.put("source", source);
        Map<String, Object> output = new LinkedHashMap<>();
        output.put("height", hls.get("outputHeight"));
        output.put("codec", codec);
        Object bandwidth = hls.get("outputBandwidth");
        output.put("kbps", bandwidth instanceof Number n ? Math.round(n.doubleValue() / 1000.0) : null);
        quality.put("output", output);
        return quality;
    }

    private static String episodeLabel(Map<String, Object> hls) {
        Object season = hls.get("seasonNumber");
        Object episode = hls.get("episodeNumber");
        if (season instanceof Number s && episode instanceof Number e) {
            return String.format("S%02dE%02d", s.intValue(), e.intValue());
        }
        Object series = hls.get("seriesTitle");
        return series != null ? String.valueOf(series) : null;
    }

    private static Integer parseHeight(String resolution) {
        if (resolution == null) return null;
        int x = resolution.indexOf('x');
        if (x < 0 || x + 1 >= resolution.length()) return null;
        try {
            return Integer.parseInt(resolution.substring(x + 1).trim());
        } catch (NumberFormatException e) {
            LOG.debug("Activity: could not parse resolution {}", resolution, e);
            return null;
        }
    }

    private static long streamingKbps(List<Map<String, Object>> sessions) {
        long total = 0;
        for (Map<String, Object> session : sessions) {
            boolean active = Boolean.TRUE.equals(session.get("playing"))
                    || Boolean.TRUE.equals(session.get("transportActive"))
                    || (session.get("encoders") instanceof Number n && n.intValue() > 0);
            if (!active) continue;
            if (!(session.get("quality") instanceof Map<?, ?> quality)) continue;
            Long kbps = firstKbps(quality);
            if (kbps != null) total += kbps;
        }
        return total;
    }

    private static Long firstKbps(Map<?, ?> quality) {
        if (quality.get("output") instanceof Map<?, ?> output
                && output.get("kbps") instanceof Number n) {
            return n.longValue();
        }
        if (quality.get("kbps") instanceof Number n) {
            return n.longValue();
        }
        if (quality.get("source") instanceof Map<?, ?> source
                && source.get("kbps") instanceof Number n) {
            return n.longValue();
        }
        return null;
    }

    private static Long asLong(Object value) {
        if (value instanceof Number n) return n.longValue();
        if (value instanceof String s) {
            try {
                return Long.parseLong(s);
            } catch (NumberFormatException e) {
                return null;
            }
        }
        return null;
    }

    private static String asString(Object value) {
        return value != null ? String.valueOf(value) : null;
    }
}
