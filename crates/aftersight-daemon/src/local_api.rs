//! Desktop token, CLI session tokens, and the events the API websocket is allowed to see.
//!
//! The bearer is stored in `secrets.db` under `desktop.admin`. It is not written
//! to a plaintext file, an environment variable, or a log line.

use std::sync::Arc;

use aftersight_api::{
    parse_token, session_secret_name, session_token_name, token_hmac, LiveEvent, PauseGate, Scope,
    SessionBearers,
};
use aftersight_capture::{
    DropReason, FaultReason, PipelineEvent, SkipReason, StageId, SystemState,
};
use aftersight_core::{Clock, CoreError, SystemClock};
use aftersight_crypto::DerivedKey;
use aftersight_db::{DbReader, DbWriter};
use aftersight_secrets::SecretStore;
use secrecy::zeroize::Zeroize;
use secrecy::{ExposeSecret, SecretString};

/// Secret name for the desktop app's admin bearer.
pub const DESKTOP_ADMIN: &str = "desktop.admin";

/// Creates an admin token when the stored one is missing, revoked, or does not
/// match, and returns the bearer for [`aftersight_api::SessionBearers::with_desktop`].
///
/// # Errors
///
/// [`CoreError`] when the secret store or the capture database cannot record the token.
pub async fn ensure_desktop_admin(
    store: &SecretStore,
    writer: &DbWriter,
    reader: &DbReader,
    key: &DerivedKey,
    clock: &dyn Clock,
) -> Result<String, CoreError> {
    ensure_sealed(store, writer, reader, key, clock, DESKTOP_ADMIN, "desktop", Scope::Admin).await
}

/// Seals one CLI session bearer per scope (ADR 0016) and returns them for the API.
///
/// Each is kept while valid and replaced when missing, revoked, or mismatched,
/// so `aftersight token revoke` on a session token takes effect at the next start.
///
/// # Errors
///
/// [`CoreError`] when the secret store or the capture database cannot record a token.
pub async fn ensure_cli_sessions(
    store: &SecretStore,
    writer: &DbWriter,
    reader: &DbReader,
    key: &DerivedKey,
    clock: &dyn Clock,
) -> Result<SessionBearers, CoreError> {
    let mut bearers = Vec::with_capacity(3);
    for scope in [Scope::Read, Scope::Control, Scope::Admin] {
        let bearer = ensure_sealed(
            store,
            writer,
            reader,
            key,
            clock,
            session_secret_name(scope),
            session_token_name(scope),
            scope,
        )
        .await?;
        bearers.push((scope, bearer));
    }
    Ok(SessionBearers::new(bearers))
}

#[allow(clippy::too_many_arguments)]
async fn ensure_sealed(
    store: &SecretStore,
    writer: &DbWriter,
    reader: &DbReader,
    key: &DerivedKey,
    clock: &dyn Clock,
    secret_name: &str,
    token_name: &str,
    scope: Scope,
) -> Result<String, CoreError> {
    if let Some(bearer) = stored_token_ok(store, reader, key, secret_name, scope).await? {
        return Ok(bearer);
    }
    if let Some(secret) = store.get(secret_name)? {
        if let Some(parsed) = parse_token(secret.expose_secret()) {
            let _ = writer.revoke_token(parsed.id, clock.now_ms()).await;
        }
    }
    let issued = aftersight_api::issue_token(writer, key, clock, token_name, scope)
        .await
        .map_err(|_| CoreError::db("a local token could not be created"))?;
    let bearer = issued.bearer().to_owned();
    store
        .put(secret_name, SecretString::from(bearer.clone()))
        .map_err(|_| CoreError::db("a local token could not be stored"))?;
    Ok(bearer)
}

async fn stored_token_ok(
    store: &SecretStore,
    reader: &DbReader,
    key: &DerivedKey,
    secret_name: &str,
    scope: Scope,
) -> Result<Option<String>, CoreError> {
    let Some(secret) = store.get(secret_name)? else {
        return Ok(None);
    };
    let bearer = secret.expose_secret();
    let Some(parsed) = parse_token(bearer) else {
        return Ok(None);
    };
    let row = reader
        .api_token(parsed.id)
        .await
        .map_err(|_| CoreError::db("a local token could not be read"))?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.revoked_at.is_some() || Scope::parse(&row.scope) != Some(scope) {
        return Ok(None);
    }
    let mut mac = token_hmac(key, bearer.as_bytes())
        .map_err(|_| CoreError::crypto("a local token could not be checked"))?;
    let matches = aftersight_api::mac_matches(&mac, &row.hmac_hash);
    mac.zeroize();
    Ok(matches.then(|| bearer.to_owned()))
}

