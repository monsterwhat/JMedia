-- Music scan duplicate-detection query filters by exact duration first; index
-- it so a fresh-library scan does not repeatedly scan the growing song table.
CREATE INDEX IF NOT EXISTS idx_song_duration_seconds ON song (duration_seconds);
