DROP INDEX IF EXISTS idx_events_fingerprint;
CREATE INDEX idx_events_fingerprint ON events (project_id, fingerprint, timestamp DESC) WHERE fingerprint IS NOT NULL;
UPDATE issues SET level = 'error' WHERE level IS NULL AND item_type = 'event';
ALTER TABLE releases ALTER COLUMN version_sort TYPE TEXT COLLATE "C";
