//! The single writer task. Capture uses `try_send`. API writes wait with a timeout.

use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aftersight_core::{AppId, Clock, FrameId, Metrics, SegmentId, SessionId, TokenId};
use aftersight_crypto::DerivedKey;
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{FaultKind, StatementError, WriteError};
use crate::guard::WriterGuard;
use crate::open::connect_reader;
use crate::reader::DbReader;
use crate::rows::{AuditWrite, ForgetOutcome, FrameWrite, ShredOutcome};
use crate::write_sql::{self, validate_frame};
use crate::{Db, DbError};

/// Queue length between capture and the writer task.
pub const WRITE_CHANNEL_CAPACITY: usize = 1024;

const FRAME_BATCH_LIMIT: usize = 64;
const FRAME_BATCH_WAIT: Duration = Duration::from_millis(250);
const API_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_READERS: usize = 32;

type Reply<T> = oneshot::Sender<Result<T, DbError>>;

enum Command {
    InsertFrame {
        frame: FrameWrite,
        reply: Reply<FrameId>,
    },
    UpsertApp {
        bundle_id: String,
        display_name: String,
        reply: Reply<AppId>,
    },
    InsertSegment {
        started_at: i64,
        ended_at: Option<i64>,
        key_id: Option<String>,
        reply: Reply<SegmentId>,
    },
    StartSession {
        started_at: i64,
        reply: Reply<SessionId>,
    },
    EndSession {
        id: SessionId,
        stopped_at: i64,
        stop_reason: Option<String>,
        reply: Reply<()>,
    },
    InsertAudit {
        audit: AuditWrite,
        reply: Reply<i64>,
    },
    ForgetRange {
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
        reply: Reply<ForgetOutcome>,
    },
    ShredSegment {
        id: SegmentId,
        shredded_at: i64,
        reply: Reply<ShredOutcome>,
    },
    TokenCreate {
        name: String,
        scope: String,
        hmac: Vec<u8>,
        created_at: i64,
        reply: Reply<TokenId>,
    },
    TokenRevoke {
        id: TokenId,
        revoked_at: i64,
        reply: Reply<()>,
    },
    TokenTouch {
        id: TokenId,
        last_used_at: i64,
        reply: Reply<()>,
    },
    RebuildSearch {
        reply: Reply<()>,
    },
}

struct PendingFrame {
    frame: FrameWrite,
    reply: Reply<FrameId>,
}

/// Handle for the writer task.
///
/// Cloning this handle clones the queue sender. The task exits after every
/// clone is dropped and the queue has been drained. [`Debug`] prints the type name.
#[derive(Clone)]
pub struct DbWriter {
    tx: mpsc::Sender<Command>,
    faults: watch::Receiver<Option<FaultKind>>,
    metrics: Arc<Metrics>,
    // Held so the actor's watch channels stay open. Tests read them.
    #[cfg_attr(not(test), allow(dead_code))]
    pause: watch::Sender<bool>,
    #[cfg_attr(not(test), allow(dead_code))]
    pause_ack: watch::Receiver<bool>,
    #[cfg_attr(not(test), allow(dead_code))]
    inject: Arc<AtomicU8>,
}

impl std::fmt::Debug for DbWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DbWriter")
    }
}

impl DbWriter {
    /// The latest fault, if the writer has stopped accepting writes.
    #[must_use]
    pub fn faults(&self) -> watch::Receiver<Option<FaultKind>> {
        self.faults.clone()
    }

    /// Enqueues a frame without waiting.
    ///
    /// [`WriteError::Backpressure`] means the queue is full. The dropped-frame
    /// counter is incremented once for that result. Do not await the returned
    /// receiver on the capture callback.
    pub fn try_insert_frame(
        &self,
        frame: FrameWrite,
    ) -> Result<oneshot::Receiver<Result<FrameId, DbError>>, WriteError> {
        if self.faults.borrow().is_some() {
            return Err(WriteError::Db(DbError::Faulted));
        }
        validate_frame(&frame)?;
        let (reply, rx) = oneshot::channel();
        match self.tx.try_send(Command::InsertFrame { frame, reply }) {
            Ok(()) => Ok(rx),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics.record_frame_dropped_backpressure();
                Err(WriteError::Backpressure)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(WriteError::Closed),
        }
    }

