package Services;

import jakarta.enterprise.context.ApplicationScoped;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentLinkedDeque;

/**
 * Audit trail for admin actions taken from the activity board.
 *
 * <p>Every action is written to the dedicated {@code JMedia.Audit} logger so it
 * lands in the server log permanently, and the most recent entries are kept in
 * a small bounded buffer so the board can show what was just done without a
 * database round trip. The buffer is deliberately in-memory: it is a UI
 * convenience, the log line is the record.
 */
@ApplicationScoped
public class AdminAuditService {

    private static final Logger LOG = LoggerFactory.getLogger(AdminAuditService.class);
    private static final Logger AUDIT = LoggerFactory.getLogger("JMedia.Audit");
    private static final int MAX_ENTRIES = 200;

    private final ConcurrentLinkedDeque<Map<String, Object>> recent = new ConcurrentLinkedDeque<>();

    public void record(String admin, String ip, String action, String target) {
        long now = System.currentTimeMillis();
        AUDIT.info("admin={} action={} target={} ip={}", admin, action, target, ip);
        Map<String, Object> entry = new LinkedHashMap<>();
        entry.put("at", now);
        entry.put("admin", admin);
        entry.put("ip", ip);
        entry.put("action", action);
        entry.put("target", target);
        recent.addFirst(entry);
        while (recent.size() > MAX_ENTRIES) {
            recent.pollLast();
        }
        LOG.debug("Admin action recorded: {} {} -> {}", admin, action, target);
    }

    public List<Map<String, Object>> recent() {
        return new ArrayList<>(recent);
    }
}
