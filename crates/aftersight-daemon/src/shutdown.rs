//! SIGTERM order: audio first (release devices, keep the partial speech
//! chunk, let speech to text finish the chunk in hand), then the screen:
//! stop triggers, drain, flush, checkpoint, end the session.

use std::path::Path;
use std::time::Duration;

use aftersight_core::CoreError;

use crate::crash::note_clean_shutdown;

/// How long in-flight frames may take to finish after triggers stop.
pub const DRAIN_LIMIT: Duration = Duration::from_secs(5);
/// Session `stop_reason` stored for a signal shutdown.
pub const STOP_REASON_SIGNAL: &str = "sigterm";

/// One step of a graceful shutdown, in the order they run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownPhase {
    /// Audio sources stop and release the microphone and the tap.
    StopAudioSources,
    /// The chunker's partial speech chunk is cut and stored.
    FlushChunker,
    /// Speech to text stops after the chunk in hand. Chunks not transcribed
    /// stay `pending` for the next start's backfill.
    StopStt,
    /// The trigger source stops accepting new work.
    StopTriggers,
    /// Queued frames get [`DRAIN_LIMIT`] to persist.
    Drain,
    /// The writer commits its open batch.
    FlushWriter,
    /// `wal_checkpoint(TRUNCATE)`.
    CheckpointWal,
    /// The session row records [`STOP_REASON_SIGNAL`].
    EndSession,
}

/// The shutdown sequence. Callers run it in this order and then clear the crash marker.
#[must_use]
pub const fn shutdown_plan() -> [ShutdownPhase; 8] {
    [
        ShutdownPhase::StopAudioSources,
        ShutdownPhase::FlushChunker,
        ShutdownPhase::StopStt,
        ShutdownPhase::StopTriggers,
        ShutdownPhase::Drain,
        ShutdownPhase::FlushWriter,
        ShutdownPhase::CheckpointWal,
        ShutdownPhase::EndSession,
    ]
}

/// A capture host the supervisor can stop without knowing the platform backend.
pub trait ShutdownSteps {
    /// Stop every audio source, releasing the devices.
    fn stop_audio_sources(&mut self);
    /// Cut and store the partial speech chunk.
    fn flush_chunker(&mut self);
    /// Stop speech to text after the chunk in hand.
    fn stop_stt(&mut self);
    /// Stop the trigger source.
    fn stop_triggers(&mut self);
    /// Drain the pipeline. `limit` is [`DRAIN_LIMIT`].
    fn drain(&mut self, limit: Duration);
    /// Commit the open writer batch.
    fn flush_writer(&mut self);
    /// Checkpoint the WAL. This does not delete the database.
    fn checkpoint_wal(&mut self);
    /// End the session row with `reason`.
    fn end_session(&mut self, reason: &str);
}

/// Waits for a stop signal; see [`StopSignals`].
///
/// # Errors
///
/// [`CoreError::io`] when the process cannot install the signal handler.
pub async fn wait_for_stop() -> Result<(), CoreError> {
    let mut signals = StopSignals::install()
        .map_err(|_| CoreError::io("the stop signal could not be installed"))?;
    signals.recv().await;
    Ok(())
}

/// The signals that stop the daemon, installed once and awaited in a loop.
///
/// - Unix: SIGTERM and SIGINT.
/// - Windows: Ctrl+C and Ctrl+Break, console close, logoff and shutdown.
///   Windows does not deliver logoff or shutdown to a process that has
///   loaded `user32.dll` (the capture hooks do), so at logoff the daemon may
///   end without the drain. The WAL keeps the database consistent; the
///   next start counts it as one unclean exit (three in ten minutes start
///   capture stopped). Open: docs/testing/windows-capture.md.
pub(crate) struct StopSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    logoff: tokio::signal::windows::CtrlLogoff,
    #[cfg(windows)]
    shutdown: tokio::signal::windows::CtrlShutdown,
}

impl StopSignals {
    /// Installs the handlers. Must run inside the Tokio runtime.
    pub(crate) fn install() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                terminate: signal(SignalKind::terminate())?,
                interrupt: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{
                ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown,
            };
            Ok(Self {
                ctrl_c: ctrl_c()?,
                ctrl_break: ctrl_break()?,
                close: ctrl_close()?,
                logoff: ctrl_logoff()?,
                shutdown: ctrl_shutdown()?,
            })
        }
    }

    /// Returns at the next stop signal.
    pub(crate) async fn recv(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
        #[cfg(windows)]
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_break.recv() => {}
            _ = self.close.recv() => {}
            _ = self.logoff.recv() => {}
            _ = self.shutdown.recv() => {}
        }
    }
}

/// Runs [`shutdown_plan`] and then removes the crash marker.
///
/// # Errors
///
/// [`CoreError::io`] when the crash marker cannot be removed.
pub fn graceful_shutdown(
    host: &mut impl ShutdownSteps,
    runtime_dir: &Path,
) -> Result<(), CoreError> {
    for phase in shutdown_plan() {
        match phase {
            ShutdownPhase::StopAudioSources => host.stop_audio_sources(),
            ShutdownPhase::FlushChunker => host.flush_chunker(),
            ShutdownPhase::StopStt => host.stop_stt(),
            ShutdownPhase::StopTriggers => host.stop_triggers(),
            ShutdownPhase::Drain => host.drain(DRAIN_LIMIT),
            ShutdownPhase::FlushWriter => host.flush_writer(),
            ShutdownPhase::CheckpointWal => host.checkpoint_wal(),
            ShutdownPhase::EndSession => host.end_session(STOP_REASON_SIGNAL),
        }
    }
    note_clean_shutdown(runtime_dir)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{graceful_shutdown, ShutdownPhase, ShutdownSteps, DRAIN_LIMIT, STOP_REASON_SIGNAL};

    struct Host {
        steps: Vec<&'static str>,
        drain: Option<Duration>,
        reason: Option<String>,
    }

    impl ShutdownSteps for Host {
        fn stop_audio_sources(&mut self) {
            self.steps.push("audio");
        }
        fn flush_chunker(&mut self) {
            self.steps.push("chunker");
        }
        fn stop_stt(&mut self) {
            self.steps.push("stt");
        }
        fn stop_triggers(&mut self) {
            self.steps.push("stop");
        }
        fn drain(&mut self, limit: Duration) {
            self.drain = Some(limit);
            self.steps.push("drain");
        }
        fn flush_writer(&mut self) {
            self.steps.push("flush");
        }
        fn checkpoint_wal(&mut self) {
            self.steps.push("checkpoint");
        }
        fn end_session(&mut self, reason: &str) {
            self.reason = Some(reason.to_owned());
            self.steps.push("session");
        }
    }

    #[test]
    fn sigterm_drains_for_five_seconds_then_checkpoints() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut host = Host { steps: Vec::new(), drain: None, reason: None };
        graceful_shutdown(&mut host, dir.path()).expect("shutdown");
        assert_eq!(
            host.steps,
            ["audio", "chunker", "stt", "stop", "drain", "flush", "checkpoint", "session"],
            "audio releases its devices first; the writer flushes after both"
        );
        assert_eq!(host.drain, Some(DRAIN_LIMIT));
        assert_eq!(DRAIN_LIMIT, Duration::from_secs(5));
        assert_eq!(host.reason.as_deref(), Some(STOP_REASON_SIGNAL));
        assert_eq!(super::shutdown_plan()[0], ShutdownPhase::StopAudioSources);
        assert!(!dir.path().join("supervisor.running").exists());
    }
}
