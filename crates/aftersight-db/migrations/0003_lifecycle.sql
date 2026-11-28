-- Per-segment wrapped media key, and a queue of media files still to unlink.
-- The migrator runs this file inside one transaction. Do not add BEGIN or COMMIT.

ALTER TABLE segments ADD COLUMN wrapped_key BLOB
    CHECK (wrapped_key IS NULL OR length(wrapped_key) = 73);

CREATE INDEX idx_segments_started ON segments (started_at);

CREATE TABLE media_deletions (
    path TEXT PRIMARY KEY,
    attempts INTEGER NOT NULL CHECK (attempts >= 0)
);
