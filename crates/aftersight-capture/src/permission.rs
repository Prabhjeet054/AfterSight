//! How a permission sample moves the capture state.
//!
//! This module does not call macOS. The macOS crate samples Screen Recording
//! and Accessibility, then applies the effect here.

use crate::event::FaultReason;
use crate::state::{CaptureState, DegradeReason, Transition};

/// What the latest permission sample means for `state`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermissionEffect {
    /// The state stays as it is.
    None,
    /// Screen Recording is missing. Grabbing stops until re-grant and resume.
    FaultScreenRecording,
    /// Accessibility is missing. Capture continues with OCR only.
    DegradeAccessibility,
    /// Accessibility returned while the pipeline was degraded for that reason.
    ///
    /// The supervisor may restart the pipeline. A restart is limited to one
    /// every 30 seconds by the permission monitor.
    AccessibilityRestored,
    /// Screen Recording returned while the pipeline is faulted for that reason.
    ///
    /// The state stays faulted until [`CaptureState::resume_with_screen`].
    AwaitingResume,
}

impl PermissionEffect {
    /// The transition to apply, when the effect changes the state.
    #[must_use]
    pub const fn transition(self) -> Option<Transition> {
        match self {
            Self::FaultScreenRecording => Some(Transition::Fault(FaultReason::PermissionRevoked)),
            Self::DegradeAccessibility => Some(Transition::Degrade(DegradeReason::NoAx)),
            Self::None | Self::AccessibilityRestored | Self::AwaitingResume => None,
        }
    }

    /// Whether this sample is allowed to restart the pipeline.
    ///
    /// A fault stops capture. It does not restart it. A restored Screen
    /// Recording grant waits for resume.
    #[must_use]
    pub const fn wants_restart(self) -> bool {
        matches!(self, Self::AccessibilityRestored)
    }
}

/// Maps `state` and the latest grants to an effect.
///
/// `screen_recording` is the preflight result. `accessibility` is trust with
/// the prompt left off. Neither flag requests a grant.
#[must_use]
pub const fn permission_effect(
    state: CaptureState,
    screen_recording: bool,
    accessibility: bool,
) -> PermissionEffect {
    if !screen_recording {
        return match state {
            CaptureState::Stopped(_) | CaptureState::Faulted(_) => PermissionEffect::None,
            _ => PermissionEffect::FaultScreenRecording,
        };
    }
    if matches!(state, CaptureState::Faulted(FaultReason::PermissionRevoked)) {
        return PermissionEffect::AwaitingResume;
    }
    if matches!(state, CaptureState::Stopped(_) | CaptureState::Faulted(_)) {
        return PermissionEffect::None;
    }
    if !accessibility {
        return match state {
            CaptureState::Starting | CaptureState::Running => {
                PermissionEffect::DegradeAccessibility
            }
            // `Paused` stays paused. `Degraded` already has a reason, and
            // `Degrade` is not a legal edge from there.
            _ => PermissionEffect::None,
        };
    }
    if matches!(state, CaptureState::Degraded(DegradeReason::NoAx)) {
        return PermissionEffect::AccessibilityRestored;
    }
    PermissionEffect::None
}

#[cfg(test)]
mod tests {
    use super::{permission_effect, PermissionEffect};
    use crate::event::FaultReason;
    use crate::state::{CaptureState, DegradeReason, StopReason, Transition};

    #[test]
    fn screen_recording_loss_faults_and_does_not_resume_until_preflight() {
        let running = CaptureState::Running;
        let effect = permission_effect(running, false, true);
        assert_eq!(effect, PermissionEffect::FaultScreenRecording);
        let faulted = running.apply(effect.transition().expect("fault")).expect("apply");
        assert_eq!(faulted, CaptureState::Faulted(FaultReason::PermissionRevoked));
        assert!(faulted.apply(Transition::Resume).is_err());
        assert!(faulted.resume_with_screen(false).is_err());
        assert_eq!(permission_effect(faulted, true, true), PermissionEffect::AwaitingResume);
        assert!(!PermissionEffect::AwaitingResume.wants_restart());
        assert_eq!(faulted.resume_with_screen(true), Ok(CaptureState::Running));
    }

    #[test]
    fn accessibility_loss_degrades_and_ocr_can_continue() {
        let effect = permission_effect(CaptureState::Running, true, false);
        assert_eq!(effect, PermissionEffect::DegradeAccessibility);
        let degraded =
            CaptureState::Running.apply(effect.transition().expect("degrade")).expect("apply");
        assert_eq!(degraded, CaptureState::Degraded(DegradeReason::NoAx));
        assert_eq!(permission_effect(degraded, true, false), PermissionEffect::None);
        let restored = permission_effect(degraded, true, true);
        assert_eq!(restored, PermissionEffect::AccessibilityRestored);
        assert!(restored.wants_restart());
        assert_eq!(degraded.apply(Transition::Resume), Ok(CaptureState::Running));
    }

    #[test]
    fn stopped_and_other_faults_are_left_alone() {
        let stopped = CaptureState::Stopped(StopReason::Manual);
        assert_eq!(permission_effect(stopped, false, false), PermissionEffect::None);
        let disk = CaptureState::Faulted(FaultReason::DiskFull);
        assert_eq!(permission_effect(disk, false, false), PermissionEffect::None);
        assert_eq!(disk.apply(Transition::Resume), Ok(CaptureState::Running));
    }

    #[test]
    fn illegal_edges_are_refused() {
        let faulted = CaptureState::Faulted(FaultReason::PermissionRevoked);
        assert!(faulted.apply(Transition::Start).is_err());
        assert!(faulted.apply(Transition::Started).is_err());
        assert!(CaptureState::Paused.apply(Transition::Degrade(DegradeReason::NoAx)).is_err());
        assert_eq!(
            permission_effect(CaptureState::Degraded(DegradeReason::DiskLow), true, false),
            PermissionEffect::None
        );
        assert!(CaptureState::Running.apply(Transition::Started).is_err());
        let starting =
            CaptureState::Stopped(StopReason::Manual).apply(Transition::Start).expect("start");
        assert_eq!(starting, CaptureState::Starting);
        assert_eq!(
            starting.apply(Transition::Degrade(DegradeReason::NoAx)),
            Ok(CaptureState::Degraded(DegradeReason::NoAx))
        );
    }
}
