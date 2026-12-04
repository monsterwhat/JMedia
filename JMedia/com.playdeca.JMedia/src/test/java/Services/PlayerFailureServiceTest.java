package Services;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.*;

class PlayerFailureServiceTest {

    @Test
    void storesReportAndReloadsItAfterRestart(@TempDir Path home) throws Exception {
        String originalHome = System.getProperty("user.home");
        System.setProperty("user.home", home.toString());
        try {
            PlayerFailureService service = new PlayerFailureService();
            Map<String, Object> report = Map.of(
                    "reportId", "pf-test",
                    "kind", "no-frames",
                    "action", "escalate",
                    "severity", "recovered",
                    "videoId", "live-7",
                    "title", "Test channel",
                    "trace", "trace-123",
                    "media", Map.of("error", Map.of("code", 4, "message", "MEDIA_ERR_SRC_NOT_SUPPORTED"))
            );

            Map<String, Object> stored = service.record(null, null, report, "127.0.0.1", "Test UA");
            assertEquals(1L, stored.get("id"));
            assertEquals("no-frames", stored.get("kind"));
            assertEquals("MEDIA_ERR_SRC_NOT_SUPPORTED", stored.get("errorMessage"));
            assertEquals(1, service.recent(10).size());

            Path file = home.resolve(".jmedia").resolve("player-failures.jsonl");
            assertTrue(Files.isRegularFile(file), "failure report file should be created");
            assertTrue(Files.size(file) > 0, "failure report file should not be empty");

            PlayerFailureService reloaded = new PlayerFailureService();
            reloaded.loadRecent();
            assertEquals(1, reloaded.recent(10).size());
            assertEquals("no-frames", reloaded.recent(10).get(0).get("kind"));
        } finally {
            System.setProperty("user.home", originalHome);
        }
    }
}
