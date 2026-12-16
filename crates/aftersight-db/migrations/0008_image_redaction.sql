-- Phase 1 image-region redaction (Prompt 18, ADR 0028).
-- The migrator runs this file inside one transaction. Do not add BEGIN or COMMIT.
--
-- How a frame's stored image was protected:
--   0  Phase 0: only private keys and seed phrases dropped the image; other
--      scrubber hits stayed visible in it. The backfill re-processes these.
--   1  Region redaction: every box holding a redacted span was painted over
--      before encryption, or the image was dropped. New frames are written
--      with 1; the backfill sets 1 after replacing or dropping the image.
--   2  Staged by the backfill: the boxes to paint are stored, and the file is
--      the old image or the painted one. Repainting the stored boxes is safe
--      either way, so a resumed backfill does that without OCR.
-- A frame without an image needs no work, so its value does not matter.
ALTER TABLE frames ADD COLUMN image_redaction INTEGER NOT NULL DEFAULT 0
    CHECK (image_redaction IN (0, 1, 2));

-- The backfill walks frames that still have an unprotected image, by id.
CREATE INDEX idx_frames_image_redaction ON frames (id)
    WHERE media_path IS NOT NULL AND image_redaction <> 1;
