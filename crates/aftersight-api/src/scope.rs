//! Bearer scopes and grants (ADR 0014, ADR 0026).
//!
//! A [`Scope`] is one permission a route asks for. A [`Grant`] is the set a
//! token holds, stored in `api_tokens.scope` as a canonical comma list. Phase 0
//! wrote one word (`read`, `control`, `admin`), which is also a valid grant
//! meaning exactly what it meant then, so an upgrade never widens a token.
//!
//! - `admin` implies every scope, the Phase 1 ones included.
//! - `control` implies `read` (Phase 0), and nothing from Phase 1.
//! - `read_audio` and `chat` are granted only by name. Neither implies `read`,
//!   and `read` does not imply them.
//! - Phase 2 adds `read_memory` (entities, episodes, suggestions) and
//!   `chat_cloud` (chat that may use a cloud provider). Both are granted only by
//!   name: no Phase 0 or Phase 1 scope implies them, they imply nothing, and an
//!   upgrade gives them to no existing token. Only `admin` holds them implicitly.

use std::fmt;

/// What a route asks for.
#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    serde::Serialize,
    serde::Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Screen history: search, frames, timeline, health, and apps.
    Read,
    /// Transcripts, meetings, speaker labels, and audio playback (Phase 1).
    ReadAudio,
    /// Entities, episodes, and suggestions (Phase 2). Person entities and
    /// audio-sourced mentions also need [`Scope::ReadAudio`].
    ReadMemory,
    /// The ask endpoints (Phase 1). Retrieval still uses the other scopes.
    Chat,
    /// Chat that may send a preview-approved payload to a cloud provider
    /// (Phase 2). [`Scope::Chat`] alone never reaches a cloud provider.
    ChatCloud,
    /// Pause, resume, forget, mute, and meeting overrides, plus [`Scope::Read`].
    Control,
    /// Tokens, settings, and speakers, plus every other scope.
    Admin,
}

/// Every scope, in canonical order.
pub const ALL_SCOPES: [Scope; 7] = [
    Scope::Read,
    Scope::ReadAudio,
    Scope::ReadMemory,
    Scope::Chat,
    Scope::ChatCloud,
    Scope::Control,
    Scope::Admin,
];

impl Scope {
    /// The stored and wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadAudio => "read_audio",
            Self::ReadMemory => "read_memory",
            Self::Chat => "chat",
            Self::ChatCloud => "chat_cloud",
            Self::Control => "control",
            Self::Admin => "admin",
        }
    }

    /// The bearer-prefix spelling, `as_<prefix>_<id>_<secret>`. No `_`, which
    /// separates the bearer's parts.
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::ReadAudio => "audio",
            Self::ReadMemory => "memory",
            Self::ChatCloud => "cloud",
            other => other.as_str(),
        }
    }

    /// Parses a stored or wire spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        ALL_SCOPES.into_iter().find(|scope| scope.as_str() == value)
    }

    /// Parses a bearer prefix.
    #[must_use]
    pub fn from_prefix(value: &str) -> Option<Self> {
        ALL_SCOPES.into_iter().find(|scope| scope.prefix() == value)
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Read => 1,
            Self::ReadAudio => 2,
            Self::ReadMemory => 4,
            Self::Chat => 8,
            Self::ChatCloud => 16,
            Self::Control => 32,
            Self::Admin => 64,
        }
    }

    /// True when a token holding only `self` may call a route that requires
    /// `needed`. The same as `Grant::of(self).permits(needed)`.
    #[must_use]
    pub const fn permits(self, needed: Self) -> bool {
        Grant::of(self).permits(needed)
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The scopes a token holds.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Grant(u8);

/// Longest canonical grant text.
pub const GRANT_MAX_CHARS: usize = 64;

impl Grant {
    /// One scope.
    #[must_use]
    pub const fn of(scope: Scope) -> Self {
        Self(scope.bit())
    }

    /// Parses a canonical grant: scopes joined by `,`, each once, in
    /// [`ALL_SCOPES`] order, with none another one implies (`admin` stands
    /// alone; `read` is not listed with `control`). One spelling per grant
    /// keeps the stored value and the bearer prefix unambiguous.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if value.is_empty() || value.len() > GRANT_MAX_CHARS {
            return None;
        }
        let mut bits = 0_u8;
        let mut last: Option<Scope> = None;
        for part in value.split(',') {
            let scope = Scope::parse(part)?;
            if last.is_some_and(|previous| previous >= scope) {
                return None;
            }
            bits |= scope.bit();
            last = Some(scope);
        }
        let grant = Self(bits);
        let admin_alone = !grant.holds(Scope::Admin) || bits == Scope::Admin.bit();
        let read_with_control = grant.holds(Scope::Read) && grant.holds(Scope::Control);
        (admin_alone && !read_with_control).then_some(grant)
    }

    /// The scopes named, in canonical order.
    pub fn scopes(self) -> impl Iterator<Item = Scope> {
        ALL_SCOPES.into_iter().filter(move |scope| self.holds(*scope))
    }

    const fn holds(self, scope: Scope) -> bool {
        self.0 & scope.bit() != 0
    }

    /// The canonical text, as stored.
    #[must_use]
    pub fn as_string(self) -> String {
        self.scopes().map(Scope::as_str).collect::<Vec<_>>().join(",")
    }

    /// The scope the bearer prefix names: the strongest one held.
    #[must_use]
    pub fn primary(self) -> Scope {
        self.scopes().max().unwrap_or(Scope::Read)
    }

    /// True when this grant may call a route that requires `needed`.
    #[must_use]
    pub const fn permits(self, needed: Scope) -> bool {
        if self.holds(Scope::Admin) || self.holds(needed) {
            return true;
        }
        matches!(needed, Scope::Read) && self.holds(Scope::Control)
    }

    /// Reads, and may not change anything: no `control` or `admin`. The MCP
    /// routes accept only such a grant that also holds `read`.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        !self.holds(Scope::Control) && !self.holds(Scope::Admin)
    }
}

