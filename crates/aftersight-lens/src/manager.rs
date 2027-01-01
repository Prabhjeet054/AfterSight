//! Install, update, revocation and uninstall (P2-16, ADR 0051).
//!
//! [`LensManager::inspect`] verifies a package and returns a
//! [`LensPlan`]: everything the consent screen shows (publisher and
//! fingerprint, each capability with its purpose, whether it is optional
//! and grantable, the egress hosts, the residual-risk text) and, for an
//! update, the capability diff. Nothing is written until the user approves:
//! [`LensManager::install`] or [`LensManager::update`] take the plan and the
//! capabilities the user left ticked. Until an update that needs re-consent
//! is approved, the installed version is what [`LensManager::load`] returns.
//!
//! Stored packages are ASM1-encrypted under the lens's own key, which is
//! wrapped under the lens root in `lenses.wrapped_key`. Uninstall
//! crypto-shreds that key in the same transaction that deletes the lens's
//! storage rows and (by default) its suggestions, then deletes the files.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_config::LensSettings;
use aftersight_core::{Clock, LensId};
use aftersight_crypto::{
    decrypt_lens_package_stream, encrypt_lens_package_to_file, unwrap_lens_key, wrap_lens_key,
    DerivedKey, LensKey, WrappedLensKey,
};
use aftersight_db::{
    DbReader, DbWriter, LensActivation, LensInstallWrite, LensRow, LensStateWrite,
    LensUninstallTally, LensUpdateWrite, PublisherRemoval, RevocationOutcome, RevocationWrite,
    TrustedPublisherWrite,
};

use crate::cache::{key_id, ComponentCache};
use crate::capability::{Capability, GrantedCaps};
use crate::engine::LensEngine;
use crate::limits::LensLimits;
use crate::package::manifest::Manifest;
use crate::package::revocation::{RevocationFetcher, RevocationList};
use crate::package::sign::PublisherKey;
use crate::package::{check_imports, tar, KnownPublisher, PackageError, Signer, VerifiedPackage};
use crate::runtime::LoadedLens;

/// Shown on the consent screen for every lens.
pub const RISK_SANDBOX: &str =
    "This lens runs in a sandbox. It can use only what you allow below, \
    and it cannot read files, open network connections or run programs on its own.";
/// Shown when a lens may both read your data and send to a host.
pub const RISK_EXFILTRATION: &str = "This lens can read your data and send requests to the hosts \
    listed. Aftersight removes secrets and names from what it sends, but a lens can hide what it \
    read inside what it sends. Allow this only if you trust the publisher.";
/// Shown for an unsigned lens.
pub const RISK_UNSIGNED: &str = "Nobody you trust signed this lens. It can never get network \
    access, transcripts or people.";
/// Name recorded for the compiled-in publisher key.
pub const FIRST_PARTY_NAME: &str = "Aftersight";

/// One capability on the consent screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentItem {
    /// The capability.
    pub capability: Capability,
    /// The publisher's plain-English purpose.
    pub purpose: String,
    /// The user may untick it.
    pub optional: bool,
    /// It can be granted to this lens (unsigned lenses never get egress,
    /// `read:audio` or `read:people`).
    pub grantable: bool,
    /// New in this update: needs re-consent.
    pub new_in_update: bool,
}

/// Install or update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanKind {
    /// Not installed yet.
    Install,
    /// A newer version of an installed lens.
    Update {
        /// The installed lens.
        lens_id: LensId,
        /// The installed version.
        from_version: semver::Version,
        /// Capabilities (and egress hosts) the old version did not declare.
        added: Vec<Capability>,
        /// Capabilities the new version no longer declares.
        removed: Vec<Capability>,
        /// What stays granted if no re-consent is needed.
        carried: Vec<Capability>,
        /// Any new capability or host: the user must approve again, and the
        /// old version keeps running until then.
        needs_reconsent: bool,
    },
}

/// What the user is asked to approve.
#[derive(Clone, Debug)]
pub struct LensPlan {
    /// The verified package.
    pub package: VerifiedPackage,
    /// Install or update.
    pub kind: PlanKind,
    /// Every declared capability.
    pub consent: Vec<ConsentItem>,
    /// Egress hosts it may contact.
    pub hosts: Vec<String>,
    /// The publisher key's fingerprint, `None` when unsigned.
    pub fingerprint: Option<String>,
    /// Plain-language residual risks to show.
    pub residual_risk: Vec<&'static str>,
}

