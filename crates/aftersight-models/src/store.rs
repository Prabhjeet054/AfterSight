//! Installed models under `<data_dir>/models/<id>/<version>/`.
//!
//! Layout:
//! - `models/` is `0700`.
//! - `models/<id>/` is `0700`; `models/<id>/<version>/` is `0500` and its files `0444`.
//!   On Windows the folders carry the data folder's owner-only access list and
//!   the files the read-only attribute; directory modes have no equivalent.
//! - `models/.partial/<id>@<version>/` (`0700`) holds `<name>.part` files while a
//!   download runs, and `<name>` once a file has verified. The finished folder
//!   is renamed into place in one step, so a model is either fully installed
//!   or absent.

use std::collections::HashMap;
#[cfg(unix)]
use std::fs::Permissions;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aftersight_core::{Clock, CoreError};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::error::ModelError;
use crate::event::{ModelEvent, ModelPhase, ProgressSink};
use crate::id::ModelId;
use crate::manifest::{Manifest, ModelEntry, ModelFile, ModelKind};
use crate::transport::{BrokerTransport, Transport};

/// Free space a download must leave beyond the model's own size: 2 GB.
pub const DISK_MARGIN_BYTES: u64 = 2_000_000_000;
/// How long a cached verification is trusted before the next full hash.
pub const FULL_RECHECK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

const PARTIAL_DIR: &str = ".partial";
const PROGRESS_STEP_BYTES: u64 = 8 * 1024 * 1024;
const HASH_BUFFER: usize = 1024 * 1024;
const MAGIC_LEN: usize = 16;

/// Why an install was started. Installing is never automatic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallReason {
    /// The user asked, in the app or the CLI.
    UserAction,
    /// The user turned audio on and accepted the consent notice. Only the VAD
    /// model may be installed this way.
    AudioConsent,
}

/// A model file path that matched its pinned SHA-256 when it was opened.
///
/// It can only be made inside this crate, by [`ModelStore::open`] or
/// [`ModelStore::download`]. VAD, speech-to-text, diarization, and embedding
/// loaders accept this type and nothing else, so a loader cannot be handed an
/// unverified path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct VerifiedModelPath {
    id: ModelId,
    kind: ModelKind,
    dir: PathBuf,
    files: Vec<(String, PathBuf)>,
}

impl VerifiedModelPath {
    /// The model id.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }
    /// What the model is for.
    #[must_use]
    pub fn kind(&self) -> ModelKind {
        self.kind
    }
    /// The model's folder.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    /// The main weights file.
    #[must_use]
    pub fn primary(&self) -> &Path {
        &self.files[0].1
    }
    /// A companion file by its manifest name, such as `tokenizer.json`.
    #[must_use]
    pub fn file(&self, name: &str) -> Option<&Path> {
        self.files.iter().find(|(file, _)| file == name).map(|(_, path)| path.as_path())
    }
}

/// What [`ModelStore::download`] installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledModel {
    /// The verified files.
    pub path: VerifiedModelPath,
    /// True when the model was already installed and verified.
    pub already_installed: bool,
}

/// Returns the free bytes on the volume holding a path.
pub type DiskProbe = Arc<dyn Fn(&Path) -> Result<u64, CoreError> + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    ino: u64,
    dev: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

struct Verified {
    stamps: Vec<FileStamp>,
    at_ms: i64,
}

/// The verified model store. It never installs anything on its own.
pub struct ModelStore {
    root: PathBuf,
    manifest: Arc<Manifest>,
    transport: Arc<dyn Transport>,
    clock: Arc<dyn Clock>,
    disk: DiskProbe,
    cache: Mutex<HashMap<ModelId, Verified>>,
    full_checks: AtomicU64,
}

impl std::fmt::Debug for ModelStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ModelStore")
    }
}

impl ModelStore {
    /// A store under `<data_dir>/models` that downloads through the egress
    /// broker ([`BrokerTransport`]).
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn new(
        data_dir: &Path,
        manifest: Manifest,
        clock: Arc<dyn Clock>,
        broker: Arc<aftersight_egress::EgressBroker>,
    ) -> Result<Self, ModelError> {
        let transport = Arc::new(BrokerTransport::new(broker));
        Self::with_transport(data_dir, manifest, clock, transport)
    }

