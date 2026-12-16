-- Collection indexes matching the Java entity annotations, plus the
-- (profile_id, collection_id) uniqueness of collection_watch_progress.

CREATE INDEX IF NOT EXISTS idx_collection_profile ON media_collection (profile_id);
CREATE INDEX IF NOT EXISTS idx_entry_collection ON collection_entry (collection_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_collection_progress_unique
    ON collection_watch_progress (profile_id, collection_id);