/// What a revocation check did for one publisher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationCheck {
    /// The publisher key id.
    pub key_id: String,
    /// Lenses newly quarantined, or the failure code.
    pub result: Result<Vec<LensId>, &'static str>,
}

/// Paths and keys the manager works with.
pub struct ManagerConfig {
    /// Where encrypted packages live (`<data_dir>/lenses`).
    pub packages_dir: PathBuf,
    /// The lens root key (`KeyClass::LensRoot`).
    pub lens_root: Arc<DerivedKey>,
    /// This build's version, for `min_host_version`.
    pub host_version: semver::Version,
    /// The compiled-in publisher key ([`PublisherKey::first_party`]).
    pub first_party: Option<PublisherKey>,
    /// Where the first-party revocation list is fetched from.
    pub first_party_revocation_url: Option<String>,
}

/// Installs, updates, revokes, uninstalls and loads lenses.
pub struct LensManager {
    engine: LensEngine,
    cache: ComponentCache,
    writer: DbWriter,
    reader: DbReader,
    clock: Arc<dyn Clock>,
    config: ManagerConfig,
}

fn db<T, E>(result: Result<T, E>) -> Result<T, PackageError> {
    result.map_err(|_| PackageError::Db)
}

impl LensManager {
    /// A manager over the capture database.
    #[must_use]
    pub fn new(
        engine: LensEngine,
        cache: ComponentCache,
        writer: DbWriter,
        reader: DbReader,
        clock: Arc<dyn Clock>,
        config: ManagerConfig,
    ) -> Self {
        Self { engine, cache, writer, reader, clock, config }
    }

    /// Records the compiled-in publisher key in `trusted_publishers`
    /// (`added_by = 'builtin'`), once. Does nothing while it is unset.
    ///
    /// # Errors
    ///
    /// [`PackageError::Db`].
    pub async fn ensure_first_party(&self) -> Result<(), PackageError> {
        let Some(key) = &self.config.first_party else { return Ok(()) };
        db(self
            .writer
            .trust_publisher(TrustedPublisherWrite {
                key_id: key.key_id(),
                public_key: key.to_bytes(),
                display_name: FIRST_PARTY_NAME.to_owned(),
                added_by: "builtin".to_owned(),
                revocation_url: self.config.first_party_revocation_url.clone(),
                added_at: self.clock.now_ms(),
            })
            .await)?;
        Ok(())
    }

    /// Trusts a publisher key the user pasted, after the app showed its
    /// [`PublisherKey::fingerprint`] and the user confirmed it.
    /// `Ok(false)` when it was already trusted.
    ///
    /// # Errors
    ///
    /// [`PackageError::Db`] (also for an invalid name or URL).
    pub async fn trust_publisher(
        &self,
        key: &PublisherKey,
        display_name: &str,
        revocation_url: Option<&str>,
    ) -> Result<bool, PackageError> {
        db(self
            .writer
            .trust_publisher(TrustedPublisherWrite {
                key_id: key.key_id(),
                public_key: key.to_bytes(),
                display_name: display_name.to_owned(),
                added_by: "user".to_owned(),
                revocation_url: revocation_url.map(str::to_owned),
                added_at: self.clock.now_ms(),
            })
            .await)
    }

    /// Stops trusting a user-added publisher with no installed lenses.
    ///
    /// # Errors
    ///
    /// [`PackageError::Db`].
    pub async fn untrust_publisher(&self, key_id: &str) -> Result<PublisherRemoval, PackageError> {
        db(self.writer.untrust_publisher(key_id.to_owned(), self.clock.now_ms()).await)
    }

    async fn publishers(&self) -> Result<Vec<KnownPublisher>, PackageError> {
        let rows = db(self.reader.trusted_publishers().await)?;
        let mut known: Vec<KnownPublisher> = rows
            .into_iter()
            .filter_map(|row| {
                let key = PublisherKey::from_bytes(&row.public_key).ok()?;
                // A row whose id does not match its key is never used.
                (key.key_id() == row.key_id).then(|| KnownPublisher {
                    key,
                    builtin: row.added_by == "builtin",
                    display_name: row.display_name,
                })
            })
            .collect();
        if let Some(first) = &self.config.first_party {
            if !known.iter().any(|k| k.key == *first) {
                known.push(KnownPublisher {
                    key: first.clone(),
                    builtin: true,
                    display_name: FIRST_PARTY_NAME.to_owned(),
                });
            }
        }
        Ok(known)
    }