    /// Inserts or updates an app. Waits up to 5 seconds for a queue slot.
    pub async fn upsert_app(
        &self,
        bundle_id: &str,
        display_name: &str,
    ) -> Result<AppId, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::UpsertApp {
            bundle_id: bundle_id.to_owned(),
            display_name: display_name.to_owned(),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Inserts a segment. Frames reference it. Waits up to 5 seconds for a queue slot.
    pub async fn insert_segment(
        &self,
        started_at: i64,
        ended_at: Option<i64>,
        key_id: Option<&str>,
    ) -> Result<SegmentId, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::InsertSegment {
            started_at,
            ended_at,
            key_id: key_id.map(str::to_owned),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Starts a capture session. Waits up to 5 seconds for a queue slot.
    pub async fn start_session(&self, started_at: i64) -> Result<SessionId, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::StartSession { started_at, reply }, rx).await
    }

    /// Ends a capture session. Waits up to 5 seconds for a queue slot.
    pub async fn end_session(
        &self,
        id: SessionId,
        stopped_at: i64,
        stop_reason: Option<&str>,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::EndSession {
            id,
            stopped_at,
            stop_reason: stop_reason.map(str::to_owned),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Appends an audit row. Waits up to 5 seconds for a queue slot.
    pub async fn insert_audit(&self, audit: AuditWrite) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::InsertAudit { audit, reply }, rx).await
    }

    /// Deletes frames in the inclusive timestamp range, in batches of 500.
    ///
    /// The returned paths are not unlinked. `completed_at` is `requested_at`.
    pub async fn forget_range(
        &self,
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
    ) -> Result<ForgetOutcome, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::ForgetRange { from_ts, to_ts, requested_at, reply };
        self.send_wait(command, rx).await
    }

    /// Deletes a segment's frames and records `shredded_at`.
    ///
    /// The returned paths are not unlinked. An unknown segment is a constraint error.
    pub async fn shred_segment(
        &self,
        id: SegmentId,
        shredded_at: i64,
    ) -> Result<ShredOutcome, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ShredSegment { id, shredded_at, reply }, rx).await
    }

    /// Inserts an API token row. `hmac` is 32 bytes and is not the bearer secret.
    pub async fn create_token(
        &self,
        name: &str,
        scope: &str,
        hmac: &[u8],
        created_at: i64,
    ) -> Result<TokenId, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::TokenCreate {
            name: name.to_owned(),
            scope: scope.to_owned(),
            hmac: hmac.to_vec(),
            created_at,
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Revokes a token. A second revoke of the same token succeeds.
    pub async fn revoke_token(&self, id: TokenId, revoked_at: i64) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::TokenRevoke { id, revoked_at, reply }, rx).await
    }

    /// Records `last_used_at` for a token that is still active.
    pub async fn touch_token(&self, id: TokenId, last_used_at: i64) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::TokenTouch { id, last_used_at, reply }, rx).await
    }

    /// Rebuilds `frame_text_fts` from the frames already stored.
    ///
    /// Runs on the writer task, in one transaction, so it does not race an insert.
    pub async fn rebuild_search(&self) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RebuildSearch { reply }, rx).await
    }

    async fn send_wait<T>(
        &self,
        command: Command,
        rx: oneshot::Receiver<Result<T, DbError>>,
    ) -> Result<T, WriteError> {
        if self.faults.borrow().is_some() {
            return Err(WriteError::Db(DbError::Faulted));
        }
        match tokio::time::timeout(API_WRITE_TIMEOUT, self.tx.send(command)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(WriteError::Closed),
            Err(_) => return Err(WriteError::Timeout),
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(WriteError::Db(err)),
            Err(_) => Err(WriteError::Closed),
        }
    }

    /// Pauses the writer and injects a fault. Compiled for tests.
    #[cfg(test)]
    pub(crate) fn test_controls(&self) -> TestControls {
        TestControls {
            pause: self.pause.clone(),
            ack: self.pause_ack.clone(),
            inject: Arc::clone(&self.inject),
        }
    }
}

