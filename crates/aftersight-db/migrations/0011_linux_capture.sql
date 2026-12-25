-- Linux capture (Phase 2, ADR 0045): Tesseract OCR language data is a model
-- of kind 'ocr' (signed manifest, VerifiedModelPath). SQLite cannot change a
-- CHECK constraint in place, so models_installed is rebuilt with its rows.

CREATE TABLE models_installed_v11 (
    model_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL
        CHECK (kind IN ('vad', 'stt', 'diarize_seg', 'speaker_embed', 'text_embed', 'reranker', 'ocr')),
    version TEXT NOT NULL,
    sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
    path TEXT NOT NULL,
    licence TEXT NOT NULL,
    verified_at INTEGER NOT NULL
);

INSERT INTO models_installed_v11 (model_id, kind, version, sha256, path, licence, verified_at)
SELECT model_id, kind, version, sha256, path, licence, verified_at FROM models_installed;

DROP TABLE models_installed;

ALTER TABLE models_installed_v11 RENAME TO models_installed;
