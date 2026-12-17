//! Manual test harness for microphone capture (docs/testing/macos-audio-mic.md).
//!
//! ```text
//! # Real microphone (needs Microphone permission for this terminal):
//! cargo run --release -p aftersight-audio-macos --example mic_harness -- --minutes 60
//! # Mock device, as fast as the CPU allows (memory soak of the pipeline code):
//! cargo run --release -p aftersight-audio-macos --example mic_harness -- --mock --minutes 60
//! ```
//!
//! Real mode runs the production pieces (`MacMicrophone`, `MicSupervisor`,
//! `AudioPipeline` with its worker threads) with an in-memory store that
//! keeps chunk times only (no audio, no text). It reads the screen lock from
//! `com.apple.screenIsLocked` and pauses while the file named by
//! `pause_file()` exists. It prints health changes, device changes (hashes
//! only), lock-to-release times, default-switch-to-audio times, permission
//! faults, and a summary with RSS and overruns. Stop early with Ctrl-C only
//! if you do not need the summary.

#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "macos")]
use std::time::Duration;
use std::time::Instant;

use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioSource};
#[cfg(target_os = "macos")]
use aftersight_audio::AudioDeviceId;
use aftersight_audio::{
    AudioChunk16k, AudioError, AudioEvent, AudioParts, AudioPipeline, AudioStore, AudioSystemState,
    ChunkTranscript, DeviceKind, PipelineConfig, VadFactory,
};
use aftersight_audio_macos::{
    MicConfig, MicParts, MicPermission, MicPlatform, MicSnapshot, MicSupervisor, Wake,
};
use aftersight_core::{AudioChunkId, TestClock};
#[cfg(target_os = "macos")]
use aftersight_core::{Clock, HealthState};

/// Keeps chunk start/end times only; never audio or text.
#[derive(Default)]
struct TimesStore {
    next: AtomicU64,
    spans: Mutex<Vec<(i64, i64)>>,
}

impl AudioStore for TimesStore {
    fn persist(&self, chunk: &AudioChunk16k) -> Result<AudioChunkId, AudioError> {
        self.spans.lock().unwrap().push((chunk.start_ts, chunk.end_ts()));
        Ok(AudioChunkId::from_raw(self.next.fetch_add(1, Ordering::Relaxed) as i64 + 1))
    }
    fn mark_transcribe_pending(&self, _: AudioChunkId) -> Result<(), AudioError> {
        Ok(())
    }
    fn next_pending(&self) -> Result<Option<AudioChunkId>, AudioError> {
        Ok(None)
    }
    fn load(&self, _: AudioChunkId) -> Result<AudioChunk16k, AudioError> {
        Err(AudioError::Store("the harness keeps no audio"))
    }
    fn store_transcript(&self, _: &ChunkTranscript) -> Result<(), AudioError> {
        Ok(())
    }
}

fn rss_mb() -> f64 {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok();
    let kb: f64 = output
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0.0);
    kb / 1024.0
}

fn args() -> (bool, u64) {
    let args: Vec<String> = std::env::args().collect();
    let mock = args.iter().any(|arg| arg == "--mock");
    let minutes = args
        .iter()
        .position(|arg| arg == "--minutes")
        .and_then(|i| args.get(i + 1))
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    (mock, minutes)
}

fn main() {
    let (mock, minutes) = args();
    if mock {
        mock_soak(minutes);
    } else {
        #[cfg(target_os = "macos")]
        real::run(minutes);
        #[cfg(not(target_os = "macos"))]
        eprintln!("real mode needs macOS; use --mock");
    }
}

// ---------------------------------------------------------------------------
// Mock soak: the pipeline and supervisor code paths, accelerated.
// ---------------------------------------------------------------------------

struct AlwaysAuthorized(MicSnapshot);

impl MicPlatform for AlwaysAuthorized {
    fn snapshot(&self, _: Instant) -> Option<MicSnapshot> {
        Some(self.0.clone())
    }
}

#[derive(Default)]
struct Unlocked;