/// User pause in front of the platform lock and sleep flags.
pub struct UserPause {
    inner: Arc<dyn SystemState>,
    gate: Arc<PauseGate>,
}

impl UserPause {
    /// `gate` is the same value the API pause route updates.
    #[must_use]
    pub fn new(inner: Arc<dyn SystemState>, gate: Arc<PauseGate>) -> Self {
        Self { inner, gate }
    }
}

impl SystemState for UserPause {
    fn is_screen_locked(&self) -> bool {
        self.inner.is_screen_locked()
    }

    fn is_paused(&self) -> bool {
        self.gate.is_held(SystemClock.now_ms()) || self.inner.is_paused()
    }

    fn is_sleeping(&self) -> bool {
        self.inner.is_sleeping()
    }
}

/// Maps a pipeline event onto the text-free websocket payload.
#[must_use]
pub fn live_event(event: PipelineEvent) -> LiveEvent {
    match event {
        PipelineEvent::FramePersisted { monitor_id, ts } => LiveEvent::Persisted { monitor_id, ts },
        PipelineEvent::FrameSkipped { reason } => LiveEvent::Skipped { reason: skip_name(reason) },
        PipelineEvent::StageTimeout { stage } => LiveEvent::Timeout { stage: stage_name(stage) },
        PipelineEvent::Dropped { reason } => LiveEvent::Dropped { reason: drop_name(reason) },
        PipelineEvent::Fault { reason } => LiveEvent::Fault { reason: fault_name(reason) },
        PipelineEvent::Model { event } => LiveEvent::Model {
            model: event.model.as_str().to_owned(),
            phase: event.phase.as_str(),
            done_bytes: event.done_bytes,
            total_bytes: event.total_bytes,
        },
    }
}

fn skip_name(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::Unchanged => "unchanged",
        SkipReason::Paused => "paused",
        SkipReason::Locked => "locked",
        SkipReason::Sleeping => "sleeping",
        SkipReason::Excluded => "excluded",
        SkipReason::PrivateWindow => "private_window",
        SkipReason::SecureField => "secure_field",
        SkipReason::RateLimited => "rate_limited",
        SkipReason::Disk => "disk",
        SkipReason::Faulted => "faulted",
        SkipReason::Disabled => "disabled",
        SkipReason::Secret => "secret",
        SkipReason::Protected => "protected",
    }
}

fn drop_name(reason: DropReason) -> &'static str {
    match reason {
        DropReason::StageTimeout => "stage_timeout",
        DropReason::Backpressure => "backpressure",
        DropReason::ChannelFull => "channel_full",
        DropReason::Fault => "fault",
        DropReason::Rejected => "rejected",
    }
}

fn stage_name(stage: StageId) -> &'static str {
    match stage {
        StageId::Gate => "gate",
        StageId::Grab => "grab",
        StageId::Diff => "diff",
        StageId::Ocr => "ocr",
        StageId::Scrub => "scrub",
        StageId::Encode => "encode",
        StageId::Persist => "persist",
    }
}

fn fault_name(reason: FaultReason) -> &'static str {
    match reason {
        FaultReason::PermissionRevoked => "permission_revoked",
        FaultReason::DbFault => "db_fault",
        FaultReason::DiskFull => "disk_full",
        FaultReason::KeyUnavailable => "key_unavailable",
    }
}

#[cfg(test)]
mod live_event_tests {
    use aftersight_api::LiveEvent;
    use aftersight_capture::PipelineEvent;
    use aftersight_core::{ModelEvent, ModelPhase, ModelTag};

