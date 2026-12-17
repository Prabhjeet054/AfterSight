// Callers live in the macOS boot path, so Linux clippy sees this module unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! The API's model catalog, over the signed store. Paths stay in the store.

use std::collections::HashSet;
use std::sync::Arc;

use aftersight_api::{
    CatalogError, CatalogFuture, InstallTick, ModelCard, ModelCatalog, ModelErrorCode,
};
use aftersight_core::Clock;
use aftersight_db::{DbReader, DbWriter};
use aftersight_models::{
    CancellationToken, InstallReason, ModelError, ModelEvent, ModelId, ModelStore, ProgressSink,
};
use tokio::sync::mpsc;

use crate::models::{install_model, ModelInstallError};

/// Manifest, install, and delete for the API routes.
pub(crate) struct StoreCatalog {
    store: Arc<ModelStore>,
    reader: DbReader,
    writer: DbWriter,
    clock: Arc<dyn Clock>,
}

impl StoreCatalog {
    pub(crate) fn new(
        store: Arc<ModelStore>,
        reader: DbReader,
        writer: DbWriter,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self { store, reader, writer, clock }
    }
}

struct ChanSink(mpsc::UnboundedSender<InstallTick>);

impl ProgressSink for ChanSink {
    fn emit(&self, event: ModelEvent) {
        let _ = self.0.send(InstallTick {
            phase: event.phase.as_str(),
            done_bytes: event.done_bytes,
            total_bytes: event.total_bytes,
        });
    }
}

fn from_model(err: ModelError) -> CatalogError {
    let message = err.message();
    let code = match err {
        ModelError::Signature => ModelErrorCode::Signature,
        ModelError::Manifest(_) => ModelErrorCode::Manifest,
        ModelError::Integrity(_) => ModelErrorCode::Integrity,
        ModelError::Licence => ModelErrorCode::Licence,
        ModelError::Network(_) => ModelErrorCode::Network,
        ModelError::DiskSpace => ModelErrorCode::DiskSpace,
        ModelError::NotInManifest => ModelErrorCode::NotInManifest,
        ModelError::NotInstalled => ModelErrorCode::NotInstalled,
        ModelError::Cancelled => ModelErrorCode::Cancelled,
        ModelError::NotAllowed(_) => ModelErrorCode::NotAllowed,
        ModelError::Io(_) | _ => ModelErrorCode::Io,
    };
    CatalogError { code, message }
}

fn missing() -> CatalogError {
    CatalogError {
        code: ModelErrorCode::NotInManifest,
        message: "the model is not in the signed manifest",
    }
}

impl ModelCatalog for StoreCatalog {
    fn list(&self) -> CatalogFuture<'_, Result<Vec<ModelCard>, ()>> {
        let store = Arc::clone(&self.store);
        let reader = self.reader.clone();
        Box::pin(async move {
            let installed = reader.models_installed().await.map_err(|_| ())?;
            let ids: HashSet<String> = installed.into_iter().map(|row| row.model_id).collect();
            let models = store
                .manifest()
                .entries()
                .iter()
                .map(|entry| ModelCard {
                    id: entry.id().as_str().to_owned(),
                    kind: entry.kind().as_str().to_owned(),
                    version: entry.version().to_owned(),
                    licence: entry.licence().to_owned(),
                    licence_allowed: entry.licence_allowed(),
                    min_ram_mb: entry.min_ram_mb(),
                    size_bytes: entry.primary().size_bytes(),
                    installed: ids.contains(entry.id().as_str()),
                })
                .collect();
            Ok(models)
        })
    }

    fn install(
        &self,
        id: String,
        progress: mpsc::UnboundedSender<InstallTick>,
    ) -> CatalogFuture<'_, Result<(), CatalogError>> {
        let store = Arc::clone(&self.store);
        let writer = self.writer.clone();
        let clock = Arc::clone(&self.clock);
        Box::pin(async move {
            let id = ModelId::parse(&id).ok_or_else(missing)?;
            let sink = ChanSink(progress);
            let cancel = CancellationToken::new();
            install_model(
                &store,
                &writer,
                clock.as_ref(),
                &id,
                InstallReason::UserAction,
                &sink,
                &cancel,
            )
            .await
            .map(|_| ())
            .map_err(|err| match err {
                ModelInstallError::Model(err) => from_model(err),
                ModelInstallError::Record(_) => CatalogError {
                    code: ModelErrorCode::Io,
                    message: "the install record could not be written",
                },
            })
        })
    }

    fn remove(&self, id: String) -> CatalogFuture<'_, Result<(), CatalogError>> {
        let store = Arc::clone(&self.store);
        let writer = self.writer.clone();
        Box::pin(async move {
            let id = ModelId::parse(&id).ok_or_else(missing)?;
            let removing = id.clone();
            let removed = tokio::task::spawn_blocking(move || store.remove(&removing))
                .await
                .map_err(|_| CatalogError {
                    code: ModelErrorCode::Io,
                    message: "a models folder operation failed",
                })?;
            removed.map_err(from_model)?;
            writer.delete_model_installed(id.as_str()).await.map_err(|_| CatalogError {
                code: ModelErrorCode::Io,
                message: "the install record could not be written",
            })?;
            Ok(())
        })
    }

    fn verify(&self) -> CatalogFuture<'_, Result<Vec<aftersight_api::VerifiedModel>, ()>> {
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            let checked =
                tokio::task::spawn_blocking(move || store.verify_all()).await.map_err(|_| ())?;
            Ok(checked
                .into_iter()
                .map(|(id, result)| match result {
                    Ok(()) => aftersight_api::VerifiedModel {
                        id: id.as_str().to_owned(),
                        ok: true,
                        code: None,
                        message: "the files match the signed manifest".to_owned(),
                    },
                    Err(err) => {
                        let mapped = from_model(err);
                        aftersight_api::VerifiedModel {
                            id: id.as_str().to_owned(),
                            ok: false,
                            code: Some(mapped.code),
                            message: mapped.message.to_owned(),
                        }
                    }
                })
                .collect())
        })
    }
}