    /// Verifies a package and plans its install or update. Writes nothing.
    ///
    /// # Errors
    ///
    /// Any [`PackageError`] from verification, the import check, or the
    /// update rules ([`PackageError::PublisherChanged`],
    /// [`PackageError::Downgrade`]).
    pub async fn inspect(
        &self,
        bytes: &[u8],
        settings: &LensSettings,
    ) -> Result<LensPlan, PackageError> {
        let publishers = self.publishers().await?;
        let package = VerifiedPackage::open(
            bytes,
            &publishers,
            settings.allow_unsigned,
            &self.config.host_version,
        )?;
        let engine = self.engine.clone();
        let checked = package.clone();
        tokio::task::spawn_blocking(move || check_imports(&engine, &checked))
            .await
            .map_err(|_| PackageError::Component)??;
        let signed = package.signer.is_signed();
        let manifest = &package.manifest;
        for declared in &manifest.capabilities {
            if !declared.optional && declared.capability.grantable(signed).is_err() {
                return Err(PackageError::NotGrantable);
            }
        }
        let existing = db(self.reader.lens_by_package(&manifest.id).await)?;
        let kind = match &existing {
            None => PlanKind::Install,
            Some(row) => update_kind(row, &package)?,
        };
        let added: &[Capability] = match &kind {
            PlanKind::Update { added, .. } => added,
            PlanKind::Install => &[],
        };
        let consent = manifest
            .capabilities
            .iter()
            .map(|declared| ConsentItem {
                capability: declared.capability.clone(),
                purpose: declared.purpose.clone(),
                optional: declared.optional,
                grantable: declared.capability.grantable(signed).is_ok(),
                new_in_update: added.contains(&declared.capability),
            })
            .collect();
        let hosts: Vec<String> = manifest.egress_hosts().map(str::to_owned).collect();
        let reads = manifest.capabilities.iter().any(|d| {
            matches!(
                d.capability,
                Capability::ReadScreen | Capability::ReadAudio | Capability::ReadMemory
            )
        });
        let mut residual_risk = vec![RISK_SANDBOX];
        if reads && !hosts.is_empty() {
            residual_risk.push(RISK_EXFILTRATION);
        }
        if !signed {
            residual_risk.push(RISK_UNSIGNED);
        }
        let fingerprint = package.signer.key_id().map(crate::package::sign::fingerprint);
        Ok(LensPlan { package, kind, consent, hosts, fingerprint, residual_risk })
    }

    /// Installs an approved plan with the capabilities the user left
    /// ticked: every required one, any optional ones, nothing else.
    ///
    /// # Errors
    ///
    /// [`PackageError::ConsentMismatch`], [`PackageError::NotGrantable`],
    /// [`PackageError::AlreadyInstalled`], [`PackageError::Storage`],
    /// [`PackageError::Db`].
    pub async fn install(
        &self,
        plan: &LensPlan,
        granted: &[Capability],
    ) -> Result<LensId, PackageError> {
        if plan.kind != PlanKind::Install {
            return Err(PackageError::AlreadyInstalled);
        }
        let package = &plan.package;
        let granted = validate_consent(&package.manifest, &package.signer, granted)?;
        if db(self.reader.lens_by_package(&package.manifest.id).await)?.is_some() {
            return Err(PackageError::AlreadyInstalled);
        }
        let raw_id = db(self
            .writer
            .begin_lens_install(LensInstallWrite {
                package_id: package.manifest.id.clone(),
                version: package.manifest.version.to_string(),
                publisher_key_id: package.signer.key_id().map(str::to_owned),
                manifest_json: package.manifest.to_json(),
                wasm_sha256: package.wasm_sha256,
                granted_caps_json: caps_json(&granted),
                installed_at: self.clock.now_ms(),
            })
            .await)?;
        let lens = LensId::from_raw(raw_id);
        match self.finish_install(lens, package).await {
            Ok(()) => Ok(lens),
            Err(err) => {
                // Leave nothing behind: no row, no key, no files.
                let _ = self.writer.uninstall_lens(raw_id, false, self.clock.now_ms()).await;
                let _ = std::fs::remove_dir_all(self.lens_dir(lens));
                Err(err)
            }
        }
    }