impl AudioSystemState for Unlocked {
    fn mic_in_use_by_others(&self) -> bool {
        false
    }
    fn is_screen_locked(&self) -> bool {
        false
    }
    fn is_paused(&self) -> bool {
        false
    }
}

fn mock_soak(minutes: u64) {
    const RATE: usize = 48_000;
    let device = MockAudioSource::device("harness-mock-mic", DeviceKind::Mic, RATE as u32, 2);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let clock = Arc::new(TestClock::new(1_700_000_000_000));
    let store = Arc::new(TimesStore::default());
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt: Arc::new(CannedStt::new(&["harness"])),
        diarizer: None,
        gate: aftersight_audio::AudioGate::always(Arc::new(Unlocked)),
        store: store.clone(),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    let mut events = pipeline.subscribe();
    let mic = MicSupervisor::new(MicParts {
        pipeline: pipeline.clone(),
        platform: Arc::new(AlwaysAuthorized(MicSnapshot {
            permission: MicPermission::Authorized,
            devices: vec![device.clone()],
            default_input: Some(device.uid_hash),
            default_input_running: None,
        })),
        system: Arc::new(Unlocked),
        clock: clock.clone(),
        wake: Arc::new(Wake::default()),
        config: MicConfig::default(),
    });
    mic.set_enabled(true);
    mic.tick();

    // 4 s speech (square wave), 3 s silence, repeated; 10 ms callbacks.
    let period: Vec<f32> = (0..RATE * 7)
        .flat_map(|i| {
            let value = if i < RATE * 4 {
                if (i / 96) % 2 == 0 {
                    0.3
                } else {
                    -0.3
                }
            } else {
                0.0
            };
            [value, value]
        })
        .collect();
    let hundred_ms = RATE / 10 * 2;
    let started = Instant::now();
    let (mut overruns, mut warm_rss, mut samples) = (0_u64, 0.0, Vec::new());
    let total_steps = minutes * 600;
    for step in 0..total_steps {
        let offset = (step as usize % 70) * hundred_ms;
        source.deliver(&device.uid_hash, &period[offset..offset + hundred_ms], RATE / 100);
        clock.advance(100);
        pipeline.pump();
        pipeline.persist_ready();
        while pipeline.transcribe_next() {}
        if step % 3 == 0 {
            mic.tick();
        }
        while let Ok(event) = events.try_recv() {
            if let AudioEvent::Overrun { samples, .. } = event {
                overruns += samples;
            }
        }
        if step == 600 {
            warm_rss = rss_mb(); // after one simulated minute
        }
        if step % 6_000 == 0 {
            samples.push((step / 600, rss_mb()));
        }
    }
    let end_rss = rss_mb();
    let chunks = store.spans.lock().unwrap().len();
    for (minute, rss) in &samples {
        println!("  simulated minute {minute:>3}: RSS {rss:.1} MB");
    }
    println!(
        "mock soak: {minutes} simulated minutes in {:.1} s; chunks {chunks}; overruns {overruns}; \
         RSS after minute 1 {warm_rss:.1} MB, at end {end_rss:.1} MB, growth {:.1} MB; health {:?}",
        started.elapsed().as_secs_f64(),
        end_rss - warm_rss,
        mic.health().state,
    );
}