/// Test-only pause and fault injection.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestControls {
    pause: watch::Sender<bool>,
    ack: watch::Receiver<bool>,
    inject: Arc<AtomicU8>,
}

#[cfg(test)]
impl TestControls {
    /// Blocks until the writer has stopped taking commands.
    pub(crate) async fn pause(&mut self) {
        let _ = self.pause.send(true);
        loop {
            if *self.ack.borrow() {
                return;
            }
            if self.ack.changed().await.is_err() {
                return;
            }
        }
    }

    /// Lets the writer take commands again.
    pub(crate) fn resume(&self) {
        let _ = self.pause.send(false);
    }

    /// The next transaction fails as `kind` and the writer latches that fault.
    pub(crate) fn inject(&self, kind: FaultKind) {
        let code = match kind {
            FaultKind::Io => 1,
            FaultKind::Corrupt => 2,
            FaultKind::Full => 3,
            FaultKind::NotADatabase => 4,
        };
        self.inject.store(code, Ordering::SeqCst);
    }
}

/// The writer task plus the read-only pool.
///
/// Dropping this drops the queue sender. The task drains queued commands, then
/// releases `writer.lock`. [`Debug`] prints the type name.
pub struct CaptureDb {
    writer: DbWriter,
    reader: DbReader,
}

impl std::fmt::Debug for CaptureDb {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CaptureDb")
    }
}

impl CaptureDb {
    /// Opens `data_dir/capture.db` and spawns the writer.
    ///
    /// `data_dir` must already exist. A second open of the same directory, in
    /// this process or another, returns [`DbError::AlreadyRunning`]. Call this
    /// on a tokio runtime. `reader_count` is 1 through 32. The default pool size
    /// is [`crate::DEFAULT_READER_COUNT`].
    pub fn open(
        data_dir: &Path,
        key: &DerivedKey,
        app_version: &str,
        clock: &dyn Clock,
        metrics: Arc<Metrics>,
        reader_count: usize,
    ) -> Result<Self, DbError> {
        if !(1..=MAX_READERS).contains(&reader_count) {
            return Err(DbError::Invalid);
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(DbError::Operation);
        }
        let guard = WriterGuard::acquire(data_dir)?;
        let path = data_dir.join("capture.db");
        let db = Db::open(&path, key, app_version, clock)?;
        let mut connections = Vec::with_capacity(reader_count);
        for _ in 0..reader_count {
            connections.push(connect_reader(&path, key)?);
        }
        let reader = DbReader::new(connections)?;
        let (tx, rx) = mpsc::channel(WRITE_CHANNEL_CAPACITY);
        let (fault_tx, fault_rx) = watch::channel(None);
        let (pause_tx, pause_rx) = watch::channel(false);
        let (ack_tx, ack_rx) = watch::channel(false);
        let inject = Arc::new(AtomicU8::new(0));
        let writer = DbWriter {
            tx,
            faults: fault_rx,
            metrics: Arc::clone(&metrics),
            pause: pause_tx,
            pause_ack: ack_rx,
            inject: Arc::clone(&inject),
        };
        let actor = Actor {
            db: Some(db),
            rx,
            faults: fault_tx,
            metrics,
            pause: pause_rx,
            pause_ack: ack_tx,
            inject,
            _guard: guard,
        };
        tokio::spawn(async move { actor.run().await });
        Ok(Self { writer, reader })
    }

    /// The read-write handle.
    #[must_use]
    pub fn writer(&self) -> &DbWriter {
        &self.writer
    }

    /// The read-only pool.
    #[must_use]
    pub fn reader(&self) -> &DbReader {
        &self.reader
    }

    /// Searches captured text. An empty query lists the timeline.
    ///
    /// The deadline defaults to [`crate::SEARCH_TIMEOUT`]. Dropping the future
    /// interrupts the statement.
    pub async fn search(&self, query: crate::SearchQuery) -> Result<crate::SearchPage, DbError> {
        self.reader.search(query).await
    }
}

type PanicPayload = Box<dyn std::any::Any + Send>;
type FrameBatchResult = Result<Vec<Result<FrameId, DbError>>, StatementError>;
type BatchJoin = Result<(Db, Result<FrameBatchResult, PanicPayload>), tokio::task::JoinError>;

