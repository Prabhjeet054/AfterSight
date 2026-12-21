-- Phase 2 tables (Prompt P2-03): platform, adapters, entities, episodes,
-- visual-search state, suggestions, the egress ledger and grants, cloud
-- providers, lenses. The image vector table image_vec is migration 0011 (P2-23).
-- The plan calls these "migration 0004/0005"; Phase 1 already used 0004–0009.
-- The migrator runs this file inside one transaction. Do not add BEGIN or COMMIT.
--
-- Derived tables (frame_context, entities, entity_mentions, entity_fts,
-- episodes, episode_entities, image_index_state, suggestions, lens_storage) are
-- rebuildable and are deleted when their sources are forgotten or expire
-- (P2-29). Rows that point at a frame cascade, so deleting a frame never fails
-- on a Phase 2 row. Text columns hold scrubbed text only.
--
-- No table here holds a payload sent over the network, a cloud API key, a
-- pseudonym map, or a key in the clear.

-- What this install runs on, recorded at startup when it changes.
CREATE TABLE platform_info (
    id INTEGER PRIMARY KEY,
    os TEXT NOT NULL CHECK (os IN ('macos', 'windows', 'linux')),
    os_version TEXT NOT NULL,
    capture_backend TEXT NOT NULL CHECK (capture_backend IN ('sck', 'wgc', 'portal', 'x11')),
    keystore_kind TEXT NOT NULL CHECK (
        keystore_kind IN ('keychain', 'tpm', 'dpapi', 'secret_service', 'passphrase')
    ),
    recorded_at INTEGER NOT NULL
);

-- Structured context from a per-app adapter (P2-20). fields is scrubbed JSON.
CREATE TABLE frame_context (
    id INTEGER PRIMARY KEY,
    frame_id INTEGER NOT NULL REFERENCES frames (id) ON DELETE CASCADE,
    adapter_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (
        kind IN ('browser', 'editor', 'chat', 'email', 'issue', 'doc', 'terminal', 'meeting')
    ),
    fields TEXT NOT NULL CHECK (json_valid(fields)),
    confidence REAL NOT NULL CHECK (confidence >= 0.0 AND confidence <= 1.0),
    UNIQUE (frame_id, adapter_id)
);

CREATE INDEX idx_frame_context_frame ON frame_context (frame_id);

-- People, organizations, projects and the rest, extracted on the device (P2-21).
-- source_classes is a bitmask: 1 = seen on screen, 2 = heard in audio.
CREATE TABLE entities (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (
        kind IN ('person', 'org', 'project', 'repo', 'ticket', 'doc', 'site', 'product')
    ),
    canonical_name TEXT NOT NULL CHECK (length(canonical_name) BETWEEN 1 AND 512),
    aliases TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(aliases)),
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    mention_count INTEGER NOT NULL DEFAULT 0 CHECK (mention_count >= 0),
    user_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (user_confirmed IN (0, 1)),
    hidden INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0, 1)),
    source_classes INTEGER NOT NULL CHECK (source_classes BETWEEN 1 AND 3),
    CHECK (last_seen >= first_seen)
);

CREATE INDEX idx_entities_kind_name ON entities (kind, canonical_name);

-- Where an entity appeared. source_id is a frames.id or a transcripts.id; the
-- forget path deletes by (source, source_id), so the pair is indexed.
CREATE TABLE entity_mentions (
    id INTEGER PRIMARY KEY,
    entity_id INTEGER NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
    source TEXT NOT NULL CHECK (source IN ('frame', 'transcript')),
    source_id INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    span_start INTEGER NOT NULL CHECK (span_start >= 0),
    span_end INTEGER NOT NULL,
    extractor TEXT NOT NULL,
    confidence REAL NOT NULL CHECK (confidence >= 0.0 AND confidence <= 1.0),
    CHECK (span_end >= span_start)
);

CREATE INDEX idx_entity_mentions_entity ON entity_mentions (entity_id);
CREATE INDEX idx_entity_mentions_source ON entity_mentions (source, source_id);

-- Entity name search. External content over entities; triggers keep it in step.
CREATE VIRTUAL TABLE entity_fts USING fts5(
    canonical_name,
    aliases,
    content='entities',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2',
    prefix='2 3'
);