// ---------------------------------------------------------------------------
// Real microphone.
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod real {
    use std::ffi::c_char;
    use std::path::PathBuf;

    use aftersight_audio_macos::{device_is_running_somewhere, MacMicrophone, MicReason};
    use aftersight_core::SystemClock;

    use super::*;

    unsafe extern "C" {
        fn notify_register_check(name: *const c_char, out_token: *mut i32) -> u32;
        fn notify_get_state(token: i32, state: *mut u64) -> u32;
        fn notify_cancel(token: i32) -> u32;
    }

    fn screen_is_locked() -> bool {
        let (mut token, mut state) = (0_i32, 0_u64);
        // SAFETY: a NUL-terminated literal and writable outputs; a failed read
        // counts as locked so the harness never captures by mistake.
        if unsafe { notify_register_check(c"com.apple.screenIsLocked".as_ptr(), &raw mut token) }
            != 0
        {
            return true;
        }
        // SAFETY: `token` came from the successful register above.
        let read = unsafe { notify_get_state(token, &raw mut state) };
        // SAFETY: as above.
        unsafe { notify_cancel(token) };
        read != 0 || state != 0
    }

    pub fn pause_file() -> PathBuf {
        std::env::temp_dir().join("aftersight-mic-harness.pause")
    }

    struct HarnessState;

    impl AudioSystemState for HarnessState {
        fn mic_in_use_by_others(&self) -> bool {
            false
        }
        fn is_screen_locked(&self) -> bool {
            screen_is_locked()
        }
        fn is_paused(&self) -> bool {
            pause_file().exists()
        }
    }

    fn stamp(start: Instant) -> String {
        format!("[{:>8.1}s]", start.elapsed().as_secs_f64())
    }

    pub fn run(minutes: u64) {
        let start = Instant::now();
        let wake = Arc::new(Wake::default());
        let mic = MacMicrophone::new(Arc::clone(&wake)).expect("control thread");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let store = Arc::new(TimesStore::default());
        let system = Arc::new(HarnessState);
        let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
        let pipeline = AudioPipeline::new(AudioParts {
            source: Arc::new(mic.clone()),
            vad,
            stt: Arc::new(CannedStt::new(&[""])),
            diarizer: None,
            gate: aftersight_audio::AudioGate::always(system.clone()),
            store: store.clone(),
            clock: clock.clone(),
            config: PipelineConfig::default(),
        });
        let mut events = pipeline.subscribe();
        let supervisor = MicSupervisor::new(MicParts {
            pipeline: pipeline.clone(),
            platform: Arc::new(mic.clone()),
            system,
            clock: clock.clone(),
            wake,
            config: MicConfig::default(),
        });
        let _workers = pipeline.spawn_workers().expect("workers");
        supervisor.set_enabled(true);
        let worker = supervisor.spawn().expect("supervisor");
        println!(
            "{} harness: {minutes} min; pause by creating {}; permission now {:?}",
            stamp(start),
            pause_file().display(),
            aftersight_audio_macos::microphone_permission()
        );

        let deadline = start + Duration::from_secs(minutes * 60);
        let mut last_health = None;
        let (mut locked_since, mut lock_windows, mut release_ms) =
            (None::<(Instant, i64)>, Vec::new(), Vec::new());
        let mut waiting_release: Option<(Instant, AudioDeviceId)> = None;
        let mut last_device: Option<AudioDeviceId> = None;
        let mut default_seen: Option<AudioDeviceId> = None;
        let mut switch_from: Option<(Instant, AudioDeviceId)> = None;
        let mut revoked_at: Option<Instant> = None;
        let (mut overruns, mut chunks, mut rss) = (0_u64, 0_u64, vec![(0_u64, rss_mb())]);
        let mut next_rss = start + Duration::from_secs(60);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            let now = Instant::now();
            let health = supervisor.health();
            if last_health != Some(health) {
                println!(
                    "{} health {:?} {:?} device {:?}",
                    stamp(start),
                    health.state,
                    health.reason,
                    health.device
                );
                if health.state == HealthState::Faulted
                    && health.reason == Some(MicReason::PermissionRevoked)
                {
                    if let Some(at) = revoked_at.take() {
                        println!(
                            "{} permission revoked -> Faulted in {} ms",
                            stamp(start),
                            at.elapsed().as_millis()
                        );
                    }
                }
                last_health = Some(health);
            }
            if health.state == HealthState::Running {
                last_device = health.device;
            }
            // Lock windows and lock -> device released.
            let locked = screen_is_locked();
            match (locked, locked_since) {
                (true, None) => {
                    locked_since = Some((now, clock.now_ms()));
                    if let Some(device) = last_device {
                        waiting_release = Some((now, device));
                    }
                    println!("{} screen locked", stamp(start));
                }
                (false, Some((_, since_ts))) => {
                    lock_windows.push((since_ts, clock.now_ms()));
                    locked_since = None;
                    println!("{} screen unlocked", stamp(start));
                }
                _ => {}
            }
            if let Some((since, device)) = waiting_release {
                if device_is_running_somewhere(&device) == Some(false) {
                    let ms = since.elapsed().as_millis();
                    release_ms.push(ms);
                    println!(
                        "{} lock -> microphone released (not running anywhere) in {ms} ms",
                        stamp(start)
                    );
                    waiting_release = None;
                } else if since.elapsed() > Duration::from_secs(10) {
                    println!("{} lock -> microphone STILL running after 10 s", stamp(start));
                    waiting_release = None;
                }
            }
            // Default input switches and permission, as the OS reports them.
            if let Some(snapshot) = mic.snapshot(Instant::now() + Duration::from_secs(2)) {
                if snapshot.default_input != default_seen {
                    if let (Some(_), Some(new)) = (default_seen, snapshot.default_input) {
                        switch_from = Some((now, new));
                        println!("{} default input -> {new:?}", stamp(start));
                    }
                    default_seen = snapshot.default_input;
                }
                if snapshot.permission != MicPermission::Authorized
                    && revoked_at.is_none()
                    && health.state != HealthState::Faulted
                {
                    revoked_at = Some(now);
                    println!("{} permission now {:?}", stamp(start), snapshot.permission);
                }
            }
            if let Some((since, new)) = switch_from {
                let delivering = pipeline
                    .health(&new)
                    .and_then(|h| h.last_buffer_at)
                    .is_some_and(|at| at >= clock.now_ms() - since.elapsed().as_millis() as i64);
                if delivering && health.device == Some(new) {
                    println!(
                        "{} capture on the new default in {} ms",
                        stamp(start),
                        since.elapsed().as_millis()
                    );
                    switch_from = None;
                }
            }
            while let Ok(event) = events.try_recv() {
                match event {
                    AudioEvent::DeviceChanged { device, change } => {
                        println!("{} DeviceChanged {device:?} {change:?}", stamp(start));
                    }
                    AudioEvent::Overrun { samples, .. } => {
                        overruns += samples;
                        println!("{} OVERRUN {samples} samples", stamp(start));
                    }
                    AudioEvent::ChunkPersisted { .. } => chunks += 1,
                    _ => {}
                }
            }
            if now >= next_rss {
                let minute = start.elapsed().as_secs() / 60;
                let mb = rss_mb();
                rss.push((minute, mb));
                let counters = mic.stream_counters();
                println!(
                    "{} minute {minute}: RSS {mb:.1} MB, chunks {chunks}, overruns {overruns}, callbacks {}, render errors {}, oversize {}",
                    stamp(start),
                    counters.callbacks.load(Ordering::Relaxed),
                    counters.render_errors.load(Ordering::Relaxed),
                    counters.oversize.load(Ordering::Relaxed),
                );
                next_rss += Duration::from_secs(60);
            }
        }
        drop(worker);
        if let Some((_, since_ts)) = locked_since {
            lock_windows.push((since_ts, clock.now_ms()));
        }
        // Chunks whose audio reaches into a lock window (300 ms grace for
        // speech that was already flowing when the lock landed).
        let during_lock = store
            .spans
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, e)| lock_windows.iter().any(|(from, to)| *e > from + 300 && *s < *to))
            .count();
        let first = rss.get(1).map_or(rss[0].1, |r| r.1);
        let last = rss.last().map_or(0.0, |r| r.1);
        let counters = mic.stream_counters();
        println!(
            "SUMMARY: {:.1} min; chunks {chunks}; chunks with audio inside a lock {during_lock}; overruns {overruns}; \
             render errors {}; oversize {}; lock->release ms {release_ms:?}; RSS minute 1 {first:.1} MB, end {last:.1} MB, growth {:.1} MB; \
             abandoned control calls {}",
            start.elapsed().as_secs_f64() / 60.0,
            counters.render_errors.load(Ordering::Relaxed),
            counters.oversize.load(Ordering::Relaxed),
            last - first,
            mic.stats().abandoned.load(Ordering::Relaxed),
        );
    }
}
