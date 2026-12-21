//! Opaque integer identifiers. The wire form is the decimal text and the JSON number.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A parse of an identifier failed. The error text does not include the input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IdParseError;

impl fmt::Display for IdParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid identifier")
    }
}

impl std::error::Error for IdParseError {}

macro_rules! id_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(i64);

        impl $name {
            /// Wraps a raw identifier.
            pub const fn from_raw(value: i64) -> Self {
                Self(value)
            }

            /// Returns the raw identifier.
            pub const fn as_raw(self) -> i64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = IdParseError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                value.parse::<i64>().map(Self).map_err(|_| IdParseError)
            }
        }

        impl From<i64> for $name {
            fn from(value: i64) -> Self {
                Self(value)
            }
        }

        impl From<$name> for i64 {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

id_newtype! {
    /// One captured frame.
    FrameId
}
id_newtype! {
    /// A contiguous run of frames that share one wrapped media key. Audio
    /// segments (Phase 1) use the same type for rows of `audio_segments`.
    SegmentId
}
id_newtype! {
    /// One persisted speech chunk in `audio_chunks` (Phase 1).
    AudioChunkId
}
id_newtype! {
    /// A capture session, from start until pause, lock, or process exit.
    SessionId
}
id_newtype! {
    /// One row of `meetings` (Phase 1).
    MeetingId
}
id_newtype! {
    /// One row of `speakers`: a voice heard in a meeting, local only.
    SpeakerId
}
id_newtype! {
    /// One row of `transcripts`: a scrubbed transcript segment (Phase 1).
    TranscriptId
}
id_newtype! {
    /// One row of `diarization_turns`: who said one transcript segment.
    TurnId
}
id_newtype! {
    /// An application identity stored with captured frames.
    AppId
}
id_newtype! {
    /// A local API token id. This is not the bearer secret.
    TokenId
}

id_newtype! {
    /// One installed lens: the row id in `lenses` (Phase 2). Its storage key is
    /// a random key wrapped under the lens root.
    LensId
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_round_trip<T>(value: i64)
    where
        T: Copy
            + From<i64>
            + Into<i64>
            + fmt::Display
            + FromStr<Err = IdParseError>
            + PartialEq
            + fmt::Debug,
        T: serde::Serialize + for<'de> serde::Deserialize<'de>,
    {
        let id = T::from(value);
        let raw: i64 = id.into();
        assert_eq!(raw, value);
        let text = id.to_string();
        assert_eq!(text.parse::<T>().unwrap(), id);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, value.to_string());
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), id);
    }

    #[test]
    fn ids_round_trip_display_and_json() {
        for value in [0, 1, 42, -7, i64::MAX, i64::MIN] {
            assert_round_trip::<FrameId>(value);
            assert_round_trip::<SegmentId>(value);
            assert_round_trip::<SessionId>(value);
            assert_round_trip::<AppId>(value);
            assert_round_trip::<TokenId>(value);
            assert_round_trip::<LensId>(value);
        }
    }

    #[test]
    fn parse_error_omits_the_input() {
        let input = "sk-live-secret-token";
        let error = input.parse::<TokenId>().unwrap_err();
        let text = error.to_string();
        assert_eq!(text, "invalid identifier");
        assert!(!text.contains(input));
        assert!(!format!("{error:?}").contains(input));
    }
}
