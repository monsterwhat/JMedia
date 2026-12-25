-- 0020_video_optimization.sql — persistent library optimizer config + job queue.
-- Follows the weekly_import_* single-row config + durable job-row pattern.

CREATE TABLE IF NOT EXISTS video_optimization_config (
    id                    INTEGER PRIMARY KEY CHECK (id = 1),
    enabled               INTEGER NOT NULL DEFAULT 0,
    preset                TEXT NOT NULL DEFAULT 'balanced',
    min_savings_percent   INTEGER NOT NULL DEFAULT 5,
    updated_at            TEXT
);

INSERT OR IGNORE INTO video_optimization_config (id) VALUES (1);

CREATE TABLE IF NOT EXISTS video_optimization_job (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    video_id           INTEGER NOT NULL,
    series_title       TEXT,
    title              TEXT,
    trigger_source     TEXT NOT NULL DEFAULT 'auto',
    preset             TEXT NOT NULL,
    status             TEXT NOT NULL DEFAULT 'queued',
    conversion_job_id  TEXT,
    source_path        TEXT,
    output_path        TEXT,
    temp_path          TEXT,
    source_size        INTEGER NOT NULL DEFAULT 0,
    output_size        INTEGER NOT NULL DEFAULT 0,
    saved_bytes        INTEGER NOT NULL DEFAULT 0,
    error_message      TEXT,
    created_at         TEXT NOT NULL,
    started_at         TEXT,
    finished_at        TEXT,
    updated_at         TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_video_optimization_job_queue
    ON video_optimization_job (status, created_at, id);

CREATE INDEX IF NOT EXISTS idx_video_optimization_job_video
    ON video_optimization_job (video_id, status);

CREATE UNIQUE INDEX IF NOT EXISTS idx_video_optimization_job_active_video
    ON video_optimization_job (video_id)
    WHERE status IN ('queued', 'running', 'verifying');
