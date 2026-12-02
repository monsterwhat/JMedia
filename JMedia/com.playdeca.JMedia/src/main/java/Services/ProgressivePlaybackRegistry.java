package Services;

import jakarta.enterprise.context.ApplicationScoped;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Live registry of progressive (non-HLS) video playbacks.
 *
 * <p>Progressive playback is a series of HTTP Range requests: the browser opens a
 * new request for the init segment, every seek, and every continuation, and the
 * server has no single connection whose close marks the end of playback. This
 * registry groups them per profile + video and records the transport decision
 * (direct file or remux/transcode), the output quality, the client identity and
 * the bytes actually served, so the admin activity board can show what a viewer
 * is really getting instead of guessing from the library metadata.
 *
 * <p>It is deliberately in-memory and read-only for the board: nothing here
 * touches the database and nothing creates playback state. An entry expires on
 * its own after {@link #IDLE_TTL_MS} without a byte or a request, which is also
 * how a closed tab disappears.
 */
@ApplicationScoped
public class ProgressivePlaybackRegistry {

    private static final Logger LOG = LoggerFactory.getLogger(ProgressivePlaybackRegistry.class);

    /** A playback with no request and no byte for this long is finished. */
    public static final long IDLE_TTL_MS = 180_000L;

    /**
     * A playback that served no byte for this long is still registered (a paused
     * player or a buffered stretch) but no longer counts as proof of life.
     */
    public static final long ACTIVE_WINDOW_MS = 60_000L;

    /** Hard cap: the registry is diagnostic state, it must never grow unbounded. */
    private static final int MAX_ENTRIES = 512;

    /** Volatile writes on the hot path are throttled to this granularity. */
    private static final long TOUCH_INTERVAL_MS = 1_000L;

    /** One progressive playback (profile + video), shared by all its Range requests. */
    private static final class Playback {
        private final Long profileId;
        private final Long videoId;
        private volatile String outputCodec;
        private volatile int outputHeight;
        private volatile String userAgent;
        private volatile String ip;
        private final long startedAt;
        private volatile long lastAccess;
        private volatile long lastByteAt;
        private final AtomicLong bytes = new AtomicLong();
        private final AtomicLong requests = new AtomicLong();

        private Playback(Long profileId, Long videoId, long startedAt) {
            this.profileId = profileId;
            this.videoId = videoId;
            this.startedAt = startedAt;
            this.lastAccess = startedAt;
        }

        private boolean isExpired(long now) {
            return now - lastAccess > IDLE_TTL_MS;
        }

        private boolean isActive(long now) {
            return lastByteAt > 0 && now - lastByteAt <= ACTIVE_WINDOW_MS;
        }
    }

    private final ConcurrentHashMap<String, Playback> playbacks = new ConcurrentHashMap<>();

    /**
     * Registers (or refreshes) the playback for this profile + video and returns
     * its key, which the caller uses to report served bytes. Returns {@code null}
     * when there is no video id to key on.
     */
    public String begin(Long profileId, Long videoId, String outputCodec, int outputHeight,
                        String userAgent, String ip) {
        if (videoId == null) {
            return null;
        }
        long now = System.currentTimeMillis();
        pruneExpired(now);
        String key = key(profileId, videoId);
        Playback playback = playbacks.computeIfAbsent(key, k -> new Playback(profileId, videoId, now));
        playback.outputCodec = outputCodec;
        playback.outputHeight = outputHeight;
        if (userAgent != null && !userAgent.isBlank()) {
            playback.userAgent = userAgent;
        }
        if (ip != null && !ip.isBlank()) {
            playback.ip = ip;
        }
        playback.requests.incrementAndGet();
        playback.lastAccess = now;
        enforceLimit(now);
        LOG.debug("Progressive playback {} for profile {} video {} ({} {}p, request #{})",
                key, profileId, videoId, outputCodec, outputHeight, playback.requests.get());
        return key;
    }

    /** Records bytes actually written to the client; cheap enough for the stream loop. */
    public void recordBytes(String key, long count) {
        if (key == null || count <= 0) {
            return;
        }
        Playback playback = playbacks.get(key);
        if (playback == null) {
            return;
        }
        playback.bytes.addAndGet(count);
        long now = System.currentTimeMillis();
        if (playback.lastByteAt == 0 || now - playback.lastByteAt > TOUCH_INTERVAL_MS) {
            playback.lastAccess = now;
            playback.lastByteAt = now;
        }
    }

    /** Playback rows for the activity board, newest activity first. Expired ones are dropped. */
    public List<Map<String, Object>> snapshot() {
        long now = System.currentTimeMillis();
        pruneExpired(now);
        List<Map<String, Object>> rows = new ArrayList<>();
        for (Map.Entry<String, Playback> entry : playbacks.entrySet()) {
            Playback playback = entry.getValue();
            Map<String, Object> row = new LinkedHashMap<>();
            row.put("playbackKey", entry.getKey());
            row.put("profileId", playback.profileId);
            row.put("videoId", playback.videoId);
            row.put("outputCodec", playback.outputCodec);
            row.put("outputHeight", playback.outputHeight);
            row.put("userAgent", playback.userAgent);
            row.put("ip", playback.ip);
            row.put("startedAt", playback.startedAt);
            row.put("lastActivity", Math.max(playback.lastAccess, playback.lastByteAt));
            row.put("bytes", playback.bytes.get());
            row.put("requests", playback.requests.get());
            row.put("active", playback.isActive(now));
            rows.add(row);
        }
        rows.sort((a, b) -> Long.compare(asLong(b.get("lastActivity")), asLong(a.get("lastActivity"))));
        return rows;
    }

    private void pruneExpired(long now) {
        playbacks.entrySet().removeIf(entry -> entry.getValue().isExpired(now));
    }

    private void enforceLimit(long now) {
        if (playbacks.size() <= MAX_ENTRIES) {
            return;
        }
        // Deterministic eviction: oldest activity first, so the board never loses
        // the rows that are currently streaming.
        playbacks.entrySet().stream()
                .sorted((a, b) -> Long.compare(a.getValue().lastAccess, b.getValue().lastAccess))
                .limit(playbacks.size() - MAX_ENTRIES)
                .map(Map.Entry::getKey)
                .forEach(key -> {
                    Playback removed = playbacks.remove(key);
                    if (removed != null) {
                        LOG.debug("Progressive playback {} evicted from the registry ({} entries)", key, MAX_ENTRIES);
                    }
                });
    }

    private static String key(Long profileId, Long videoId) {
        return (profileId != null ? profileId : "-") + "|" + videoId;
    }

    private static long asLong(Object value) {
        return value instanceof Number n ? n.longValue() : 0L;
    }
}