CREATE TRIGGER entities_fts_insert AFTER INSERT ON entities BEGIN
    INSERT INTO entity_fts (rowid, canonical_name, aliases)
    VALUES (new.id, new.canonical_name, new.aliases);
END;

CREATE TRIGGER entities_fts_delete AFTER DELETE ON entities BEGIN
    INSERT INTO entity_fts (entity_fts, rowid, canonical_name, aliases)
    VALUES ('delete', old.id, old.canonical_name, old.aliases);
END;

CREATE TRIGGER entities_fts_update AFTER UPDATE OF canonical_name, aliases ON entities BEGIN
    INSERT INTO entity_fts (entity_fts, rowid, canonical_name, aliases)
    VALUES ('delete', old.id, old.canonical_name, old.aliases);
    INSERT INTO entity_fts (rowid, canonical_name, aliases)
    VALUES (new.id, new.canonical_name, new.aliases);
END;

-- Work episodes (P2-22). title is a template over scrubbed text; summary is
-- written by the local model only, or NULL.
CREATE TABLE episodes (
    id INTEGER PRIMARY KEY,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    title TEXT NOT NULL,
    summary TEXT,
    primary_app_id INTEGER REFERENCES apps (id),
    project_entity_id INTEGER REFERENCES entities (id) ON DELETE SET NULL,
    meeting_id INTEGER REFERENCES meetings (id) ON DELETE SET NULL,
    frame_count INTEGER NOT NULL CHECK (frame_count >= 0),
    boundary_reason TEXT NOT NULL,
    CHECK (ended_at >= started_at)
);

CREATE INDEX idx_episodes_started ON episodes (started_at);

CREATE TABLE episode_entities (
    episode_id INTEGER NOT NULL REFERENCES episodes (id) ON DELETE CASCADE,
    entity_id INTEGER NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
    weight REAL NOT NULL CHECK (weight >= 0.0),
    PRIMARY KEY (episode_id, entity_id)
);

CREATE INDEX idx_episode_entities_entity ON episode_entities (entity_id);