    /// A store that opens, verifies and removes installed models but refuses
    /// every download. For tools and examples that never install (they work
    /// with the network denied).
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn without_network(
        data_dir: &Path,
        manifest: Manifest,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelError> {
        Self::with_transport(data_dir, manifest, clock, Arc::new(crate::transport::NoNetwork))
    }

    /// A store with another transport. Used by tests.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn with_transport(
        data_dir: &Path,
        manifest: Manifest,
        clock: Arc<dyn Clock>,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, ModelError> {
        let root = data_dir.join("models");
        aftersight_fs::ensure_private_dir(&root).map_err(|err| ModelError::core(&err))?;
        Ok(Self {
            root,
            manifest: Arc::new(manifest),
            transport,
            clock,
            disk: Arc::new(aftersight_fs::disk_free_bytes),
            cache: Mutex::new(HashMap::new()),
            full_checks: AtomicU64::new(0),
        })
    }

    /// Replaces the free-space check. Used by tests.
    #[must_use]
    pub fn with_disk_probe(mut self, probe: DiskProbe) -> Self {
        self.disk = probe;
        self
    }

    /// The signed manifest this store installs from.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn entry(&self, id: &ModelId) -> Result<&ModelEntry, ModelError> {
        self.manifest.get(id).ok_or(ModelError::NotInManifest)
    }

    fn installed_dir(&self, entry: &ModelEntry) -> PathBuf {
        self.root.join(entry.id().as_str()).join(entry.version())
    }

    fn partial_dir(&self, entry: &ModelEntry) -> PathBuf {
        let mut name = entry.id().as_str().to_owned();
        name.push('@');
        name.push_str(entry.version());
        self.root.join(PARTIAL_DIR).join(name)
    }

    /// True when the manifest version of `id` has an installed folder. This
    /// does not verify it; [`ModelStore::open`] does.
    #[must_use]
    pub fn is_installed(&self, id: &ModelId) -> bool {
        self.entry(id).is_ok_and(|entry| is_real_dir(&self.installed_dir(entry)))
    }

