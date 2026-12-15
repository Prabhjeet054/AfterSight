//! Defense in depth: text reaching the embedder was scrubbed before it was
//! stored, so a high-severity secret here means a scrubber gap or a bypass.
//! It is refused, never embedded: a vector can be inverted back to much of
//! its text (threat T38).

use aftersight_scrub::{
    ContextDetector, Detector, Label, PatternDetector, PemDetector, SeedDetector, Span,
};

use crate::EmbedError;

/// The labels refused: private-key blocks, seed phrases, and API keys
/// (named providers' keys and `api_key = ...` assignments).
pub const HIGH_SEVERITY: &[Label] = &[
    Label::PrivateKeyBlock,
    Label::SeedPhrase,
    Label::ApiKey,
    Label::OpenAiKey,
    Label::AnthropicKey,
    Label::AwsKey,
    Label::GcpKey,
    Label::GitHubToken,
    Label::SlackToken,
    Label::StripeKey,
];

/// What the scrubber leaves in place of a secret. A detector that matches
/// one (`api_key = [REDACTED:APIKEY]`) has found the redaction, not a secret.
const REDACTION: &str = "[REDACTED:";

/// The first high-severity label found in `text`, if any.
fn unredacted(text: &str) -> Option<Label> {
    let mut spans: Vec<Span> = PemDetector.detect(text);
    spans.extend(SeedDetector.detect(text));
    spans.extend(PatternDetector.detect(text));
    spans.extend(ContextDetector.detect(text));
    spans
        .into_iter()
        .filter(|span| HIGH_SEVERITY.contains(&span.label))
        .find(|span| text.get(span.start..span.end).is_some_and(|found| !found.contains(REDACTION)))
        .map(|span| span.label)
}

/// `Ok` when no text contains an unredacted high-severity secret.
///
/// # Errors
///
/// [`EmbedError::Unscrubbed`] with the first offending text's position and
/// the label; never the text.
pub fn check_scrubbed(texts: &[&str]) -> Result<(), EmbedError> {
    for (index, text) in texts.iter().enumerate() {
        if let Some(label) = unredacted(text) {
            return Err(EmbedError::Unscrubbed { index, label: label.token() });
        }
    }
    Ok(())
}