    #[test]
    fn model_progress_maps_to_an_id_and_byte_counts() {
        let event = ModelEvent {
            model: ModelTag::new("whisper-small").expect("tag"),
            phase: ModelPhase::Verifying,
            done_bytes: 5,
            total_bytes: 9,
        };
        let LiveEvent::Model { model, phase, done_bytes, total_bytes } =
            super::live_event(PipelineEvent::Model { event })
        else {
            panic!("not a model event");
        };
        assert_eq!(
            (model.as_str(), phase, done_bytes, total_bytes),
            ("whisper-small", "verifying", 5, 9)
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use aftersight_core::{Clock, Metrics, SystemClock};
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
    use aftersight_secrets::{SecretStore, SECRETS_FILE_NAME};
    use secrecy::ExposeSecret;

    use super::{ensure_cli_sessions, ensure_desktop_admin, DESKTOP_ADMIN};

    #[tokio::test]
    async fn the_desktop_token_is_sealed_and_replaced_when_revoked() {
        let dir = tempfile::tempdir().expect("temp");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).expect("data");
        let master = MasterKey::generate().expect("rng");
        let clock = SystemClock;
        let db_key = derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class");
        let token_key = derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
        };
        let db = CaptureDb::open(
            &data,
            &db_key,
            secrets,
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            &clock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("db");
        let store = SecretStore::open(&data.join(SECRETS_FILE_NAME), &master, Arc::new(clock))
            .expect("secrets");
        ensure_desktop_admin(&store, db.writer(), db.reader(), &token_key, &clock)
            .await
            .expect("create");
        let first = store.get(DESKTOP_ADMIN).expect("get").expect("present");
        ensure_desktop_admin(&store, db.writer(), db.reader(), &token_key, &clock)
            .await
            .expect("keep");
        let second = store.get(DESKTOP_ADMIN).expect("get").expect("present");
        assert_eq!(first.expose_secret(), second.expose_secret());
        let parsed = aftersight_api::parse_token(first.expose_secret()).expect("parse");
        db.writer().revoke_token(parsed.id, clock.now_ms()).await.expect("revoke");
        ensure_desktop_admin(&store, db.writer(), db.reader(), &token_key, &clock)
            .await
            .expect("replace");
        let replaced = store.get(DESKTOP_ADMIN).expect("get").expect("present");
        assert_ne!(first.expose_secret(), replaced.expose_secret());
        for entry in fs::read_dir(&data).expect("dir") {
            let entry = entry.expect("entry");
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !(name.ends_with(".asm") || name.ends_with(".txt") || name.contains("token")),
                "a plaintext token file was created"
            );
        }
        let raw = fs::read(data.join(SECRETS_FILE_NAME)).expect("read");
        assert!(!raw
            .windows(first.expose_secret().len())
            .any(|window| { window == first.expose_secret().as_bytes() }));
    }

    #[tokio::test]
    async fn cli_sessions_are_one_per_scope_and_replaced_when_revoked() {
        let dir = tempfile::tempdir().expect("temp");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).expect("data");
        let master = MasterKey::generate().expect("rng");
        let clock = SystemClock;
        let db_key = derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class");
        let token_key = derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
        };
        let db = CaptureDb::open(
            &data,
            &db_key,
            secrets,
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            &clock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("db");
        let store = SecretStore::open(&data.join(SECRETS_FILE_NAME), &master, Arc::new(clock))
            .expect("secrets");
        let first = ensure_cli_sessions(&store, db.writer(), db.reader(), &token_key, &clock)
            .await
            .expect("create");
        for scope in [
            aftersight_api::Scope::Read,
            aftersight_api::Scope::Control,
            aftersight_api::Scope::Admin,
        ] {
            let bearer = first.get(scope).expect("bearer");
            assert_eq!(aftersight_api::parse_token(bearer).expect("parse").scope, scope);
        }
        let again = ensure_cli_sessions(&store, db.writer(), db.reader(), &token_key, &clock)
            .await
            .expect("keep");
        let read = first.get(aftersight_api::Scope::Read).expect("read").to_owned();
        assert_eq!(again.get(aftersight_api::Scope::Read), Some(read.as_str()));
        let parsed = aftersight_api::parse_token(&read).expect("parse");
        db.writer().revoke_token(parsed.id, clock.now_ms()).await.expect("revoke");
        let replaced = ensure_cli_sessions(&store, db.writer(), db.reader(), &token_key, &clock)
            .await
            .expect("replace");
        assert_ne!(replaced.get(aftersight_api::Scope::Read), Some(read.as_str()));
        assert!(!format!("{replaced:?}").contains("as_read_"));
    }
}
