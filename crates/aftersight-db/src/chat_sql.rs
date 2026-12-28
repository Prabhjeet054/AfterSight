//! Chat history (Phase 1 Prompt 21): sessions, and question/answer pairs
//! with the ids they cite.
//!
//! - A message stores the (scrubbed) question or the validated answer, and
//!   citations as ids only: a JSON array of `"F<frame id>"` and
//!   `"T<transcript id>"` strings. No cited content is copied here.
//! - A session's title is the first [`CHAT_TITLE_MAX_CHARS`] characters of
//!   its first question, scrubbed again as a window title is.
//! - When a cited frame or transcript is deleted, [`sweep_citations`] either
//!   removes those ids and marks the message `sources_forgotten`, or (a
//!   forget with "delete chats that cited it") deletes the question and its
//!   answer. Forget, shred, retention, and meeting forget all run it.
//! - Retention deletes messages older than `keep_days`, and sessions left
//!   empty by it.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{statement_error, StatementError};
use crate::DbError;

/// Longest session title, in characters.
pub const CHAT_TITLE_MAX_CHARS: usize = 60;
/// Longest stored question, in bytes.
pub const CHAT_QUESTION_MAX_BYTES: usize = 8 * 1024;
/// Longest stored answer, in bytes.
pub const CHAT_ANSWER_MAX_BYTES: usize = 64 * 1024;
/// Most citations kept for one answer.
pub const CHAT_MAX_CITATIONS: usize = 64;
/// Longest model name kept on a session.
const MODEL_MAX_BYTES: usize = 200;
/// Most messages a session read returns: the latest ones.
pub const CHAT_SESSION_MESSAGES_MAX: usize = 500;
/// Most sessions one list page returns.
pub const CHAT_SESSIONS_PAGE_MAX: usize = 100;

fn invalid() -> StatementError {
    StatementError::Db(DbError::Invalid)
}

/// One cited source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChatCitation {
    /// A captured frame.
    Frame(i64),
    /// A transcript segment.
    Transcript(i64),
}

impl ChatCitation {
    fn push_json(self, out: &mut String) {
        let (tag, id) = match self {
            Self::Frame(id) => ('F', id),
            Self::Transcript(id) => ('T', id),
        };
        out.push('"');
        out.push(tag);
        out.push_str(&id.to_string());
        out.push('"');
    }

    /// Parses `F123` or `T45`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let (tag, digits) = value.split_at_checked(1)?;
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let id: i64 = digits.parse().ok().filter(|id| *id > 0)?;
        match tag {
            "F" => Some(Self::Frame(id)),
            "T" => Some(Self::Transcript(id)),
            _ => None,
        }
    }
}

fn citations_json(citations: &[ChatCitation]) -> Result<String, StatementError> {
    if citations.len() > CHAT_MAX_CITATIONS {
        return Err(invalid());
    }
    let mut out = String::from("[");
    for (index, citation) in citations.iter().enumerate() {
        let id = match *citation {
            ChatCitation::Frame(id) | ChatCitation::Transcript(id) => id,
        };
        if id <= 0 {
            return Err(invalid());
        }
        if index > 0 {
            out.push(',');
        }
        citation.push_json(&mut out);
    }
    out.push(']');
    Ok(out)
}

/// A question and its validated answer, written together when the answer
/// is done. [`Debug`] leaves out both texts.
pub struct ChatExchangeWrite {
    /// The session.
    pub session_id: i64,
    /// The question, already scrubbed by the caller.
    pub question: String,
    /// When it was asked, Unix milliseconds.
    pub asked_at: i64,
    /// The validated answer.
    pub answer: String,
    /// The ids the answer cites.
    pub citations: Vec<ChatCitation>,
    /// The answer had at least one valid citation.
    pub grounded: bool,
    /// When the answer finished, Unix milliseconds.
    pub answered_at: i64,
    /// Screen text could be retrieved for it (the asker held `read`).
    pub used_screen: bool,
    /// Transcripts could be retrieved for it (the asker held `read_audio`).
    pub used_audio: bool,
}

impl std::fmt::Debug for ChatExchangeWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatExchangeWrite")
            .field("session_id", &self.session_id)
            .field("citations", &self.citations.len())
            .field("grounded", &self.grounded)
            .finish_non_exhaustive()
    }
}