struct Actor {
    db: Option<Db>,
    rx: mpsc::Receiver<Command>,
    faults: watch::Sender<Option<FaultKind>>,
    metrics: Arc<Metrics>,
    pause: watch::Receiver<bool>,
    pause_ack: watch::Sender<bool>,
    inject: Arc<AtomicU8>,
    _guard: WriterGuard,
}

impl Actor {
    async fn run(mut self) {
        loop {
            if self.parked().await.is_err() {
                break;
            }
            if self.faults.borrow().is_some() {
                match self.rx.recv().await {
                    Some(command) => reject(command),
                    None => break,
                }
                continue;
            }
            tokio::select! {
                biased;
                changed = self.pause.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                incoming = self.rx.recv() => {
                    match incoming {
                        None => break,
                        Some(Command::InsertFrame { frame, reply }) => {
                            let pending = PendingFrame { frame, reply };
                            if self.collect_and_commit(pending).await.is_err() {
                                break;
                            }
                        }
                        Some(other) => self.dispatch(other).await,
                    }
                }
            }
        }
    }

    async fn parked(&mut self) -> Result<(), ()> {
        loop {
            let paused = *self.pause.borrow();
            let _ = self.pause_ack.send(paused);
            if !paused {
                return Ok(());
            }
            if self.pause.changed().await.is_err() {
                return Err(());
            }
        }
    }

    async fn collect_and_commit(&mut self, first: PendingFrame) -> Result<(), ()> {
        let mut frames = vec![first];
        let sleep = tokio::time::sleep(FRAME_BATCH_WAIT);
        tokio::pin!(sleep);
        loop {
            if frames.len() >= FRAME_BATCH_LIMIT {
                self.commit_frames(std::mem::take(&mut frames)).await;
                return Ok(());
            }
            tokio::select! {
                biased;
                changed = self.pause.changed() => {
                    self.commit_frames(std::mem::take(&mut frames)).await;
                    if changed.is_err() {
                        return Err(());
                    }
                    return Ok(());
                }
                () = &mut sleep => {
                    self.commit_frames(std::mem::take(&mut frames)).await;
                    return Ok(());
                }
                incoming = self.rx.recv() => {
                    match incoming {
                        Some(Command::InsertFrame { frame, reply }) => {
                            frames.push(PendingFrame { frame, reply });
                        }
                        Some(other) => {
                            self.commit_frames(std::mem::take(&mut frames)).await;
                            self.dispatch(other).await;
                            return Ok(());
                        }
                        None => {
                            self.commit_frames(std::mem::take(&mut frames)).await;
                            return Err(());
                        }
                    }
                }
            }
        }
    }

