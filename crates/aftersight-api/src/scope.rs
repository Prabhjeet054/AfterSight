//! Bearer scopes. A higher scope includes the ones below it.

use std::fmt;

/// What a token is allowed to call.
#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Search, frames, timeline, health, and apps.
    Read,
    /// Pause, resume, and forget, plus [`Scope::Read`].
    Control,
    /// Tokens and settings, plus [`Scope::Control`].
    Admin,
}

impl Scope {
    /// The token-string spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
            Self::Admin => "admin",
        }
    }

    /// Parses `read`, `control`, or `admin`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "control" => Some(Self::Control),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    /// True when `self` may call a route that requires `needed`.
    #[must_use]
    pub const fn permits(self, needed: Self) -> bool {
        self.rank() >= needed.rank()
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Read => 1,
            Self::Control => 2,
            Self::Admin => 3,
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::Scope;

    #[test]
    fn higher_scopes_include_lower_ones() {
        assert!(Scope::Admin.permits(Scope::Read));
        assert!(Scope::Admin.permits(Scope::Control));
        assert!(Scope::Control.permits(Scope::Read));
        assert!(!Scope::Read.permits(Scope::Control));
        assert!(!Scope::Control.permits(Scope::Admin));
        assert_eq!(Scope::parse("read"), Some(Scope::Read));
        assert_eq!(Scope::parse("write"), None);
        for scope in [Scope::Read, Scope::Control, Scope::Admin] {
            let wire = serde_json::to_value(scope).expect("scope");
            assert_eq!(wire.as_str(), Some(scope.as_str()));
        }
    }
}