    /// Downloads, verifies, and installs `id`.
    ///
    /// Refuses a licence off the allowlist, a consent install of anything but
    /// VAD, and a volume without the model's size plus 2 GB free. A partial
    /// download resumes with a Range request; the whole file is hashed at the
    /// end either way. Cancelling keeps the partial data for the next attempt.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub async fn download(
        &self,
        id: &ModelId,
        reason: InstallReason,
        progress: &dyn ProgressSink,
        cancel: &CancellationToken,
    ) -> Result<InstalledModel, ModelError> {
        let entry = self.entry(id)?;
        if !entry.licence_allowed() {
            return Err(ModelError::Licence);
        }
        if reason == InstallReason::AudioConsent && entry.kind() != ModelKind::Vad {
            return Err(ModelError::NotAllowed("only the VAD model installs with audio consent"));
        }
        if is_real_dir(&self.installed_dir(entry)) {
            match self.open(id) {
                Ok(path) => return Ok(InstalledModel { path, already_installed: true }),
                // A damaged install is replaced, never loaded.
                Err(ModelError::Integrity(_) | ModelError::Io(_)) => {
                    self.remove_installed(entry)?;
                }
                Err(other) => return Err(other),
            }
        }
        let tag = entry.id().tag();
        let total = entry.total_bytes();
        let emit = |phase, done| {
            progress.emit(ModelEvent { model: tag, phase, done_bytes: done, total_bytes: total });
        };
        let result = self.install(entry, &emit, cancel).await;
        match &result {
            Ok(_) => emit(ModelPhase::Installed, total),
            Err(ModelError::Cancelled) => emit(ModelPhase::Cancelled, 0),
            Err(_) => emit(ModelPhase::Failed, 0),
        }
        result.map(|path| InstalledModel { path, already_installed: false })
    }

    async fn install(
        &self,
        entry: &ModelEntry,
        emit: &(dyn Fn(ModelPhase, u64) + Sync),
        cancel: &CancellationToken,
    ) -> Result<VerifiedModelPath, ModelError> {
        let partial = self.partial_dir(entry);
        aftersight_fs::ensure_private_dir(&partial).map_err(|err| ModelError::core(&err))?;
        let have = on_disk_bytes(&partial, entry);
        let needed = entry.total_bytes().saturating_sub(have);
        let free = (self.disk)(&self.root).map_err(|err| ModelError::core(&err))?;
        if free < needed.saturating_add(DISK_MARGIN_BYTES) {
            return Err(ModelError::DiskSpace);
        }
        emit(ModelPhase::Started, have);
        let mut done_before = 0_u64;
        for file in entry.files() {
            let finished = partial.join(file.name());
            if is_regular_file(&finished) {
                emit(ModelPhase::Verifying, done_before);
                if verify_file(&finished, file).is_err() {
                    remove_file_if_present(&finished)?;
                }
            }
            if !is_regular_file(&finished) {
                let part = partial.join(part_name(file.name()));
                self.fetch_file(file, &part, done_before, emit, cancel).await?;
                emit(ModelPhase::Verifying, done_before.saturating_add(file.size_bytes()));
                if let Err(err) = verify_file(&part, file) {
                    // A bad full file never resumes: start that file over next time.
                    remove_file_if_present(&part)?;
                    return Err(err);
                }
                fs::rename(&part, &finished).map_err(|err| ModelError::io(&err))?;
            }
            set_read_only_file(&finished)?;
            done_before = done_before.saturating_add(file.size_bytes());
        }
        self.publish(entry, &partial)
    }

    async fn fetch_file(
        &self,
        file: &ModelFile,
        part: &Path,
        done_before: u64,
        emit: &(dyn Fn(ModelPhase, u64) + Sync),
        cancel: &CancellationToken,
    ) -> Result<(), ModelError> {
        refuse_symlink(part)?;
        let mut offset = match fs::metadata(part) {
            Ok(meta) if meta.len() <= file.size_bytes() => meta.len(),
            Ok(_) => {
                remove_file_if_present(part)?;
                0
            }
            Err(_) => 0,
        };
        if offset == file.size_bytes() {
            return Ok(());
        }
        let response = tokio::select! {
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            response = self.transport.fetch(file.url(), offset) => response?,
        };
        if !response.partial {
            // The server ignored the range: start the file over.
            offset = 0;
        }
        // Content-Range's total (206) and Content-Length (200) are both the full size.
        if response.total_bytes.is_some_and(|total| total != file.size_bytes()) {
            return Err(ModelError::Integrity("the model host reports a different size"));
        }
        let mut out = open_part(part, offset == 0)?;
        let mut body = response.body;
        let mut written = offset;
        let mut next_report = offset.saturating_add(PROGRESS_STEP_BYTES);
        loop {
            let chunk = tokio::select! {
                () = cancel.cancelled() => {
                    out.sync_all().map_err(|err| ModelError::io(&err))?;
                    return Err(ModelError::Cancelled);
                }
                chunk = body.next_chunk() => chunk,
            };
            let chunk = match chunk {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(err) => {
                    // Keep what arrived for a resume.
                    let _ = out.sync_all();
                    return Err(err);
                }
            };
            let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            written = written.saturating_add(len);
            if written > file.size_bytes() {
                drop(out);
                remove_file_if_present(part)?;
                return Err(ModelError::Integrity("the download is larger than the manifest says"));
            }
            out.write_all(&chunk).map_err(|err| ModelError::io(&err))?;
            if written >= next_report {
                emit(ModelPhase::Downloading, done_before.saturating_add(written));
                next_report = written.saturating_add(PROGRESS_STEP_BYTES);
            }
        }
        out.sync_all().map_err(|err| ModelError::io(&err))?;
        if written != file.size_bytes() {
            return Err(ModelError::Network("the download ended early"));
        }
        emit(ModelPhase::Downloading, done_before.saturating_add(written));
        Ok(())
    }

    /// Moves a fully verified partial folder into place, then locks its modes.
    fn publish(&self, entry: &ModelEntry, partial: &Path) -> Result<VerifiedModelPath, ModelError> {
        let model_dir = self.root.join(entry.id().as_str());
        aftersight_fs::ensure_private_dir(&model_dir).map_err(|err| ModelError::core(&err))?;
        let dest = self.installed_dir(entry);
        if fs::symlink_metadata(&dest).is_ok() {
            self.remove_installed(entry)?;
        }
        fs::rename(partial, &dest).map_err(|err| ModelError::io(&err))?;
        set_read_only_dir(&dest)?;
        sync_dir(&model_dir);
        let path = verified_path(entry, &dest);
        let stamps = stamps(&path)?;
        self.remember(entry.id(), stamps);
        Ok(path)
    }

    /// Returns the verified files of an installed model.
    ///
    /// Each file's SHA-256 is checked unless the same files (by device, inode,
    /// size, mtime, and ctime) passed a full check within the last 7 days.
    /// A full check hashes every byte; call this from a blocking task.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn open(&self, id: &ModelId) -> Result<VerifiedModelPath, ModelError> {
        let entry = self.entry(id)?;
        let dir = self.installed_dir(entry);
        if !is_real_dir(&dir) {
            return Err(ModelError::NotInstalled);
        }
        let path = verified_path(entry, &dir);
        let current = stamps(&path)?;
        let now = self.clock.now_ms();
        if self.cached(id, &current, now) {
            return Ok(path);
        }
        self.full_checks.fetch_add(1, Ordering::Relaxed);
        for (file, (_, location)) in entry.files().iter().zip(&path.files) {
            if let Err(err) = verify_file(location, file) {
                self.forget(id);
                return Err(err);
            }
        }
        // Stamp after hashing, so a change during the hash forces a new one.
        let after = stamps(&path)?;
        if after != current {
            self.forget(id);
            return Err(ModelError::Integrity("a model file changed while it was verified"));
        }
        self.remember(id, after);
        Ok(path)
    }

    /// Deletes every installed version of `id` and any partial download.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn remove(&self, id: &ModelId) -> Result<(), ModelError> {
        let entry = self.entry(id)?;
        self.forget(id);
        let model_dir = self.root.join(entry.id().as_str());
        remove_tree(&model_dir)?;
        remove_tree(&self.partial_dir(entry))
    }

    fn remove_installed(&self, entry: &ModelEntry) -> Result<(), ModelError> {
        self.forget(entry.id());
        remove_tree(&self.installed_dir(entry))
    }

    /// Fully verifies every installed model, ignoring the cache.
    pub fn verify_all(&self) -> Vec<(ModelId, Result<(), ModelError>)> {
        let mut out = Vec::new();
        for entry in self.manifest.entries() {
            if !is_real_dir(&self.installed_dir(entry)) {
                continue;
            }
            self.forget(entry.id());
            out.push((entry.id().clone(), self.open(entry.id()).map(|_| ())));
        }
        out
    }

    /// Full hash checks [`ModelStore::open`] has run.
    #[cfg(test)]
    pub(crate) fn full_checks(&self) -> u64 {
        self.full_checks.load(Ordering::Relaxed)
    }

    fn cached(&self, id: &ModelId, current: &[FileStamp], now: i64) -> bool {
        let Ok(cache) = self.cache.lock() else {
            return false;
        };
        cache.get(id).is_some_and(|seen| {
            seen.stamps == current
                && now.saturating_sub(seen.at_ms) < FULL_RECHECK_MS
                && now >= seen.at_ms
        })
    }

    fn remember(&self, id: &ModelId, stamps: Vec<FileStamp>) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(id.clone(), Verified { stamps, at_ms: self.clock.now_ms() });
        }
    }

    fn forget(&self, id: &ModelId) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.remove(id);
        }
    }
}

