-- 0016_scan_state.sql -- persisted video scan state (Models/Video/ScanState).
-- Stores the scan lifecycle (running -> COMPLETED / failed / interrupted /
-- cancelled) plus the JSON array of processed file paths so an interrupted
-- scan can skip already-recorded files after an app restart.
-- Runs in every database file; the video pool is used.

CREATE TABLE IF NOT EXISTS scan_state (
    id                   INTEGER PRIMARY KEY AUTOINCREMENT,
    scan_type            TEXT,
    status               TEXT,
    start_time           TEXT,
    end_time             TEXT,
    total_files          INTEGER NOT NULL DEFAULT 0,
    processed_files      INTEGER NOT NULL DEFAULT 0,
    batch_size           INTEGER NOT NULL DEFAULT 0,
    library_path         TEXT,
    processed_paths_json TEXT NOT NULL DEFAULT '[]',
    error_message        TEXT
);

CREATE INDEX IF NOT EXISTS idx_scan_state_status ON scan_state (status);
CREATE INDEX IF NOT EXISTS idx_scan_state_start_time ON scan_state (start_time);
