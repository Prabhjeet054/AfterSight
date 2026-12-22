//! Capture state. `Faulted` returns to `Running` only through an explicit resume.
//! `Faulted(PermissionRevoked)` also requires a passing Screen Recording preflight.

use crate::error::CaptureError;
use crate::event::FaultReason;

/// Why a stopped pipeline is not running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    /// A person or an agent stopped capture.
    Manual,
    /// The process crashed three times inside the window.
    CrashLoop,
    /// Settings have capture disabled.
    Disabled,
}

/// Why capture continues without the accessibility tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DegradeReason {
    /// Accessibility permission is missing. OCR still runs.
    NoAx,
    /// Free disk is low. The daemon may lower quality.
    DiskLow,
    /// The screen backend wedged and was rebuilt.
    CaptureWedge,
    /// The OCR engine has no language pack for the user's languages
    /// (Windows.Media.Ocr). Accessibility text still runs.
    NoOcrLanguage,
    /// Triggers are still arriving and frames are not being persisted.
    ///
    /// The supervisor sets this from `last_frame_persisted_at` and
    /// `last_trigger_at`. A live thread is not a reason to leave this state.
    Stalled,
}

/// What the menu bar shows. It is derived from [`CaptureState`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuIndicator {
    /// A frame can still be persisted.
    Recording,
    /// Grabbing is suspended.
    Paused,
    /// Capture is stopped.
    Stopped,
    /// Capture is faulted and will not persist until an explicit resume.
    Faulted,
}

/// Where the pipeline is. Illegal transitions return [`CaptureError::InvalidTransition`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureState {
    /// Not grabbing. [`Transition::Start`] is required.
    Stopped(StopReason),
    /// Start was accepted and the backend is coming up.
    Starting,
    /// Grabbing when the gate allows it.
    Running,
    /// Grabbing is suspended until resume.
    Paused,
    /// Grabbing continues with a reduced source.
    Degraded(DegradeReason),
    /// Grabbing is stopped until an explicit resume.
    Faulted(FaultReason),
}

/// A requested change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transition {
    /// `Stopped` to `Starting`.
    Start,
    /// `Starting` to `Running`.
    Started,
    /// `Running` or `Degraded` to `Paused`.
    Pause,
    /// `Paused`, `Degraded`, or `Faulted` to `Running`.
    ///
    /// `Faulted(PermissionRevoked)` refuses this. Screen Recording has to pass
    /// preflight and the caller has to use [`CaptureState::resume_with_screen`].
    Resume,
    /// `Starting` or `Running` to `Degraded`.
    Degrade(DegradeReason),
    /// Any live state to `Faulted`.
    Fault(FaultReason),
    /// Any state to `Stopped`.
    Stop(StopReason),
}

impl CaptureState {
    /// Applies `transition`. The same state and the same request is not an error
    /// when it is the explicit resume from `Faulted` or a repeated stop.
    ///
    /// # Errors
    ///
    /// [`CaptureError::InvalidTransition`] when the pair is not in the table.
    /// `Faulted` does not accept [`Transition::Start`] or [`Transition::Started`].
    /// `Faulted(PermissionRevoked)` does not accept [`Transition::Resume`].
    pub fn apply(self, transition: Transition) -> Result<Self, CaptureError> {
        use CaptureState::{Degraded, Faulted, Paused, Running, Starting, Stopped};
        use Transition::{Degrade, Fault, Pause, Resume, Start, Started, Stop};
        let next = match (self, transition) {
            (Stopped(_), Start) => Starting,
            (Faulted(FaultReason::PermissionRevoked), Resume) => {
                return Err(CaptureError::InvalidTransition);
            }
            (Starting, Started) | (Paused | Degraded(_) | Faulted(_), Resume) => Running,
            (Starting | Running | Paused | Degraded(_), Fault(reason)) => Faulted(reason),
            (Running | Degraded(_), Pause) => Paused,
            (Starting | Running, Degrade(reason)) => Degraded(reason),
            (_, Stop(reason)) => Stopped(reason),
            _ => return Err(CaptureError::InvalidTransition),
        };
        Ok(next)
    }