fn verified_path(entry: &ModelEntry, dir: &Path) -> VerifiedModelPath {
    VerifiedModelPath {
        id: entry.id().clone(),
        kind: entry.kind(),
        dir: dir.to_path_buf(),
        files: entry
            .files()
            .iter()
            .map(|file| (file.name().to_owned(), dir.join(file.name())))
            .collect(),
    }
}

fn stamps(path: &VerifiedModelPath) -> Result<Vec<FileStamp>, ModelError> {
    path.files
        .iter()
        .map(|(_, location)| {
            let meta = fs::symlink_metadata(location).map_err(|err| ModelError::io(&err))?;
            if !meta.file_type().is_file() {
                return Err(ModelError::Integrity("a model file is not a regular file"));
            }
            Ok(file_stamp(&meta))
        })
        .collect()
}

/// Checks size, SHA-256, and format of one file.
fn verify_file(path: &Path, file: &ModelFile) -> Result<(), ModelError> {
    let mut handle: File =
        aftersight_fs::secure_open_read(path).map_err(|err| ModelError::core(&err))?;
    let meta = handle.metadata().map_err(|err| ModelError::io(&err))?;
    if !meta.file_type().is_file() || meta.len() != file.size_bytes() {
        return Err(ModelError::Integrity("model file size does not match the manifest"));
    }
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; HASH_BUFFER];
    let mut head = Vec::with_capacity(MAGIC_LEN);
    let mut total = 0_u64;
    loop {
        let read = handle.read(&mut buffer).map_err(|err| ModelError::io(&err))?;
        if read == 0 {
            break;
        }
        if head.len() < MAGIC_LEN {
            let take = (MAGIC_LEN - head.len()).min(read);
            head.extend_from_slice(&buffer[..take]);
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
    if total != file.size_bytes() {
        return Err(ModelError::Integrity("model file size does not match the manifest"));
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if !constant_time_eq(&digest, file.sha256()) {
        return Err(ModelError::Integrity("model file hash does not match the manifest"));
    }
    file.format().check_magic(&head)
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn part_name(name: &str) -> String {
    let mut part = name.to_owned();
    part.push_str(".part");
    part
}

/// Bytes already on disk for this entry, finished or partial.
fn on_disk_bytes(partial: &Path, entry: &ModelEntry) -> u64 {
    entry
        .files()
        .iter()
        .map(|file| {
            let len = |path: PathBuf| {
                fs::symlink_metadata(path).ok().filter(fs::Metadata::is_file).map(|m| m.len())
            };
            len(partial.join(file.name()))
                .or_else(|| len(partial.join(part_name(file.name()))))
                .unwrap_or(0)
                .min(file.size_bytes())
        })
        .sum()
}

fn open_part(path: &Path, truncate: bool) -> Result<File, ModelError> {
    refuse_symlink(path)?;
    let mut options = OpenOptions::new();
    private_no_follow(&mut options);
    options.create(true);
    if truncate {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    options.open(path).map_err(|err| ModelError::io(&err))
}

/// macOS `O_NOFOLLOW`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const O_NOFOLLOW: i32 = 0x100;
/// Linux `O_NOFOLLOW`.
#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0x20000;
/// Windows `FILE_FLAG_OPEN_REPARSE_POINT`: a link opens as itself.
#[cfg(windows)]
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Mode `0600` (Windows: inherited from the private folder) and no symlink
/// following at open.
fn private_no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(OPEN_REPARSE_POINT);
    }
}

/// Mode `0444` (Windows: the read-only attribute).
fn set_read_only_file(path: &Path) -> Result<(), ModelError> {
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        Permissions::from_mode(0o444)
    };
    #[cfg(windows)]
    let permissions = {
        let mut permissions =
            fs::symlink_metadata(path).map_err(|err| ModelError::io(&err))?.permissions();
        permissions.set_readonly(true);
        permissions
    };
    fs::set_permissions(path, permissions).map_err(|err| ModelError::io(&err))
}

/// Mode `0500`. Windows ignores a folder's read-only attribute, so the
/// folder keeps the private data folder's access list instead.
fn set_read_only_dir(path: &Path) -> Result<(), ModelError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, Permissions::from_mode(0o500)).map_err(|err| ModelError::io(&err))
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
}

