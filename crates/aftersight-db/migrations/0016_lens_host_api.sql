-- Lens host API (P2-17, ADR 0050).
--
-- lens_runs.cap_calls summarizes one run's host calls: a JSON object from a
-- short call name ("query.search", "storage.put", ...) to three counts,
-- {"ok":n,"denied":n,"error":n}. "denied" is a call outside the lens's
-- granted capabilities. Counts only: never arguments, ids or text.
ALTER TABLE lens_runs ADD COLUMN cap_calls TEXT NOT NULL DEFAULT '{}' CHECK (
    json_valid(cap_calls) AND length(cap_calls) <= 4096
);

-- Records a lens was handed (its seen-set), so storage writes and
-- suggestions may cite only those, in this run or a later one. kind is
-- 'F' frame, 'T' transcript segment, 'N' entity, 'E' episode. Ids only.
-- Rows whose record no longer exists are swept with lens_storage on forget,
-- shred and retention, and go with the lens.
CREATE TABLE lens_received (
    lens_id INTEGER NOT NULL REFERENCES lenses (id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('F', 'T', 'N', 'E')),
    source_id INTEGER NOT NULL,
    received_at INTEGER NOT NULL,
    PRIMARY KEY (lens_id, kind, source_id)
) WITHOUT ROWID;

CREATE INDEX idx_lens_received_at ON lens_received (lens_id, received_at);

-- lens_storage.source_refs holds the same codes as strings ("F12", "T3",
-- "N7", "E9"). A value is deleted when any record it cites is forgotten; a
-- value that cites nothing is deleted by any forget whose range covers its
-- updated_at (conservative default, P2-17).
CREATE INDEX idx_suggestions_source_created ON suggestions (source, created_at);
