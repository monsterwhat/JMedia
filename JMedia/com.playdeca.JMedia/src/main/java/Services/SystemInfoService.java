package Services;

import jakarta.enterprise.context.ApplicationScoped;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.lang.management.ManagementFactory;
import java.lang.management.OperatingSystemMXBean;
import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Small, dependency-free snapshot of the host/JVM for the activity board.
 * Extended OS metrics are read reflectively so a native image without
 * com.sun.management still boots (they are simply omitted).
 */
@ApplicationScoped
public class SystemInfoService {

    private static final Logger LOG = LoggerFactory.getLogger(SystemInfoService.class);

    @ConfigProperty(name = "quarkus.application.version", defaultValue = "dev")
    String version;

    public Map<String, Object> snapshot() {
        Map<String, Object> m = new LinkedHashMap<>();
        m.put("version", version);

        Runtime rt = Runtime.getRuntime();
        m.put("heapUsedMb", (rt.totalMemory() - rt.freeMemory()) / (1024 * 1024));
        m.put("heapMaxMb", rt.maxMemory() / (1024 * 1024));
        m.put("uptimeMs", ManagementFactory.getRuntimeMXBean().getUptime());

        OperatingSystemMXBean os = ManagementFactory.getOperatingSystemMXBean();
        m.put("availableProcessors", os.getAvailableProcessors());

        // Prefer /proc/meminfo: getFreeMemorySize() excludes page cache, so the
        // bean reports cache as used (e.g. 92% on a healthy host). MemAvailable is
        // the kernel's own estimate and matches `free` / what users expect.
        boolean memFromProc = false;
        long[] mem = readMemInfoKb();
        if (mem != null) {
            long totalMb = mem[0] / 1024;
            long usedMb = (mem[0] - mem[1]) / 1024;
            m.put("ramTotalMb", totalMb);
            m.put("ramAvailableMb", mem[1] / 1024);
            m.put("ramUsedMb", usedMb);
            m.put("ramUsedPct", totalMb > 0 ? Math.round(usedMb * 100.0 / totalMb) : null);
            memFromProc = true;
        }
        m.put("processRssMb", readProcessRssMb());

        try {
            Class<?> sunOs = Class.forName("com.sun.management.OperatingSystemMXBean");
            if (sunOs.isInstance(os)) {
                Method cpu = sunOs.getMethod("getCpuLoad");
                Object cpuValue = cpu.invoke(os);
                if (cpuValue instanceof Number n && n.doubleValue() >= 0) {
                    m.put("cpuLoadPct", Math.round(n.doubleValue() * 1000.0) / 10.0);
                }
                if (!memFromProc) {
                    Method total = sunOs.getMethod("getTotalMemorySize");
                    Method free = sunOs.getMethod("getFreeMemorySize");
                    Object totalValue = total.invoke(os);
                    Object freeValue = free.invoke(os);
                    if (totalValue instanceof Number t && freeValue instanceof Number f && t.longValue() > 0) {
                        m.put("ramTotalMb", t.longValue() / (1024 * 1024));
                        m.put("ramUsedMb", (t.longValue() - f.longValue()) / (1024 * 1024));
                        m.put("ramUsedPct", Math.round((1.0 - f.doubleValue() / t.doubleValue()) * 100));
                    }
                }
            }
        } catch (ReflectiveOperationException | RuntimeException e) {
            LOG.debug("Extended OS metrics unavailable: {}", e.toString());
        }

        Map<String, Long> db = new LinkedHashMap<>();
        Path base = Path.of(System.getProperty("user.home"), ".jmedia");
        for (String name : List.of("jmedia-settings", "jmedia-music", "jmedia-video")) {
            Path file = base.resolve(name + ".mv.db");
            try {
                if (Files.exists(file)) {
                    db.put(name, Files.size(file));
                }
            } catch (Exception e) {
                LOG.debug("Could not stat {}: {}", file, e.toString());
            }
        }
        m.put("dbBytes", db);
        return m;
    }

    /** [MemTotalKb, MemAvailableKb] from /proc/meminfo, or null off Linux. */
    private static long[] readMemInfoKb() {
        try {
            long total = -1;
            long available = -1;
            for (String line : Files.readAllLines(Path.of("/proc/meminfo"))) {
                if (line.startsWith("MemTotal:")) {
                    total = memInfoKb(line);
                } else if (line.startsWith("MemAvailable:")) {
                    available = memInfoKb(line);
                }
                if (total > 0 && available >= 0) {
                    return new long[]{total, available};
                }
            }
        } catch (Exception e) {
            LOG.debug("Could not read /proc/meminfo: {}", e.toString());
        }
        return null;
    }

    private static long memInfoKb(String line) {
        String[] parts = line.trim().split("\\s+");
        try {
            return parts.length >= 2 ? Long.parseLong(parts[1]) : -1;
        } catch (NumberFormatException e) {
            LOG.debug("Unparseable /proc/meminfo line: {}", line);
            return -1;
        }
    }

    /** Resident set size of this JVM in MB, or null when /proc is unavailable. */
    private static Long readProcessRssMb() {
        try {
            for (String line : Files.readAllLines(Path.of("/proc/self/status"))) {
                if (line.startsWith("VmRSS:")) {
                    String[] parts = line.trim().split("\\s+");
                    if (parts.length >= 2) {
                        return Long.parseLong(parts[1]) / 1024;
                    }
                }
            }
        } catch (Exception e) {
            LOG.debug("Could not read process RSS: {}", e.toString());
        }
        return null;
    }
}
