//! The signed model manifest. It is parsed only after its signature verifies.

use std::collections::HashSet;

use reqwest::Url;
use serde::Deserialize;

use crate::error::ModelError;
use crate::format::FileFormat;
use crate::id::{valid_file_name, valid_version, ModelId};
use crate::licence::{licence_allowed, requires_attribution, spdx_shaped};
use crate::policy::{last_segment, manifest_url_allowed};
use crate::sig::{decode_hex, encode_hex, ManifestKey};

/// The manifest committed with this build.
const BUNDLED_MANIFEST: &[u8] = include_bytes!("../../../models/manifest.json");
/// Its detached signature.
const BUNDLED_SIGNATURE: &[u8] = include_bytes!("../../../models/manifest.json.sig");

/// Manifest format this build reads.
pub const MANIFEST_SCHEMA: u32 = 1;
/// Largest model file the manifest may list: 8 GiB.
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_MODELS: usize = 64;
const MAX_FILES: usize = 16;
const MAX_NOTES: usize = 2_000;
const MAX_RAM_MB: u32 = 262_144;

/// What a model is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    /// Voice activity detection.
    Vad,
    /// Speech to text.
    Stt,
    /// Speaker segmentation, for diarization.
    DiarizeSeg,
    /// Speaker embedding, for diarization.
    SpeakerEmbed,
    /// Text embedding, for semantic search.
    TextEmbed,
    /// Search result reranker.
    Reranker,
    /// OCR language data (Tesseract `traineddata`, Linux).
    Ocr,
}

impl ModelKind {
    /// Lowercase name, as in the manifest.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vad => "vad",
            Self::Stt => "stt",
            Self::DiarizeSeg => "diarize_seg",
            Self::SpeakerEmbed => "speaker_embed",
            Self::TextEmbed => "text_embed",
            Self::Reranker => "reranker",
            Self::Ocr => "ocr",
        }
    }
}

/// One file of a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    name: String,
    url: Url,
    sha256: [u8; 32],
    size_bytes: u64,
    format: FileFormat,
}

impl ModelFile {
    /// File name inside the model's folder.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Upstream HTTPS URL.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }
    /// Pinned SHA-256.
    #[must_use]
    pub fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }
    /// Pinned SHA-256 as lowercase hex.
    #[must_use]
    pub fn sha256_hex(&self) -> String {
        encode_hex(&self.sha256)
    }
    /// Exact size in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }
    /// How the file is read.
    #[must_use]
    pub fn format(&self) -> FileFormat {
        self.format
    }
}

/// One allowed model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    id: ModelId,
    kind: ModelKind,
    version: String,
    licence: String,
    min_ram_mb: u32,
    notes: String,
    optional: bool,
    files: Vec<ModelFile>,
}

impl ModelEntry {
    /// Manifest id.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }
    /// What the model is for.
    #[must_use]
    pub fn kind(&self) -> ModelKind {
        self.kind
    }
    /// Pinned upstream version (a release tag or a commit).
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }
    /// SPDX licence id.
    #[must_use]
    pub fn licence(&self) -> &str {
        &self.licence
    }
    /// True when the licence is on the allowlist, so the model may be installed.
    #[must_use]
    pub fn licence_allowed(&self) -> bool {
        licence_allowed(&self.licence)
    }
    /// True when the About screen must credit this model.
    #[must_use]
    pub fn requires_attribution(&self) -> bool {
        requires_attribution(&self.licence)
    }
    /// Memory the model needs to run, in MiB (an estimate).
    #[must_use]
    pub fn min_ram_mb(&self) -> u32 {
        self.min_ram_mb
    }
    /// Human notes: provenance, attribution text, caveats.
    #[must_use]
    pub fn notes(&self) -> &str {
        &self.notes
    }
    /// True for models no feature needs by default.
    #[must_use]
    pub fn optional(&self) -> bool {
        self.optional
    }
    /// The main weights file.
    #[must_use]
    pub fn primary(&self) -> &ModelFile {
        &self.files[0]
    }
    /// The main file followed by any companion files (tokenizers, decoders).
    #[must_use]
    pub fn files(&self) -> &[ModelFile] {
        &self.files
    }
    /// Bytes across every file.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(ModelFile::size_bytes).sum()
    }
}

/// A manifest whose signature verified and whose entries passed every rule.
#[derive(Debug, Clone)]
pub struct Manifest {
    entries: Vec<ModelEntry>,
}

impl Manifest {
    /// The manifest committed with this build, verified with the compiled key.
    ///
    /// Fails with [`ModelError::Signature`] until a maintainer has generated
    /// the manifest key and signed the manifest.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn bundled() -> Result<Self, ModelError> {
        Self::verify(BUNDLED_MANIFEST, BUNDLED_SIGNATURE, &ManifestKey::compiled()?)
    }

    /// Verifies `signature` over `json`, then parses and checks it.
    ///
    /// Nothing in `json` is parsed before the signature verifies.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn verify(json: &[u8], signature: &[u8], key: &ManifestKey) -> Result<Self, ModelError> {
        key.verify(json, signature)?;
        let raw: RawManifest = serde_json::from_slice(json)
            .map_err(|_| ModelError::Manifest("manifest JSON does not match the schema"))?;
        Self::from_raw(raw)
    }

    /// Every entry, in manifest order.
    #[must_use]
    pub fn entries(&self) -> &[ModelEntry] {
        &self.entries
    }

    /// The entry for `id`.
    #[must_use]
    pub fn get(&self, id: &ModelId) -> Option<&ModelEntry> {
        self.entries.iter().find(|entry| entry.id == *id)
    }

    /// Entries the About screen must credit, with their licence.
    #[must_use]
    pub fn attributions(&self) -> Vec<&ModelEntry> {
        self.entries.iter().filter(|entry| entry.requires_attribution()).collect()
    }

    fn from_raw(raw: RawManifest) -> Result<Self, ModelError> {
        if raw.schema != MANIFEST_SCHEMA {
            return Err(ModelError::Manifest("manifest schema is not supported"));
        }
        if raw.models.is_empty() || raw.models.len() > MAX_MODELS {
            return Err(ModelError::Manifest("manifest must list 1 to 64 models"));
        }
        let mut ids = HashSet::new();
        let mut entries = Vec::with_capacity(raw.models.len());
        for model in raw.models {
            if !ids.insert(model.id.clone()) {
                return Err(ModelError::Manifest("a model id appears twice"));
            }
            entries.push(entry(model)?);
        }
        Ok(Self { entries })
    }
}