/// Makes a file or folder writable again before removal.
fn make_writable(path: &Path, meta: &fs::Metadata) -> Result<(), ModelError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A `0444` file in a writable folder can be removed as it is.
        if !meta.file_type().is_dir() {
            return Ok(());
        }
        fs::set_permissions(path, Permissions::from_mode(0o700)).map_err(|err| ModelError::io(&err))
    }
    #[cfg(windows)]
    {
        let mut permissions = meta.permissions();
        if !permissions.readonly() {
            return Ok(());
        }
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions).map_err(|err| ModelError::io(&err))
    }
}

/// Identity and change times of one installed file. Windows has no stable
/// file index in std, so the stamp is size plus write and creation times;
/// the full hash still runs every [`FULL_RECHECK_MS`].
fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileStamp {
            ino: meta.ino(),
            dev: meta.dev(),
            size: meta.len(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        FileStamp {
            ino: 0,
            dev: 0,
            size: meta.len(),
            mtime_ns: i128::from(meta.last_write_time()) * 100,
            ctime_ns: i128::from(meta.creation_time()) * 100,
        }
    }
}

fn refuse_symlink(path: &Path) -> Result<(), ModelError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(ModelError::Io("a model path is a symlink"))
        }
        _ => Ok(()),
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn remove_file_if_present(path: &Path) -> Result<(), ModelError> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(ModelError::io(&err)),
        _ => Ok(()),
    }
}

/// Removes a tree whose folders may be `0500`. Symlinks are removed, not followed.
fn remove_tree(path: &Path) -> Result<(), ModelError> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !meta.file_type().is_dir() {
        if !meta.file_type().is_symlink() {
            make_writable(path, &meta)?;
        }
        return fs::remove_file(path).map_err(|err| ModelError::io(&err));
    }
    make_writable(path, &meta)?;
    for child in fs::read_dir(path).map_err(|err| ModelError::io(&err))? {
        let child = child.map_err(|err| ModelError::io(&err))?;
        remove_tree(&child.path())?;
    }
    fs::remove_dir(path).map_err(|err| ModelError::io(&err))
}

fn sync_dir(path: &Path) {
    if let Ok(dir) = File::open(path) {
        let _ = dir.sync_all();
    }
}
