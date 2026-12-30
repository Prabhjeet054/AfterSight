//! `manifest.toml`: what a lens is, who published it and what it may do
//! (ADR 0051). Parsed with strict limits; everything here is untrusted text
//! shown to the user at install, so each field is bounded and plain.

use serde::{Deserialize, Serialize};

use super::PackageError;
use crate::capability::Capability;

/// Largest `manifest.toml`, bytes.
pub const MANIFEST_MAX_BYTES: usize = 16 * 1024;
/// Most capabilities one lens may declare.
pub const MAX_CAPABILITIES: usize = 16;
/// Most egress hosts one lens may declare.
pub const MAX_EGRESS_HOSTS: usize = 4;
/// Most triggers.
pub const MAX_TRIGGERS: usize = 8;
/// Longest lens name, characters.
pub const NAME_MAX: usize = 64;
/// Longest description, characters.
pub const DESCRIPTION_MAX: usize = 500;
/// Longest capability purpose, characters.
pub const PURPOSE_MAX: usize = 280;
/// The WIT package version this host implements.
pub const WIT_VERSION: &str = "0.1.0";
/// Deepest nesting of TOML arrays and tables before parsing.
const MAX_NESTING: usize = 4;

/// What starts a lens run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Trigger {
    /// A command the user runs.
    #[serde(rename = "manual")]
    Manual,
    /// A meeting ended.
    #[serde(rename = "meeting_ended")]
    MeetingEnded,
    /// An episode ended.
    #[serde(rename = "episode_ended")]
    EpisodeEnded,
    /// Once a day (needs `schedule:daily`).
    #[serde(rename = "schedule:daily")]
    ScheduleDaily,
    /// Once an hour (needs `schedule:hourly`).
    #[serde(rename = "schedule:hourly")]
    ScheduleHourly,
}

/// One declared capability and why the lens wants it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeclaredCapability {
    /// The capability.
    pub capability: Capability,
    /// Plain-English purpose shown at install.
    pub purpose: String,
    /// The user may untick it at install.
    pub optional: bool,
}

/// A validated manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Manifest {
    /// Reverse-DNS id, e.g. `com.example.notes`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Semver version, without build metadata.
    #[serde(serialize_with = "as_string")]
    pub version: semver::Version,
    /// Publisher key id (32 hex characters); `None` for an unsigned package.
    pub publisher: Option<String>,
    /// What it does.
    pub description: String,
    /// Oldest host it runs on.
    #[serde(serialize_with = "as_string")]
    pub min_host_version: semver::Version,
    /// The WIT package version it was built against.
    pub wit_version: String,
    /// What starts it.
    pub triggers: Vec<Trigger>,
    /// What it may do.
    pub capabilities: Vec<DeclaredCapability>,
}