    async fn finish_install(
        &self,
        lens: LensId,
        package: &VerifiedPackage,
    ) -> Result<(), PackageError> {
        let (key, wrapped) =
            wrap_lens_key(&self.config.lens_root, lens).map_err(|_| PackageError::Storage)?;
        self.store_package(lens, &key, package)?;
        db(self
            .writer
            .activate_lens(LensActivation {
                lens_id: lens.as_raw(),
                wrapped_key: wrapped.as_bytes().to_vec(),
                at: self.clock.now_ms(),
            })
            .await)
    }

    /// Applies an approved update. `consent` is required when the plan
    /// needs re-consent and is the new set of granted capabilities; without
    /// it, the old grants that the new version still declares carry over.
    ///
    /// # Errors
    ///
    /// [`PackageError::ConsentMismatch`] (re-consent missing or invalid),
    /// [`PackageError::Stale`] (the lens changed since the plan),
    /// [`PackageError::Storage`], [`PackageError::Db`].
    pub async fn update(
        &self,
        plan: &LensPlan,
        consent: Option<&[Capability]>,
    ) -> Result<(), PackageError> {
        let PlanKind::Update { lens_id, from_version, carried, needs_reconsent, .. } = &plan.kind
        else {
            return Err(PackageError::NotInstalled);
        };
        let package = &plan.package;
        let granted = match (needs_reconsent, consent) {
            (_, Some(consent)) => validate_consent(&package.manifest, &package.signer, consent)?,
            (true, None) => return Err(PackageError::ConsentMismatch),
            (false, None) => carried.clone(),
        };
        let row = db(self.reader.lens(lens_id.as_raw()).await)?.ok_or(PackageError::Stale)?;
        if row.version != from_version.to_string() || row.package_id != package.manifest.id {
            return Err(PackageError::Stale);
        }
        let key = self.lens_key(&row)?;
        self.store_package(*lens_id, &key, package)?;
        let written = self
            .writer
            .update_lens(LensUpdateWrite {
                lens_id: lens_id.as_raw(),
                from_version: row.version.clone(),
                version: package.manifest.version.to_string(),
                manifest_json: package.manifest.to_json(),
                wasm_sha256: package.wasm_sha256,
                granted_caps_json: caps_json(&granted),
                at: self.clock.now_ms(),
            })
            .await;
        let new_sha = crate::package::sign::encode_hex(&package.wasm_sha256);
        if written.is_err() {
            if new_sha != row.wasm_sha256 {
                self.remove_files(*lens_id, &new_sha);
            }
            return Err(PackageError::Db);
        }
        if new_sha != row.wasm_sha256 {
            self.remove_files(*lens_id, &row.wasm_sha256);
            if let Some(old) = crate::package::sign::decode_hex::<32>(&row.wasm_sha256) {
                let _ = std::fs::remove_file(self.cache.entry_path(&self.engine, *lens_id, &old));
            }
        }
        Ok(())
    }

    /// Enables or disables (reason `user`) a lens. A quarantined lens stays
    /// quarantined. `Ok(false)` when nothing changed.
    ///
    /// # Errors
    ///
    /// [`PackageError::Db`].
    pub async fn set_enabled(&self, lens: LensId, enabled: bool) -> Result<bool, PackageError> {
        db(self
            .writer
            .set_lens_state(LensStateWrite {
                lens_id: lens.as_raw(),
                state: if enabled { "enabled" } else { "disabled" }.to_owned(),
                reason: (!enabled).then(|| "user".to_owned()),
                at: self.clock.now_ms(),
            })
            .await)
    }

