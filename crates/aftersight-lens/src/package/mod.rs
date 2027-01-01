//! Lens packages, trust and the capability model (P2-16, ADR 0051).
//!
//! [`VerifiedPackage::open`] runs the checks every install and update begin
//! with, in order: the strict tar reader, the publisher's signature over
//! every entry (or the unsigned path, only with `lenses.allow_unsigned`),
//! the manifest under strict limits, the README, the component's size and
//! hash, and the icon's re-encoding. [`check_imports`] then matches the
//! component's imports to its declared capabilities. [`crate::LensManager`]
//! turns a verified package into an installed lens.

pub mod icon;
pub mod manifest;
pub mod revocation;
pub mod sign;
pub mod tar;

use sha2::{Digest, Sha256};

use crate::capability::Capability;
use crate::engine::{LensEngine, MAX_COMPONENT_BYTES};
use manifest::Manifest;
use sign::{PublisherKey, SIGNATURE_ENTRY};
use tar::Entry;

/// Largest `README.md`, bytes.
pub const README_MAX_BYTES: usize = 64 * 1024;

/// Why a package, update or revocation list was refused. Each is a stable
/// code ([`PackageError::code`]); none carries text from the package.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PackageError {
    /// Over a size limit.
    #[error("too large")]
    TooLarge,
    /// Not a ustar archive, or a broken one.
    #[error("not a lens package")]
    BadTar,
    /// A tar the package builder would not write (order, mtime, owner, mode, padding).
    #[error("package is not in canonical form")]
    NotCanonical,
    /// An entry name with a path (`../`, `/`, `\\`).
    #[error("package entry has a path")]
    PathTraversal,
    /// A symlink or hard link.
    #[error("package entry is a link")]
    Link,
    /// An entry that is not one of the package's files.
    #[error("unknown package entry")]
    UnknownEntry,
    /// The same entry twice.
    #[error("duplicate package entry")]
    Duplicate,
    /// A required entry is missing.
    #[error("package entry missing")]
    Missing(&'static str),
    /// The signature does not verify, or names another key than the manifest.
    #[error("signature does not verify")]
    Signature,
    /// Signed by a key the user has not trusted.
    #[error("publisher key is not trusted")]
    UntrustedPublisher,
    /// Unsigned, and `lenses.allow_unsigned` is off.
    #[error("unsigned lenses are not allowed")]
    UnsignedRefused,
    /// A publisher key that is not a valid Ed25519 key.
    #[error("not a valid publisher key")]
    BadKey,
    /// A manifest field is missing, unknown or out of bounds.
    #[error("manifest field is invalid")]
    Manifest(&'static str),
    /// The manifest needs a newer host.
    #[error("needs a newer Aftersight")]
    HostTooOld,
    /// Built against another WIT package version.
    #[error("unsupported WIT version")]
    WitVersion,
    /// The icon is not one small still PNG.
    #[error("icon is invalid")]
    Icon,
    /// The README is not UTF-8.
    #[error("README is invalid")]
    Readme,
    /// The component is not a valid lens component.
    #[error("component is invalid")]
    Component,
    /// The component imports an interface its capabilities do not cover.
    #[error("component imports exceed its capabilities")]
    ImportsExceedCapabilities,
    /// An `act:*` capability: reserved, always refused.
    #[error("reserved capability")]
    ReservedCapability,
    /// A capability this lens can never be granted (unsigned: egress, audio, people).
    #[error("capability cannot be granted")]
    NotGrantable,
    /// The consent does not match the plan (unknown or missing required capability).
    #[error("consent does not match")]
    ConsentMismatch,
    /// Already installed (use update).
    #[error("already installed")]
    AlreadyInstalled,
    /// Not installed.
    #[error("not installed")]
    NotInstalled,
    /// Installed but disabled by the user.
    #[error("disabled")]
    Disabled,
    /// An update with a version that is not newer.
    #[error("downgrade refused")]
    Downgrade,
    /// An update signed by another key, or signed vs unsigned.
    #[error("publisher changed")]
    PublisherChanged,
    /// The plan is out of date (the lens changed since it was made).
    #[error("plan is stale")]
    Stale,
    /// A revocation list that is malformed.
    #[error("revocation list is invalid")]
    Revocation,
    /// Encrypting, writing or reading a stored package failed.
    #[error("package storage failed")]
    Storage,
    /// The database refused or failed.
    #[error("database failed")]
    Db,
}

impl PackageError {
    /// A stable code for logs, the API and the UI.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::BadTar => "bad_tar",
            Self::NotCanonical => "not_canonical",
            Self::PathTraversal => "path_traversal",
            Self::Link => "link",
            Self::UnknownEntry => "unknown_entry",
            Self::Duplicate => "duplicate_entry",
            Self::Missing(_) => "missing_entry",
            Self::Signature => "signature",
            Self::UntrustedPublisher => "untrusted_publisher",
            Self::UnsignedRefused => "unsigned_refused",
            Self::BadKey => "bad_key",
            Self::Manifest(_) => "manifest",
            Self::HostTooOld => "host_too_old",
            Self::WitVersion => "wit_version",
            Self::Icon => "icon",
            Self::Readme => "readme",
            Self::Component => "component",
            Self::ImportsExceedCapabilities => "imports_exceed_capabilities",
            Self::ReservedCapability => "reserved_capability",
            Self::NotGrantable => "not_grantable",
            Self::ConsentMismatch => "consent_mismatch",
            Self::AlreadyInstalled => "already_installed",
            Self::NotInstalled => "not_installed",
            Self::Disabled => "disabled",
            Self::Downgrade => "downgrade",
            Self::PublisherChanged => "publisher_changed",
            Self::Stale => "stale",
            Self::Revocation => "revocation",
            Self::Storage => "storage",
            Self::Db => "db",
        }
    }
}