fn as_string<S: serde::Serializer>(version: &semver::Version, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(version)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    id: String,
    name: String,
    version: String,
    publisher: Option<String>,
    description: String,
    min_host_version: String,
    wit_version: String,
    triggers: Vec<Trigger>,
    #[serde(default)]
    capabilities: Vec<RawCapability>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCapability {
    name: String,
    purpose: String,
    #[serde(default)]
    optional: bool,
}

fn bad(field: &'static str) -> PackageError {
    PackageError::Manifest(field)
}

impl Manifest {
    /// Parses and validates `manifest.toml`.
    ///
    /// # Errors
    ///
    /// [`PackageError::TooLarge`] past [`MANIFEST_MAX_BYTES`];
    /// [`PackageError::Manifest`] naming the first field that is missing,
    /// unknown or out of bounds; [`PackageError::ReservedCapability`] for an
    /// `act:*` capability.
    pub fn parse(bytes: &[u8]) -> Result<Self, PackageError> {
        if bytes.len() > MANIFEST_MAX_BYTES {
            return Err(PackageError::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| bad("utf8"))?;
        if nesting(text) > MAX_NESTING {
            return Err(bad("nesting"));
        }
        let raw: RawManifest = toml::from_str(text).map_err(|_| bad("toml"))?;
        let version = version_field(&raw.version).ok_or(bad("version"))?;
        let min_host_version =
            version_field(&raw.min_host_version).ok_or(bad("min_host_version"))?;
        if !reverse_dns(&raw.id) {
            return Err(bad("id"));
        }
        if !plain_line(&raw.name, NAME_MAX) {
            return Err(bad("name"));
        }
        if !plain_text(&raw.description, DESCRIPTION_MAX) {
            return Err(bad("description"));
        }
        if raw.publisher.as_deref().is_some_and(|key| !key_id(key)) {
            return Err(bad("publisher"));
        }
        if raw.wit_version != WIT_VERSION {
            return Err(PackageError::WitVersion);
        }
        let capabilities = capabilities(raw.capabilities)?;
        let triggers = triggers(raw.triggers, &capabilities)?;
        Ok(Self {
            id: raw.id,
            name: raw.name,
            version,
            publisher: raw.publisher,
            description: raw.description,
            min_host_version,
            wit_version: raw.wit_version,
            triggers,
            capabilities,
        })
    }

    /// The manifest as JSON, for `lenses.manifest`.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }

    /// The declared capability for `capability`, if any.
    #[must_use]
    pub fn declared(&self, capability: &Capability) -> Option<&DeclaredCapability> {
        self.capabilities.iter().find(|declared| &declared.capability == capability)
    }

    /// Declared egress hosts.
    pub fn egress_hosts(&self) -> impl Iterator<Item = &str> {
        self.capabilities.iter().filter_map(|declared| match &declared.capability {
            Capability::Egress(host) => Some(host.as_str()),
            _ => None,
        })
    }
}

fn capabilities(raw: Vec<RawCapability>) -> Result<Vec<DeclaredCapability>, PackageError> {
    if raw.len() > MAX_CAPABILITIES {
        return Err(bad("capabilities"));
    }
    let mut out: Vec<DeclaredCapability> = Vec::with_capacity(raw.len());
    for entry in raw {
        let capability = Capability::parse(&entry.name).map_err(|_| bad("capability"))?;
        if matches!(capability, Capability::Reserved(_)) {
            return Err(PackageError::ReservedCapability);
        }
        if !plain_line(&entry.purpose, PURPOSE_MAX) {
            return Err(bad("purpose"));
        }
        if out.iter().any(|seen| seen.capability == capability) {
            return Err(bad("capability_duplicate"));
        }
        out.push(DeclaredCapability {
            capability,
            purpose: entry.purpose,
            optional: entry.optional,
        });
    }
    let hosts = out.iter().filter(|d| matches!(d.capability, Capability::Egress(_))).count();
    if hosts > MAX_EGRESS_HOSTS {
        return Err(bad("egress_hosts"));
    }
    Ok(out)
}

fn triggers(
    mut raw: Vec<Trigger>,
    capabilities: &[DeclaredCapability],
) -> Result<Vec<Trigger>, PackageError> {
    if raw.is_empty() || raw.len() > MAX_TRIGGERS {
        return Err(bad("triggers"));
    }
    let count = raw.len();
    raw.sort_unstable();
    raw.dedup();
    if raw.len() != count {
        return Err(bad("trigger_duplicate"));
    }
    let declares = |name: &str| capabilities.iter().any(|d| d.capability.to_string() == name);
    for trigger in &raw {
        let needs = match trigger {
            Trigger::ScheduleDaily => Some("schedule:daily"),
            Trigger::ScheduleHourly => Some("schedule:hourly"),
            _ => None,
        };
        if needs.is_some_and(|name| !declares(name)) {
            return Err(bad("trigger_schedule"));
        }
    }
    Ok(raw)
}

fn version_field(text: &str) -> Option<semver::Version> {
    if text.len() > 64 {
        return None;
    }
    let parsed = semver::Version::parse(text).ok()?;
    // Build metadata does not order versions, so it cannot tell an update
    // from a replay.
    parsed.build.is_empty().then_some(parsed)
}

/// `com.example.notes`: 2 to 8 labels of lowercase letters, digits and
/// inner hyphens, the first starting with a letter, 128 bytes at most.
pub(crate) fn reverse_dns(id: &str) -> bool {
    let labels: Vec<&str> = id.split('.').collect();
    id.len() <= 128
        && (2..=8).contains(&labels.len())
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && labels[0].starts_with(|c: char| c.is_ascii_lowercase())
}

pub(crate) fn key_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One line of plain text: trimmed, non-empty, no control characters, no
/// markup brackets, at most `max` characters.
fn plain_line(text: &str, max: usize) -> bool {
    plain_text(text, max) && !text.contains('\n')
}

/// Like [`plain_line`], but newlines are allowed.
fn plain_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.trim() == text
        && text.chars().count() <= max
        && !text.chars().any(|c| {
            (c.is_control() && c != '\n')
                || matches!(c, '<' | '>' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

/// Deepest `[`/`{` nesting outside strings and comments. Overestimates for
/// table headers, which is fine: a manifest nests at most two deep.
fn nesting(text: &str) -> usize {
    let bytes = text.as_bytes();
    let (mut depth, mut deepest, mut i) = (0usize, 0usize, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            quote @ (b'"' | b'\'') => {
                let triple = bytes.get(i..i + 3) == Some(&[quote, quote, quote][..]);
                i += if triple { 3 } else { 1 };
                loop {
                    let Some(&b) = bytes.get(i) else { return deepest };
                    if quote == b'"' && b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == quote
                        && (!triple || bytes.get(i..i + 3) == Some(&[quote, quote, quote][..]))
                    {
                        i += if triple { 3 } else { 1 };
                        break;
                    }
                    if !triple && b == b'\n' {
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    deepest
}
