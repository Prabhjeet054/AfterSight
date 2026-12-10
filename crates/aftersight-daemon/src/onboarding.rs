//! The desktop app's first run, served by the daemon because the daemon is the
//! process that captures: permission prompts and one test capture.
//!
//! The test capture builds a short-lived [`Pipeline`] from the same parts as
//! continuous capture (screen source, accessibility text, OCR, scrubber, media
//! sealer, and database sink), pushes one manual trigger, and waits for its
//! outcome. Privacy rules apply as they would to any frame: an excluded app, a
//! private window, a focused password field, or a user pause stores nothing.
//! The Aftersight app itself is excluded, so the app hides its window first.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aftersight_api::{
    Onboarding, PauseGate, PermissionGrants, PermissionKind, SettingsHandle, TestCapture,
    TestCaptureReason,
};
use aftersight_capture::{
    DbMediaSealer, DbWriterSink, FrameSink, PersistFrame, Pipeline, PipelineConfig, PipelineEvent,
    PipelineParts, SinkError, SkipReason, SystemState, Trigger, TriggerKind,
};
use aftersight_capture_macos::{
    accessibility_trusted, preflight_screen_recording, prompt_accessibility,
    request_screen_recording, AllowedMonitors, MacOcrEngine, MacScreenSource, MacTextSource,
    ScreenOptions,
};
use aftersight_config::Monitors;
use aftersight_core::{Clock, Metrics, SystemClock};
use aftersight_db::DbWriter;

use crate::local_api::UserPause;

/// Bundle id of the desktop app. Its windows are never captured.
pub const APP_BUNDLE_ID: &str = "com.aftersight.app";

/// How long one test capture may take before it is reported as a timeout.
const TEST_CAPTURE_DEADLINE: Duration = Duration::from_secs(12);

/// Prompts and the test capture for macOS.
pub struct MacOnboarding {
    settings: SettingsHandle,
    writer: DbWriter,
    media_dir: PathBuf,
    gate: Arc<PauseGate>,
    metrics: Arc<Metrics>,
    busy: tokio::sync::Mutex<()>,
}

impl MacOnboarding {
    /// `gate` is the API's pause, so a paused user is not captured by a test.
    #[must_use]
    pub fn new(
        settings: SettingsHandle,
        writer: DbWriter,
        media_dir: PathBuf,
        gate: Arc<PauseGate>,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self { settings, writer, media_dir, gate, metrics, busy: tokio::sync::Mutex::new(()) }
    }

    async fn capture_once(&self) -> TestCapture {
        let Ok(_running) = self.busy.try_lock() else {
            return TestCapture::failed(TestCaptureReason::Busy);
        };
        if !preflight_screen_recording() {
            return TestCapture::skipped(TestCaptureReason::NoScreenRecording);
        }
        let settings = self.settings.get();
        let mut config = PipelineConfig::from_settings(&settings);
        // Continuous capture may still be off; this one frame is asked for.
        config.enabled = true;
        config.min_interval_ms = 0;
        config.excluded_bundles.push(APP_BUNDLE_ID.to_owned());
        let allowed = match &settings.capture.monitors {
            Monitors::All => AllowedMonitors::All,
            Monitors::List(ids) => AllowedMonitors::List(ids.clone()),
        };
        let screen = Arc::new(MacScreenSource::new(ScreenOptions {
            max_frame_dimension: settings.capture.max_frame_dimension,
            excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
            own_bundles: vec![APP_BUNDLE_ID.to_owned()],
            allowed,
            ..ScreenOptions::default()
        }));
        let sink = Arc::new(RecordingSink::new(DbWriterSink::new(self.writer.clone())));
        let pipeline = Pipeline::start(PipelineParts {
            screen,
            text: Arc::new(MacTextSource::start()),
            ocr: Arc::new(MacOcrEngine::new()),
            system: Arc::new(UserPause::new(Arc::new(Awake), Arc::clone(&self.gate))),
            sink: Arc::clone(&sink) as Arc<dyn FrameSink>,
            sealer: Arc::new(DbMediaSealer::new(self.writer.clone(), &self.media_dir)),
            config,
            metrics: Arc::clone(&self.metrics),
        });
        let mut events = pipeline.subscribe();
        pipeline.push(Trigger {
            kind: TriggerKind::Manual,
            ts: SystemClock.now_ms(),
            monitor_id: None,
        });
        if tokio::time::timeout(TEST_CAPTURE_DEADLINE, pipeline.settled()).await.is_err() {
            return TestCapture::failed(TestCaptureReason::Timeout);
        }
        if let Some(frame_id) = sink.first() {
            return TestCapture::stored(frame_id);
        }
        let mut outcome = TestCapture::failed(TestCaptureReason::Error);
        while let Ok(event) = events.try_recv() {
            match event {
                PipelineEvent::FrameSkipped { reason } => {
                    outcome = TestCapture::skipped(skip_reason(reason));
                }
                PipelineEvent::StageTimeout { .. } => {
                    outcome = TestCapture::failed(TestCaptureReason::Timeout);
                }
                _ => {}
            }
        }
        outcome
    }
}

