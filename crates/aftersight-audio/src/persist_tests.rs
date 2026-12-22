//! Prompt 08: the audio gate, Ogg/Opus, and the database-backed store.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_lossless
)] // Test arithmetic on small, known values.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_config::AudioMode;
use aftersight_core::{AudioDropReason, Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};

use crate::codec::{decode_ogg_opus, encode_ogg_opus, BufferPool};
use crate::mock::{CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState};
use crate::{
    AudioChunk16k, AudioDeviceId, AudioError, AudioGate, AudioParts, AudioPipeline, AudioStore,
    DbAudioStore, DeviceKind, GatePolicy, PipelineConfig, VadFactory,
};

const RATE: u32 = 48_000;
/// 2023-11-14T22:13:20Z.
const START_TS: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------- gate --

fn gate(policy: GatePolicy) -> (AudioGate, Arc<MockSystemState>, Arc<Metrics>) {
    let system = Arc::new(MockSystemState::default());
    let metrics = Arc::new(Metrics::new());
    (AudioGate::new(system.clone(), metrics.clone(), policy), system, metrics)
}

#[test]
fn the_default_gate_is_closed() {
    let (gate, _, metrics) = gate(GatePolicy::default());
    assert_eq!(gate.check(DeviceKind::Mic), Err(AudioDropReason::NoConsent));
    assert!(!gate.admit(DeviceKind::Mic, 250));
    assert_eq!(metrics.snapshot().audio_dropped_no_consent, 250);
}

#[test]
fn every_reason_closes_the_gate_in_order_and_is_counted() {
    let (gate, system, metrics) = gate(GatePolicy::recording(AudioMode::MeetingsOnly));
    let check = |kind| gate.check(kind);
    assert_eq!(check(DeviceKind::Mic), Err(AudioDropReason::NoMeeting));
    gate.set_policy(|policy| policy.in_meeting = true);
    assert_eq!(check(DeviceKind::Mic), Ok(()));
    // Other people's voices wait for the meeting consent notice.
    assert_eq!(check(DeviceKind::System), Err(AudioDropReason::NoMeetingConsent));
    gate.set_policy(|policy| policy.meeting_notice = true);
    assert_eq!(check(DeviceKind::System), Ok(()));
    gate.set_policy(|policy| policy.excluded = true);
    assert_eq!(check(DeviceKind::Mic), Err(AudioDropReason::Excluded));
    gate.set_policy(|policy| policy.muted = true);
    assert_eq!(check(DeviceKind::Mic), Err(AudioDropReason::Muted));
    system.set_locked(true);
    assert_eq!(check(DeviceKind::Mic), Err(AudioDropReason::Locked));
    system.set_paused(true);
    assert_eq!(check(DeviceKind::Mic), Err(AudioDropReason::Paused));
    gate.set_policy(|policy| policy.consent = false);
    assert_eq!(check(DeviceKind::Mic), Err(AudioDropReason::NoConsent));

    // mic_only keeps the mic and drops system audio.
    gate.set_policy(|policy| *policy = GatePolicy::recording(AudioMode::MicOnly));
    system.set_locked(false);
    system.set_paused(false);
    assert!(gate.admit(DeviceKind::Mic, 100));
    assert!(!gate.admit(DeviceKind::System, 100));
    // always needs no meeting.
    gate.set_policy(|policy| policy.mode = AudioMode::Always);
    assert!(gate.admit(DeviceKind::System, 100));

    let counted = |reason| {
        let (gate, system, metrics) = gate_for(reason);
        let _ = system;
        assert!(!gate.admit(DeviceKind::System, 40));
        metrics.snapshot()
    };
    let snap = counted(AudioDropReason::Paused);
    assert_eq!(snap.audio_dropped_paused, 40);
    assert_eq!(counted(AudioDropReason::Locked).audio_dropped_locked, 40);
    assert_eq!(counted(AudioDropReason::Muted).audio_dropped_muted, 40);
    assert_eq!(counted(AudioDropReason::Excluded).audio_dropped_excluded, 40);
    assert_eq!(counted(AudioDropReason::NoMeeting).audio_dropped_no_meeting, 40);
    assert_eq!(counted(AudioDropReason::MicOnly).audio_dropped_mic_only, 40);
    let notice = counted(AudioDropReason::NoMeetingConsent);
    assert_eq!(notice.audio_dropped_no_meeting_consent, 40);
    let declined = counted(AudioDropReason::MeetingDeclined);
    assert_eq!(declined.audio_dropped_meeting_declined, 40);
    let playing = counted(AudioDropReason::ExcludedAppActive);
    assert_eq!(playing.audio_dropped_excluded_app_active, 40);
    assert_eq!(metrics.snapshot().audio_dropped_mic_only, 100);
}

