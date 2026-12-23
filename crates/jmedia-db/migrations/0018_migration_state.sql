-- Startup data-backfill completion markers (Java Migration/DatabaseMigration).
CREATE TABLE IF NOT EXISTS migration_state (
    step_name TEXT PRIMARY KEY,
    completed_at TEXT
);