    /// Menu-bar state. Recording means a frame can still be persisted.
    #[must_use]
    pub const fn menu_indicator(self) -> MenuIndicator {
        match self {
            Self::Starting | Self::Running | Self::Degraded(_) => MenuIndicator::Recording,
            Self::Paused => MenuIndicator::Paused,
            Self::Stopped(_) => MenuIndicator::Stopped,
            Self::Faulted(_) => MenuIndicator::Faulted,
        }
    }

    /// True when the gate is allowed to persist a frame that passes its checks.
    #[must_use]
    pub const fn can_persist(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Degraded(_))
    }

    /// Leaves `Faulted(PermissionRevoked)` only when Screen Recording preflight
    /// passed and the user or an agent asked to resume.
    ///
    /// Other states use [`Transition::Resume`]. A missing grant stays faulted.
    ///
    /// # Errors
    ///
    /// [`CaptureError::InvalidTransition`] when the state cannot resume, or
    /// Screen Recording is still absent.
    pub fn resume_with_screen(self, screen_recording: bool) -> Result<Self, CaptureError> {
        if matches!(self, Self::Faulted(FaultReason::PermissionRevoked)) {
            if !screen_recording {
                return Err(CaptureError::InvalidTransition);
            }
            return Ok(Self::Running);
        }
        self.apply(Transition::Resume)
    }
}

#[cfg(test)]
mod tests {
    use super::{CaptureState, DegradeReason, FaultReason, MenuIndicator, StopReason, Transition};

    #[test]
    fn faulted_does_not_start_without_resume() {
        let faulted = CaptureState::Faulted(FaultReason::PermissionRevoked);
        assert!(faulted.apply(Transition::Start).is_err());
        assert!(faulted.apply(Transition::Started).is_err());
        assert!(faulted.apply(Transition::Resume).is_err());
        assert!(faulted.resume_with_screen(false).is_err());
        assert_eq!(faulted.resume_with_screen(true), Ok(CaptureState::Running));
    }

    #[test]
    fn accessibility_loss_degrades_and_screen_loss_faults() {
        let running = CaptureState::Running;
        let degraded = running.apply(Transition::Degrade(DegradeReason::NoAx)).expect("degrade");
        assert_eq!(degraded, CaptureState::Degraded(DegradeReason::NoAx));
        let faulted =
            degraded.apply(Transition::Fault(FaultReason::PermissionRevoked)).expect("fault");
        assert_eq!(faulted, CaptureState::Faulted(FaultReason::PermissionRevoked));
        assert_eq!(
            running.apply(Transition::Stop(StopReason::Manual)),
            Ok(CaptureState::Stopped(StopReason::Manual))
        );
    }

    #[test]
    fn the_indicator_shows_recording_only_while_frames_can_be_persisted() {
        assert_eq!(CaptureState::Starting.menu_indicator(), MenuIndicator::Recording);
        assert_eq!(CaptureState::Running.menu_indicator(), MenuIndicator::Recording);
        assert_eq!(
            CaptureState::Degraded(DegradeReason::NoAx).menu_indicator(),
            MenuIndicator::Recording
        );
        assert!(CaptureState::Running.can_persist());
        assert!(CaptureState::Degraded(DegradeReason::DiskLow).can_persist());
        assert!(CaptureState::Degraded(DegradeReason::Stalled).can_persist());
        assert_eq!(
            CaptureState::Degraded(DegradeReason::Stalled).menu_indicator(),
            MenuIndicator::Recording
        );
        assert!(CaptureState::Degraded(DegradeReason::Stalled)
            .apply(Transition::Degrade(DegradeReason::DiskLow))
            .is_err());
        assert_eq!(CaptureState::Paused.menu_indicator(), MenuIndicator::Paused);
        assert_eq!(
            CaptureState::Stopped(StopReason::Manual).menu_indicator(),
            MenuIndicator::Stopped
        );
        assert_eq!(
            CaptureState::Faulted(FaultReason::DiskFull).menu_indicator(),
            MenuIndicator::Faulted
        );
        assert!(!CaptureState::Paused.can_persist());
        assert!(!CaptureState::Faulted(FaultReason::DbFault).can_persist());
    }
}
