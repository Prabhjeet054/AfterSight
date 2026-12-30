//! Read-only pool. Dropping a query interrupts it and returns the connection.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, InterruptHandle};
use tokio::sync::{oneshot, Semaphore};

use crate::error::{statement_error, DbError, StatementError};

/// How many read-only connections [`crate::CaptureDb::open`] uses when the caller
/// passes this value.
pub const DEFAULT_READER_COUNT: usize = 4;

/// A pool of read-only connections.
///
/// Every connection is opened with `PRAGMA query_only = ON`. Dropping the future
/// returned by [`DbReader::read`] calls `sqlite3_interrupt` and checks the
/// connection back in.
#[derive(Clone)]
pub struct DbReader {
    pool: Arc<Pool>,
}

impl std::fmt::Debug for DbReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DbReader")
    }
}

struct Pool {
    slots: Mutex<Vec<Connection>>,
    available: Semaphore,
}

impl DbReader {
    pub(crate) fn new(connections: Vec<Connection>) -> Result<Self, DbError> {
        if connections.is_empty() {
            return Err(DbError::Invalid);
        }
        let available = Semaphore::new(connections.len());
        Ok(Self { pool: Arc::new(Pool { slots: Mutex::new(connections), available }) })
    }

    /// Runs `work` on a pooled connection.
    ///
    /// `work` must not assume it can write. The future is cancellable: dropping
    /// it interrupts the query and returns the connection to the pool.
    pub async fn read<T, F>(&self, work: F) -> Result<T, DbError>
    where
        F: FnOnce(&Connection) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.pool.checkout().await?;
        let interrupt = conn.get_interrupt_handle();
        let (back_tx, back_rx) = oneshot::channel();
        let mut guard =
            ReturnGuard { returning: Some(back_rx), interrupt, pool: Arc::clone(&self.pool) };
        let join = tokio::task::spawn_blocking(move || {
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| work(&conn)));
            let _ = back_tx.send(conn);
            result
        });
        let joined = join.await;
        let mut returning = guard.returning.take().ok_or(DbError::Operation)?;
        let conn = returning.try_recv().map_err(|_| DbError::Operation)?;
        self.pool.checkin(conn);
        match joined {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) | Err(_) => Err(DbError::Operation),
        }
    }

    /// One API token row, including the stored HMAC. The HMAC is not logged.
    pub async fn api_token(
        &self,
        id: aftersight_core::TokenId,
    ) -> Result<Option<crate::ApiTokenRow>, DbError> {
        self.read(move |conn| crate::store::select_api_token(conn, id)).await
    }

    /// Audit rows in id order, for [`crate::verify_audit_chain`].
    pub async fn audit_log(&self) -> Result<Vec<crate::AuditLogRow>, DbError> {
        self.read(|conn| {
            crate::audit::list_audit(conn).map_err(|err| match err {
                StatementError::Db(err) => err,
                StatementError::Fatal(_) => DbError::Faulted,
            })
        })
        .await
    }

    /// `egress_ledger` rows with `from <= ts < to`, optionally one purpose,
    /// oldest first, at most `limit`.
    pub async fn egress_ledger(
        &self,
        from: i64,
        to: i64,
        purpose: Option<String>,
        limit: u32,
    ) -> Result<Vec<crate::EgressLedgerRow>, DbError> {
        self.read(move |conn| {
            map_statement(crate::egress_sql::list(conn, from, to, purpose.as_deref(), limit))
        })
        .await
    }

    /// Every standing grant, oldest first.
    pub async fn egress_grants(&self) -> Result<Vec<crate::GrantRow>, DbError> {
        self.read(|conn| map_statement(crate::cloud_sql::list_grants(conn))).await
    }

    /// One lens's runs, oldest first (ADR 0050).
    pub async fn lens_runs(&self, lens_id: i64) -> Result<Vec<crate::LensRunRow>, DbError> {
        self.read(move |conn| map_statement(crate::lens_sql::list_lens_runs(conn, lens_id))).await
    }

    /// One installed lens (ADR 0051).
    pub async fn lens(&self, lens_id: i64) -> Result<Option<crate::LensRow>, DbError> {
        self.read(move |conn| map_statement(crate::lens_sql::get_lens(conn, lens_id))).await
    }

    /// The installed lens with this package id.
    pub async fn lens_by_package(
        &self,
        package_id: &str,
    ) -> Result<Option<crate::LensRow>, DbError> {
        let package_id = package_id.to_owned();
        self.read(move |conn| map_statement(crate::lens_sql::lens_by_package(conn, &package_id)))
            .await
    }

    /// Every installed lens, by id.
    pub async fn lenses(&self) -> Result<Vec<crate::LensRow>, DbError> {
        self.read(|conn| map_statement(crate::lens_sql::list_lenses(conn))).await
    }

    /// Every trusted publisher key, built-in first.
    pub async fn trusted_publishers(&self) -> Result<Vec<crate::TrustedPublisherRow>, DbError> {
        self.read(|conn| map_statement(crate::lens_sql::list_trusted_publishers(conn))).await
    }

    /// A lens's `state` (`enabled`, `disabled`, `quarantined`), or `None`.
    pub async fn lens_state(&self, lens_id: i64) -> Result<Option<String>, DbError> {
        self.read(move |conn| map_statement(crate::lens_sql::lens_state(conn, lens_id))).await
    }

    /// Every configured cloud provider (P2-13). Keys are not here.
    pub async fn cloud_providers(&self) -> Result<Vec<crate::CloudProviderRow>, DbError> {
        self.read(|conn| map_statement(crate::cloud_sql::list_providers(conn))).await
    }

    /// Estimated cloud spend for a month (`yyyymm`), in micro-dollars.
    pub async fn cloud_spend(&self, month: u32) -> Result<u64, DbError> {
        self.read(move |conn| map_statement(crate::cloud_sql::spent(conn, month))).await
    }

    /// One frame with its scrubbed text, or `None` when the id is absent.
    pub async fn frame_detail(
        &self,
        id: aftersight_core::FrameId,
    ) -> Result<Option<crate::api_read::FrameDetail>, DbError> {
        self.read(move |conn| map_statement(crate::api_read::select_frame(conn, id))).await
    }

    /// The stored text boxes of one frame, in reading order (ADR 0028).
    /// Empty for a frame without boxes or an absent id.
    pub async fn frame_boxes(
        &self,
        id: aftersight_core::FrameId,
    ) -> Result<Vec<crate::OcrBoxRow>, DbError> {
        self.read(move |conn| map_statement(crate::api_read::select_frame_boxes(conn, id))).await
    }

    /// Up to `limit` Phase 0 frames whose image still needs region redaction,
    /// by id after `after` (ADR 0028).
    pub async fn image_backlog(
        &self,
        after: aftersight_core::FrameId,
        limit: u32,
    ) -> Result<Vec<crate::ImageBacklogFrame>, DbError> {
        let after = after.as_raw();
        self.read(move |conn| {
            map_statement(crate::api_read::select_image_backlog(conn, after, limit))
        })
        .await
    }

    /// How many Phase 0 images still need region redaction.
    pub async fn image_backlog_count(&self) -> Result<i64, DbError> {
        self.read(|conn| map_statement(crate::api_read::count_image_backlog(conn))).await
    }

    /// Every speaker, oldest first. No voiceprints: a count only.
    pub async fn speakers(&self) -> Result<Vec<crate::SpeakerRow>, DbError> {
        self.read(crate::speaker_sql::speakers).await
    }

    /// Meetings that overlap `[from, to)`, oldest first.
    pub async fn meetings(&self, from: i64, to: i64) -> Result<Vec<crate::MeetingRow>, DbError> {
        self.read(move |conn| crate::meeting_sql::meetings(conn, from, to)).await
    }

    /// Chat sessions, newest first: at most `limit` (1 to
    /// [`crate::CHAT_SESSIONS_PAGE_MAX`]), with ids below `before` when given.
    pub async fn chat_sessions(
        &self,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<crate::ChatSessionRow>, DbError> {
        self.read(move |conn| crate::chat_sql::list_sessions(conn, limit, before)).await
    }

    /// One chat session and its latest messages, oldest first.
    pub async fn chat_session(
        &self,
        id: i64,
    ) -> Result<Option<(crate::ChatSessionRow, Vec<crate::ChatMessageRow>)>, DbError> {
        self.read(move |conn| crate::chat_sql::session(conn, id)).await
    }

    /// Frames captured during `meeting`, by time range (to `now` while it
    /// is in progress).
    pub async fn meeting_frames(
        &self,
        meeting: aftersight_core::MeetingId,
        now: i64,
    ) -> Result<Vec<aftersight_core::FrameId>, DbError> {
        self.read(move |conn| crate::meeting_sql::meeting_frames(conn, meeting, now)).await
    }

    /// Remembered speakers and the mean of their voiceprints, for the
    /// diarizer in this process only. Biometric data: never serialize it.
    pub async fn remembered_speakers(&self) -> Result<Vec<crate::RememberedSpeaker>, DbError> {
        self.read(crate::speaker_sql::remembered_speakers).await
    }

    /// The latest `platform_info` record.
    pub async fn platform_info(&self) -> Result<Option<crate::PlatformInfoRow>, DbError> {
        self.read(|conn| map_statement(crate::write_sql::select_platform_info(conn))).await
    }

    /// Installed model records, by id.
    pub async fn models_installed(&self) -> Result<Vec<crate::ModelInstalledRow>, DbError> {
        self.read(|conn| map_statement(crate::write_sql::select_models_installed(conn))).await
    }

    /// Consent acknowledgements, newest first. Ids, kinds, and dates only.
    pub async fn consent_acks(&self) -> Result<Vec<crate::ConsentAck>, DbError> {
        self.read(crate::meeting_sql::list_consent_acks).await
    }

    /// Apps and their frame counts.
    pub async fn app_counts(&self) -> Result<Vec<crate::api_read::AppCount>, DbError> {
        self.read(|conn| map_statement(crate::api_read::select_apps(conn))).await
    }

    /// Apps with frames in `from..=to`, most recently seen first, at most `limit`.
    pub async fn app_activity(
        &self,
        from: i64,
        to: i64,
        limit: i64,
    ) -> Result<Vec<crate::api_read::AppActivity>, DbError> {
        self.read(move |conn| {
            map_statement(crate::api_read::select_activity(conn, from, to, limit))
        })
        .await
    }

    /// Distinct window titles of one app in `from..=to`, newest first, at most `limit`.
    pub async fn recent_titles(
        &self,
        bundle_id: String,
        from: i64,
        to: i64,
        limit: i64,
    ) -> Result<Vec<crate::api_read::RecentTitle>, DbError> {
        self.read(move |conn| {
            map_statement(crate::api_read::select_recent_titles(conn, &bundle_id, from, to, limit))
        })
        .await
    }

    /// `PRAGMA quick_check` on a read connection. `Ok(true)` means `ok`.
    ///
    /// A failed check is `Ok(false)`, not an error, so callers can report it.
    pub async fn quick_check(&self) -> Result<bool, DbError> {
        self.read(|conn| map_statement(crate::api_read::quick_check(conn))).await
    }

    /// The index's model, next model, chunker position, and cap count.
    pub async fn index_state(&self) -> Result<crate::IndexState, DbError> {
        self.read(|conn| map_statement(crate::index_sql::index_state(conn))).await
    }

    /// Counts for health (`indexed / total`). No content.
    pub async fn index_progress(&self) -> Result<crate::IndexProgress, DbError> {
        self.read(|conn| map_statement(crate::index_sql::index_progress(conn))).await
    }

    /// Audio chunks waiting for transcription, and the oldest one's start.
    pub async fn transcribe_backlog(&self) -> Result<crate::TranscribeBacklog, DbError> {
        self.read(|conn| map_statement(crate::index_sql::transcribe_backlog(conn))).await
    }

    /// Up to `limit` frames after `after`, in id order, for the chunker.
    pub async fn frames_for_index(
        &self,
        after: i64,
        limit: usize,
    ) -> Result<Vec<crate::FrameForIndex>, DbError> {
        self.read(move |conn| map_statement(crate::index_sql::frames_for_index(conn, after, limit)))
            .await
    }

    /// The frame before `before` from the same app and monitor, with its text.
    pub async fn previous_frame(
        &self,
        app_id: i64,
        monitor_id: i64,
        before: i64,
    ) -> Result<Option<(i64, String)>, DbError> {
        self.read(move |conn| {
            map_statement(crate::index_sql::previous_frame(conn, app_id, monitor_id, before))
        })
        .await
    }

    /// Up to `limit` transcripts after `after`, in id order, for the chunker.
    pub async fn transcripts_for_index(
        &self,
        after: i64,
        limit: usize,
    ) -> Result<Vec<crate::TranscriptForIndex>, DbError> {
        self.read(move |conn| {
            map_statement(crate::index_sql::transcripts_for_index(conn, after, limit))
        })
        .await
    }

    /// Up to `limit` chunks with no vector from `model`, most recent first.
    pub async fn pending_chunks(
        &self,
        model: &str,
        limit: usize,
    ) -> Result<Vec<crate::PendingChunk>, DbError> {
        let model = model.to_owned();
        self.read(move |conn| map_statement(crate::index_sql::pending_chunks(conn, &model, limit)))
            .await
    }

    /// The `k` chunks nearest `query` among `model`'s vectors; empty when
    /// `model` is not the search model.
    pub async fn nearest_chunks(
        &self,
        model: &str,
        query: Vec<f32>,
        k: usize,
    ) -> Result<Vec<crate::VectorHit>, DbError> {
        let model = model.to_owned();
        self.read(move |conn| map_statement(crate::index_sql::nearest(conn, &model, &query, k)))
            .await
    }

    /// Active tokens. The query does not read `hmac_hash`.
    pub async fn list_tokens(&self) -> Result<Vec<crate::api_read::ListedToken>, DbError> {
        self.read(|conn| map_statement(crate::api_read::select_tokens(conn))).await
    }

    /// Relative media paths stored on frame rows.
    pub async fn media_paths(&self) -> Result<Vec<String>, DbError> {
        self.read(|conn| {
            list_media_paths(conn).map_err(|err| match err {
                StatementError::Db(err) => err,
                StatementError::Fatal(_) => DbError::Faulted,
            })
        })
        .await
    }
}

