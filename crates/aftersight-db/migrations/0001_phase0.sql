-- Phase 0 capture schema. Search adds frame_text_fts later.
-- The migrator runs this file inside one transaction. Do not add BEGIN or COMMIT.

CREATE TABLE schema_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    schema_version INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    app_version TEXT NOT NULL
);

CREATE TABLE capture_sessions (
    id INTEGER PRIMARY KEY,
    started_at INTEGER NOT NULL,
    stopped_at INTEGER,
    stop_reason TEXT,
    CHECK (stopped_at IS NULL OR stopped_at >= started_at)
);

CREATE TABLE segments (
    id INTEGER PRIMARY KEY,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    key_id TEXT,
    shredded_at INTEGER,
    CHECK (ended_at IS NULL OR ended_at >= started_at),
    CHECK (shredded_at IS NULL OR shredded_at >= started_at)
);

CREATE TABLE apps (
    id INTEGER PRIMARY KEY,
    bundle_id TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL
);

CREATE TABLE frames (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    segment_id INTEGER NOT NULL REFERENCES segments (id),
    monitor_id INTEGER NOT NULL,
    app_id INTEGER NOT NULL REFERENCES apps (id),
    window_title TEXT,
    url TEXT,
    media_path TEXT,
    phash BLOB,
    text_source TEXT NOT NULL CHECK (text_source IN ('ax', 'ocr', 'none')),
    redaction_count INTEGER NOT NULL CHECK (redaction_count >= 0)
);

CREATE INDEX idx_frames_ts ON frames (ts);
CREATE INDEX idx_frames_app_ts ON frames (app_id, ts);
CREATE INDEX idx_frames_segment ON frames (segment_id);

CREATE TABLE frame_text (
    frame_id INTEGER PRIMARY KEY REFERENCES frames (id),
    text TEXT NOT NULL,
    char_len INTEGER NOT NULL CHECK (char_len >= 0)
);

CREATE TABLE api_tokens (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    scope TEXT NOT NULL,
    hmac_hash BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    revoked_at INTEGER
);

CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    actor_token_id INTEGER REFERENCES api_tokens (id),
    action TEXT NOT NULL,
    target TEXT,
    result TEXT NOT NULL,
    prev_hmac BLOB,
    hmac BLOB NOT NULL
);

CREATE TABLE forget_requests (
    id INTEGER PRIMARY KEY,
    from_ts INTEGER NOT NULL,
    to_ts INTEGER NOT NULL,
    requested_at INTEGER NOT NULL,
    completed_at INTEGER,
    CHECK (from_ts <= to_ts),
    CHECK (completed_at IS NULL OR completed_at >= requested_at)
);
