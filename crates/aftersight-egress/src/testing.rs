//! Test-only stand-ins for the outbound pipeline and the preview flow
//! (P2-12), so tests in other crates can drive a cloud request end to end
//! (the ledger in the real database, TP2-11 item 5).
//!
//! Only with the `test-network` feature, which a release build refuses to
//! compile (see `lib.rs`). Production code has no path to these functions:
//! the pipeline and preview constructors stay `pub(crate)`, and the
//! compile-fail tests in `tests/ui` keep proving it.

use crate::approval::ApprovalToken;
use crate::body::{OutboundBody, PipelinePayload};

/// A body as the outbound pipeline would hand it over: `bytes` already
/// redacted, with its redaction and pseudonym counts.
#[must_use]
pub fn pipeline_body(bytes: Vec<u8>, redactions: u32, pseudonyms: u32) -> OutboundBody {
    OutboundBody::from_pipeline(PipelinePayload {
        bytes: bytes.into(),
        redactions,
        pseudonyms,
        audio_ms: None,
    })
}

/// A preview approval for exactly `body`, as if the user approved it.
#[must_use]
pub fn preview_token(body: &OutboundBody) -> ApprovalToken {
    ApprovalToken::preview(body, 0)
}