    /// Fetches each trusted publisher's signed revocation list (only call it
    /// when the user checks for updates), verifies it with that publisher's
    /// key and quarantines the installed lenses it names, with reason
    /// `revoked:<code>`.
    ///
    /// # Errors
    ///
    /// [`PackageError::Db`] reading the publishers or lenses; per-publisher
    /// failures are in the result.
    pub async fn check_revocations(
        &self,
        fetcher: &dyn RevocationFetcher,
    ) -> Result<Vec<RevocationCheck>, PackageError> {
        let rows = db(self.reader.trusted_publishers().await)?;
        let lenses = db(self.reader.lenses().await)?;
        let mut checks = Vec::new();
        for row in rows {
            let Some(url) = row.revocation_url.as_deref() else { continue };
            let result = async {
                let key = PublisherKey::from_bytes(&row.public_key).map_err(PackageError::code)?;
                let bytes = fetcher.fetch(url).map_err(|_| "fetch")?;
                let list = RevocationList::verify(&bytes, &key).map_err(PackageError::code)?;
                let quarantine: Vec<(i64, String)> = lenses
                    .iter()
                    .filter(|lens| lens.publisher_key_id.as_deref() == Some(row.key_id.as_str()))
                    .filter_map(|lens| {
                        let version = semver::Version::parse(&lens.version).ok()?;
                        let reason = list.reason_for(&lens.package_id, &version)?;
                        let mut code = String::from("revoked:");
                        code.push_str(reason);
                        Some((lens.id, code))
                    })
                    .collect();
                let outcome = self
                    .writer
                    .apply_revocation(RevocationWrite {
                        key_id: row.key_id.clone(),
                        sequence: list.sequence,
                        quarantine,
                        at: self.clock.now_ms(),
                    })
                    .await
                    .map_err(|_| "db")?;
                match outcome {
                    RevocationOutcome::Applied(ids) => {
                        Ok(ids.into_iter().map(LensId::from_raw).collect())
                    }
                    RevocationOutcome::Stale => Err("stale"),
                    RevocationOutcome::UnknownPublisher => Err("unknown_publisher"),
                }
            }
            .await;
            checks.push(RevocationCheck { key_id: row.key_id, result });
        }
        Ok(checks)
    }

    /// Uninstalls a lens: deletes its storage rows, crypto-shreds its key,
    /// deletes its suggestions unless `lenses.keep_suggestions_on_uninstall`,
    /// audits it, then deletes its package files and compiled cache entry.
    /// `Ok(None)` when it was not installed.
    ///
    /// # Errors
    ///
    /// [`PackageError::Db`].
    pub async fn uninstall(
        &self,
        lens: LensId,
        settings: &LensSettings,
    ) -> Result<Option<LensUninstallTally>, PackageError> {
        let row = db(self.reader.lens(lens.as_raw()).await)?;
        let tally = db(self
            .writer
            .uninstall_lens(
                lens.as_raw(),
                settings.keep_suggestions_on_uninstall,
                self.clock.now_ms(),
            )
            .await)?;
        let _ = std::fs::remove_dir_all(self.lens_dir(lens));
        if let Some(sha) =
            row.and_then(|row| crate::package::sign::decode_hex::<32>(&row.wasm_sha256))
        {
            let _ = std::fs::remove_file(self.cache.entry_path(&self.engine, lens, &sha));
        }
        Ok(tally)
    }

