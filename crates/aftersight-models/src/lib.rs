//! Signed model manifest, verified downloads, and verified model files.
//!
//! # Purpose
//!
//! Every Phase 1 model (VAD, speech to text, diarization, text embedding)
//! passes through this crate before a loader sees it. It holds the signed
//! allowlist of models, downloads a model when the user asks, and hands out
//! [`VerifiedModelPath`], the only type the loaders accept. See
//! `docs/adr/0025-model-supply-chain.md`.
//!
//! # Invariants
//!
//! - The manifest is parsed only after its Ed25519 signature verifies with the
//!   public key compiled into the binary (`models/manifest.pub`).
//! - A download goes only to a URL in the signed manifest, through the egress
//!   broker (`aftersight-egress`, purpose `ModelDownload`): HTTPS with rustls
//!   (TLS 1.2+), no proxy unless the settings name one, redirects only to the
//!   publishers' own hosts ([`MANIFEST_HOSTS`], [`REDIRECT_HOSTS`]), and a
//!   ledger record per request.
//! - A file is installed only after its size and full SHA-256 match, into
//!   `models/<id>/<version>/` with files `0444` and the folder `0500`.
//! - [`ModelStore::open`] re-hashes unless the same file passed within 7 days.
//! - Licences outside [`ALLOWED_LICENCES`] refuse install. CC-BY-4.0 models are
//!   listed by [`Manifest::attributions`] for the About screen.
//! - Executable formats (pickle, torch checkpoints) are refused by name and content.
//!
//! # Must never
//!
//! - Download at daemon startup or on its own. Installing is a user action,
//!   except the VAD model, which installs when the user accepts audio consent.
//! - Load a model whose bytes do not match the manifest.
//! - Read captured frames, audio, or text, or open the credential store.
//! - Put a URL, path, or file content in an error or a progress event.
//!
//! This crate has no network code of its own: it reaches the network only
//! through `aftersight-egress`.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

#[cfg(all(not(debug_assertions), any(feature = "test-manifest-key", feature = "test-https")))]
compile_error!("a release build cannot include the model test key or the test HTTPS host");

mod error;
mod event;
mod format;
mod id;
mod licence;
mod manifest;
#[cfg(feature = "onnx")]
mod onnx;
mod policy;
mod sig;
mod store;
mod transport;

pub use error::ModelError;
pub use event::ModelTag;
pub use event::{ModelEvent, ModelPhase, NoProgress, ProgressSink};
pub use format::FileFormat;
pub use id::{ModelId, MAX_MODEL_ID_LEN};
pub use licence::{licence_allowed, requires_attribution, ALLOWED_LICENCES};
pub use manifest::{
    bundled_manifest_bytes, Manifest, ModelEntry, ModelFile, ModelKind, MANIFEST_SCHEMA,
    MAX_FILE_BYTES,
};
#[cfg(feature = "onnx")]
pub use onnx::{gpu_providers, gpu_then_cpu, has_cuda, has_directml, onnx_environment};
pub use policy::{
    manifest_url_allowed, redirect_allowed, MANIFEST_HOSTS, MAX_REDIRECTS, REDIRECT_HOSTS,
    REDIRECT_HOST_SUFFIXES,
};
pub use sig::ManifestKey;
pub use store::{
    DiskProbe, InstallReason, InstalledModel, ModelStore, VerifiedModelPath, DISK_MARGIN_BYTES,
    FULL_RECHECK_MS,
};
pub use tokio_util::sync::CancellationToken;
pub use transport::{BoxFuture, BrokerTransport, FetchBody, FetchResponse, Transport};

#[cfg(test)]
mod tests;