impl Onboarding for MacOnboarding {
    fn grants(&self) -> PermissionGrants {
        PermissionGrants {
            screen_recording: preflight_screen_recording(),
            accessibility: accessibility_trusted(),
        }
    }

    fn request(&self, kind: PermissionKind) -> PermissionGrants {
        match kind {
            PermissionKind::ScreenRecording => {
                let _ = request_screen_recording();
            }
            PermissionKind::Accessibility => {
                let _ = prompt_accessibility();
            }
        }
        self.grants()
    }

    fn test_capture(&self) -> Pin<Box<dyn Future<Output = TestCapture> + Send + '_>> {
        Box::pin(self.capture_once())
    }
}

/// The wire reason for a pipeline skip. Never carries captured text.
#[must_use]
pub const fn skip_reason(reason: SkipReason) -> TestCaptureReason {
    match reason {
        SkipReason::Paused => TestCaptureReason::Paused,
        SkipReason::Locked | SkipReason::Sleeping => TestCaptureReason::Locked,
        SkipReason::Excluded => TestCaptureReason::Excluded,
        SkipReason::PrivateWindow => TestCaptureReason::PrivateWindow,
        SkipReason::SecureField => TestCaptureReason::SecureField,
        SkipReason::Protected => TestCaptureReason::Protected,
        SkipReason::Secret => TestCaptureReason::Secret,
        SkipReason::Disk => TestCaptureReason::Disk,
        SkipReason::Faulted => TestCaptureReason::NoScreenRecording,
        SkipReason::Unchanged | SkipReason::RateLimited | SkipReason::Disabled => {
            TestCaptureReason::Error
        }
    }
}

/// Not locked and not asleep: the user is at the onboarding window. The user
/// pause still applies through [`UserPause`].
struct Awake;

impl SystemState for Awake {
    fn is_screen_locked(&self) -> bool {
        false
    }

    fn is_paused(&self) -> bool {
        false
    }

    fn is_sleeping(&self) -> bool {
        false
    }
}

/// Stores through the writer and remembers which frame ids it stored.
struct RecordingSink {
    inner: DbWriterSink,
    stored: Mutex<Vec<i64>>,
}

impl RecordingSink {
    fn new(inner: DbWriterSink) -> Self {
        Self { inner, stored: Mutex::new(Vec::new()) }
    }

    fn first(&self) -> Option<i64> {
        self.stored.lock().unwrap_or_else(PoisonError::into_inner).first().copied()
    }
}

impl FrameSink for RecordingSink {
    fn persist<'a>(
        &'a self,
        frame: PersistFrame,
    ) -> Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>> {
        let id = frame.frame_id.as_raw();
        Box::pin(async move {
            self.inner.persist(frame).await?;
            self.stored.lock().unwrap_or_else(PoisonError::into_inner).push(id);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use aftersight_api::TestCaptureReason;
    use aftersight_capture::SkipReason;

    use super::skip_reason;

    #[test]
    fn every_skip_maps_to_a_fixed_reason() {
        assert_eq!(skip_reason(SkipReason::Excluded), TestCaptureReason::Excluded);
        assert_eq!(skip_reason(SkipReason::SecureField), TestCaptureReason::SecureField);
        assert_eq!(skip_reason(SkipReason::Sleeping), TestCaptureReason::Locked);
        assert_eq!(skip_reason(SkipReason::Faulted), TestCaptureReason::NoScreenRecording);
    }
}
