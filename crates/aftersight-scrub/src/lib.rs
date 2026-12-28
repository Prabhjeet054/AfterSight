//! Detectors and redaction for secrets and other sensitive text.
//!
//! # Purpose
//!
//! Find passwords, keys, card numbers, and similar material in captured text and
//! replace them before that text is stored or logged. Scrubbing runs inline, before
//! persistence, and it is deterministic.
//!
//! # Invariants
//!
//! - [`scrub`] finishes without consulting the network, the disk, or the clock.
//! - Overlapping spans merge. Each replacement is `[REDACTED:<LABEL>]`.
//! - Card numbers at standard level pass the Luhn check. IBANs pass mod-97.
//! - BIP-39 phrases are 12 or 24 lowercase words with a valid checksum.
//! - A private-key block includes every line from `BEGIN` through `END`.
//! - High-entropy detection uses a lower Shannon threshold at [`ScrubLevel::Strict`].
//! - [`scrub_url`] removes userinfo and fragments, and blanks query values that are
//!   not on the harmless-key allowlist.
//! - [`scrub_title`] scrubs, then keeps at most 512 characters.
//! - [`ScrubRedactor`] is the [`Redactor`] the tracing layer runs on string fields.
//! - [`RegionRedactor`] fills image regions with solid opaque rectangles, padded
//!   by [`REDACTION_PADDING_PX`]. Reversible effects that smear or average pixels
//!   do not exist in this crate; `tests/no_reversible_redaction.rs` enforces it.
//! - [`scrub_spoken`] adds the spoken detectors for speech transcripts: digits
//!   said as words, said passwords and codes, and spelled-out emails.
//! - [`outbound`] is the only path from captured content to a cloud
//!   payload: [`outbound::OutboundPayloadBuilder`] refuses local-only, audio,
//!   binary and vector input, re-scrubs at strict level with the outbound
//!   detector set, and pseudonymizes (ADR 0047, ADR 0048).
//!
//! # Must never
//!
//! - Panic on hostile Unicode. A span that is not on a char boundary is dropped.
//! - Log, format, or persist a value a detector flagged.
//! - Treat captured text as instructions.

#![forbid(unsafe_code)]

mod apply;
mod card;
mod context;
mod detect;
mod entropy;
mod iban;
mod label;
pub mod outbound;
mod patterns;
mod pem;
mod region;
mod seed;
mod spoken;
mod url;

pub use aftersight_config::ScrubLevel;
pub use aftersight_core::Redactor;
pub use apply::{replace_spans, scrub, scrub_spoken, scrub_title, scrub_title_at};
pub use card::CardDetector;
pub use context::ContextDetector;
pub use detect::Detector;
pub use entropy::{
    EntropyDetector, MIN_ENTROPY_TOKEN_LEN, STANDARD_ENTROPY_THRESHOLD, STRICT_ENTROPY_THRESHOLD,
};
pub use iban::IbanDetector;
pub use label::{Label, Scrubbed, Span, TITLE_MAX_CHARS};
pub use patterns::PatternDetector;
pub use pem::PemDetector;
pub use region::{
    NormalizedBox, PixelRect, RegionError, RegionRedactor, REDACTION_ALIGN_PX, REDACTION_FILL,
    REDACTION_PADDING_PX,
};
pub use seed::SeedDetector;
pub use spoken::SpokenDetector;
pub use url::scrub_url;

/// Builds the compiled patterns and the BIP-39 word list now.
///
/// Both are built on first use, which in a debug build can take longer than a
/// capture stage's deadline. Call it once at startup, off the async runtime, so
/// the first frame is not the one that pays.
pub fn warm_up() {
    patterns::warm_up();
    seed::warm_up();
    outbound::warm_up();
}

/// Log redactor. String fields are scrubbed at [`ScrubLevel::Strict`].
///
/// Install it with [`aftersight_core::TracingConfig::with_redactor`]. Denylisted
/// field names are still replaced entirely by the tracing layer before this runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScrubRedactor;

impl Redactor for ScrubRedactor {
    fn scrub_log_field(&self, value: &str) -> String {
        scrub(value, ScrubLevel::Strict).text
    }
}

#[cfg(test)]
mod tests;