/// Who signed a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signer {
    /// The compiled-in first-party key.
    FirstParty {
        /// Its key id.
        key_id: String,
    },
    /// A publisher the user trusted.
    Trusted {
        /// Its key id.
        key_id: String,
        /// The name the user gave it.
        display_name: String,
    },
    /// Nobody: installed under `lenses.allow_unsigned`.
    Unsigned,
}

impl Signer {
    /// The publisher key id, `None` when unsigned.
    #[must_use]
    pub fn key_id(&self) -> Option<&str> {
        match self {
            Self::FirstParty { key_id } | Self::Trusted { key_id, .. } => Some(key_id),
            Self::Unsigned => None,
        }
    }

    /// Signed by a trusted key.
    #[must_use]
    pub const fn is_signed(&self) -> bool {
        !matches!(self, Self::Unsigned)
    }
}

/// A publisher key the installer may verify against.
#[derive(Clone, Debug)]
pub struct KnownPublisher {
    /// The key.
    pub key: PublisherKey,
    /// Built in or added by the user.
    pub builtin: bool,
    /// The name shown.
    pub display_name: String,
}

/// A package whose signature, manifest and files passed every check.
#[derive(Clone, Debug)]
pub struct VerifiedPackage {
    /// The manifest.
    pub manifest: Manifest,
    /// Who signed it.
    pub signer: Signer,
    /// `README.md`.
    pub readme: String,
    /// `component.wasm`.
    pub(crate) component: Vec<u8>,
    /// SHA-256 of `component.wasm`.
    pub wasm_sha256: [u8; 32],
    /// The re-encoded icon.
    pub icon: Option<Vec<u8>>,
    /// The package exactly as received, kept (encrypted) after install.
    pub(crate) raw: Vec<u8>,
}

