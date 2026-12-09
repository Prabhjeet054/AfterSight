//! Every capture transition, driven by [`ScriptPermissions`].

use aftersight_capture::{
    permission_effect, CaptureError, CaptureState, DegradeReason, FaultReason, PermissionEffect,
    StopReason, Transition,
};
use aftersight_capture_macos::{PermissionSnapshot, PermissionSource, ScriptPermissions};

fn snap(screen_recording: bool, accessibility: bool) -> PermissionSnapshot {
    PermissionSnapshot { screen_recording, accessibility }
}

fn states() -> Vec<CaptureState> {
    let mut states = vec![
        CaptureState::Stopped(StopReason::Manual),
        CaptureState::Stopped(StopReason::CrashLoop),
        CaptureState::Stopped(StopReason::Disabled),
        CaptureState::Starting,
        CaptureState::Running,
        CaptureState::Paused,
    ];
    for reason in [
        DegradeReason::NoAx,
        DegradeReason::DiskLow,
        DegradeReason::CaptureWedge,
        DegradeReason::Stalled,
    ] {
        states.push(CaptureState::Degraded(reason));
    }
    for reason in [
        FaultReason::PermissionRevoked,
        FaultReason::DbFault,
        FaultReason::DiskFull,
        FaultReason::KeyUnavailable,
    ] {
        states.push(CaptureState::Faulted(reason));
    }
    states
}

fn transitions() -> Vec<Transition> {
    let mut transitions =
        vec![Transition::Start, Transition::Started, Transition::Pause, Transition::Resume];
    for reason in [
        DegradeReason::NoAx,
        DegradeReason::DiskLow,
        DegradeReason::CaptureWedge,
        DegradeReason::Stalled,
    ] {
        transitions.push(Transition::Degrade(reason));
    }
    for reason in [
        FaultReason::PermissionRevoked,
        FaultReason::DbFault,
        FaultReason::DiskFull,
        FaultReason::KeyUnavailable,
    ] {
        transitions.push(Transition::Fault(reason));
    }
    for reason in [StopReason::Manual, StopReason::CrashLoop, StopReason::Disabled] {
        transitions.push(Transition::Stop(reason));
    }
    transitions
}

/// The legal table, written as who may take each request. Every other pair is refused.
fn specified(state: CaptureState, transition: Transition) -> Result<CaptureState, CaptureError> {
    let allowed = match transition {
        Transition::Start => matches!(state, CaptureState::Stopped(_)),
        Transition::Started => matches!(state, CaptureState::Starting),
        Transition::Pause => matches!(state, CaptureState::Running | CaptureState::Degraded(_)),
        Transition::Resume => match state {
            CaptureState::Faulted(FaultReason::PermissionRevoked) => false,
            CaptureState::Paused | CaptureState::Degraded(_) | CaptureState::Faulted(_) => true,
            _ => false,
        },
        Transition::Degrade(_) => {
            matches!(state, CaptureState::Starting | CaptureState::Running)
        }
        Transition::Fault(_) => matches!(
            state,
            CaptureState::Starting
                | CaptureState::Running
                | CaptureState::Paused
                | CaptureState::Degraded(_)
        ),
        Transition::Stop(_) => true,
    };
    if !allowed {
        return Err(CaptureError::InvalidTransition);
    }
    Ok(match transition {
        Transition::Start => CaptureState::Starting,
        Transition::Started | Transition::Resume => CaptureState::Running,
        Transition::Pause => CaptureState::Paused,
        Transition::Degrade(reason) => CaptureState::Degraded(reason),
        Transition::Fault(reason) => CaptureState::Faulted(reason),
        Transition::Stop(reason) => CaptureState::Stopped(reason),
    })
}

fn specified_effect(state: CaptureState, screen: bool, accessibility: bool) -> PermissionEffect {
    if !screen {
        return match state {
            CaptureState::Stopped(_) | CaptureState::Faulted(_) => PermissionEffect::None,
            CaptureState::Starting
            | CaptureState::Running
            | CaptureState::Paused
            | CaptureState::Degraded(_) => PermissionEffect::FaultScreenRecording,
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
            CaptureState::Paused | CaptureState::Degraded(_) => PermissionEffect::None,
            CaptureState::Stopped(_) | CaptureState::Faulted(_) => PermissionEffect::None,
        };
    }
    if matches!(state, CaptureState::Degraded(DegradeReason::NoAx)) {
        return PermissionEffect::AccessibilityRestored;
    }
    PermissionEffect::None
}

#[test]
fn every_transition_is_explicit_and_illegal_ones_are_refused() {
    let mut pairs = 0_u32;
    let mut refused = 0_u32;
    for state in states() {
        for transition in transitions() {
            pairs += 1;
            let expected = specified(state, transition);
            assert_eq!(state.apply(transition), expected, "{state:?} + {transition:?}");
            if expected.is_err() {
                refused += 1;
            }
        }
    }
    let revoked = CaptureState::Faulted(FaultReason::PermissionRevoked);
    assert!(revoked.apply(Transition::Resume).is_err());
    assert!(revoked.resume_with_screen(false).is_err());
    assert_eq!(revoked.resume_with_screen(true), Ok(CaptureState::Running));
    assert!(pairs > refused);
    assert_eq!(pairs, 14 * 15);
}

#[test]
fn every_permission_sample_uses_the_mock_and_only_legal_edges() {
    for state in states() {
        for screen in [false, true] {
            for accessibility in [false, true] {
                let source = ScriptPermissions::new(snap(screen, accessibility));
                let sample = source.snapshot();
                assert_eq!(sample.screen_recording, screen);
                assert_eq!(sample.accessibility, accessibility);
                let effect =
                    permission_effect(state, sample.screen_recording, sample.accessibility);
                assert_eq!(effect, specified_effect(state, screen, accessibility));
                match effect.transition() {
                    Some(transition) => {
                        let next = state
                            .apply(transition)
                            .unwrap_or_else(|_| panic!("{state:?} refused {effect:?}"));
                        assert!(!effect.wants_restart());
                        match effect {
                            PermissionEffect::FaultScreenRecording => {
                                assert_eq!(
                                    next,
                                    CaptureState::Faulted(FaultReason::PermissionRevoked)
                                );
                                assert!(next.apply(Transition::Resume).is_err());
                                assert!(next.resume_with_screen(false).is_err());
                            }
                            PermissionEffect::DegradeAccessibility => {
                                assert_eq!(next, CaptureState::Degraded(DegradeReason::NoAx));
                                assert_eq!(
                                    next.apply(Transition::Resume),
                                    Ok(CaptureState::Running)
                                );
                            }
                            PermissionEffect::None
                            | PermissionEffect::AccessibilityRestored
                            | PermissionEffect::AwaitingResume => panic!("no transition"),
                        }
                    }
                    None => apply_none(state, effect, sample.screen_recording),
                }
            }
        }
    }
}

fn apply_none(state: CaptureState, effect: PermissionEffect, screen: bool) {
    match effect {
        PermissionEffect::AwaitingResume => {
            assert!(!effect.wants_restart());
            assert!(state.apply(Transition::Resume).is_err());
            assert_eq!(state.resume_with_screen(screen), Ok(CaptureState::Running));
            assert!(screen);
        }
        PermissionEffect::AccessibilityRestored => {
            assert!(effect.wants_restart());
            assert_eq!(state.apply(Transition::Resume), Ok(CaptureState::Running));
        }
        PermissionEffect::None => assert!(!effect.wants_restart()),
        PermissionEffect::FaultScreenRecording | PermissionEffect::DegradeAccessibility => {
            panic!("those effects carry a transition")
        }
    }
}
