package Services;

import Models.Settings.User;
import Models.Video.Video;
import com.fasterxml.jackson.databind.ObjectMapper;
import jakarta.annotation.PostConstruct;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import org.eclipse.microprofile.config.ConfigProvider;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;
import java.time.Instant;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentLinkedDeque;
import java.util.concurrent.atomic.AtomicLong;
import java.util.stream.Stream;

/**
 * Durable record of video-player failure reports. The player sends the report
 * after a failure (and on each escalation), because an unrecoverable browser
 * decoder is impossible to diagnose from the server's own logs alone: the
 * server sees a successful stream, while the client sees a black picture or a
 * media error.
 *
 * <p>Reports are kept in a small in-memory ring for the Activity board and
 * appended as one JSON object per line to {@code ~/.jmedia/player-failures.jsonl}.
 * The file survives restarts; the ring is capped and reloads its tail at boot.
 * A report is never allowed to break playback: a storage failure is logged and
 * the request still succeeds.
 */
@ApplicationScoped
public class PlayerFailureService {

    private static final Logger LOG = LoggerFactory.getLogger(PlayerFailureService.class);
    private static final Logger FAILURE_LOG = LoggerFactory.getLogger("JMedia.PlayerFailure");

    private static final int MAX_ENTRIES = 200;
    private static final int MAX_REPORT_BYTES = 400_000;
    private static final long MAX_FILE_BYTES = 10L * 1024 * 1024;
    private static final int MAX_UA_CHARS = 500;
    private static final int MAX_TITLE_CHARS = 300;

    @Inject
    SettingsService settingsService;

    private final ObjectMapper mapper = new ObjectMapper().findAndRegisterModules();
    private final ConcurrentLinkedDeque<Map<String, Object>> recent = new ConcurrentLinkedDeque<>();
    private final AtomicLong sequence = new AtomicLong();
    private final Object fileLock = new Object();
    private final Path file = Paths.get(System.getProperty("user.home"), ".jmedia", "player-failures.jsonl");

    @PostConstruct
    void loadRecent() {
        if (!Files.isRegularFile(file)) {
            return;
        }
        Deque<String> tail = new ArrayDeque<>();
        try (Stream<String> lines = Files.lines(file, StandardCharsets.UTF_8)) {
            lines.filter(line -> line != null && !line.isBlank()).forEach(line -> {
                tail.addLast(line);
                while (tail.size() > MAX_ENTRIES) {
                    tail.removeFirst();
                }
            });
        } catch (IOException e) {
            LOG.warn("Could not read the player-failure history {}: {}", file, e.getMessage());
            return;
        }
        for (String line : tail) {
            try {
                Map<String, Object> entry = mapper.readValue(line, Map.class);
                if (entry != null) {
                    Object id = entry.get("id");
                    if (id instanceof Number number) {
                        sequence.accumulateAndGet(number.longValue(), Math::max);
                    }
                    recent.addFirst(entry);
                }
            } catch (Exception e) {
                LOG.warn("Skipping one malformed line in {}: {}", file, e.getMessage());
            }
        }
        LOG.info("Loaded {} recent player failure report(s) from {}", recent.size(), file);
    }

