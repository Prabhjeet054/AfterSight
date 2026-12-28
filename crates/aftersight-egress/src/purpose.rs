//! Why a request leaves the device, and the limits that follow from it.

use std::fmt;
use std::time::Duration;

/// Why a request is made. Every request names exactly one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// A model file from the signed manifest.
    ModelDownload,
    /// The update manifest or the update package.
    UpdateCheck,
    /// A cloud language model (`cloud_providers.id`).
    CloudLlm {
        /// `cloud_providers.id`.
        provider_id: i64,
    },
    /// A cloud speech-to-text provider (`cloud_providers.id`).
    CloudStt {
        /// `cloud_providers.id`.
        provider_id: i64,
    },
    /// A lens request to one of its granted hosts (`lenses.id`).
    Lens {
        /// `lenses.id`.
        lens_id: i64,
    },
}

/// Purposes that share an HTTP client and its policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PurposeClass {
    /// [`Purpose::ModelDownload`].
    Models,
    /// [`Purpose::UpdateCheck`].
    Updates,
    /// [`Purpose::CloudLlm`] and [`Purpose::CloudStt`].
    Cloud,
    /// [`Purpose::Lens`].
    Lens,
}

/// Per-purpose limits. A request over any of them is refused or cut off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// From the first byte sent to the last byte read, redirects included.
    pub total: Duration,
    /// Longest wait for the next piece of the response.
    pub read: Duration,
    /// Largest response body.
    pub max_response_bytes: u64,
    /// Largest request body.
    pub max_request_bytes: u64,
    /// Requests per minute for one purpose (one provider, one lens).
    pub requests_per_minute: u32,
}

/// Connect timeout for every purpose.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Most redirects one request may follow.
pub const MAX_REDIRECTS: usize = 5;

const MIB: u64 = 1024 * 1024;

impl Purpose {
    /// The client and policy class.
    #[must_use]
    pub fn class(self) -> PurposeClass {
        match self {
            Self::ModelDownload => PurposeClass::Models,
            Self::UpdateCheck => PurposeClass::Updates,
            Self::CloudLlm { .. } | Self::CloudStt { .. } => PurposeClass::Cloud,
            Self::Lens { .. } => PurposeClass::Lens,
        }
    }

    /// True for purposes whose body may carry captured content. They need a
    /// preview or grant approval and are refused while Offline mode is on.
    #[must_use]
    pub fn carries_user_content(self) -> bool {
        matches!(self.class(), PurposeClass::Cloud | PurposeClass::Lens)
    }

    /// The cloud provider, for a cloud purpose.
    #[must_use]
    pub const fn provider_id(self) -> Option<i64> {
        match self {
            Self::CloudLlm { provider_id } | Self::CloudStt { provider_id } => Some(provider_id),
            _ => None,
        }
    }

    /// The `egress_ledger.purpose` value: `model_download`, `update_check`,
    /// `cloud_llm`, `cloud_stt` or `lens:<id>`.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::ModelDownload => "model_download".to_owned(),
            Self::UpdateCheck => "update_check".to_owned(),
            Self::CloudLlm { .. } => "cloud_llm".to_owned(),
            Self::CloudStt { .. } => "cloud_stt".to_owned(),
            Self::Lens { lens_id } => {
                let mut label = String::from("lens:");
                label.push_str(&lens_id.to_string());
                label
            }
        }
    }

    /// The limits for this purpose.
    #[must_use]
    pub fn limits(self) -> Limits {
        match self {
            // Model files are up to 8 GiB (aftersight-models MAX_FILE_BYTES)
            // and resume after a cut, so the total is long and the read short.
            Self::ModelDownload => Limits {
                total: Duration::from_hours(6),
                read: Duration::from_secs(60),
                max_response_bytes: 8 * 1024 * MIB,
                max_request_bytes: 0,
                requests_per_minute: 120,
            },
            // The manifest is small; the package is the app bundle.
            Self::UpdateCheck => Limits {
                total: Duration::from_mins(15),
                read: Duration::from_secs(60),
                max_response_bytes: 512 * MIB,
                max_request_bytes: 0,
                requests_per_minute: 20,
            },
            Self::CloudLlm { .. } => Limits {
                total: Duration::from_secs(180),
                read: Duration::from_secs(60),
                max_response_bytes: 16 * MIB,
                max_request_bytes: 4 * MIB,
                requests_per_minute: 30,
            },
            // One meeting chunk per request.
            Self::CloudStt { .. } => Limits {
                total: Duration::from_secs(300),
                read: Duration::from_secs(120),
                max_response_bytes: 16 * MIB,
                max_request_bytes: 32 * MIB,
                requests_per_minute: 120,
            },
            // Lens responses are text only, at most 256 KiB (Prompt 17).
            Self::Lens { .. } => Limits {
                total: Duration::from_secs(30),
                read: Duration::from_secs(15),
                max_response_bytes: 256 * 1024,
                max_request_bytes: 256 * 1024,
                requests_per_minute: 30,
            },
        }
    }
}

impl fmt::Display for Purpose {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.label())
    }
}

impl PurposeClass {
    /// Every class, in client order.
    pub const ALL: [Self; 4] = [Self::Models, Self::Updates, Self::Cloud, Self::Lens];

    /// The read timeout of the class's client.
    #[must_use]
    pub fn read_timeout(self) -> Duration {
        match self {
            Self::Models => Purpose::ModelDownload.limits().read,
            Self::Updates => Purpose::UpdateCheck.limits().read,
            Self::Cloud => Purpose::CloudStt { provider_id: 0 }.limits().read,
            Self::Lens => Purpose::Lens { lens_id: 0 }.limits().read,
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Self::Models => 0,
            Self::Updates => 1,
            Self::Cloud => 2,
            Self::Lens => 3,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_match_the_ledger_check_constraint() {
        assert_eq!(Purpose::ModelDownload.label(), "model_download");
        assert_eq!(Purpose::UpdateCheck.label(), "update_check");
        assert_eq!(Purpose::CloudLlm { provider_id: 3 }.label(), "cloud_llm");
        assert_eq!(Purpose::CloudStt { provider_id: 3 }.label(), "cloud_stt");
        assert_eq!(Purpose::Lens { lens_id: 12 }.label(), "lens:12");
    }

    #[test]
    fn only_cloud_and_lens_carry_user_content() {
        assert!(!Purpose::ModelDownload.carries_user_content());
        assert!(!Purpose::UpdateCheck.carries_user_content());
        assert!(Purpose::CloudLlm { provider_id: 1 }.carries_user_content());
        assert!(Purpose::CloudStt { provider_id: 1 }.carries_user_content());
        assert!(Purpose::Lens { lens_id: 1 }.carries_user_content());
    }

    #[test]
    fn downloads_send_no_body() {
        assert_eq!(Purpose::ModelDownload.limits().max_request_bytes, 0);
        assert_eq!(Purpose::UpdateCheck.limits().max_request_bytes, 0);
    }
}