fn entry(raw: RawEntry) -> Result<ModelEntry, ModelError> {
    if !valid_version(&raw.version) {
        return Err(ModelError::Manifest("model version is not a safe folder name"));
    }
    if !spdx_shaped(&raw.licence) {
        return Err(ModelError::Manifest("licence must be one SPDX id"));
    }
    if raw.min_ram_mb == 0 || raw.min_ram_mb > MAX_RAM_MB {
        return Err(ModelError::Manifest("min_ram_mb is out of range"));
    }
    if raw.notes.chars().count() > MAX_NOTES || raw.notes.chars().any(char::is_control) {
        return Err(ModelError::Manifest("notes are too long or contain control characters"));
    }
    if raw.files.len() + 1 > MAX_FILES {
        return Err(ModelError::Manifest("a model may have at most 16 files"));
    }
    let primary_name = Url::parse(&raw.url)
        .ok()
        .as_ref()
        .and_then(last_segment)
        .map(str::to_owned)
        .ok_or(ModelError::Manifest("model url has no file name"))?;
    let primary = RawFile {
        name: primary_name,
        url: raw.url,
        sha256: raw.sha256,
        size_bytes: raw.size_bytes,
    };
    let mut names = HashSet::new();
    let mut files = Vec::with_capacity(raw.files.len() + 1);
    for raw_file in std::iter::once(primary).chain(raw.files) {
        if !names.insert(raw_file.name.clone()) {
            return Err(ModelError::Manifest("a file name appears twice in one model"));
        }
        files.push(file(raw_file, raw.kind)?);
    }
    if !files[0].format.is_weights() {
        return Err(ModelError::Manifest("a model's main file must be weights"));
    }
    if files[0].format == FileFormat::Ggml && raw.kind != ModelKind::Stt {
        return Err(ModelError::Manifest("ggml weights are allowed only for speech to text"));
    }
    if (raw.kind == ModelKind::Ocr) != (files[0].format == FileFormat::Traineddata) {
        return Err(ModelError::Manifest(
            "OCR models are Tesseract traineddata, and only they are",
        ));
    }
    Ok(ModelEntry {
        id: raw.id,
        kind: raw.kind,
        version: raw.version,
        licence: raw.licence,
        min_ram_mb: raw.min_ram_mb,
        notes: raw.notes,
        optional: raw.optional,
        files,
    })
}

fn file(raw: RawFile, kind: ModelKind) -> Result<ModelFile, ModelError> {
    if !valid_file_name(&raw.name) {
        return Err(ModelError::Manifest("file name is not a safe file name"));
    }
    let url = Url::parse(&raw.url).map_err(|_| ModelError::Manifest("model url does not parse"))?;
    if !manifest_url_allowed(&url) {
        return Err(ModelError::Manifest("model url is not HTTPS on an allowed publisher host"));
    }
    if last_segment(&url) != Some(raw.name.as_str()) {
        return Err(ModelError::Manifest("model url must end with the file name"));
    }
    let sha256 = decode_hex::<32>(&raw.sha256)
        .ok_or(ModelError::Manifest("sha256 must be 64 lowercase hex characters"))?;
    if raw.size_bytes == 0 || raw.size_bytes > MAX_FILE_BYTES {
        return Err(ModelError::Manifest("size_bytes is out of range"));
    }
    let format = FileFormat::for_name(&raw.name, kind)?;
    Ok(ModelFile { name: raw.name, url, sha256, size_bytes: raw.size_bytes, format })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema: u32,
    models: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    id: ModelId,
    kind: ModelKind,
    version: String,
    url: String,
    sha256: String,
    size_bytes: u64,
    licence: String,
    min_ram_mb: u32,
    notes: String,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    files: Vec<RawFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    name: String,
    url: String,
    sha256: String,
    size_bytes: u64,
}

/// The committed manifest bytes, for tests and `aftersight models verify`.
#[doc(hidden)]
#[must_use]
pub fn bundled_manifest_bytes() -> (&'static [u8], &'static [u8]) {
    (BUNDLED_MANIFEST, BUNDLED_SIGNATURE)
}

/// Parses the committed manifest without its signature, only to check its
/// contents in tests while the maintainer key is not yet set.
#[cfg(test)]
pub(crate) fn parse_unsigned_for_tests(json: &[u8]) -> Result<Manifest, ModelError> {
    let raw: RawManifest = serde_json::from_slice(json)
        .map_err(|_| ModelError::Manifest("manifest JSON does not match the schema"))?;
    Manifest::from_raw(raw)
}
