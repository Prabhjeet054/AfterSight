-- Phase 1 chat history (Prompt 21). The tables are migration 0004.
-- The migrator runs this file inside one transaction. Do not add BEGIN or COMMIT.
--
-- chat_messages.citations holds ids only, as a JSON array of "F<frame id>"
-- and "T<transcript id>" strings, never copied content. When a cited source
-- is deleted (forget, retention, a forgotten meeting) the id is removed from
-- the array and sources_forgotten is set: the answer text may still quote
-- what the source said. A forget can instead delete the exchange.
ALTER TABLE chat_messages ADD COLUMN sources_forgotten INTEGER NOT NULL DEFAULT 0
    CHECK (sources_forgotten IN (0, 1));

-- The validated answer had at least one valid citation. NULL for questions.
ALTER TABLE chat_messages ADD COLUMN grounded INTEGER
    CHECK (grounded IS NULL OR grounded IN (0, 1));

-- Which data classes the asking token could read, so the answer was built
-- from them: a reader needs the same scopes (screen text needs `read`,
-- transcripts need `read_audio`, ADR 0026). NULL for questions.
ALTER TABLE chat_messages ADD COLUMN used_screen INTEGER
    CHECK (used_screen IS NULL OR used_screen IN (0, 1));
ALTER TABLE chat_messages ADD COLUMN used_audio INTEGER
    CHECK (used_audio IS NULL OR used_audio IN (0, 1));

-- Retention deletes messages by age.
CREATE INDEX idx_chat_messages_created ON chat_messages (created_at);

-- "And delete chats that cited it", kept with the request so a forget that a
-- restart resumes still honours it. 1 (on) is the default, as in the app.
ALTER TABLE forget_requests ADD COLUMN delete_cited_chats INTEGER NOT NULL DEFAULT 1
    CHECK (delete_cited_chats IN (0, 1));
