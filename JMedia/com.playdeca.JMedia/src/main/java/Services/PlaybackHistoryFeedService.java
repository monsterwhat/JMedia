package Services;

import Models.Music.PlaybackHistory;
import Models.Music.Song;
import Models.Settings.Profile;
import Models.Settings.XtreamSession;
import Models.Video.MediaFile;
import Models.Video.Video;
import Models.Video.VideoHistory;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.time.LocalDateTime;
import java.time.ZoneId;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Unified read-only playback history for the admin activity board.
 *
 * <p>Merges the three histories that already exist — music per song, video per
 * media file, and Xtream sessions (active or ended) — into one time-ordered
 * list. It deliberately runs outside any transaction: each source queries its
 * own persistence unit through its own short transaction, so two units are
 * never enlisted together.
 */
@ApplicationScoped
public class PlaybackHistoryFeedService {

    private static final Logger LOG = LoggerFactory.getLogger(PlaybackHistoryFeedService.class);
    private static final int MAX_ROWS = 200;

    @Inject PlaybackHistoryService playbackHistoryService;
    @Inject VideoHistoryService videoHistoryService;
    @Inject XtreamSessionService xtreamSessionService;
    @Inject ProfileService profileService;

    public List<Map<String, Object>> recent(int limit) {
        int cap = Math.max(1, Math.min(limit, MAX_ROWS));
        Map<Long, String> profileNames = loadProfileNames();

        List<Map<String, Object>> rows = new ArrayList<>();
        appendMusic(rows, cap, profileNames);
        appendVideo(rows, cap, profileNames);
        appendXtream(rows, cap);

        rows.sort((a, b) -> Long.compare(asLong(b.get("at")), asLong(a.get("at"))));
        if (rows.size() > cap) {
            return new ArrayList<>(rows.subList(0, cap));
        }
        return rows;
    }

    private void appendMusic(List<Map<String, Object>> rows, int cap, Map<Long, String> profileNames) {
        try {
            for (PlaybackHistory history : playbackHistoryService.getRecentForAllProfiles(cap)) {
                if (history == null || history.playedAt == null) continue;
                Song song = history.song;
                Map<String, Object> row = new LinkedHashMap<>();
                row.put("key", "music:" + history.id);
                row.put("at", epochMillis(history.playedAt));
                row.put("kind", "music");
                row.put("profileId", history.profileId);
                row.put("user", profileNames.get(history.profileId));
                row.put("title", song != null ? song.getTitle() : null);
                row.put("subtitle", song != null ? song.getArtist() : null);
                rows.add(row);
            }
        } catch (RuntimeException e) {
            LOG.warn("History: music feed failed", e);
        }
    }

    private void appendVideo(List<Map<String, Object>> rows, int cap, Map<Long, String> profileNames) {
        try {
            List<VideoHistory> history = videoHistoryService.getAllHistory(1, cap);
            Map<String, String> titles = loadVideoTitles(history);
            for (VideoHistory entry : history) {
                if (entry == null || entry.playedAt == null) continue;
                MediaFile mediaFile = entry.mediaFile;
                String path = mediaFile != null ? mediaFile.path : null;
                Map<String, Object> row = new LinkedHashMap<>();
                row.put("key", "video:" + entry.id);
                row.put("at", epochMillis(entry.playedAt));
                row.put("kind", "video");
                row.put("profileId", entry.profileId);
                row.put("user", profileNames.get(entry.profileId));
                row.put("title", path != null ? titles.getOrDefault(path, fileName(path)) : null);
                row.put("subtitle", path != null ? fileName(path) : null);
                if (mediaFile != null && mediaFile.durationSeconds > 0) {
                    row.put("durationSeconds", mediaFile.durationSeconds);
                }
                rows.add(row);
            }
        } catch (RuntimeException e) {
            LOG.warn("History: video feed failed", e);
        }
    }

    private void appendXtream(List<Map<String, Object>> rows, int cap) {
        try {
            for (XtreamSession session : xtreamSessionService.listRecent(cap)) {
                if (session == null || session.startedAt == null) continue;
                long at = session.endedAt != null
                        ? session.endedAt.toEpochMilli()
                        : session.startedAt.toEpochMilli();
                Map<String, Object> row = new LinkedHashMap<>();
                row.put("key", "xtream:" + session.sessionId);
                row.put("at", at);
                row.put("kind", "xtream");
                row.put("user", session.username);
                row.put("title", session.title != null && !session.title.isBlank()
                        ? session.title : "#" + session.streamId);
                row.put("subtitle", session.type);
                row.put("detail", xtreamDetail(session));
                row.put("active", session.active);
                row.put("ip", session.ipAddress);
                row.put("device", session.userAgent);
                rows.add(row);
            }
        } catch (RuntimeException e) {
            LOG.warn("History: Xtream feed failed", e);
        }
    }

    private static String xtreamDetail(XtreamSession session) {
        StringBuilder detail = new StringBuilder();
        if (session.active) {
            detail.append("playing");
        } else if (session.endReason != null && !session.endReason.isBlank()) {
            detail.append(session.endReason);
        } else {
            detail.append("ended");
        }
        if (Boolean.TRUE.equals(session.reachedEnd)) {
            detail.append(" · finished");
        }
        if (session.durationSeconds > 0) {
            detail.append(" · ").append(session.durationSeconds).append('s');
        }
        return detail.toString();
    }

    /** Titles for the history rows in one query (video and history share the video unit). */
    private Map<String, String> loadVideoTitles(List<VideoHistory> history) {
        Set<String> paths = new LinkedHashSet<>();
        for (VideoHistory entry : history) {
            if (entry != null && entry.mediaFile != null && entry.mediaFile.path != null) {
                paths.add(entry.mediaFile.path);
            }
        }
        Map<String, String> titles = new HashMap<>();
        if (paths.isEmpty()) {
            return titles;
        }
        try {
            for (Object item : Video.list("path in ?1", new ArrayList<>(paths))) {
                if (item instanceof Video video && video.path != null && video.title != null) {
                    titles.put(video.path, video.title);
                }
            }
        } catch (RuntimeException e) {
            LOG.warn("History: could not resolve video titles", e);
        }
        return titles;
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
            LOG.warn("History: could not load profile names", e);
        }
        return names;
    }

    private static long epochMillis(LocalDateTime time) {
        return time.atZone(ZoneId.systemDefault()).toInstant().toEpochMilli();
    }

    private static String fileName(String path) {
        if (path == null) return null;
        int slash = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'));
        return slash >= 0 ? path.substring(slash + 1) : path;
    }

    private static long asLong(Object value) {
        return value instanceof Number n ? n.longValue() : 0L;
    }
}