impl From<Scope> for Grant {
    fn from(scope: Scope) -> Self {
        Self::of(scope)
    }
}

impl fmt::Display for Grant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.as_string())
    }
}

impl serde::Serialize for Grant {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_string())
    }
}

impl<'de> serde::Deserialize<'de> for Grant {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("invalid grant"))
    }
}

impl utoipa::PartialSchema for Grant {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .description(Some(
                "Scopes joined by `,` in the order read, read_audio, read_memory, chat, \
                 chat_cloud, control, admin. `admin` stands alone and implies every scope; \
                 `control` implies `read`.",
            ))
            .pattern(Some(
                "^(admin|(read|read_audio|read_memory|chat|chat_cloud|control)\
                 (,(read_audio|read_memory|chat|chat_cloud|control))*)$",
            ))
            .max_length(Some(GRANT_MAX_CHARS))
            .into()
    }
}

impl utoipa::ToSchema for Grant {}

#[cfg(test)]
mod tests {
    use super::{Grant, Scope, ALL_SCOPES};

    #[test]
    fn phase_0_scopes_keep_exactly_their_meaning() {
        assert!(Scope::Admin.permits(Scope::Read));
        assert!(Scope::Admin.permits(Scope::Control));
        assert!(Scope::Control.permits(Scope::Read));
        assert!(!Scope::Read.permits(Scope::Control));
        assert!(!Scope::Control.permits(Scope::Admin));
        // ADR 0026: an upgrade never widens a token.
        for phase0 in ["read", "control"] {
            let grant = Grant::parse(phase0).expect(phase0);
            assert_eq!(grant.as_string(), phase0, "stored value unchanged");
            assert!(!grant.permits(Scope::ReadAudio), "{phase0} gained audio");
            assert!(!grant.permits(Scope::Chat), "{phase0} gained chat");
        }
        let admin = Grant::parse("admin").expect("admin");
        assert!(admin.permits(Scope::ReadMemory) && admin.permits(Scope::ChatCloud));
        let admin = Grant::parse("admin").expect("admin");
        assert!(ALL_SCOPES.iter().all(|scope| admin.permits(*scope)), "admin implies all");
        assert_eq!(Scope::parse("write"), None);
        for scope in ALL_SCOPES {
            let wire = serde_json::to_value(scope).expect("scope");
            assert_eq!(wire.as_str(), Some(scope.as_str()));
            assert_eq!(Scope::from_prefix(scope.prefix()), Some(scope));
            assert!(!scope.prefix().contains('_'));
        }
    }

