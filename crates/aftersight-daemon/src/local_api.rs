//! Desktop token and the events the API websocket is allowed to see.
//!
//! The bearer is stored in `secrets.db` under `desktop.admin`. It is not written
//! to a plaintext file, an environment variable, or a log line.

use std::sync::Arc;

use aftersight_api::{parse_token, token_hmac, LiveEvent, PauseGate, Scope};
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

/// Creates an admin token when the stored one is missing, revoked, or does not match.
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
) -> Result<(), CoreError> {
    if desktop_token_ok(store, reader, key).await? {
        return Ok(());
    }
    if let Some(secret) = store.get(DESKTOP_ADMIN)? {
        if let Some(parsed) = parse_token(secret.expose_secret()) {
            let _ = writer.revoke_token(parsed.id, clock.now_ms()).await;
        }
    }
    let issued = aftersight_api::issue_token(writer, key, clock, "desktop", Scope::Admin)
        .await
        .map_err(|_| CoreError::db("the desktop token could not be created"))?;
    let bearer = SecretString::from(issued.bearer().to_owned());
    store
        .put(DESKTOP_ADMIN, bearer)
        .map_err(|_| CoreError::db("the desktop token could not be stored"))?;
    Ok(())
}

async fn desktop_token_ok(
    store: &SecretStore,
    reader: &DbReader,
    key: &DerivedKey,
) -> Result<bool, CoreError> {
    let Some(secret) = store.get(DESKTOP_ADMIN)? else {
        return Ok(false);
    };
    let bearer = secret.expose_secret();
    let Some(parsed) = parse_token(bearer) else {
        return Ok(false);
    };
    let row = reader
        .api_token(parsed.id)
        .await
        .map_err(|_| CoreError::db("the desktop token could not be read"))?;
    let Some(row) = row else {
        return Ok(false);
    };
    if row.revoked_at.is_some() || aftersight_api::Scope::parse(&row.scope) != Some(Scope::Admin) {
        return Ok(false);
    }
    let mut mac = token_hmac(key, bearer.as_bytes())
        .map_err(|_| CoreError::crypto("the desktop token could not be checked"))?;
    let matches = aftersight_api::mac_matches(&mac, &row.hmac_hash);
    mac.zeroize();
    Ok(matches)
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
mod tests {
    use std::fs;
    use std::sync::Arc;

    use aftersight_core::{Clock, Metrics, SystemClock};
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
    use aftersight_secrets::{SecretStore, SECRETS_FILE_NAME};
    use secrecy::ExposeSecret;

    use super::{ensure_desktop_admin, DESKTOP_ADMIN};

    #[tokio::test]
    async fn the_desktop_token_is_sealed_and_replaced_when_revoked() {
        let dir = tempfile::tempdir().expect("temp");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).expect("data");
        let master = MasterKey::generate().expect("rng");
        let clock = SystemClock;
        let db_key = derive_key(&master, KeyClass::Db, b"");
        let token_key = derive_key(&master, KeyClass::TokenHmac, b"");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b""),
            audit_key: derive_key(&master, KeyClass::Audit, b""),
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
}