#[test]
fn an_excluded_app_playing_closes_system_audio_only() {
    let (gate, _system, _) = gate(GatePolicy::recording(AudioMode::Always));
    gate.set_policy(|policy| policy.excluded_app_audio = true);
    assert_eq!(gate.check(DeviceKind::Mic), Ok(()));
    assert_eq!(gate.check(DeviceKind::System), Err(AudioDropReason::ExcludedAppActive));
    // A finished system chunk is not written while the app plays.
    assert_eq!(gate.check_chunk(DeviceKind::System, None), Err(AudioDropReason::ExcludedAppActive));
    gate.set_policy(|policy| policy.excluded_app_audio = false);
    assert_eq!(gate.check(DeviceKind::System), Ok(()));
}

#[test]
fn a_chunk_heard_in_a_meeting_is_kept_after_it_ends_unless_another_reason_holds() {
    let (gate, system, _) = gate(GatePolicy::recording(AudioMode::MeetingsOnly));
    let meeting = Some(aftersight_core::MeetingId::from(1));
    assert_eq!(gate.check_chunk(DeviceKind::Mic, None), Err(AudioDropReason::NoMeeting));
    assert_eq!(gate.check_chunk(DeviceKind::Mic, meeting), Ok(()));
    gate.set_policy(|policy| policy.muted = true);
    assert_eq!(gate.check_chunk(DeviceKind::Mic, meeting), Err(AudioDropReason::Muted));
    gate.set_policy(|policy| policy.muted = false);
    system.set_paused(true);
    assert_eq!(gate.check_chunk(DeviceKind::Mic, meeting), Err(AudioDropReason::Paused));
    system.set_paused(false);
    // System audio heard in a meeting needs that meeting's notice, even
    // once it has ended (Prompt 12).
    assert_eq!(
        gate.check_chunk(DeviceKind::System, meeting),
        Err(AudioDropReason::NoMeetingConsent)
    );
    gate.set_policy(|policy| policy.noticed = meeting);
    assert_eq!(gate.check_chunk(DeviceKind::System, meeting), Ok(()));
    let other = Some(aftersight_core::MeetingId::from(2));
    assert_eq!(gate.check_chunk(DeviceKind::System, other), Err(AudioDropReason::NoMeetingConsent));
    // A declined meeting's chunks are never written, whatever else holds.
    gate.set_policy(|policy| policy.declined = meeting);
    assert_eq!(gate.check_chunk(DeviceKind::Mic, meeting), Err(AudioDropReason::MeetingDeclined));
    assert_eq!(gate.check_chunk(DeviceKind::Mic, other), Ok(()));
    gate.set_policy(|policy| policy.mode = AudioMode::MicOnly);
    assert_eq!(gate.check_chunk(DeviceKind::System, other), Err(AudioDropReason::MicOnly));
}

fn gate_for(reason: AudioDropReason) -> (AudioGate, Arc<MockSystemState>, Arc<Metrics>) {
    let (gate, system, metrics) = gate(GatePolicy::recording(AudioMode::Always));
    match reason {
        AudioDropReason::Paused => system.set_paused(true),
        AudioDropReason::Locked => system.set_locked(true),
        AudioDropReason::Muted => gate.set_policy(|policy| policy.muted = true),
        AudioDropReason::Excluded => gate.set_policy(|policy| policy.excluded = true),
        AudioDropReason::NoMeeting => {
            gate.set_policy(|policy| policy.mode = AudioMode::MeetingsOnly);
        }
        AudioDropReason::MicOnly => gate.set_policy(|policy| policy.mode = AudioMode::MicOnly),
        AudioDropReason::NoConsent => gate.set_policy(|policy| policy.consent = false),
        AudioDropReason::NoMeetingConsent => gate.set_policy(|policy| policy.in_meeting = true),
        AudioDropReason::MeetingDeclined => gate.set_policy(|policy| policy.dont_record = true),
        AudioDropReason::ExcludedAppActive => {
            gate.set_policy(|policy| policy.excluded_app_audio = true);
        }
    }
    (gate, system, metrics)
}