-- Visual-search backfill state per frame (P2-23). Either embedded or skipped.
CREATE TABLE image_index_state (
    frame_id INTEGER PRIMARY KEY REFERENCES frames (id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    embedded_at INTEGER,
    skipped_reason TEXT,
    CHECK ((embedded_at IS NULL) <> (skipped_reason IS NULL))
);

-- Suggestions (P2-22). citations holds ids only ("F<frame id>", "T<transcript
-- id>", "E<episode id>"), never copied content. Nothing here can act.
CREATE TABLE suggestions (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    citations TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(citations)),
    source TEXT NOT NULL CHECK (source = 'engine' OR source GLOB 'lens:[0-9]*'),
    state TEXT NOT NULL DEFAULT 'new' CHECK (state IN ('new', 'seen', 'dismissed', 'snoozed')),
    snoozed_until INTEGER,
    feedback TEXT CHECK (feedback IS NULL OR feedback IN ('useful', 'not_useful')),
    CHECK (expires_at IS NULL OR expires_at >= created_at),
    CHECK (state <> 'snoozed' OR snoozed_until IS NOT NULL)
);

CREATE INDEX idx_suggestions_state_created ON suggestions (state, created_at);

-- Every network request made or refused (P2-11). Never the payload: only its
-- SHA-256. data_classes is a bitmask defined in aftersight-egress. hmac chains
-- each row to the previous one under the audit key, like audit_log.
CREATE TABLE egress_ledger (
    id INTEGER PRIMARY KEY,
    ts INTEGER NOT NULL,
    purpose TEXT NOT NULL CHECK (
        purpose IN ('model_download', 'update_check', 'cloud_llm', 'cloud_stt')
        OR purpose GLOB 'lens:[0-9]*'
    ),
    host TEXT NOT NULL,
    bytes_out INTEGER NOT NULL DEFAULT 0 CHECK (bytes_out >= 0),
    bytes_in INTEGER NOT NULL DEFAULT 0 CHECK (bytes_in >= 0),
    data_classes INTEGER NOT NULL DEFAULT 0 CHECK (data_classes >= 0),
    redaction_count INTEGER NOT NULL DEFAULT 0 CHECK (redaction_count >= 0),
    pseudonym_count INTEGER NOT NULL DEFAULT 0 CHECK (pseudonym_count >= 0),
    payload_sha256 TEXT CHECK (payload_sha256 IS NULL OR length(payload_sha256) = 64),
    approval TEXT CHECK (
        approval IS NULL OR approval IN ('preview', 'system') OR approval GLOB 'grant:[0-9]*'
    ),
    outcome TEXT NOT NULL,
    prev_hmac BLOB,
    hmac BLOB NOT NULL
);

CREATE INDEX idx_egress_ledger_ts ON egress_ledger (ts);

-- Standing grants, created only in the desktop app (P2-12). At most 30 days.
CREATE TABLE egress_grants (
    id INTEGER PRIMARY KEY,
    purpose TEXT NOT NULL CHECK (purpose IN ('cloud_llm', 'cloud_stt') OR purpose GLOB 'lens:[0-9]*'),
    provider_id INTEGER REFERENCES cloud_providers (id) ON DELETE CASCADE,
    data_classes INTEGER NOT NULL CHECK (data_classes >= 0),
    max_requests INTEGER NOT NULL CHECK (max_requests >= 1),
    max_bytes INTEGER NOT NULL CHECK (max_bytes >= 1),
    used_requests INTEGER NOT NULL DEFAULT 0 CHECK (used_requests >= 0),
    used_bytes INTEGER NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    revoked_at INTEGER,
    CHECK (expires_at > created_at AND expires_at - created_at <= 2592000000),
    CHECK (used_requests <= max_requests)
);

-- Configured cloud providers (P2-13). The API key is in aftersight-secrets;
-- secret_ref names that entry and is not a key.
CREATE TABLE cloud_providers (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (
        kind IN ('anthropic', 'openai', 'openai_compat') OR kind GLOB 'stt_[a-z]*'
    ),
    base_url TEXT NOT NULL CHECK (base_url GLOB 'https://*'),
    model TEXT,
    secret_ref TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL
);

-- Installed lenses (P2-16). package_id is the manifest's reverse-DNS id.
-- wrapped_key is the per-lens key sealed under the lens root (73 bytes, like a
-- segment key); uninstall sets it to NULL, which crypto-shreds lens_storage.
CREATE TABLE lenses (
    id INTEGER PRIMARY KEY,
    package_id TEXT NOT NULL UNIQUE,
    publisher_key_id TEXT REFERENCES trusted_publishers (key_id),
    version TEXT NOT NULL,
    manifest TEXT NOT NULL CHECK (json_valid(manifest)),
    wasm_sha256 TEXT NOT NULL CHECK (length(wasm_sha256) = 64),
    granted_caps TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(granted_caps)),
    state TEXT NOT NULL CHECK (state IN ('enabled', 'disabled', 'quarantined')),
    installed_at INTEGER NOT NULL,
    wrapped_key BLOB CHECK (wrapped_key IS NULL OR length(wrapped_key) = 73)
);

-- A lens's private notebook. value is encrypted with the lens key; source_refs
-- lists the frame/transcript ids it was derived from, so forget can find it.
CREATE TABLE lens_storage (
    lens_id INTEGER NOT NULL REFERENCES lenses (id) ON DELETE CASCADE,
    key TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 256),
    value BLOB NOT NULL,
    source_refs TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(source_refs)),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (lens_id, key)
);

CREATE INDEX idx_lens_storage_updated ON lens_storage (updated_at);

CREATE TABLE lens_runs (
    id INTEGER PRIMARY KEY,
    lens_id INTEGER NOT NULL REFERENCES lenses (id) ON DELETE CASCADE,
    trigger TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    fuel_used INTEGER NOT NULL CHECK (fuel_used >= 0),
    mem_peak INTEGER NOT NULL CHECK (mem_peak >= 0),
    outcome TEXT NOT NULL CHECK (outcome IN ('ok', 'trap', 'timeout', 'fuel', 'memory', 'refused')),
    error_code TEXT
);

CREATE INDEX idx_lens_runs_lens_started ON lens_runs (lens_id, started_at);

-- Lens publisher keys. The first-party key is compiled in and recorded here as
-- 'builtin'; others are added by the user in the app.
CREATE TABLE trusted_publishers (
    key_id TEXT PRIMARY KEY,
    public_key BLOB NOT NULL CHECK (length(public_key) = 32),
    display_name TEXT NOT NULL,
    added_at INTEGER NOT NULL,
    added_by TEXT NOT NULL CHECK (added_by IN ('builtin', 'user'))
);
