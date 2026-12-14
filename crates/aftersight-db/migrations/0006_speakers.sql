-- Phase 1 Prompt 10: speakers per clustering scope.
--
-- A scope is one meeting, or audio heard outside meetings until it goes quiet.
-- The diarizer numbers the voices of a scope 1, 2, 3, ...; (scope, ordinal)
-- names one row, so every chunk of the scope finds the same speaker. scope is
-- a random token, never reused.
--
-- source     'mic' (the user or someone in the room) or 'system' (remote).
-- remembered 1 when audio.remember_speakers was on: the speaker's voiceprints
--            outlive the meeting and are matched in later ones. 0: they are
--            deleted when the scope ends (labels are then per meeting).
--
-- Voiceprints stay in speaker_embeddings (biometric; inside SQLCipher only).
ALTER TABLE speakers ADD COLUMN meeting_id INTEGER REFERENCES meetings (id) ON DELETE SET NULL;
ALTER TABLE speakers ADD COLUMN source TEXT NOT NULL DEFAULT 'mic'
    CHECK (source IN ('mic', 'system'));
ALTER TABLE speakers ADD COLUMN scope INTEGER;
ALTER TABLE speakers ADD COLUMN ordinal INTEGER NOT NULL DEFAULT 0 CHECK (ordinal >= 0);
ALTER TABLE speakers ADD COLUMN remembered INTEGER NOT NULL DEFAULT 0
    CHECK (remembered IN (0, 1));

CREATE UNIQUE INDEX idx_speakers_scope ON speakers (scope, ordinal) WHERE scope IS NOT NULL;
CREATE INDEX idx_speakers_meeting ON speakers (meeting_id);