    /**
     * Store one report. The caller has already authenticated the user and
     * verified the profile (when supplied).
     */
    public Map<String, Object> record(User user, Long profileId, Map<String, Object> report,
                                      String clientIp, String userAgent) {
        long now = System.currentTimeMillis();
        Map<String, Object> entry = new LinkedHashMap<>();
        entry.put("id", sequence.incrementAndGet());
        entry.put("receivedAt", now);
        entry.put("receivedAtIso", Instant.ofEpochMilli(now).toString());
        entry.put("username", user != null ? user.getUsername() : null);
        entry.put("profileId", profileId);
        entry.put("clientIp", clientIp);
        entry.put("userAgent", truncate(userAgent, MAX_UA_CHARS));
        entry.put("reportId", text(report, "reportId", 120));
        entry.put("trace", text(report, "trace", 120));
        entry.put("kind", text(report, "kind", 80));
        entry.put("action", text(report, "action", 40));
        entry.put("severity", text(report, "severity", 40));
        entry.put("videoId", text(report, "videoId", 80));
        entry.put("title", truncate(text(report, "title", MAX_TITLE_CHARS), MAX_TITLE_CHARS));
        entry.put("errorMessage", errorMessage(report));
        entry.put("server", serverInfo());
        entry.put("serverVideo", videoInfo(text(report, "videoId", 80)));
        entry.put("report", report);
        entry = enforceReportLimit(entry);

        recent.addFirst(entry);
        while (recent.size() > MAX_ENTRIES) {
            recent.pollLast();
        }

        FAILURE_LOG.error("player failure id={} user={} profile={} video={} kind={} action={} severity={} trace={} error={} ip={} ua={}",
                entry.get("id"), entry.get("username"), profileId, logSafe(entry.get("videoId"), 80),
                logSafe(entry.get("kind"), 80), logSafe(entry.get("action"), 40),
                logSafe(entry.get("severity"), 40), logSafe(entry.get("trace"), 120),
                logSafe(entry.get("errorMessage"), 500), clientIp, logSafe(userAgent, 180));

        logDump(entry, report);
        append(entry);
        return entry;
    }

    /**
     * Always write the complete client dump to the server log. The one-line
     * summary cannot explain why a browser rejected a stream, and the JSONL
     * store is not available while tailing the log during an incident. The
     * report is serialized, so client-supplied text cannot forge log lines.
     */
    private void logDump(Map<String, Object> entry, Map<String, Object> report) {
        Object id = entry.get("id");
        String dump;
        try {
            dump = mapper.writeValueAsString(report);
        } catch (Exception e) {
            FAILURE_LOG.error("player failure dump id={} could not be serialized: {}", id, e.getMessage(), e);
            return;
        }
        if (dump.length() > MAX_REPORT_BYTES) {
            FAILURE_LOG.error("player failure dump id={} video={} was {} chars, truncated to {}: {}",
                    id, logSafe(entry.get("videoId"), 80), dump.length(), MAX_REPORT_BYTES,
                    dump.substring(0, MAX_REPORT_BYTES));
            return;
        }
        FAILURE_LOG.error("player failure dump id={} video={} report={}",
                id, logSafe(entry.get("videoId"), 80), dump);
    }

    /** Newest first, for the admin Activity board. */
    public List<Map<String, Object>> recent(int limit) {
        int safeLimit = Math.max(1, Math.min(MAX_ENTRIES, limit));
        List<Map<String, Object>> result = new ArrayList<>(safeLimit);
        for (Map<String, Object> entry : recent) {
            if (result.size() >= safeLimit) break;
            result.add(entry);
        }
        return result;
    }

    /** Keep a runaway report out of both the in-memory ring and the file. */
    private Map<String, Object> enforceReportLimit(Map<String, Object> entry) {
        try {
            String line = mapper.writeValueAsString(entry);
            if (line.length() <= MAX_REPORT_BYTES) return entry;
            Map<String, Object> compact = new LinkedHashMap<>(entry);
            compact.put("report", Map.of(
                    "truncated", true,
                    "originalChars", line.length(),
                    "message", "Report exceeded the storage limit; the summary fields are intact."));
            LOG.warn("Player failure {} was {} chars; stored the compact form", entry.get("id"), line.length());
            return compact;
        } catch (Exception e) {
            LOG.error("Could not serialize player failure {}: {}", entry.get("id"), e.getMessage(), e);
            Map<String, Object> compact = new LinkedHashMap<>(entry);
            compact.put("report", Map.of("truncated", true, "message", "Report could not be serialized"));
            return compact;
        }
    }