    async fn commit_frames(&mut self, frames: Vec<PendingFrame>) {
        if frames.is_empty() {
            return;
        }
        if self.faults.borrow().is_some() {
            reply_faulted(frames);
            return;
        }
        let Some(db) = self.db.take() else {
            reply_faulted(frames);
            return;
        };
        let inject = Arc::clone(&self.inject);
        let mut replies = Vec::with_capacity(frames.len());
        let mut owned = Vec::with_capacity(frames.len());
        for pending in frames {
            owned.push(pending.frame);
            replies.push(pending.reply);
        }
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                write_sql::commit_frame_batch(db.connection(), &owned)
            }));
            (db, caught)
        })
        .await;
        self.finish_batch(joined, replies);
    }

    fn finish_batch(&mut self, joined: BatchJoin, replies: Vec<Reply<FrameId>>) {
        match joined {
            Ok((db, Ok(Ok(results)))) => {
                self.db = Some(db);
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            Ok((db, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.enter_fault(kind);
                for reply in replies {
                    let _ = reply.send(Err(DbError::Faulted));
                }
            }
            Ok((db, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                for reply in replies {
                    let _ = reply.send(Err(err));
                }
            }
            Ok((db, Err(_panic))) => {
                self.db = Some(db);
                self.enter_fault(FaultKind::Io);
                for reply in replies {
                    let _ = reply.send(Err(DbError::Faulted));
                }
            }
            Err(_join) => {
                self.enter_fault(FaultKind::Io);
                for reply in replies {
                    let _ = reply.send(Err(DbError::Faulted));
                }
            }
        }
    }

    async fn dispatch(&mut self, command: Command) {
        match command {
            Command::InsertFrame { frame, reply } => {
                self.commit_frames(vec![PendingFrame { frame, reply }]).await;
            }
            Command::UpsertApp { bundle_id, display_name, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::upsert_app(conn, &bundle_id, &display_name)
                })
                .await;
            }
            Command::InsertSegment { started_at, ended_at, key_id, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::insert_segment(conn, started_at, ended_at, key_id.as_deref())
                })
                .await;
            }
            Command::StartSession { started_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::start_session(conn, started_at)).await;
            }
            Command::EndSession { id, stopped_at, stop_reason, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::end_session(conn, id, stopped_at, stop_reason.as_deref())
                })
                .await;
            }
            Command::InsertAudit { audit, reply } => {
                self.run_sql(reply, move |conn| write_sql::insert_audit(conn, &audit)).await;
            }
            Command::ForgetRange { from_ts, to_ts, requested_at, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::forget_range(conn, from_ts, to_ts, requested_at)
                })
                .await;
            }
            Command::ShredSegment { id, shredded_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::shred_segment(conn, id, shredded_at))
                    .await;
            }
            Command::TokenCreate { name, scope, hmac, created_at, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::insert_token(conn, &name, &scope, &hmac, created_at)
                })
                .await;
            }
            Command::TokenRevoke { id, revoked_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::revoke_token(conn, id, revoked_at))
                    .await;
            }
            Command::TokenTouch { id, last_used_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::touch_token(conn, id, last_used_at))
                    .await;
            }
            Command::RebuildSearch { reply } => {
                self.run_sql(reply, write_sql::rebuild_fts).await;
            }
        }
    }

    async fn run_sql<T, F>(&mut self, reply: Reply<T>, work: F)
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> Result<T, StatementError> + Send + 'static,
    {
        if self.faults.borrow().is_some() {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        }
        let Some(db) = self.db.take() else {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        };
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                work(db.connection())
            }));
            (db, caught)
        })
        .await;
        match joined {
            Ok((db, Ok(Ok(value)))) => {
                self.db = Some(db);
                let _ = reply.send(Ok(value));
            }
            Ok((db, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.enter_fault(kind);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Ok((db, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                let _ = reply.send(Err(err));
            }
            Ok((db, Err(_panic))) => {
                self.db = Some(db);
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Err(_join) => {
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
        }
    }

    fn enter_fault(&self, kind: FaultKind) {
        if self.faults.borrow().is_some() {
            return;
        }
        self.metrics.record_db_write_error();
        let _ = self.faults.send(Some(kind));
    }
}

fn take_inject(flag: &AtomicU8) -> Option<FaultKind> {
    match flag.swap(0, Ordering::SeqCst) {
        1 => Some(FaultKind::Io),
        2 => Some(FaultKind::Corrupt),
        3 => Some(FaultKind::Full),
        4 => Some(FaultKind::NotADatabase),
        _ => None,
    }
}

fn reply_faulted(frames: Vec<PendingFrame>) {
    for pending in frames {
        let _ = pending.reply.send(Err(DbError::Faulted));
    }
}

#[allow(clippy::match_same_arms)]
fn reject(command: Command) {
    match command {
        Command::InsertFrame { reply, .. } => fail(reply),
        Command::UpsertApp { reply, .. } => fail(reply),
        Command::InsertSegment { reply, .. } => fail(reply),
        Command::StartSession { reply, .. } => fail(reply),
        Command::EndSession { reply, .. } => fail(reply),
        Command::InsertAudit { reply, .. } => fail(reply),
        Command::ForgetRange { reply, .. } => fail(reply),
        Command::ShredSegment { reply, .. } => fail(reply),
        Command::TokenCreate { reply, .. } => fail(reply),
        Command::TokenRevoke { reply, .. } => fail(reply),
        Command::TokenTouch { reply, .. } => fail(reply),
        Command::RebuildSearch { reply } => fail(reply),
    }
}

fn fail<T>(reply: Reply<T>) {
    let _ = reply.send(Err(DbError::Faulted));
}