// ------------------------------------------------------ gated pipeline --

/// 48 kHz mono: a 0.3 square wave for speech, zeros for silence.
fn script(runs: &[(bool, u64)]) -> Vec<f32> {
    let mut out = Vec::new();
    for &(speech, ms) in runs {
        for i in 0..u64::from(RATE) * ms / 1_000 {
            out.push(if !speech {
                0.0
            } else if i % 96 < 48 {
                0.3
            } else {
                -0.3
            });
        }
    }
    out
}

struct GatedRig {
    source: Arc<MockAudioSource>,
    store: Arc<MockAudioStore>,
    clock: Arc<TestClock>,
    gate: AudioGate,
    system: Arc<MockSystemState>,
    metrics: Arc<Metrics>,
    pipeline: AudioPipeline,
    device: crate::AudioDeviceInfo,
}

fn gated_rig(kind: DeviceKind, policy: GatePolicy) -> GatedRig {
    let device = MockAudioSource::device("rig-device", kind, RATE, 1);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(START_TS));
    let (gate, system, metrics) = gate(policy);
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt: Arc::new(CannedStt::new(&["words"])),
        diarizer: None,
        gate: gate.clone(),
        store: store.clone(),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    pipeline.start_device(&device).expect("start");
    GatedRig { source, store, clock, gate, system, metrics, pipeline, device }
}

impl GatedRig {
    /// Delivers `audio` in 100 ms blocks, pumping each; persists when asked.
    fn play(&self, audio: &[f32], persist: bool) {
        for piece in audio.chunks(RATE as usize / 10) {
            self.source.deliver(&self.device.uid_hash, piece, 480);
            self.clock.advance(100);
            self.pipeline.pump();
            if persist {
                self.pipeline.persist_ready();
            }
        }
    }
}

#[test]
fn audio_outside_a_meeting_is_dropped_and_counted_then_kept_in_one() {
    let rig = gated_rig(DeviceKind::Mic, GatePolicy::recording(AudioMode::MeetingsOnly));
    rig.play(&script(&[(true, 3_000), (false, 1_000)]), true);
    assert!(rig.store.chunks().is_empty(), "nothing is kept outside a meeting");
    let dropped = rig.metrics.snapshot().audio_dropped_no_meeting;
    assert!((3_900..=4_000).contains(&dropped), "dropped {dropped} ms");

    rig.gate.set_policy(|policy| policy.in_meeting = true);
    rig.play(&script(&[(true, 3_000), (false, 1_000)]), true);
    assert_eq!(rig.store.chunks().len(), 1, "speech in a meeting is kept");
    assert_eq!(rig.metrics.snapshot().audio_dropped_no_meeting, dropped);
}

#[test]
fn system_audio_in_mic_only_mode_is_dropped() {
    let rig = gated_rig(DeviceKind::System, GatePolicy::recording(AudioMode::MicOnly));
    rig.play(&script(&[(true, 2_000), (false, 1_000)]), true);
    assert_eq!(rig.store.chunks().len(), 0);
    assert!(rig.metrics.snapshot().audio_dropped_mic_only >= 2_900);
}