    /// Loads an installed lens for the runtime: unwraps its key, decrypts and
    /// re-reads its stored package, checks the component's hash against the
    /// row, compiles it (through the encrypted cache) and grants exactly the
    /// stored capabilities. A quarantined lens loads but never runs.
    ///
    /// # Errors
    ///
    /// [`PackageError::NotInstalled`], [`PackageError::Disabled`],
    /// [`PackageError::Storage`], [`PackageError::Component`].
    pub async fn load(
        &self,
        lens: LensId,
        settings: &LensSettings,
    ) -> Result<LoadedLens, PackageError> {
        let row = db(self.reader.lens(lens.as_raw()).await)?.ok_or(PackageError::NotInstalled)?;
        if row.state == "disabled" {
            return Err(PackageError::Disabled);
        }
        let key = self.lens_key(&row)?;
        let sha = crate::package::sign::decode_hex::<32>(&row.wasm_sha256)
            .ok_or(PackageError::Storage)?;
        let raw = self.read_package(lens, &key, &row.wasm_sha256)?;
        let entries = tar::read(&raw).map_err(|_| PackageError::Storage)?;
        let component = entries
            .into_iter()
            .find(|entry| entry.name == "component.wasm")
            .ok_or(PackageError::Storage)?;
        if crate::cache::wasm_sha256(&component.data) != sha {
            return Err(PackageError::Storage);
        }
        let granted: Vec<String> =
            serde_json::from_str(&row.granted_caps_json).map_err(|_| PackageError::Storage)?;
        let caps = granted
            .iter()
            .map(|name| Capability::parse(name))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| PackageError::Storage)?;
        let caps = GrantedCaps::new(caps, row.publisher_key_id.is_some())
            .map_err(|_| PackageError::NotGrantable)?;
        let engine = self.engine.clone();
        let cache = self.cache.clone();
        let (compiled, key) = tokio::task::spawn_blocking(move || {
            let compiled = cache.load_or_compile(&engine, lens, &key, &component.data);
            (compiled, key)
        })
        .await
        .map_err(|_| PackageError::Component)?;
        let (compiled, _) = compiled.map_err(|_| PackageError::Component)?;
        let name = serde_json::from_str::<serde_json::Value>(&row.manifest_json)
            .ok()
            .and_then(|manifest| manifest.get("name").and_then(|n| n.as_str()).map(str::to_owned))
            .unwrap_or_else(|| row.package_id.clone());
        let loaded = self
            .engine
            .load(
                lens,
                &compiled,
                caps,
                LensLimits::from_settings(settings),
                row.state == "quarantined",
            )
            .map_err(|_| PackageError::Component)?;
        Ok(loaded.with_name(&name).with_storage_key(key))
    }

    /// The decrypted re-encoded icon of an installed lens, if it has one.
    ///
    /// # Errors
    ///
    /// [`PackageError::NotInstalled`], [`PackageError::Storage`].
    pub async fn icon(&self, lens: LensId) -> Result<Option<Vec<u8>>, PackageError> {
        let row = db(self.reader.lens(lens.as_raw()).await)?.ok_or(PackageError::NotInstalled)?;
        let key = self.lens_key(&row)?;
        let path = self.lens_dir(lens).join(format!("{}.icon", row.wasm_sha256));
        match std::fs::File::open(&path) {
            Ok(file) => Ok(Some(decrypt_all(&key, lens, file)?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(PackageError::Storage),
        }
    }

    fn lens_dir(&self, lens: LensId) -> PathBuf {
        self.config.packages_dir.join(lens.as_raw().to_string())
    }

    fn lens_key(&self, row: &LensRow) -> Result<LensKey, PackageError> {
        let wrapped = row.wrapped_key.as_deref().ok_or(PackageError::NotInstalled)?;
        let wrapped = WrappedLensKey::from_bytes(wrapped).map_err(|_| PackageError::Storage)?;
        unwrap_lens_key(&self.config.lens_root, LensId::from_raw(row.id), &wrapped)
            .map_err(|_| PackageError::Storage)
    }

    fn store_package(
        &self,
        lens: LensId,
        key: &LensKey,
        package: &VerifiedPackage,
    ) -> Result<(), PackageError> {
        let dir = self.lens_dir(lens);
        std::fs::create_dir_all(&dir).map_err(|_| PackageError::Storage)?;
        let sha = crate::package::sign::encode_hex(&package.wasm_sha256);
        let write = |name: String, bytes: &[u8]| {
            encrypt_lens_package_to_file(key, &key_id(lens), lens, bytes, &dir.join(name))
                .map_err(|_| PackageError::Storage)
        };
        write(format!("{sha}.alens"), &package.raw)?;
        match &package.icon {
            Some(icon) => write(format!("{sha}.icon"), icon)?,
            None => {
                let _ = std::fs::remove_file(dir.join(format!("{sha}.icon")));
            }
        }
        Ok(())
    }

    fn read_package(
        &self,
        lens: LensId,
        key: &LensKey,
        sha: &str,
    ) -> Result<Vec<u8>, PackageError> {
        let path = self.lens_dir(lens).join(format!("{sha}.alens"));
        let file = std::fs::File::open(path).map_err(|_| PackageError::Storage)?;
        decrypt_all(key, lens, file)
    }

    fn remove_files(&self, lens: LensId, sha: &str) {
        let dir = self.lens_dir(lens);
        let _ = std::fs::remove_file(dir.join(format!("{sha}.alens")));
        let _ = std::fs::remove_file(dir.join(format!("{sha}.icon")));
    }

    /// The stored package file of an installed lens (tests and diagnostics).
    #[must_use]
    pub fn package_path(&self, lens: LensId, wasm_sha_hex: &str) -> PathBuf {
        self.lens_dir(lens).join(format!("{wasm_sha_hex}.alens"))
    }

    /// The directory holding a lens's encrypted files.
    #[must_use]
    pub fn lens_files(&self, lens: LensId) -> PathBuf {
        self.lens_dir(lens)
    }

    /// Where packages live.
    #[must_use]
    pub fn packages_dir(&self) -> &Path {
        &self.config.packages_dir
    }
}

fn decrypt_all(key: &LensKey, lens: LensId, file: std::fs::File) -> Result<Vec<u8>, PackageError> {
    let limit = crate::package::tar::MAX_PACKAGE_BYTES as u64 + 1;
    let mut reader = decrypt_lens_package_stream(key, lens, std::io::BufReader::new(file))
        .map_err(|_| PackageError::Storage)?
        .take(limit);
    let mut out = Vec::new();
    reader.read_to_end(&mut out).map_err(|_| PackageError::Storage)?;
    if out.len() as u64 >= limit {
        return Err(PackageError::Storage);
    }
    Ok(out)
}

fn caps_json(caps: &[Capability]) -> String {
    let mut names: Vec<String> = caps.iter().map(ToString::to_string).collect();
    names.sort();
    names.dedup();
    serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned())
}