fn map_statement<T>(result: Result<T, StatementError>) -> Result<T, DbError> {
    result.map_err(|err| match err {
        StatementError::Db(err) => err,
        StatementError::Fatal(_) => DbError::Faulted,
    })
}

fn list_media_paths(conn: &Connection) -> Result<Vec<String>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT media_path FROM frames WHERE media_path IS NOT NULL
             UNION ALL
             SELECT media_path FROM audio_chunks WHERE media_path IS NOT NULL",
        )
        .map_err(|err| statement_error(&err))?;
    let rows =
        stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|err| statement_error(&err))?;
    let mut paths = Vec::new();
    for row in rows {
        paths.push(row.map_err(|err| statement_error(&err))?);
    }
    Ok(paths)
}

impl Pool {
    async fn checkout(&self) -> Result<Connection, DbError> {
        self.available.acquire().await.map_err(|_| DbError::Operation)?.forget();
        let Ok(mut slots) = self.slots.lock() else {
            self.available.add_permits(1);
            return Err(DbError::Operation);
        };
        let Some(conn) = slots.pop() else {
            self.available.add_permits(1);
            return Err(DbError::Operation);
        };
        Ok(conn)
    }

    fn checkin(&self, conn: Connection) {
        let Ok(mut slots) = self.slots.lock() else {
            return;
        };
        slots.push(conn);
        self.available.add_permits(1);
    }
}

struct ReturnGuard {
    returning: Option<oneshot::Receiver<Connection>>,
    interrupt: InterruptHandle,
    pool: Arc<Pool>,
}

impl Drop for ReturnGuard {
    fn drop(&mut self) {
        let Some(returning) = self.returning.take() else {
            return;
        };
        self.interrupt.interrupt();
        let pool = Arc::clone(&self.pool);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            if let Ok(conn) = returning.await {
                pool.checkin(conn);
            }
        });
    }
}