#[test]
fn a_chunk_cut_before_a_pause_is_not_written_during_it() {
    let rig = gated_rig(DeviceKind::Mic, GatePolicy::recording(AudioMode::Always));
    // The chunk is cut (600 ms of silence) but not yet persisted.
    rig.play(&script(&[(true, 2_000), (false, 1_000)]), false);
    rig.system.set_paused(true);
    rig.pipeline.persist_ready();
    assert_eq!(rig.store.chunks().len(), 0);
    let stats = rig.pipeline.stats();
    assert_eq!(stats.dropped_gated_chunks.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(rig.metrics.snapshot().audio_dropped_paused >= 2_000);
}

// --------------------------------------------------------------- codec --

/// A voiced, speech-like test signal: 140 Hz with harmonics, vibrato, and
/// syllable-rate amplitude changes.
fn voiced(seconds: f32) -> Vec<f32> {
    let count = (seconds * 16_000.0) as usize;
    let mut phase = 0.0_f32;
    (0..count)
        .map(|i| {
            let t = i as f32 / 16_000.0;
            phase += 2.0
                * std::f32::consts::PI
                * 140.0
                * (1.0 + 0.03 * (2.0 * std::f32::consts::PI * 5.0 * t).sin())
                / 16_000.0;
            let envelope = 0.55 + 0.45 * (2.0 * std::f32::consts::PI * 4.0 * t).sin();
            let value: f32 = (1..=8).map(|k| (phase * k as f32).sin() / k as f32).sum();
            0.25 * envelope * value
        })
        .collect()
}

fn snr_db(reference: &[f32], decoded: &[f32]) -> f64 {
    assert_eq!(reference.len(), decoded.len());
    let signal: f64 = reference.iter().map(|v| f64::from(*v).powi(2)).sum();
    let noise: f64 = reference.iter().zip(decoded).map(|(a, b)| f64::from(a - b).powi(2)).sum();
    10.0 * (signal / noise.max(1e-12)).log10()
}

#[test]
fn ogg_opus_round_trips_with_the_exact_length_and_good_snr() {
    let pool = BufferPool::new(2);
    let samples = voiced(5.0);
    let stream = encode_ogg_opus(&samples, 7, &pool).expect("encode");
    assert!(stream.starts_with(b"OggS"));
    assert!(stream.windows(8).any(|window| window == b"OpusHead"));
    let decoded = decode_ogg_opus(&stream).expect("decode");
    assert_eq!(decoded.len(), samples.len(), "pre-skip and end trim give back every sample");
    let snr = snr_db(&samples, &decoded);
    assert!(snr > 20.0, "SNR {snr:.1} dB");
    // 24 kbps VBR: about 3 KB per second, Ogg framing included.
    let per_second = stream.len() as f64 / 5.0;
    eprintln!("ogg/opus: SNR {snr:.1} dB, {per_second:.0} bytes/s");
    assert!(per_second < 3_400.0, "{per_second:.0} bytes/s");
}

#[test]
fn an_hour_of_speech_like_audio_is_under_12_mb_encrypted() {
    let pool = BufferPool::new(1);
    let minute = voiced(60.0);
    let stream = encode_ogg_opus(&minute, 1, &pool).expect("encode");
    // ASM1 adds a header and a 16-byte tag per 64 KiB chunk.
    let sealed = stream.len() as u64
        + aftersight_crypto::ASM1_HEADER_LEN as u64
        + 16 * (stream.len() as u64 / 65_536 + 1);
    let hour = sealed * 60;
    eprintln!("an hour of speech-like audio, sealed: {hour} bytes");
    assert!(hour < 12_000_000, "an hour would be {hour} bytes");
}

#[test]
fn malformed_streams_are_refused() {
    let pool = BufferPool::new(1);
    let stream = encode_ogg_opus(&voiced(1.0), 3, &pool).expect("encode");
    assert!(decode_ogg_opus(b"").is_err());
    assert!(decode_ogg_opus(b"RIFF....WAVEfmt ").is_err());
    assert!(decode_ogg_opus(&stream[..stream.len() / 2]).is_err(), "a truncated stream");
    let mut stereo = stream.to_vec();
    let head = stereo.windows(8).position(|w| w == b"OpusHead").expect("head");
    stereo[head + 9] = 2;
    assert!(
        decode_ogg_opus(&stereo).is_err(),
        "a changed header fails the page CRC or the mono check"
    );
    assert_eq!(
        encode_ogg_opus(&[], 1, &pool).err(),
        Some(AudioError::Format("no audio to encode"))
    );
}

#[test]
fn pooled_buffers_come_back_empty_and_are_reused() {
    let pool = BufferPool::new(1);
    let first = encode_ogg_opus(&voiced(1.0), 1, &pool).expect("encode");
    assert!(!first.is_empty());
    assert_eq!(pool.idle(), 0);
    drop(first);
    assert_eq!(pool.idle(), 1);
    let again = pool.take();
    assert!(again.is_empty(), "a reused buffer holds nothing");
    drop(again);
    let (a, b) = (pool.take(), pool.take());
    drop(a);
    drop(b);
    assert_eq!(pool.idle(), 1, "the pool keeps at most `keep` buffers");
}

// --------------------------------------------------------------- store --

struct StoreRig {
    runtime: tokio::runtime::Runtime,
    db: CaptureDb,
    media: PathBuf,
    gate: AudioGate,
    system: Arc<MockSystemState>,
    metrics: Arc<Metrics>,
    _dir: tempfile::TempDir,
}

fn store_rig() -> StoreRig {
    let dir = tempfile::tempdir().expect("temp");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).expect("data");
    let media = data.join("media");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let master = MasterKey::generate().expect("rng");
    let key = |class| derive_key(&master, class, b"").expect("key");
    let db = runtime.block_on(async {
        CaptureDb::open(
            &data,
            &key(KeyClass::Db),
            WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(NopMediaCleanup),
            "0.2.0-audio-test",
            &TestClock::new(START_TS),
            Arc::new(Metrics::new()),
            2,
        )
        .expect("db")
    });
    let (gate, system, metrics) = gate(GatePolicy::recording(AudioMode::Always));
    StoreRig { runtime, db, media, gate, system, metrics, _dir: dir }
}

