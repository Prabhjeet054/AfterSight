//! Pipeline failures. `Display` is a fixed sentence.

use aftersight_core::CoreError;

/// A capture-pipeline failure that is not a skipped frame.
///
/// Skips and drops are counted. They are not errors. This type is for a
/// transition the state machine refuses, or a backend failure the caller asked
/// to surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[must_use]
pub enum CaptureError {
    /// The state machine refused the transition.
    #[error("that capture transition is not allowed")]
    InvalidTransition,
    /// A stage missed its deadline.
    #[error("the capture stage missed its deadline")]
    Deadline,
    /// The backend failed. The detail is a [`CoreError`] whose text is static.
    #[error("the capture backend failed")]
    Backend,
}

impl CaptureError {
    /// A deadline miss as a [`CoreError`] for trait methods.
    pub fn deadline_error() -> CoreError {
        CoreError::capture("the capture stage missed its deadline")
    }

    /// A backend failure whose public text does not include captured content.
    pub fn backend_error() -> CoreError {
        CoreError::capture("the capture backend failed")
    }

    /// The backend refused to grab because an excluded app's window is
    /// visible on the monitor. The pipeline counts it as
    /// [`crate::SkipReason::ExcludedVisible`], not as a failure.
    pub fn excluded_visible_error() -> CoreError {
        CoreError::capture(EXCLUDED_VISIBLE)
    }

    /// True for [`excluded_visible_error`](Self::excluded_visible_error).
    #[must_use]
    pub fn is_excluded_visible(error: &CoreError) -> bool {
        error.kind() == aftersight_core::ErrorKind::Capture && error.message() == EXCLUDED_VISIBLE
    }
}

const EXCLUDED_VISIBLE: &str = "an excluded app is visible on that monitor; nothing was grabbed";
