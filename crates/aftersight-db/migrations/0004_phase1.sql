-- Phase 1 tables: audio, transcripts, speakers, meetings, consent, text chunks,
-- chat, and installed models. The vector table chunk_vec is migration 0005.
-- The migrator runs this file inside one transaction. Do not add BEGIN or COMMIT.
--
-- Child rows of a Phase 0 table cascade, so deleting a frame (forget, retention)
-- never fails on a Phase 1 row that points at it.

CREATE TABLE ocr_boxes (
    frame_id INTEGER NOT NULL REFERENCES frames (id) ON DELETE CASCADE,
    block_idx INTEGER NOT NULL CHECK (block_idx >= 0),
    x REAL NOT NULL CHECK (x >= 0.0 AND x <= 1.0),
    y REAL NOT NULL CHECK (y >= 0.0 AND y <= 1.0),
    w REAL NOT NULL CHECK (w >= 0.0 AND w <= 1.0),
    h REAL NOT NULL CHECK (h >= 0.0 AND h <= 1.0),
    text TEXT NOT NULL,
    redacted INTEGER NOT NULL CHECK (redacted IN (0, 1)),
    PRIMARY KEY (frame_id, block_idx)
);

CREATE TABLE audio_devices (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('mic', 'system')),
    uid_hash TEXT NOT NULL UNIQUE CHECK (length(uid_hash) = 64),
    display_name TEXT NOT NULL,
    last_seen INTEGER NOT NULL
);

-- One-hour audio retention buckets, independent of screen segments.
CREATE TABLE audio_segments (
    id INTEGER PRIMARY KEY,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    wrapped_key BLOB CHECK (wrapped_key IS NULL OR length(wrapped_key) = 73),
    shredded_at INTEGER,
    CHECK (ended_at IS NULL OR ended_at >= started_at),
    CHECK (shredded_at IS NULL OR shredded_at >= started_at)
);

CREATE INDEX idx_audio_segments_started ON audio_segments (started_at);

CREATE TABLE consent_acks (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('audio_enable', 'meeting_notice')),
    jurisdiction TEXT NOT NULL,
    text_version INTEGER NOT NULL CHECK (text_version >= 1),
    acked_at INTEGER NOT NULL
);

CREATE TABLE meetings (
    id INTEGER PRIMARY KEY,
    app_bundle_id TEXT,
    title TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    consent_ack_id INTEGER REFERENCES consent_acks (id),
    detection_reason TEXT NOT NULL,
    CHECK (ended_at IS NULL OR ended_at >= started_at)
);

CREATE INDEX idx_meetings_started ON meetings (started_at);

CREATE TABLE audio_chunks (
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES audio_devices (id),
    segment_id INTEGER NOT NULL REFERENCES audio_segments (id),
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    media_path TEXT,
    codec TEXT NOT NULL CHECK (codec IN ('opus')),
    vad_speech_ms INTEGER NOT NULL CHECK (vad_speech_ms >= 0),
    meeting_id INTEGER REFERENCES meetings (id) ON DELETE SET NULL,
    CHECK (end_ts >= start_ts)
);

CREATE INDEX idx_audio_chunks_start ON audio_chunks (start_ts);
CREATE INDEX idx_audio_chunks_meeting ON audio_chunks (meeting_id);
CREATE INDEX idx_audio_chunks_segment ON audio_chunks (segment_id);

-- A transcript outlives its audio (keep_transcripts_days > keep_audio_days),
-- so chunk_id is cleared, not cascaded, when the audio row goes.
CREATE TABLE transcripts (
    id INTEGER PRIMARY KEY,
    chunk_id INTEGER REFERENCES audio_chunks (id) ON DELETE SET NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    text TEXT NOT NULL,
    engine TEXT NOT NULL CHECK (engine IN ('whisper', 'parakeet')),
    model_id TEXT NOT NULL,
    avg_logprob REAL,
    redaction_count INTEGER NOT NULL CHECK (redaction_count >= 0),
    CHECK (end_ts >= start_ts)
);

CREATE INDEX idx_transcripts_start ON transcripts (start_ts);
CREATE INDEX idx_transcripts_chunk ON transcripts (chunk_id);

-- Same tokenizer as frame_text_fts. The writer keeps it in step with
-- transcripts in the insert and delete transactions.
CREATE VIRTUAL TABLE transcript_fts USING fts5(
    text,
    content='transcripts',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2',
    prefix='2 3'
);

CREATE TABLE speakers (
    id INTEGER PRIMARY KEY,
    label TEXT,
    is_self INTEGER NOT NULL DEFAULT 0 CHECK (is_self IN (0, 1)),
    created_at INTEGER NOT NULL
);

-- Biometric data. Deleted with the speaker or the audio it came from.
CREATE TABLE speaker_embeddings (
    id INTEGER PRIMARY KEY,
    speaker_id INTEGER NOT NULL REFERENCES speakers (id) ON DELETE CASCADE,
    vector BLOB NOT NULL CHECK (length(vector) > 0),
    source_chunk_id INTEGER REFERENCES audio_chunks (id) ON DELETE CASCADE
);

CREATE INDEX idx_speaker_embeddings_speaker ON speaker_embeddings (speaker_id);
CREATE INDEX idx_speaker_embeddings_chunk ON speaker_embeddings (source_chunk_id);

CREATE TABLE diarization_turns (
    id INTEGER PRIMARY KEY,
    transcript_id INTEGER NOT NULL REFERENCES transcripts (id) ON DELETE CASCADE,
    speaker_id INTEGER REFERENCES speakers (id) ON DELETE SET NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    confidence REAL CHECK (confidence IS NULL OR (confidence >= 0.0 AND confidence <= 1.0)),
    CHECK (end_ts >= start_ts)
);

CREATE INDEX idx_diarization_turns_transcript ON diarization_turns (transcript_id);
CREATE INDEX idx_diarization_turns_speaker ON diarization_turns (speaker_id);

-- Text units for embedding. source_id points at frames or transcripts by
-- source; the writer deletes chunks with their source in one transaction.
CREATE TABLE chunks (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL CHECK (source IN ('frame', 'transcript')),
    source_id INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    text TEXT NOT NULL,
    token_count INTEGER NOT NULL CHECK (token_count >= 0),
    embedded_at INTEGER,
    model_id TEXT
);

CREATE INDEX idx_chunks_source ON chunks (source, source_id);
CREATE INDEX idx_chunks_embedded ON chunks (embedded_at);

CREATE TABLE chat_sessions (
    id INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL,
    title TEXT,
    model_id TEXT NOT NULL
);

-- Citations are ids as JSON, never copied content.
CREATE TABLE chat_messages (
    id INTEGER PRIMARY KEY,
    session_id INTEGER NOT NULL REFERENCES chat_sessions (id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    content TEXT NOT NULL,
    citations TEXT CHECK (citations IS NULL OR json_valid(citations)),
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_chat_messages_session ON chat_messages (session_id, created_at);

CREATE TABLE models_installed (
    model_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL
        CHECK (kind IN ('vad', 'stt', 'diarize_seg', 'speaker_embed', 'text_embed', 'reranker')),
    version TEXT NOT NULL,
    sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
    path TEXT NOT NULL,
    licence TEXT NOT NULL,
    verified_at INTEGER NOT NULL
);
