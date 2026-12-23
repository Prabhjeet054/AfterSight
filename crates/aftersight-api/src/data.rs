//! Storage usage and "Delete all data".
//!
//! `GET /v1/storage` reports how much the data folder holds against the
//! storage cap. `POST /v1/data/delete-all` crypto-shreds everything: the
//! daemon destroys the master key first, so every database page and every
//! sealed frame becomes unreadable even if removing the files then stops
//! partway, then removes the data and log folders and exits. launchd starts a
//! fresh daemon, which creates a new key and first-run settings with capture
//! off. The request must carry the exact phrase [`DELETE_ALL_PHRASE`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::{invalid, unavailable};
use crate::state::AppState;
use crate::write_routes::json_required;

/// The phrase `POST /v1/data/delete-all` requires, so no stray call can erase.
pub const DELETE_ALL_PHRASE: &str = "delete all data";

/// Most directory entries the usage walk visits before it stops counting.
const MAX_WALK_ENTRIES: usize = 2_000_000;

/// `GET /v1/storage`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// Bytes in regular files under the data folder: database, write-ahead
    /// log, sealed frames, and the credential store.
    pub used_bytes: u64,
    /// The part of `used_bytes` that is sealed frame images.
    pub media_bytes: u64,
    /// `retention.max_storage_gb` in bytes (a gigabyte is 10^9 bytes).
    pub cap_bytes: u64,
    /// Free bytes on the volume, when the system reports it.
    #[schema(required = true)]
    pub disk_free_bytes: Option<u64>,
    /// True when the walk stopped at its entry limit; `used_bytes` is then a floor.
    pub partial: bool,
}

/// `POST /v1/data/delete-all`.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteAllRequest {
    /// Must be exactly `delete all data`.
    #[schema(pattern = "^delete all data$")]
    pub confirm: String,
    /// Also delete downloaded models. They are not personal data, so they
    /// stay unless this is true.
    #[serde(default)]
    pub remove_models: bool,
}

/// What `POST /v1/data/delete-all` did before the daemon exits.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeletedAll {
    /// The master key is gone, so nothing captured can be decrypted again.
    pub key_destroyed: bool,
    /// The data and log folders were removed. False means some file stayed
    /// behind; it is unreadable ciphertext.
    pub files_removed: bool,
    /// The daemon exits after this answer; launchd starts it fresh.
    pub restarting: bool,
}

/// Why the erase did not start. Nothing was destroyed.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EraseError {
    /// The master key could not be destroyed.
    Key,
}

/// The daemon's erase. It must destroy the key before it removes any file,
/// and arrange to exit after the answer is sent.
pub trait DataEraser: Send + Sync {
    /// Destroys the master key, removes the files, and schedules the exit.
    /// Downloaded models are kept.
    fn erase(&self) -> Pin<Box<dyn Future<Output = Result<DeletedAll, EraseError>> + Send + '_>>;

    /// [`DataEraser::erase`]. `remove_models` also deletes `<data_dir>/models`.
    fn erase_options(
        &self,
        _remove_models: bool,
    ) -> Pin<Box<dyn Future<Output = Result<DeletedAll, EraseError>> + Send + '_>> {
        self.erase()
    }
}

/// Data folder usage against the storage cap.
#[utoipa::path(
    get,
    path = "/v1/storage",
    tag = "read",
    operation_id = "storage",
    responses(
        (status = 200, description = "Usage of the data folder and the cap.", body = Storage),
        (status = 503, description = "The data folder could not be measured."),
    ),
)]
pub async fn storage(state: AppState) -> Response {
    let media = state.media_dir.clone();
    let Some(data) = media.parent().map(Path::to_path_buf) else {
        return unavailable();
    };
    let cap_gb = state.settings.get().retention.max_storage_gb;
    let measured = tokio::task::spawn_blocking(move || measure(&data, &media)).await;
    match measured {
        Ok(mut storage) => {
            storage.cap_bytes = u64::from(cap_gb).saturating_mul(1_000_000_000);
            Json(storage).into_response()
        }
        Err(_) => unavailable(),
    }
}

/// Destroys the master key and every captured byte, then restarts the daemon.
#[utoipa::path(
    post,
    path = "/v1/data/delete-all",
    tag = "admin",
    operation_id = "deleteAllData",
    request_body = DeleteAllRequest,
    responses(
        (status = 200, description = "The key is destroyed. The daemon exits next and starts fresh with capture off.", body = DeletedAll),
        (status = 400, description = "The body is not `{\"confirm\": \"delete all data\"}`."),
        (status = 503, description = "The key could not be destroyed, or this daemon cannot erase. Nothing was deleted."),
    ),
)]
pub async fn delete_all(state: AppState, request: Request<Body>) -> Response {
    let caller = request.extensions().get::<crate::middleware::Caller>().map(|caller| caller.id);
    let body: DeleteAllRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.confirm != DELETE_ALL_PHRASE {
        return invalid("confirm must be exactly `delete all data`");
    }
    let Some(eraser) = state.eraser.clone() else {
        return unavailable();
    };
    // Recorded before anything is destroyed. If the row cannot be written,
    // nothing is erased, as for every audited call.
    let recorded = state
        .writer
        .append_chained_audit(state.clock.now_ms(), caller, "data.delete_all", None, "ok")
        .await;
    if recorded.is_err() {
        return unavailable();
    }
    match eraser.erase_options(body.remove_models).await {
        Ok(done) => Json(done).into_response(),
        Err(EraseError::Key) => unavailable(),
    }
}

/// Sums regular files under `data`, and separately under `media`. Symlinks
/// are not followed.
#[must_use]
pub fn measure(data: &Path, media: &Path) -> Storage {
    let (used_bytes, partial) = walk(data);
    let (media_bytes, _) = walk(media);
    Storage { used_bytes, media_bytes, cap_bytes: 0, disk_free_bytes: free_bytes(data), partial }
}

fn walk(root: &Path) -> (u64, bool) {
    let mut total = 0_u64;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut seen = 0_usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                return (total, true);
            }
            let Ok(meta) = entry.path().symlink_metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    (total, false)
}

fn free_bytes(path: &Path) -> Option<u64> {
    aftersight_fs::disk_free_bytes(path).ok()
}

#[cfg(test)]
mod tests {
    use super::measure;

    #[test]
    fn usage_counts_files_and_not_symlinks() {
        let temp = tempfile::tempdir().expect("temp");
        let data = temp.path().join("data");
        let media = data.join("media/7");
        std::fs::create_dir_all(&media).expect("dirs");
        std::fs::write(data.join("aftersight.db"), vec![0_u8; 1_000]).expect("db");
        std::fs::write(media.join("1.asm"), vec![0_u8; 300]).expect("frame");
        let outside = temp.path().join("outside");
        std::fs::write(&outside, vec![0_u8; 50_000]).expect("outside");
        // Windows refuses a symlink without Developer Mode: then the walk is
        // checked without one.
        let _ = aftersight_platform::testing::make_symlink(&outside, &data.join("link"));
        let storage = measure(&data, &data.join("media"));
        assert_eq!((storage.used_bytes, storage.media_bytes), (1_300, 300));
        assert!(!storage.partial);
        assert!(storage.disk_free_bytes.is_some());
    }
}