/// The rows [`ChatExchangeWrite`] made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatExchangeIds {
    /// The question's message id.
    pub question: i64,
    /// The answer's message id.
    pub answer: i64,
    /// A cited source was deleted while the answer was produced: its id
    /// was dropped and the answer is marked `sources_forgotten`.
    pub sources_forgotten: bool,
}

/// A session, for the list. [`Debug`] leaves out the title.
#[derive(Clone)]
pub struct ChatSessionRow {
    /// Row id.
    pub id: i64,
    /// Unix milliseconds.
    pub created_at: i64,
    /// The scrubbed start of the first question, if one was asked.
    pub title: Option<String>,
    /// The model name the session was created with.
    pub model_id: String,
    /// Who answers: `local` or `cloud:<cloud_providers.id>` (P2-13).
    pub provider: String,
    /// Messages in it, questions and answers.
    pub messages: u64,
    /// The latest message, Unix milliseconds.
    pub last_message_at: Option<i64>,
}

impl std::fmt::Debug for ChatSessionRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatSessionRow")
            .field("id", &self.id)
            .field("created_at", &self.created_at)
            .field("messages", &self.messages)
            .finish_non_exhaustive()
    }
}

/// Who wrote a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    /// The user's question.
    User,
    /// The validated answer.
    Assistant,
}

/// One message. [`Debug`] leaves out the content.
#[derive(Clone)]
pub struct ChatMessageRow {
    /// Row id.
    pub id: i64,
    /// Question or answer.
    pub role: ChatRole,
    /// The text.
    pub content: String,
    /// Ids still cited (answers only).
    pub citations: Vec<ChatCitation>,
    /// A cited source was deleted after the answer was saved.
    pub sources_forgotten: bool,
    /// The answer had at least one valid citation (answers only).
    pub grounded: Option<bool>,
    /// Screen text could be in the answer: reading it needs `read` (answers only).
    pub used_screen: Option<bool>,
    /// Transcripts could be in the answer: reading it needs `read_audio` (answers only).
    pub used_audio: Option<bool>,
    /// Unix milliseconds.
    pub created_at: i64,
}

impl std::fmt::Debug for ChatMessageRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatMessageRow")
            .field("id", &self.id)
            .field("role", &self.role)
            .field("citations", &self.citations)
            .field("sources_forgotten", &self.sources_forgotten)
            .finish_non_exhaustive()
    }
}

/// What a citation sweep changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChatForgotten {
    /// Questions and answers deleted because the answer cited a deleted source.
    pub messages_deleted: u64,
    /// Answers kept with the deleted sources' ids removed.
    pub messages_marked: u64,
    /// Sessions deleted because they were left empty.
    pub sessions_deleted: u64,
}

/// The title for `question`: scrubbed as a window title, whitespace folded,
/// cut to [`CHAT_TITLE_MAX_CHARS`].
fn title_of(question: &str) -> Option<String> {
    let scrubbed = aftersight_scrub::scrub_title(question);
    let folded: String = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = folded.chars().take(CHAT_TITLE_MAX_CHARS).collect();
    let cut = cut.trim_end();
    (!cut.is_empty()).then(|| cut.to_owned())
}

/// `local`, or `cloud:` and a positive id.
#[must_use]
pub fn valid_provider(provider: &str) -> bool {
    provider == "local"
        || provider.strip_prefix("cloud:").is_some_and(|id| {
            (1..=19).contains(&id.len())
                && !id.starts_with('0')
                && id.bytes().all(|byte| byte.is_ascii_digit())
        })
}