    private void append(Map<String, Object> entry) {
        String line;
        try {
            line = mapper.writeValueAsString(entry);
        } catch (Exception e) {
            LOG.error("Could not serialize player failure {}: {}", entry.get("id"), e.getMessage(), e);
            return;
        }
        synchronized (fileLock) {
            try {
                Files.createDirectories(file.getParent());
                if (Files.isRegularFile(file) && Files.size(file) > MAX_FILE_BYTES) {
                    Path rotated = file.resolveSibling(file.getFileName() + ".1");
                    Files.move(file, rotated, StandardCopyOption.REPLACE_EXISTING);
                    LOG.info("Rotated the player-failure report file to {}", rotated);
                }
                Files.writeString(file, line + System.lineSeparator(), StandardCharsets.UTF_8,
                        StandardOpenOption.CREATE, StandardOpenOption.WRITE, StandardOpenOption.APPEND);
            } catch (IOException e) {
                LOG.error("Could not append player failure {} to {}: {}", entry.get("id"), file, e.getMessage(), e);
            }
        }
    }

    private Map<String, Object> serverInfo() {
        Map<String, Object> server = new LinkedHashMap<>();
        server.put("time", System.currentTimeMillis());
        String version = "unknown";
        try {
            version = ConfigProvider.getConfig()
                    .getOptionalValue("quarkus.application.version", String.class).orElse("unknown");
        } catch (RuntimeException e) {
            LOG.debug("Could not read the application version for a failure report: {}", e.getMessage());
        }
        server.put("version", version);
        server.put("os", System.getProperty("os.name") + " " + System.getProperty("os.version"));
        server.put("java", System.getProperty("java.version"));
        return server;
    }

    /** Metadata for a local video id; live/external ids are not database rows. */
    private Map<String, Object> videoInfo(String videoId) {
        Long id = parseLong(videoId);
        if (id == null) return null;
        try {
            Video video = Video.findById(id);
            if (video == null) return null;
            Map<String, Object> info = new LinkedHashMap<>();
            info.put("id", video.id);
            info.put("title", video.title);
            info.put("seriesTitle", video.seriesTitle);
            info.put("type", video.type);
            info.put("container", video.container);
            info.put("videoCodec", video.videoCodec);
            info.put("audioCodec", video.audioCodec);
            info.put("resolution", video.resolution);
            info.put("duration", video.duration);
            info.put("path", video.path);
            info.put("filename", video.filename);
            if (video.path != null) {
                try {
                    Path path = Paths.get(video.path);
                    if (!path.isAbsolute() && settingsService != null) {
                        String library = settingsService.getOrCreateSettings().getVideoLibraryPath();
                        if (library != null && !library.isBlank()) path = Paths.get(library, video.path);
                    }
                    info.put("pathExists", Files.isRegularFile(path));
                    if (Files.isRegularFile(path)) info.put("fileBytes", Files.size(path));
                } catch (Exception e) {
                    LOG.warn("Could not inspect the video path for failure report video {}: {}", id, e.getMessage());
                }
            }
            return info;
        } catch (RuntimeException e) {
            LOG.warn("Could not load video {} for a failure report: {}", id, e.getMessage());
            return null;
        }
    }

    private String errorMessage(Map<String, Object> report) {
        if (report == null) return null;
        Object media = report.get("media");
        if (media instanceof Map<?, ?> mediaMap) {
            Object error = mediaMap.get("error");
            if (error instanceof Map<?, ?> errorMap) {
                Object message = errorMap.get("message");
                if (message != null && !String.valueOf(message).isBlank()) return truncate(String.valueOf(message), 500);
                Object code = errorMap.get("code");
                if (code != null) return "media error " + code;
            }
        }
        Object error = report.get("error");
        return error != null ? truncate(String.valueOf(error), 500) : null;
    }

    private static String text(Map<String, Object> map, String key, int max) {
        if (map == null) return null;
        Object value = map.get(key);
        return value != null ? truncate(String.valueOf(value), max) : null;
    }

    private static Long parseLong(String value) {
        if (value == null) return null;
        try {
            return Long.parseLong(value);
        } catch (NumberFormatException e) {
            return null;
        }
    }

    private static String truncate(String value, int max) {
        if (value == null) return null;
        return value.length() <= max ? value : value.substring(0, max) + "…";
    }

    /** Keep client-supplied text from breaking a log line into forged entries. */
    private static String logSafe(Object value, int max) {
        if (value == null) return null;
        String text = String.valueOf(value).replaceAll("[\\r\\n\\t]", " ");
        return truncate(text, max);
    }
}
