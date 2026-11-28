-- External-content search index. The writer updates it in the insert transaction.
-- This file must not contain BEGIN or COMMIT.

CREATE VIEW frame_fts_source AS
SELECT
    frame_text.frame_id AS frame_id,
    frame_text.text AS text,
    COALESCE(frames.window_title, '') AS window_title,
    apps.display_name AS app
FROM frame_text
JOIN frames ON frames.id = frame_text.frame_id
JOIN apps ON apps.id = frames.app_id;

CREATE VIRTUAL TABLE frame_text_fts USING fts5(
    text,
    window_title,
    app,
    content='frame_fts_source',
    content_rowid='frame_id',
    tokenize='unicode61 remove_diacritics 2',
    prefix='2 3'
);
