package Services;

import io.quarkus.scheduler.Scheduled;
import jakarta.enterprise.context.ApplicationScoped;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.Map;

/**
 * Host network throughput from {@code /proc/net/dev}, sampled every five seconds.
 *
 * <p>The activity board asks for total upload/download because streaming is the
 * main outbound load. Only physical interfaces are summed: WireGuard, bridges,
 * veth and loopback would double-count traffic that already crosses the NIC.
 */
@ApplicationScoped
public class NetworkStatsService {

    private static final Logger LOG = LoggerFactory.getLogger(NetworkStatsService.class);

    private volatile long lastRx;
    private volatile long lastTx;
    private volatile long lastSampleAt;
    private volatile long rxBps;
    private volatile long txBps;
    private volatile long totalRx;
    private volatile long totalTx;
    private volatile boolean primed;

    @Scheduled(every = "5s", concurrentExecution = Scheduled.ConcurrentExecution.SKIP)
    public void sample() {
        try {
            long[] totals = interfaceTotals();
            if (totals == null) {
                return;
            }
            long now = System.currentTimeMillis();
            long rx = totals[0];
            long tx = totals[1];
            if (primed) {
                long elapsed = now - lastSampleAt;
                if (elapsed >= 500) {
                    rxBps = Math.max(0L, (rx - lastRx) * 1000L / elapsed);
                    txBps = Math.max(0L, (tx - lastTx) * 1000L / elapsed);
                }
            }
            lastRx = rx;
            lastTx = tx;
            lastSampleAt = now;
            totalRx = rx;
            totalTx = tx;
            primed = true;
        } catch (RuntimeException e) {
            LOG.warn("Network sampler failed", e);
        }
    }

    public Map<String, Object> snapshot() {
        Map<String, Object> m = new LinkedHashMap<>();
        m.put("uploadBps", primed ? txBps : null);
        m.put("downloadBps", primed ? rxBps : null);
        m.put("uploadTotalBytes", primed ? totalTx : null);
        m.put("downloadTotalBytes", primed ? totalRx : null);
        m.put("sampledAt", lastSampleAt);
        return m;
    }

    /** Sum [rx, tx] over physical interfaces; null when /proc/net/dev is unreadable. */
    private static long[] interfaceTotals() {
        try {
            long rx = 0;
            long tx = 0;
            for (String line : Files.readAllLines(Path.of("/proc/net/dev"))) {
                int colon = line.indexOf(':');
                if (colon < 0) {
                    continue;
                }
                String iface = line.substring(0, colon).trim();
                if (!isPhysical(iface)) {
                    continue;
                }
                String[] fields = line.substring(colon + 1).trim().split("\\s+");
                if (fields.length < 9) {
                    continue;
                }
                rx += Long.parseLong(fields[0]);
                tx += Long.parseLong(fields[8]);
            }
            return new long[]{rx, tx};
        } catch (Exception e) {
            LOG.debug("Could not read /proc/net/dev: {}", e.toString());
            return null;
        }
    }

    private static boolean isPhysical(String iface) {
        return iface.startsWith("en") || iface.startsWith("eth")
                || iface.startsWith("wl") || iface.startsWith("ww");
    }
}
