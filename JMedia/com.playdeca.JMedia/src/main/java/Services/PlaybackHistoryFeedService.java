package Services;

import Models.Music.PlaybackHistory;
import Models.Music.Song;
import Models.Settings.Profile;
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
 * Read-only playback history for the admin activity board.
 *
 * <p>The board wants a compact summary, not a feed: one row per profile with the
 * last song and the last video that profile played. Both histories are read
 * through their own short transactions (separate persistence units), grouped in
 * memory, and never enlisted in one transaction.
 */
@ApplicationScoped
public class PlaybackHistoryFeedService {

    private static final Logger LOG = LoggerFactory.getLogger(PlaybackHistoryFeedService.class);
    private static final int MAX_ROWS = 200;
    private static final int SCAN = 200;

    @Inject PlaybackHistoryService playbackHistoryService;
    @Inject VideoHistoryService videoHistoryService;
    @Inject ProfileService profileService;

    /**
     * One row per profile: {@code lastMusic} and {@code lastVideo}, whichever
     * exist, ordered by the most recent of the two. {@code limit} caps the
     * number of profiles returned.
     */
    public List<Map<String, Object>> latestPerUser(int limit) {
        int cap = Math.max(1, Math.min(limit, MAX_ROWS));
        Map<Long, String> profileNames = loadProfileNames();
        Map<Long, Map<String, Object>> byProfile = new LinkedHashMap<>();
        java.util.function.LongFunction<Map<String, Object>> rowFor = id -> byProfile.computeIfAbsent(id, x -> {
            Map<String, Object> row = new LinkedHashMap<>();
            row.put("profileId", x);
            row.put("user", profileNames.get(x));
            return row;
        });

        try {
            for (PlaybackHistory history : playbackHistoryService.getRecentForAllProfiles(SCAN)) {
                if (history == null || history.playedAt == null || history.profileId == null) continue;
                Map<String, Object> row = rowFor.apply(history.profileId);
                if (row.get("lastMusic") != null) continue; // first hit is the newest
                Song song = history.song;
                Map<String, Object> music = new LinkedHashMap<>();
                music.put("at", epochMillis(history.playedAt));
                music.put("songId", song != null ? song.id : null);
                music.put("title", song != null ? song.getTitle() : null);
                music.put("subtitle", song != null ? song.getArtist() : null);
                row.put("lastMusic", music);
                touch(row, (Long) music.get("at"));
            }
        } catch (RuntimeException e) {
            LOG.warn("History: music feed failed", e);
        }

        try {
            List<VideoHistory> videos = videoHistoryService.getAllHistory(1, SCAN);
            Map<String, Video> videosByPath = loadVideos(videos);
            for (VideoHistory entry : videos) {
                if (entry == null || entry.playedAt == null || entry.profileId == null) continue;
                Map<String, Object> row = rowFor.apply(entry.profileId);
                if (row.get("lastVideo") != null) continue;
                MediaFile mediaFile = entry.mediaFile;
                String path = mediaFile != null ? mediaFile.path : null;
                Video libraryVideo = path != null ? videosByPath.get(path) : null;
                Map<String, Object> video = new LinkedHashMap<>();
                video.put("at", epochMillis(entry.playedAt));
                video.put("videoId", libraryVideo != null ? libraryVideo.id : null);
                video.put("title", libraryVideo != null && libraryVideo.title != null
                        ? libraryVideo.title : (path != null ? fileName(path) : null));
                video.put("subtitle", path != null ? fileName(path) : null);
                if (mediaFile != null && mediaFile.durationSeconds > 0) {
                    video.put("durationSeconds", mediaFile.durationSeconds);
                }
                row.put("lastVideo", video);
                touch(row, (Long) video.get("at"));
            }
        } catch (RuntimeException e) {
            LOG.warn("History: video feed failed", e);
        }

        List<Map<String, Object>> rows = new ArrayList<>(byProfile.values());
        rows.sort((a, b) -> Long.compare(asLong(b.get("at")), asLong(a.get("at"))));
        if (rows.size() > cap) {
            return new ArrayList<>(rows.subList(0, cap));
        }
        return rows;
    }

    private static void touch(Map<String, Object> row, Long at) {
        if (at == null) return;
        Object previous = row.get("at");
        if (previous == null || at > ((Number) previous).longValue()) {
            row.put("at", at);
        }
    }

    /** Library rows for the history paths in one query (video and history share the video unit). */
    private Map<String, Video> loadVideos(List<VideoHistory> history) {
        Set<String> paths = new LinkedHashSet<>();
        for (VideoHistory entry : history) {
            if (entry != null && entry.mediaFile != null && entry.mediaFile.path != null) {
                paths.add(entry.mediaFile.path);
            }
        }
        Map<String, Video> videos = new HashMap<>();
        if (paths.isEmpty()) {
            return videos;
        }
        try {
            for (Object item : Video.list("path in ?1", new ArrayList<>(paths))) {
                if (item instanceof Video video && video.path != null) {
                    videos.put(video.path, video);
                }
            }
        } catch (RuntimeException e) {
            LOG.warn("History: could not resolve video rows", e);
        }
        return videos;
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
