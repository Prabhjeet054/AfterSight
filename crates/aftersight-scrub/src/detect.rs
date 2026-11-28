//! The detector interface shared by every scrubber pass.

use crate::label::Span;

/// Finds sensitive byte ranges in `text`.
///
/// Implementations return ranges on char boundaries and do not panic.
pub trait Detector {
    /// Returns every span this detector recognizes.
    ///
    /// Overlaps are allowed. [`crate::scrub`] merges them.
    fn detect(&self, text: &str) -> Vec<Span>;
}
