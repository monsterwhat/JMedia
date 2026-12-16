import java.sql.*;
import java.nio.file.*;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.time.*;
import java.time.format.*;
import java.util.*;

public class ExportH2 {
    static String esc(String s) {
        StringBuilder b = new StringBuilder(s.length() + 16);
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"': b.append("\\\""); break;
                case '\\': b.append("\\\\"); break;
                case '\b': b.append("\\b"); break;
                case '\f': b.append("\\f"); break;
                case '\n': b.append("\\n"); break;
                case '\r': b.append("\\r"); break;
                case '\t': b.append("\\t"); break;
                default:
                    if (c < 0x20) b.append(String.format("\\u%04x", (int) c));
                    else b.append(c);
            }
        }
        return b.toString();
    }

    public static void main(String[] args) throws Exception {
        String db = args[0];
        String outDir = args[1];
        Class.forName("org.h2.Driver");
        String url = "jdbc:h2:file:" + db + ";ACCESS_MODE_DATA=r";
        DateTimeFormatter fmt = DateTimeFormatter.ofPattern("yyyy-MM-dd'T'HH:mm:ss.SSS");
        try (Connection c = DriverManager.getConnection(url, "sa", "")) {
            List<String> tables = new ArrayList<>();
            try (Statement st = c.createStatement();
                 ResultSet rs = st.executeQuery("SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA='PUBLIC' ORDER BY TABLE_NAME")) {
                while (rs.next()) tables.add(rs.getString(1));
            }
            Files.createDirectories(Paths.get(outDir));
            for (String table : tables) {
                Path out = Paths.get(outDir, table + ".jsonl");
                long rows = 0;
                try (BufferedWriter w = Files.newBufferedWriter(out, StandardCharsets.UTF_8);
                     Statement st = c.createStatement();
                     ResultSet rs = st.executeQuery("SELECT * FROM \"" + table + "\"")) {
                    ResultSetMetaData md = rs.getMetaData();
                    int n = md.getColumnCount();
                    while (rs.next()) {
                        StringBuilder sb = new StringBuilder(512);
                        sb.append('{');
                        for (int i = 1; i <= n; i++) {
                            if (i > 1) sb.append(',');
                            sb.append('"').append(esc(md.getColumnLabel(i).toLowerCase(Locale.ROOT))).append("\":");
                            Object o = rs.getObject(i);
                            if (o == null) {
                                sb.append("null");
                            } else if (o instanceof Boolean) {
                                sb.append(((Boolean) o) ? "true" : "false");
                            } else if (o instanceof byte[]) {
                                sb.append("{\"__b64__\":\"").append(Base64.getEncoder().encodeToString((byte[]) o)).append("\"}");
                            } else if (o instanceof Blob) {
                                byte[] b = rs.getBytes(i);
                                if (b == null) sb.append("null");
                                else sb.append("{\"__b64__\":\"").append(Base64.getEncoder().encodeToString(b)).append("\"}");
                            } else if (o instanceof Clob) {
                                sb.append('"').append(esc(rs.getString(i))).append('"');
                            } else if (o instanceof java.sql.Timestamp) {
                                sb.append('"').append(((java.sql.Timestamp) o).toLocalDateTime().format(fmt)).append('"');
                            } else if (o instanceof LocalDateTime) {
                                sb.append('"').append(((LocalDateTime) o).format(fmt)).append('"');
                            } else if (o instanceof OffsetDateTime) {
                                sb.append('"').append(((OffsetDateTime) o).toLocalDateTime().format(fmt)).append('"');
                            } else if (o instanceof java.sql.Date || o instanceof LocalDate) {
                                sb.append('"').append(o.toString()).append('"');
                            } else if (o instanceof Number) {
                                sb.append(o.toString());
                            } else if (o instanceof String) {
                                sb.append('"').append(esc((String) o)).append('"');
                            } else {
                                String s = rs.getString(i);
                                if (s == null) sb.append("null");
                                else sb.append('"').append(esc(s)).append('"');
                            }
                        }
                        sb.append("}\n");
                        w.write(sb.toString());
                        rows++;
                    }
                }
                System.out.println("exported " + table + " rows=" + rows);
            }
        }
    }
}
