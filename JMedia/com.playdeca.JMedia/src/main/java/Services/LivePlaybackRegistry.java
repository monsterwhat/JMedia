package Services;

import jakarta.enterprise.context.ApplicationScoped;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Live registry for browser Live TV channels and external videos played through
 * {@code /api/video/external/proxy/stream}.
 *
 * <p>That proxy is a raw pass-through of an upstream URL: HLS clients fetch a
 * playlist and then segments, progressive clients fetch byte ranges, and the
 * server has no session object for any of them. This registry groups those
 * requests by user + item so the activity board can show browser Live TV at
 * all, and counts the bytes the proxy actually copied downstream.
 *
 * <p>In-memory only, display-only, bounded, and self-expiring: nothing here is
 * used for access control or persistence.
 */
@ApplicationScoped
public class LivePlaybackRegistry {

    private static final Logger LOG = LoggerFactory.getLogger(LivePlaybackRegistry.class);

    /** No request and no byte for this long means the player is gone. */
    public static final long IDLE_TTL_MS = 120_000L;

    /** A live player proves liveness with an HLS segment or a range byte this often. */
    public static final long ACTIVE_WINDOW_MS = 30_000L;

    private static final int MAX_ENTRIES = 256;
    private static final long TOUCH_INTERVAL_MS = 1_000L;

    private static final class Playback {
        private final Long userId;
        private final String kind;
        private final Long itemId;
        private volatile String title;
        private volatile String ip;
        private volatile String userAgent;
        private final long startedAt;
        private volatile long lastAccess;
        private volatile long lastByteAt;
        private final AtomicLong bytes = new AtomicLong();
        private final AtomicLong requests = new AtomicLong();

        private Playback(Long userId, String kind, Long itemId, long startedAt) {
            this.userId = userId;
            this.kind = kind;
            this.itemId = itemId;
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
     * Registers or refreshes a playback. Returns its key, or null when there is
     * no item to key on (a bare external URL is not tracked).
     */
    public String begin(Long userId, String kind, Long itemId, String title, String ip, String userAgent) {
        if (kind == null || itemId == null) {
            return null;
        }
        long now = System.currentTimeMillis();
        pruneExpired(now);
        String key = (userId != null ? userId : "anon") + "|" + kind + "|" + itemId;
        Playback playback = playbacks.computeIfAbsent(key, k -> new Playback(userId, kind, itemId, now));
        if (title != null && !title.isBlank()) {
            playback.title = title;
        }
        if (ip != null && !ip.isBlank()) {
            playback.ip = ip;
        }
        if (userAgent != null && !userAgent.isBlank()) {
            playback.userAgent = userAgent;
        }
        playback.requests.incrementAndGet();
        playback.lastAccess = now;
        enforceLimit();
        LOG.debug("Live playback {} ({} #{}, request #{})", key, kind, itemId, playback.requests.get());
        return key;
    }

    /** Counts bytes copied to the client without changing what the caller sees. */
    public InputStream countingStream(String key, InputStream delegate) {
        if (key == null || delegate == null) {
            return delegate;
        }
        return new FilterInputStream(delegate) {
            @Override
            public int read() throws IOException {
                int b = super.read();
                if (b >= 0) recordBytes(key, 1);
                return b;
            }

            @Override
            public int read(byte[] buffer, int offset, int length) throws IOException {
                int read = super.read(buffer, offset, length);
                if (read > 0) recordBytes(key, read);
                return read;
            }
        };
    }

    private void recordBytes(String key, long count) {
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

    public List<Map<String, Object>> snapshot() {
        long now = System.currentTimeMillis();
        pruneExpired(now);
        List<Map<String, Object>> rows = new ArrayList<>();
        for (Map.Entry<String, Playback> entry : playbacks.entrySet()) {
            Playback playback = entry.getValue();
            Map<String, Object> row = new LinkedHashMap<>();
            row.put("key", entry.getKey());
            row.put("userId", playback.userId);
            row.put("kind", playback.kind);
            row.put("itemId", playback.itemId);
            row.put("title", playback.title);
            row.put("ip", playback.ip);
            row.put("userAgent", playback.userAgent);
            row.put("startedAt", playback.startedAt);
            row.put("lastActivity", Math.max(playback.lastAccess, playback.lastByteAt));
            row.put("bytes", playback.bytes.get());
            row.put("requests", playback.requests.get());
            row.put("active", playback.isActive(now));
            rows.add(row);
        }
        return rows;
    }

    private void pruneExpired(long now) {
        playbacks.entrySet().removeIf(entry -> entry.getValue().isExpired(now));
    }

    private void enforceLimit() {
        if (playbacks.size() <= MAX_ENTRIES) {
            return;
        }
        playbacks.entrySet().stream()
                .sorted((a, b) -> Long.compare(a.getValue().lastAccess, b.getValue().lastAccess))
                .limit(playbacks.size() - MAX_ENTRIES)
                .map(Map.Entry::getKey)
                .forEach(playbacks::remove);
    }
}
