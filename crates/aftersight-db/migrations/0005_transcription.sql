-- Phase 1 Prompt 09: transcription state and VAD speech spans per chunk.
--
-- transcribe_state:
--   queued   handed to the in-memory STT queue (or claimed by the backfill)
--   pending  waiting for the backfill (queue full, timeout, failure, restart)
--   done     its transcript rows are stored
-- A chunk is inserted 'queued'. Queued rows left by a crash become 'pending'
-- at startup, so no stored chunk is ever forgotten. Chunks stored before this
-- migration have no transcript yet, so they start 'pending'.
ALTER TABLE audio_chunks ADD COLUMN transcribe_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (transcribe_state IN ('queued', 'pending', 'done'));

-- Speech spans from the VAD, in milliseconds from the chunk start: little-endian
-- u32 (start, end) pairs. Timing only, no audio. The hallucination guard reads
-- it for chunks transcribed by the backfill.
ALTER TABLE audio_chunks ADD COLUMN vad_spans BLOB
    CHECK (vad_spans IS NULL OR length(vad_spans) % 8 = 0);

CREATE INDEX idx_audio_chunks_pending ON audio_chunks (transcribe_state, start_ts)
    WHERE transcribe_state <> 'done';
