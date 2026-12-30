//! Manifest capabilities (ADR 0051 decision 2).
//!
//! The `act:` names (also spelled `act-`) are reserved: they parse, so a
//! manifest that asks for one is understood and shown, and they are always
//! refused. No code path grants them.

use std::collections::BTreeSet;
use std::fmt;

/// One capability a manifest can declare.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    /// `read:screen`: frame text and screen search.
    ReadScreen,
    /// `read:audio`: transcripts ("Speaker N" without `read:people`).
    ReadAudio,
    /// `read:memory`: non-person entities and episodes.
    ReadMemory,
    /// `read:people`: speaker names and person entities.
    ReadPeople,
    /// `storage`: the lens's own notebook.
    Storage,
    /// `suggest`: propose suggestions.
    Suggest,
    /// `schedule:daily`.
    ScheduleDaily,
    /// `schedule:hourly`.
    ScheduleHourly,
    /// `egress:<exact hostname>`.
    Egress(String),
    /// `llm:local`: the local model only.
    LlmLocal,
    /// A reserved `act:*` name. Parsed, never granted (ADR 0054).
    Reserved(String),
}

/// A capability string that is not one of the names above.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityError {
    /// Not a known capability name.
    #[error("unknown capability")]
    Unknown,
    /// `egress:` with a host that is not one exact DNS name.
    #[error("egress host must be one exact hostname")]
    BadHost,
    /// A reserved `act:*` capability: always refused.
    #[error("act capabilities are reserved and never granted")]
    Reserved,
    /// Unsigned lenses never get egress, `read:audio` or `read:people`.
    #[error("an unsigned lens cannot be granted this capability")]
    UnsignedRefused,
}

impl Capability {
    /// Parses a manifest capability.
    ///
    /// # Errors
    ///
    /// [`CapabilityError::Unknown`] or [`CapabilityError::BadHost`].
    pub fn parse(name: &str) -> Result<Self, CapabilityError> {
        if let Some(rest) = name.strip_prefix("act:").or_else(|| name.strip_prefix("act-")) {
            if rest.is_empty()
                || rest.len() > 64
                || !rest.bytes().all(|b| b.is_ascii_lowercase() || b == b'-' || b == b'_')
            {
                return Err(CapabilityError::Unknown);
            }
            return Ok(Self::Reserved(name.to_owned()));
        }
        if let Some(host) = name.strip_prefix("egress:") {
            return if valid_host(host) {
                Ok(Self::Egress(host.to_owned()))
            } else {
                Err(CapabilityError::BadHost)
            };
        }
        Ok(match name {
            "read:screen" => Self::ReadScreen,
            "read:audio" => Self::ReadAudio,
            "read:memory" => Self::ReadMemory,
            "read:people" => Self::ReadPeople,
            "storage" => Self::Storage,
            "suggest" => Self::Suggest,
            "schedule:daily" => Self::ScheduleDaily,
            "schedule:hourly" => Self::ScheduleHourly,
            "llm:local" => Self::LlmLocal,
            _ => return Err(CapabilityError::Unknown),
        })
    }

    /// May a lens be granted this? Reserved names never; egress, `read:audio`
    /// and `read:people` only when the lens is signed by a trusted publisher.
    ///
    /// # Errors
    ///
    /// [`CapabilityError::Reserved`] or [`CapabilityError::UnsignedRefused`].
    pub fn grantable(&self, signed: bool) -> Result<(), CapabilityError> {
        match self {
            Self::Reserved(_) => Err(CapabilityError::Reserved),
            Self::Egress(_) | Self::ReadAudio | Self::ReadPeople if !signed => {
                Err(CapabilityError::UnsignedRefused)
            }
            _ => Ok(()),
        }
    }
}

impl serde::Serialize for Capability {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadScreen => f.write_str("read:screen"),
            Self::ReadAudio => f.write_str("read:audio"),
            Self::ReadMemory => f.write_str("read:memory"),
            Self::ReadPeople => f.write_str("read:people"),
            Self::Storage => f.write_str("storage"),
            Self::Suggest => f.write_str("suggest"),
            Self::ScheduleDaily => f.write_str("schedule:daily"),
            Self::ScheduleHourly => f.write_str("schedule:hourly"),
            Self::Egress(host) => write!(f, "egress:{host}"),
            Self::LlmLocal => f.write_str("llm:local"),
            Self::Reserved(name) => f.write_str(name),
        }
    }
}

/// One exact, lowercase DNS name: no wildcard, port, path, IP literal or
/// trailing dot; at least two labels.
fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let label_ok = |label: &&str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    // The last label is alphabetic, so `10.0.0.1` is not a host.
    labels.iter().all(label_ok)
        && labels.last().is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_lowercase()))
}

/// The capabilities the user granted one lens. Built only through
/// [`GrantedCaps::new`], which refuses what may never be granted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrantedCaps {
    caps: BTreeSet<Capability>,
}

impl GrantedCaps {
    /// Checks every capability with [`Capability::grantable`].
    ///
    /// # Errors
    ///
    /// The first capability that may not be granted.
    pub fn new(
        caps: impl IntoIterator<Item = Capability>,
        signed: bool,
    ) -> Result<Self, CapabilityError> {
        let mut out = BTreeSet::new();
        for cap in caps {
            cap.grantable(signed)?;
            out.insert(cap);
        }
        Ok(Self { caps: out })
    }

    /// Granted.
    #[must_use]
    pub fn has(&self, cap: &Capability) -> bool {
        self.caps.contains(cap)
    }

    /// `egress:<host>` granted for exactly this host.
    #[must_use]
    pub fn egress_to(&self, host: &str) -> bool {
        self.caps.iter().any(|cap| matches!(cap, Capability::Egress(granted) if granted == host))
    }

    /// Every granted capability, sorted.
    pub fn iter(&self) -> impl Iterator<Item = &Capability> {
        self.caps.iter()
    }
}