pub(crate) fn create_session(
    conn: &Connection,
    created_at: i64,
    model_id: &str,
    provider: &str,
) -> Result<i64, StatementError> {
    if created_at < 0
        || !valid_provider(provider)
        || model_id.is_empty()
        || model_id.len() > MODEL_MAX_BYTES
        || model_id.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    conn.query_row(
        "INSERT INTO chat_sessions (created_at, title, model_id, provider)
         VALUES (?1, NULL, ?2, ?3) RETURNING id",
        params![created_at, model_id, provider],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

/// One answer cites a source that no longer exists.
const ONE_DANGLING: &str = "SELECT EXISTS (
    SELECT 1 FROM chat_messages AS m, json_each(m.citations) AS c
    WHERE m.id = ?1
      AND ((substr(c.value, 1, 1) = 'F' AND NOT EXISTS
               (SELECT 1 FROM frames WHERE frames.id = CAST(substr(c.value, 2) AS INTEGER)))
        OR (substr(c.value, 1, 1) = 'T' AND NOT EXISTS
               (SELECT 1 FROM transcripts
                WHERE transcripts.id = CAST(substr(c.value, 2) AS INTEGER)))))";

/// Every answer that cites a source that no longer exists.
const ALL_DANGLING: &str = "SELECT m.id, m.session_id FROM chat_messages AS m
    WHERE m.role = 'assistant' AND m.citations IS NOT NULL
      AND EXISTS (
          SELECT 1 FROM json_each(m.citations) AS c
          WHERE (substr(c.value, 1, 1) = 'F' AND NOT EXISTS
                    (SELECT 1 FROM frames WHERE frames.id = CAST(substr(c.value, 2) AS INTEGER)))
             OR (substr(c.value, 1, 1) = 'T' AND NOT EXISTS
                    (SELECT 1 FROM transcripts
                     WHERE transcripts.id = CAST(substr(c.value, 2) AS INTEGER))))
    ORDER BY m.id";

/// Keeps the ids whose source exists and marks the answer.
const KEEP_LIVE: &str = "UPDATE chat_messages
     SET citations = (
         SELECT json_group_array(c.value) FROM json_each(chat_messages.citations) AS c
         WHERE (substr(c.value, 1, 1) = 'F' AND EXISTS
                   (SELECT 1 FROM frames WHERE frames.id = CAST(substr(c.value, 2) AS INTEGER)))
            OR (substr(c.value, 1, 1) = 'T' AND EXISTS
                   (SELECT 1 FROM transcripts
                    WHERE transcripts.id = CAST(substr(c.value, 2) AS INTEGER)))
     ),
     sources_forgotten = 1
     WHERE id = ?1";

pub(crate) fn append_exchange(
    conn: &Connection,
    exchange: &ChatExchangeWrite,
) -> Result<ChatExchangeIds, StatementError> {
    let question = exchange.question.trim();
    if question.is_empty()
        || question.len() > CHAT_QUESTION_MAX_BYTES
        || exchange.answer.len() > CHAT_ANSWER_MAX_BYTES
        || question.contains('\0')
        || exchange.answer.contains('\0')
        || exchange.asked_at < 0
        || exchange.answered_at < exchange.asked_at
    {
        return Err(invalid());
    }
    let citations = citations_json(&exchange.citations)?;
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let title: Option<Option<String>> = tx
        .query_row(
            "SELECT title FROM chat_sessions WHERE id = ?1",
            params![exchange.session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some(title) = title else {
        return Err(StatementError::Db(DbError::Constraint));
    };
    let question_id: i64 = tx
        .query_row(
            "INSERT INTO chat_messages (session_id, role, content, citations, created_at)
             VALUES (?1, 'user', ?2, NULL, ?3) RETURNING id",
            params![exchange.session_id, question, exchange.asked_at],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let answer_id: i64 = tx
        .query_row(
            "INSERT INTO chat_messages
                 (session_id, role, content, citations, created_at, grounded,
                  used_screen, used_audio)
             VALUES (?1, 'assistant', ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![
                exchange.session_id,
                exchange.answer,
                citations,
                exchange.answered_at,
                i64::from(exchange.grounded),
                i64::from(exchange.used_screen),
                i64::from(exchange.used_audio)
            ],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    // A source forgotten while the answer was being written is not cited.
    let dangling: bool = tx
        .query_row(ONE_DANGLING, params![answer_id], |row| row.get(0))
        .map_err(|err| statement_error(&err))?;
    if dangling {
        tx.execute(KEEP_LIVE, params![answer_id]).map_err(|err| statement_error(&err))?;
    }
    if title.is_none() {
        tx.execute(
            "UPDATE chat_sessions SET title = ?1 WHERE id = ?2",
            params![title_of(question), exchange.session_id],
        )
        .map_err(|err| statement_error(&err))?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(ChatExchangeIds { question: question_id, answer: answer_id, sources_forgotten: dangling })
}

/// Deletes an answer and the question it answered (the user message just
/// before it in the session).
fn delete_exchange(conn: &Connection, answer: i64, session: i64) -> Result<u64, StatementError> {
    let question: Option<i64> = conn
        .query_row(
            "SELECT id FROM chat_messages
             WHERE session_id = ?1 AND id < ?2 AND role = 'user'
               AND id > coalesce((SELECT max(id) FROM chat_messages
                                  WHERE session_id = ?1 AND id < ?2 AND role = 'assistant'), 0)
             ORDER BY id DESC LIMIT 1",
            params![session, answer],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let mut deleted = conn
        .execute("DELETE FROM chat_messages WHERE id = ?1", params![answer])
        .map_err(|err| statement_error(&err))?;
    if let Some(question) = question {
        deleted += conn
            .execute("DELETE FROM chat_messages WHERE id = ?1", params![question])
            .map_err(|err| statement_error(&err))?;
    }
    Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
}

fn delete_if_empty(conn: &Connection, session: i64) -> Result<u64, StatementError> {
    let deleted = conn
        .execute(
            "DELETE FROM chat_sessions WHERE id = ?1
               AND NOT EXISTS (SELECT 1 FROM chat_messages WHERE session_id = ?1)",
            params![session],
        )
        .map_err(|err| statement_error(&err))?;
    Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
}

/// After sources were deleted: each answer that cites one either loses
/// those ids and is marked, or (with `delete_cited`) is deleted with its
/// question, and a session left empty is deleted. One transaction.
pub(crate) fn sweep_citations(
    conn: &Connection,
    delete_cited: bool,
) -> Result<ChatForgotten, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let found: Vec<(i64, i64)> = {
        let mut statement = tx.prepare(ALL_DANGLING).map_err(|err| statement_error(&err))?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|err| statement_error(&err))?;
        rows.collect::<Result<_, _>>().map_err(|err| statement_error(&err))?
    };
    let mut outcome = ChatForgotten::default();
    let mut sessions = Vec::new();
    for (answer, session) in found {
        if delete_cited {
            outcome.messages_deleted += delete_exchange(&tx, answer, session)?;
            if !sessions.contains(&session) {
                sessions.push(session);
            }
        } else {
            tx.execute(KEEP_LIVE, params![answer]).map_err(|err| statement_error(&err))?;
            outcome.messages_marked += 1;
        }
    }
    for session in sessions {
        outcome.sessions_deleted += delete_if_empty(&tx, session)?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(outcome)
}

/// Retention: messages older than `cutoff`, then sessions created before it
/// that have no messages left. Returns messages deleted.
pub(crate) fn retain(conn: &Connection, cutoff: i64) -> Result<u64, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let deleted = tx
        .execute("DELETE FROM chat_messages WHERE created_at < ?1", params![cutoff])
        .map_err(|err| statement_error(&err))?;
    tx.execute(
        "DELETE FROM chat_sessions WHERE created_at < ?1
           AND NOT EXISTS (SELECT 1 FROM chat_messages
                           WHERE chat_messages.session_id = chat_sessions.id)",
        params![cutoff],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
}

/// Deletes one session and its messages. `false` when there was none.
pub(crate) fn delete_session(conn: &Connection, id: i64) -> Result<bool, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    tx.execute("DELETE FROM chat_messages WHERE session_id = ?1", params![id])
        .map_err(|err| statement_error(&err))?;
    let deleted = tx
        .execute("DELETE FROM chat_sessions WHERE id = ?1", params![id])
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(deleted > 0)
}

/// "Delete all chat history". Returns sessions deleted.
pub(crate) fn delete_all(conn: &Connection) -> Result<u64, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    tx.execute("DELETE FROM chat_messages", []).map_err(|err| statement_error(&err))?;
    let deleted =
        tx.execute("DELETE FROM chat_sessions", []).map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
}

// ---- reads ----------------------------------------------------------------

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatSessionRow> {
    Ok(ChatSessionRow {
        id: row.get(0)?,
        created_at: row.get(1)?,
        title: row.get(2)?,
        model_id: row.get(3)?,
        provider: row.get(4)?,
        messages: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
        last_message_at: row.get(6)?,
    })
}

/// Sessions, newest first, with `id < before` when given.
pub(crate) fn list_sessions(
    conn: &Connection,
    limit: usize,
    before: Option<i64>,
) -> Result<Vec<ChatSessionRow>, DbError> {
    let limit = i64::try_from(limit.clamp(1, CHAT_SESSIONS_PAGE_MAX)).unwrap_or(1);
    let mut statement = conn
        .prepare(
            "SELECT s.id, s.created_at, s.title, s.model_id, s.provider,
                    (SELECT count(*) FROM chat_messages WHERE session_id = s.id),
                    (SELECT max(created_at) FROM chat_messages WHERE session_id = s.id)
             FROM chat_sessions AS s
             WHERE s.id < ?1
             ORDER BY s.id DESC
             LIMIT ?2",
        )
        .map_err(|_| DbError::Operation)?;
    let rows = statement
        .query_map(params![before.unwrap_or(i64::MAX), limit], session_row)
        .map_err(|_| DbError::Operation)?;
    rows.collect::<Result<_, _>>().map_err(|_| DbError::Operation)
}

fn parse_citations(json: Option<&str>) -> Vec<ChatCitation> {
    let Some(json) = json else {
        return Vec::new();
    };
    // Written by `citations_json` (or SQLite's json_group_array): an array of
    // plain strings with no escapes.
    json.trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .filter_map(|item| ChatCitation::parse(item.trim().trim_matches('"')))
        .collect()
}

/// One session and its latest [`CHAT_SESSION_MESSAGES_MAX`] messages, oldest first.
pub(crate) fn session(
    conn: &Connection,
    id: i64,
) -> Result<Option<(ChatSessionRow, Vec<ChatMessageRow>)>, DbError> {
    let row = conn
        .query_row(
            "SELECT s.id, s.created_at, s.title, s.model_id, s.provider,
                    (SELECT count(*) FROM chat_messages WHERE session_id = s.id),
                    (SELECT max(created_at) FROM chat_messages WHERE session_id = s.id)
             FROM chat_sessions AS s WHERE s.id = ?1",
            params![id],
            session_row,
        )
        .optional()
        .map_err(|_| DbError::Operation)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut statement = conn
        .prepare(
            "SELECT id, role, content, citations, sources_forgotten, grounded, created_at,
                    used_screen, used_audio
             FROM (SELECT * FROM chat_messages WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2)
             ORDER BY id",
        )
        .map_err(|_| DbError::Operation)?;
    let max = i64::try_from(CHAT_SESSION_MESSAGES_MAX).unwrap_or(i64::MAX);
    let rows = statement
        .query_map(params![id, max], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<i64>>(8)?,
            ))
        })
        .map_err(|_| DbError::Operation)?;
    let mut messages = Vec::new();
    for item in rows {
        let (id, role, content, citations, forgotten, grounded, created_at, screen, audio) =
            item.map_err(|_| DbError::Operation)?;
        let role = match role.as_str() {
            "user" => ChatRole::User,
            "assistant" => ChatRole::Assistant,
            _ => return Err(DbError::Operation),
        };
        messages.push(ChatMessageRow {
            id,
            role,
            content,
            citations: parse_citations(citations.as_deref()),
            sources_forgotten: forgotten != 0,
            grounded: grounded.map(|value| value != 0),
            used_screen: screen.map(|value| value != 0),
            used_audio: audio.map(|value| value != 0),
            created_at,
        });
    }
    Ok(Some((row, messages)))
}

#[cfg(test)]
mod tests {
    use super::{citations_json, parse_citations, title_of, ChatCitation};

    #[test]
    fn citations_round_trip_as_ids_only() {
        let ids = [ChatCitation::Frame(12), ChatCitation::Transcript(7)];
        let json = citations_json(&ids).expect("json");
        assert_eq!(json, r#"["F12","T7"]"#);
        assert_eq!(parse_citations(Some(&json)), ids);
        assert_eq!(parse_citations(Some("[]")), []);
        assert!(citations_json(&[ChatCitation::Frame(0)]).is_err());
        for bad in ["F", "X1", "F-1", "F1a", "F0", ""] {
            assert_eq!(ChatCitation::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn titles_are_scrubbed_folded_and_cut() {
        let long =
            "what   did\nwe decide about the launch plan for the new billing service next quarter";
        let title = title_of(long).expect("title");
        assert_eq!(title.chars().count(), 60);
        assert!(title.starts_with("what did we decide"));
        let key = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
        let with_key = title_of(&("is ".to_owned() + key + " valid")).expect("title");
        assert!(!with_key.contains(key), "{with_key}");
        assert_eq!(title_of("   "), None);
    }
}