impl StoreRig {
    fn store(&self) -> DbAudioStore {
        DbAudioStore::new(
            self.runtime.handle().clone(),
            self.db.writer().clone(),
            &self.media,
            self.gate.clone(),
        )
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        walk(&self.media, &mut out);
        out
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn chunk(kind: DeviceKind, seconds: f32) -> AudioChunk16k {
    AudioChunk16k {
        device: AudioDeviceId::from_uid("BuiltInMicrophoneDevice"),
        kind,
        start_ts: START_TS,
        samples: voiced(seconds).into(),
        speech_ms: (seconds * 900.0) as u64,
        speech_spans: vec![(0, (seconds * 900.0) as u32)].into(),
        meeting: None,
    }
}

#[test]
fn a_stored_chunk_is_sealed_private_and_reads_back() {
    let rig = store_rig();
    let store = rig.store();
    let original = chunk(DeviceKind::Mic, 3.0);
    let id = store.persist(&original).expect("persist");

    let files = rig.files();
    assert_eq!(files.len(), 1);
    let file = &files[0];
    let relative =
        file.strip_prefix(&rig.media).expect("under media").to_string_lossy().into_owned();
    assert!(relative.starts_with("audio/2023/11/14/"), "{relative}");
    assert!(relative.ends_with(&format!("/{}.asm", id.as_raw())), "{relative}");
    assert_eq!(std::fs::metadata(file).expect("meta").permissions().mode() & 0o777, 0o600);
    let mut parent = file.parent().expect("parent");
    while parent != rig.media {
        assert_eq!(
            std::fs::metadata(parent).expect("meta").permissions().mode() & 0o777,
            0o700,
            "{}",
            parent.display()
        );
        parent = parent.parent().expect("parent");
    }
    let sealed = std::fs::read(file).expect("read");
    assert!(sealed.starts_with(b"ASM1"));
    assert!(!sealed.windows(4).any(|window| window == b"OggS"), "no plaintext Ogg on disk");
    assert!(!sealed.windows(4).any(|window| window == b"Opus"));

    let mut ogg = Vec::new();
    store.decrypt_audio_stream(id).expect("stream").read_to_end(&mut ogg).expect("read");
    assert!(ogg.starts_with(b"OggS"));
    let decoded = decode_ogg_opus(&ogg).expect("decode");
    assert!(snr_db(&original.samples, &decoded) > 20.0);

    let loaded = store.load(id).expect("load");
    assert_eq!(
        (loaded.device, loaded.kind, loaded.start_ts),
        (original.device, original.kind, original.start_ts)
    );
    assert_eq!(loaded.samples.len(), original.samples.len());
    assert_eq!(loaded.speech_ms, original.speech_ms);
    assert_eq!(loaded.speech_spans, original.speech_spans, "VAD spans round-trip with the chunk");

    // The async form, as the API uses it.
    let writer = rig.db.writer().clone();
    let reader = rig
        .runtime
        .block_on(crate::decrypt_audio_stream(&writer, &rig.media, id))
        .expect("async open");
    drop(reader);
    assert!(store.decrypt_audio_stream(aftersight_core::AudioChunkId::from_raw(12_345)).is_err());
    assert_eq!(store.pool().idle(), 1, "plaintext buffers went back to the pool");
}

#[test]
fn a_failed_row_insert_deletes_the_file() {
    let rig = store_rig();
    let store = rig.store();
    let original = chunk(DeviceKind::Mic, 2.0);
    store.pin_device_row(original.device, 999_999);
    let result = store.persist(&original);
    assert!(matches!(result, Err(AudioError::Store(_))), "{result:?}");
    assert!(rig.files().is_empty(), "the encrypted file is removed with its failed row");
}

#[test]
fn the_store_asks_the_gate_before_writing() {
    let rig = store_rig();
    let store = rig.store();
    rig.system.set_locked(true);
    assert_eq!(store.persist(&chunk(DeviceKind::Mic, 2.0)), Err(AudioError::Gated));
    assert_eq!(rig.files().len(), 0);
    assert_eq!(rig.metrics.snapshot().audio_dropped_locked, 2_000);
}

#[test]
fn the_startup_sweep_removes_planted_audio_files() {
    let rig = store_rig();
    let store = rig.store();
    let id = store.persist(&chunk(DeviceKind::System, 2.0)).expect("persist");
    let kept = rig.files().pop().expect("stored file");
    let planted =
        [rig.media.join("audio/2023/11/14/1/42.asm"), rig.media.join("audio/2024/01/01/9/7.asm")];
    for path in &planted {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, b"orphan").expect("plant");
    }
    let removed = rig.runtime.block_on(rig.db.reconcile_media(&rig.media)).expect("sweep");
    assert_eq!(removed, 2);
    assert!(kept.exists());
    assert!(planted.iter().all(|path| !path.exists()));
    assert!(store.load(id).is_ok());
}

#[test]
fn chunk_ids_never_reuse_a_file() {
    let rig = store_rig();
    let (first, second) = (rig.store(), rig.store());
    let a = first.persist(&chunk(DeviceKind::Mic, 1.5)).expect("first");
    // A second store on the same writer starts its sequence again.
    let b = second.persist(&chunk(DeviceKind::Mic, 1.5)).expect("second");
    assert_ne!(a, b);
    assert_eq!(rig.files().len(), 2);
    assert!(first.load(a).is_ok() && first.load(b).is_ok());
}

#[test]
fn the_store_refuses_to_block_an_async_thread() {
    let rig = store_rig();
    let store = rig.store();
    let result = rig.runtime.block_on(async { store.persist(&chunk(DeviceKind::Mic, 1.0)) });
    assert!(matches!(result, Err(AudioError::Store(_))));
    assert_eq!(rig.files().len(), 0);
}

#[test]
fn vad_settings_are_checked() {
    use crate::VadConfig;
    assert!(VadConfig::default().validate().is_ok());
    for bad in [
        VadConfig { threshold: 1.5, ..VadConfig::default() },
        VadConfig { negative_threshold: 0.9, ..VadConfig::default() },
        VadConfig { threshold: f32::NAN, ..VadConfig::default() },
        VadConfig { hangover_ms: 60_000, ..VadConfig::default() },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}

// ---------------------------------------------------------- transcripts --

fn scrubbed_segment(start_ts: i64, text: &str) -> crate::types::ScrubbedSegment {
    crate::types::ScrubbedSegment {
        start_ts,
        end_ts: start_ts + 1_500,
        text: text.to_owned(),
        redaction_count: usize::from(text.contains("[REDACTED:")),
        avg_logprob: -0.25,
        no_speech_prob: 0.05,
        speaker: None,
        speaker_confidence: None,
        kind: DeviceKind::Mic,
        is_self: true,
    }
}

fn transcript_state(rig: &StoreRig, id: aftersight_core::AudioChunkId) -> String {
    let raw = id.as_raw();
    rig.runtime
        .block_on(rig.db.reader().read(move |conn| {
            conn.query_row(
                "SELECT transcribe_state FROM audio_chunks WHERE id = ?1",
                [raw],
                |row| row.get(0),
            )
            .map_err(|_| aftersight_db::DbError::Operation)
        }))
        .expect("state")
}

#[test]
fn a_transcript_is_stored_searchable_with_its_engine_and_marks_the_chunk_done() {
    let rig = store_rig();
    let store = rig.store();
    let original = chunk(DeviceKind::Mic, 3.0);
    let id = store.persist(&original).expect("persist");
    assert_eq!(transcript_state(&rig, id), "queued");
    let transcript = crate::types::ChunkTranscript {
        chunk: id,
        segments: vec![
            scrubbed_segment(original.start_ts, "the quarterly forecast is ready"),
            scrubbed_segment(original.start_ts + 1_500, "my card number is [REDACTED:CREDITCARD]"),
        ],
        speakers: Vec::new(),
        engine: "whisper",
        model_id: "whisper-small".to_owned(),
    };
    store.store_transcript(&transcript).expect("store");
    assert_eq!(transcript_state(&rig, id), "done");
    let rows: Vec<(String, String, String, i64)> = rig
        .runtime
        .block_on(rig.db.reader().read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT t.text, t.engine, t.model_id, t.redaction_count FROM transcript_fts f
                     JOIN transcripts t ON t.id = f.rowid
                     WHERE transcript_fts MATCH 'forecast OR card' ORDER BY t.start_ts",
                )
                .map_err(|_| aftersight_db::DbError::Operation)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map_err(|_| aftersight_db::DbError::Operation)?;
            rows.collect::<Result<_, _>>().map_err(|_| aftersight_db::DbError::Operation)
        }))
        .expect("search");
    assert_eq!(rows.len(), 2, "both segments are searchable");
    assert_eq!(rows[0].1, "whisper");
    assert_eq!(rows[0].2, "whisper-small");
    assert_eq!(rows[1].3, 1);
    // Stored twice: refused, nothing duplicated.
    assert!(store.store_transcript(&transcript).is_err());
    // A cloud or unknown engine is never stored.
    let other = store.persist(&chunk(DeviceKind::Mic, 2.0)).expect("persist");
    let cloud = crate::types::ChunkTranscript { chunk: other, engine: "cloud", ..transcript };
    assert!(matches!(store.store_transcript(&cloud), Err(AudioError::Store(_))));
}

#[test]
fn pending_chunks_go_to_the_backfill_and_survive_a_restart() {
    let rig = store_rig();
    let store = rig.store();
    let first = store.persist(&chunk(DeviceKind::Mic, 2.0)).expect("persist");
    let second = store.persist(&chunk(DeviceKind::System, 2.0)).expect("persist");
    assert_eq!(
        store.next_pending().expect("pending"),
        None,
        "queued chunks belong to the STT queue"
    );
    store.mark_transcribe_pending(second).expect("mark");
    assert_eq!(store.next_pending().expect("pending"), Some(second));
    assert_eq!(transcript_state(&rig, second), "queued", "claimed by this backfill");
    assert_eq!(store.next_pending().expect("pending"), None);
    // A restart: the in-memory STT queue is gone; everything queued is pending again.
    assert_eq!(store.requeue_after_restart().expect("requeue"), 2);
    assert_eq!(store.next_pending().expect("pending"), Some(first), "oldest first");
    // A loaded backfill chunk carries its VAD spans back.
    let loaded = store.load(first).expect("load");
    assert!(!loaded.speech_spans.is_empty());
}