    #[test]
    fn grants_are_canonical_and_read_audio_is_separate() {
        let both = Grant::parse("read,read_audio").expect("both");
        assert!(both.permits(Scope::Read) && both.permits(Scope::ReadAudio));
        assert!(!both.permits(Scope::Chat) && !both.permits(Scope::Control));
        assert_eq!(both.primary(), Scope::ReadAudio);
        assert!(both.is_read_only());
        let audio = Grant::parse("read_audio").expect("audio only");
        assert!(!audio.permits(Scope::Read), "read_audio does not imply read");
        let ctl = Grant::parse("read_audio,control").expect("control with audio");
        assert!(ctl.permits(Scope::Read) && ctl.permits(Scope::ReadAudio));
        assert_eq!(ctl.primary(), Scope::Control);
        assert!(!ctl.is_read_only());
        for bad in [
            "",
            "read,",
            ",read",
            "read,read",
            "read_audio,read",
            "admin,read",
            "read,admin",
            "read,control",
            "READ",
            "read audio",
            "write",
        ] {
            assert_eq!(Grant::parse(bad), None, "{bad:?}");
        }
        let json = serde_json::to_string(&both).expect("json");
        assert_eq!(json, "\"read,read_audio\"");
        assert_eq!(serde_json::from_str::<Grant>(&json).expect("back"), both);
        assert!(serde_json::from_str::<Grant>("\"admin,chat\"").is_err());
    }

    /// Every grant a v0.2.0 token can hold (each valid stored value) keeps
    /// exactly its scopes: none gains `read_memory` or `chat_cloud`.
    #[test]
    fn phase_1_grants_never_gain_phase_2_scopes() {
        let phase1 = [Scope::Read, Scope::ReadAudio, Scope::Chat, Scope::Control, Scope::Admin];
        let mut checked = 0;
        for mask in 1_u32..(1 << phase1.len()) {
            let text: Vec<&str> = phase1
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, scope)| scope.as_str())
                .collect();
            let text = text.join(",");
            let Some(grant) = Grant::parse(&text) else { continue };
            checked += 1;
            assert_eq!(grant.as_string(), text, "stored value unchanged");
            let admin = text == "admin";
            assert_eq!(grant.permits(Scope::ReadMemory), admin, "{text} and read_memory");
            assert_eq!(grant.permits(Scope::ChatCloud), admin, "{text} and chat_cloud");
        }
        // `admin` alone, plus the 11 non-empty subsets of read, read_audio,
        // chat, control that do not pair read with control.
        assert_eq!(checked, 12, "phase 1 grant shapes");
    }

    #[test]
    fn phase_2_scopes_are_granted_only_by_name() {
        let memory = Grant::parse("read_memory").expect("memory");
        assert!(memory.permits(Scope::ReadMemory));
        assert!(!memory.permits(Scope::Read) && !memory.permits(Scope::ReadAudio));
        assert!(memory.is_read_only());
        let cloud = Grant::parse("chat,chat_cloud").expect("cloud");
        assert!(cloud.permits(Scope::Chat) && cloud.permits(Scope::ChatCloud));
        assert!(!Grant::of(Scope::Chat).permits(Scope::ChatCloud), "chat implies chat_cloud");
        assert!(!Grant::of(Scope::ChatCloud).permits(Scope::Chat), "chat_cloud implies chat");
        assert!(!Grant::of(Scope::Control).permits(Scope::ReadMemory));
        let all = Grant::parse("read,read_audio,read_memory,chat,chat_cloud").expect("all reads");
        assert_eq!(all.as_string(), "read,read_audio,read_memory,chat,chat_cloud");
        assert_eq!(all.primary(), Scope::ChatCloud);
        for bad in ["read_memory,read", "chat_cloud,chat", "admin,read_memory"] {
            assert_eq!(Grant::parse(bad), None, "{bad:?}");
        }
        assert_eq!(Scope::from_prefix("memory"), Some(Scope::ReadMemory));
        assert_eq!(Scope::from_prefix("cloud"), Some(Scope::ChatCloud));
    }
}
