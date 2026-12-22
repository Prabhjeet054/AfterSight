//! The OS-neutral halves of the platform audio backends, shared by
//! `aftersight-audio-macos` and `aftersight-audio-windows` (moved here from
//! the macOS crate in P2-07 so both backends run the same rules).
//!
//! - [`control`]: the control thread every stream open, close and device
//!   query runs on, with deadlines a wedged OS call cannot break.
//! - [`mic`]: the microphone supervisor (which input runs, and when none may).
//! - [`system`]: the system-audio supervisor and [`system::SplitSource`].
//! - [`signals`]: meeting signals over a [`signals::MeetingPlatform`].
//!
//! Each OS part is a trait ([`control::StreamBackend`], [`mic::MicPlatform`],
//! [`system::SystemPlatform`], [`signals::MeetingPlatform`]), so these rules
//! are tested with fakes on every platform.

pub mod control;
pub mod mic;
pub mod signals;
pub mod system;