impl VerifiedPackage {
    /// Opens and verifies `bytes`. `publishers` holds the first-party key and
    /// the user's trusted keys; `host_version` is this build's version.
    ///
    /// # Errors
    ///
    /// The first [`PackageError`] found.
    pub fn open(
        bytes: &[u8],
        publishers: &[KnownPublisher],
        allow_unsigned: bool,
        host_version: &semver::Version,
    ) -> Result<Self, PackageError> {
        let entries = tar::read(bytes)?;
        let find = |name: &str| entries.iter().find(|entry| entry.name == name);
        let signature = find(SIGNATURE_ENTRY);
        let signed: Vec<Entry> =
            entries.iter().filter(|entry| entry.name != SIGNATURE_ENTRY).cloned().collect();
        let signed_by = match signature {
            Some(signature) => {
                let key_id =
                    sign::signature_key_id(&signature.data).ok_or(PackageError::Signature)?;
                let known = publishers
                    .iter()
                    .find(|known| known.key.key_id() == key_id)
                    .ok_or(PackageError::UntrustedPublisher)?;
                known.key.verify(&signed, &signature.data)?;
                if known.builtin {
                    Signer::FirstParty { key_id }
                } else {
                    Signer::Trusted { key_id, display_name: known.display_name.clone() }
                }
            }
            None if allow_unsigned => Signer::Unsigned,
            None => return Err(PackageError::UnsignedRefused),
        };
        let manifest_bytes = find("manifest.toml").ok_or(PackageError::Missing("manifest.toml"))?;
        let component = find("component.wasm").ok_or(PackageError::Missing("component.wasm"))?;
        let readme = find("README.md").ok_or(PackageError::Missing("README.md"))?;
        let manifest = Manifest::parse(&manifest_bytes.data)?;
        if manifest.publisher.as_deref() != signed_by.key_id() {
            return Err(PackageError::Signature);
        }
        if &manifest.min_host_version > host_version {
            return Err(PackageError::HostTooOld);
        }
        if readme.data.len() > README_MAX_BYTES {
            return Err(PackageError::TooLarge);
        }
        let readme = String::from_utf8(readme.data.clone()).map_err(|_| PackageError::Readme)?;
        if component.data.len() > MAX_COMPONENT_BYTES {
            return Err(PackageError::TooLarge);
        }
        let icon = find("icon.png").map(|icon| icon::reencode(&icon.data)).transpose()?;
        Ok(Self {
            manifest,
            signer: signed_by,
            readme,
            wasm_sha256: Sha256::digest(&component.data).into(),
            component: component.data.clone(),
            icon,
            raw: bytes.to_vec(),
        })
    }

    /// `component.wasm`.
    #[must_use]
    pub fn component(&self) -> &[u8] {
        &self.component
    }
}

/// The capability an import needs; `None` for imports every lens may have.
fn import_needs(name: &str) -> Option<fn(&Capability) -> bool> {
    let interface = name.strip_prefix("aftersight:lens/")?.split('@').next()?;
    Some(match interface {
        "egress" => |c| matches!(c, Capability::Egress(_)),
        "query" => |c| {
            matches!(
                c,
                Capability::ReadScreen
                    | Capability::ReadAudio
                    | Capability::ReadMemory
                    | Capability::ReadPeople
            )
        },
        "storage" => |c| matches!(c, Capability::Storage),
        "suggest" => |c| matches!(c, Capability::Suggest),
        "llm" => |c| matches!(c, Capability::LlmLocal),
        _ => return None,
    })
}

/// Compiles the component and checks that each interface it imports is
/// covered by a declared capability: no `egress` import without an
/// `egress:*` capability, no `query` without a `read:*`, no `storage`,
/// `suggest` or `llm` (`llm:local`) without that capability. `log`, `clock`, `types` and
/// `wasi:random` need none. An import outside the world fails as well.
///
/// # Errors
///
/// [`PackageError::Component`] for an invalid component or unknown import;
/// [`PackageError::ImportsExceedCapabilities`].
pub fn check_imports(engine: &LensEngine, package: &VerifiedPackage) -> Result<(), PackageError> {
    let component = engine.compile(&package.component).map_err(|_| PackageError::Component)?;
    engine.prepare(&component).map_err(|_| PackageError::Component)?;
    for name in engine.import_names(&component) {
        if let Some(needs) = import_needs(&name) {
            if !package.manifest.capabilities.iter().any(|declared| needs(&declared.capability)) {
                return Err(PackageError::ImportsExceedCapabilities);
            }
        }
    }
    Ok(())
}
