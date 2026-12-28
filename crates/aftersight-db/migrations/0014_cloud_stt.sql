-- Cloud speech-to-text, opt-in per meeting (P2-14, ADR 0049).
--
-- SQLite cannot change a CHECK constraint in place, so transcripts and
-- egress_ledger are rebuilt with their rows, ids unchanged. The migrator runs
-- with foreign keys off and checks them before it commits (the SQLite
-- table-rebuild procedure): dropping transcripts with them on would delete
-- every diarization turn by cascade.

-- A transcript records the engine that wrote it: a local engine, or
-- `cloud:<provider>` for a meeting transcribed in the cloud.
CREATE TABLE transcripts_v14 (
    id INTEGER PRIMARY KEY,
    chunk_id INTEGER REFERENCES audio_chunks (id) ON DELETE SET NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    text TEXT NOT NULL,
    engine TEXT NOT NULL CHECK (
        engine IN ('whisper', 'parakeet', 'cloud:openai', 'cloud:deepgram')
    ),
    model_id TEXT NOT NULL,
    avg_logprob REAL,
    redaction_count INTEGER NOT NULL CHECK (redaction_count >= 0),
    CHECK (end_ts >= start_ts)
);

INSERT INTO transcripts_v14
    (id, chunk_id, start_ts, end_ts, text, engine, model_id, avg_logprob, redaction_count)
SELECT id, chunk_id, start_ts, end_ts, text, engine, model_id, avg_logprob, redaction_count
FROM transcripts;

DROP TABLE transcripts;
ALTER TABLE transcripts_v14 RENAME TO transcripts;
CREATE INDEX idx_transcripts_start ON transcripts (start_ts);
CREATE INDEX idx_transcripts_chunk ON transcripts (chunk_id);

-- The ledger: a cloud STT request is approved by the meeting's opt-in
-- (`meeting:<meetings.id>`), and records its provider and the length of the
-- audio sent. The row HMAC covers provider_id and audio_ms only when they
-- are set, so older rows verify unchanged.
CREATE TABLE egress_ledger_v14 (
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
        approval IS NULL OR approval IN ('preview', 'system')
        OR approval GLOB 'grant:[0-9]*'
        OR approval GLOB 'meeting:[0-9]*'
    ),
    outcome TEXT NOT NULL,
    prev_hmac BLOB,
    hmac BLOB NOT NULL,
    private_gateway INTEGER NOT NULL DEFAULT 0 CHECK (private_gateway IN (0, 1)),
    provider_id INTEGER CHECK (provider_id IS NULL OR provider_id > 0),
    audio_ms INTEGER CHECK (audio_ms IS NULL OR audio_ms >= 0)
);

INSERT INTO egress_ledger_v14
    (id, ts, purpose, host, bytes_out, bytes_in, data_classes, redaction_count,
     pseudonym_count, payload_sha256, approval, outcome, prev_hmac, hmac, private_gateway)
SELECT id, ts, purpose, host, bytes_out, bytes_in, data_classes, redaction_count,
       pseudonym_count, payload_sha256, approval, outcome, prev_hmac, hmac, private_gateway
FROM egress_ledger;

DROP TABLE egress_ledger;
ALTER TABLE egress_ledger_v14 RENAME TO egress_ledger;
CREATE INDEX idx_egress_ledger_ts ON egress_ledger (ts);

-- The meeting the user chose to transcribe in the cloud, and with whom.
ALTER TABLE meetings
    ADD COLUMN cloud_stt_provider_id INTEGER REFERENCES cloud_providers (id) ON DELETE SET NULL;

-- The one-time warning that spoken secrets reach the provider, acknowledged.
ALTER TABLE cloud_providers ADD COLUMN audio_warning_acked_at INTEGER;
