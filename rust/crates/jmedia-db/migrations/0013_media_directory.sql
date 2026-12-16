-- Media directories (Models/Settings/MediaDirectory.java).
CREATE TABLE IF NOT EXISTS media_directory (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    path                  TEXT NOT NULL UNIQUE,
    media_type            TEXT NOT NULL,
    enabled               INTEGER DEFAULT 1,
    date_added            TEXT,
    file_count            INTEGER,
    last_scan             TEXT,
    scan_duration_seconds INTEGER,
    scan_in_progress      INTEGER DEFAULT 0,
    last_scan_start       TEXT
);