/// The capabilities to grant: each one declared, every required one
/// present, each grantable to this signer.
fn validate_consent(
    manifest: &Manifest,
    signer: &Signer,
    granted: &[Capability],
) -> Result<Vec<Capability>, PackageError> {
    for capability in granted {
        let declared = manifest.declared(capability).ok_or(PackageError::ConsentMismatch)?;
        if declared.capability.grantable(signer.is_signed()).is_err() {
            return Err(PackageError::NotGrantable);
        }
    }
    let missing_required = manifest
        .capabilities
        .iter()
        .any(|declared| !declared.optional && !granted.contains(&declared.capability));
    if missing_required {
        return Err(PackageError::ConsentMismatch);
    }
    let mut out = granted.to_vec();
    out.sort();
    out.dedup();
    Ok(out)
}

/// The update rules: same publisher, strictly newer version, and the
/// capability diff against what the installed version declared.
fn update_kind(row: &LensRow, package: &VerifiedPackage) -> Result<PlanKind, PackageError> {
    if row.publisher_key_id.as_deref() != package.signer.key_id() {
        return Err(PackageError::PublisherChanged);
    }
    let from_version = semver::Version::parse(&row.version).map_err(|_| PackageError::Storage)?;
    if package.manifest.version <= from_version {
        return Err(PackageError::Downgrade);
    }
    let old_declared = declared_in_json(&row.manifest_json)?;
    let new_declared: Vec<Capability> =
        package.manifest.capabilities.iter().map(|d| d.capability.clone()).collect();
    let added: Vec<Capability> =
        new_declared.iter().filter(|c| !old_declared.contains(c)).cloned().collect();
    let removed: Vec<Capability> =
        old_declared.iter().filter(|c| !new_declared.contains(c)).cloned().collect();
    let granted: Vec<String> =
        serde_json::from_str(&row.granted_caps_json).map_err(|_| PackageError::Storage)?;
    let carried: Vec<Capability> = granted
        .iter()
        .filter_map(|name| Capability::parse(name).ok())
        .filter(|c| new_declared.contains(c))
        .collect();
    // A capability that became required in the update must have been granted.
    let newly_required = package
        .manifest
        .capabilities
        .iter()
        .any(|d| !d.optional && !carried.contains(&d.capability));
    let needs_reconsent = !added.is_empty() || newly_required;
    Ok(PlanKind::Update {
        lens_id: LensId::from_raw(row.id),
        from_version,
        added,
        removed,
        carried,
        needs_reconsent,
    })
}

fn declared_in_json(manifest_json: &str) -> Result<Vec<Capability>, PackageError> {
    #[derive(serde::Deserialize)]
    struct Stored {
        capabilities: Vec<StoredCapability>,
    }
    #[derive(serde::Deserialize)]
    struct StoredCapability {
        capability: String,
    }
    let stored: Stored = serde_json::from_str(manifest_json).map_err(|_| PackageError::Storage)?;
    stored
        .capabilities
        .iter()
        .map(|c| Capability::parse(&c.capability).map_err(|_| PackageError::Storage))
        .collect()
}
