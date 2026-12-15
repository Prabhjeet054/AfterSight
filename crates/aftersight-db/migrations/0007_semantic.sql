-- Phase 1 semantic index (Prompt 16, ADR 0024). Vectors live in vec0
-- virtual tables inside this SQLCipher database, so their pages are
-- encrypted like every other page; sqlite-vec is compiled into the binary
-- and registered per connection (vec_ext.rs). The dimension is the
-- embedding model's (multilingual-e5-small: 384).

-- The vectors search uses: one per chunk, from index_state.model_id.
CREATE VIRTUAL TABLE chunk_vec USING vec0(chunk_id INTEGER PRIMARY KEY, embedding float[384]);

-- A new model's vectors while it is being built (re-embed). Search keeps
-- using chunk_vec until every chunk has one here; then both swap in one
-- transaction and this table is emptied.
CREATE VIRTUAL TABLE chunk_vec_next USING vec0(chunk_id INTEGER PRIMARY KEY, embedding float[384]);

-- Every frame or transcript a chunk was made from. A merged near-duplicate
-- frame, or a speaker turn of several transcripts, is one chunk with several
-- members; deleting any member deletes the chunk and its vectors.
CREATE TABLE chunk_members (
    chunk_id INTEGER NOT NULL REFERENCES chunks (id) ON DELETE CASCADE,
    source TEXT NOT NULL CHECK (source IN ('frame', 'transcript')),
    source_id INTEGER NOT NULL,
    PRIMARY KEY (chunk_id, source, source_id)
) WITHOUT ROWID;

CREATE INDEX idx_chunk_members_source ON chunk_members (source, source_id);

-- Why a chunk has no vector and will not get one: refused by the
-- embedder's scrubber check, or dropped by the index cap (oldest first).
-- Its text stays keyword-searchable either way.
ALTER TABLE chunks ADD COLUMN skip TEXT CHECK (skip IN ('refused', 'capped'));

-- Set when the chunk has a vector in chunk_vec_next.
ALTER TABLE chunks ADD COLUMN next_embedded_at INTEGER;

-- Recent first among chunks waiting for a vector (a backward scan gives
-- ts DESC, id DESC), for the search model and for a model being built.
CREATE INDEX idx_chunks_pending ON chunks (ts) WHERE embedded_at IS NULL AND skip IS NULL;
CREATE INDEX idx_chunks_next_pending ON chunks (ts) WHERE next_embedded_at IS NULL AND skip IS NULL;
-- Oldest first among chunks with a vector, for the cap.
CREATE INDEX idx_chunks_vectored ON chunks (ts)
    WHERE embedded_at IS NOT NULL OR next_embedded_at IS NOT NULL;
CREATE INDEX idx_chunks_skip ON chunks (skip) WHERE skip IS NOT NULL;
CREATE INDEX idx_chunks_ts ON chunks (ts);

-- One row: which model the vectors in chunk_vec come from, which model is
-- being built in chunk_vec_next, how far the chunker has read, how many
-- vectors the cap dropped, and how many vectors each table holds.
CREATE TABLE index_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    model_id TEXT,
    next_model_id TEXT,
    frames_done INTEGER NOT NULL DEFAULT 0 CHECK (frames_done >= 0),
    transcripts_done INTEGER NOT NULL DEFAULT 0 CHECK (transcripts_done >= 0),
    capped INTEGER NOT NULL DEFAULT 0 CHECK (capped >= 0),
    -- Rows in chunk_vec and chunk_vec_next, kept by every write that adds or
    -- deletes one, so the cap check does not count the table each time.
    vectors INTEGER NOT NULL DEFAULT 0 CHECK (vectors >= 0),
    next_vectors INTEGER NOT NULL DEFAULT 0 CHECK (next_vectors >= 0)
);

INSERT INTO index_state (id) VALUES (1);
