//! Speakers across chunks (Prompt 10, ADR 0033).
//!
//! The diarizer numbers speakers within one chunk. The tracker matches them
//! to the speakers of the chunk's scope: one scope per meeting, and one for
//! audio outside meetings ("ambient"). Each scope has a random 63-bit token
//! (not a secret: it only keeps scopes apart, also across runs and clock
//! changes);
//! its speakers are "Speaker 1", "Speaker 2", ... in order of first voice.
//!
//! - Matching is greedy and one-to-one per chunk: the most similar (chunk
//!   speaker, scope speaker) pair first, cosine similarity of voiceprints at
//!   least [`TrackerConfig::match_threshold`]; anything left is a new speaker.
//!   A scope speaker's centroid is the duration-weighted mean of its chunks.
//! - Mic and system-audio speakers are separate pools: a remote voice played
//!   through the speakers is never merged with a person at the mic.
//! - Device prior: the one voice of a mic chunk is the user, unless the scope
//!   already has one. System-audio speakers are never the user.
//! - With `audio.remember_speakers` on, a new scope starts from the
//!   remembered speakers, so a voice heard in an earlier meeting gets the
//!   same row. Off, every scope starts empty and its voiceprints are deleted
//!   when it ends: labels are per meeting only.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_config::{AudioSettings, ConsentSettings, BIOMETRIC_NOTICE_VERSION};
use aftersight_core::MeetingId;

use crate::diarize::{cosine, normalized};
use crate::types::{ChunkSpeaker, DeviceKind, RememberedVoice, SpeakerKey, Turn};

/// Tracker settings.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerConfig {
    /// A chunk speaker joins a scope speaker at this cosine similarity or above.
    pub match_threshold: f32,
    /// `audio.remember_speakers`.
    pub remember: bool,
    /// The ambient scope ends after this long with no chunk.
    pub ambient_idle: Duration,
}

impl TrackerConfig {
    /// From the settings. Voiceprints are remembered across meetings only
    /// with `audio.remember_speakers` on *and* the biometric notice
    /// acknowledged: validation already refuses one without the other, and
    /// this holds even if it was bypassed.
    #[must_use]
    pub fn from_settings(audio: &AudioSettings, consent: &ConsentSettings) -> Self {
        Self {
            remember: audio.remember_speakers
                && consent.biometric_notice_version >= BIOMETRIC_NOTICE_VERSION,
            ..Self::default()
        }
    }
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self { match_threshold: 0.6, remember: false, ambient_idle: Duration::from_mins(10) }
    }
}

struct Tracked {
    key: SpeakerKey,
    kind: DeviceKind,
    centroid: Vec<f32>,
    /// Seconds of speech behind the centroid, capped so it can still adapt.
    weight: f32,
    is_self: bool,
    remembered: bool,
}

struct Scope {
    token: i64,
    speakers: Vec<Tracked>,
    next_ordinal: u32,
    last_used: Instant,
}

impl Scope {
    fn has_self(&self) -> bool {
        self.speakers.iter().any(|speaker| speaker.is_self)
    }
}

/// Most seconds of speech a centroid weighs.
const MAX_WEIGHT: f32 = 120.0;

/// See the module docs.
pub struct SpeakerTracker {
    config: TrackerConfig,
    scopes: Mutex<HashMap<Option<MeetingId>, Scope>>,
}

impl std::fmt::Debug for SpeakerTracker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scopes = self.scopes.lock().map_or(0, |scopes| scopes.len());
        formatter
            .debug_struct("SpeakerTracker")
            .field("config", &self.config)
            .field("scopes", &scopes)
            .finish()
    }
}

/// The tracker's answer for one chunk.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Assignment {
    /// The chunk's speakers.
    pub speakers: Vec<ChunkSpeaker>,
    /// For each diarizer local speaker, its index in `speakers`.
    pub local: HashMap<u32, usize>,
}

impl SpeakerTracker {
    /// A tracker with no scope open.
    #[must_use]
    pub fn new(config: TrackerConfig) -> Self {
        Self { config, scopes: Mutex::new(HashMap::new()) }
    }

    /// Whether remembered speakers are used.
    #[must_use]
    pub const fn remembers(&self) -> bool {
        self.config.remember
    }

    /// A random positive token. `RandomState` keys come from the operating
    /// system's random source (once per process, then stepped per instance),
    /// so tokens differ across scopes, runs, and clock changes.
    fn token() -> i64 {
        let bits = RandomState::new().hash_one(0x5eed_u32) >> 1;
        i64::try_from(bits).unwrap_or(i64::MAX).max(1)
    }

    /// Matches a chunk's turns to its scope's speakers. `remembered` is read
    /// only when the scope opens (and only with remembering on).
    pub fn assign(
        &self,
        kind: DeviceKind,
        meeting: Option<MeetingId>,
        turns: &[Turn],
        now: Instant,
        remembered: impl FnOnce() -> Vec<RememberedVoice>,
    ) -> Assignment {
        // One voiceprint (all turns of a local speaker share it) and the
        // seconds of speech per local speaker, in order of first turn.
        let mut locals: Vec<(u32, &[f32], f32)> = Vec::new();
        for turn in turns {
            #[allow(clippy::cast_precision_loss)] // At most 30 s.
            let seconds = turn.end_ms.saturating_sub(turn.start_ms) as f32 / 1_000.0;
            match locals.iter_mut().find(|(local, _, _)| *local == turn.local_speaker) {
                Some(entry) => entry.2 += seconds,
                None => locals.push((turn.local_speaker, &turn.embedding[..], seconds)),
            }
        }
        if locals.is_empty() {
            return Assignment::default();
        }
        let mut scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        let scope = scopes.entry(meeting).or_insert_with(|| self.open(remembered));
        scope.last_used = now;

        // Greedy one-to-one matching within the chunk's device pool.
        let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
        for (local_index, (_, vector, _)) in locals.iter().enumerate() {
            for (tracked_index, tracked) in scope.speakers.iter().enumerate() {
                if tracked.kind != kind {
                    continue;
                }
                let similarity = cosine(vector, &tracked.centroid);
                if similarity >= self.config.match_threshold {
                    pairs.push((similarity, local_index, tracked_index));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut matched: Vec<Option<usize>> = vec![None; locals.len()];
        let mut taken = vec![false; scope.speakers.len()];
        for (_, local_index, tracked_index) in pairs {
            if matched[local_index].is_none() && !taken[tracked_index] {
                matched[local_index] = Some(tracked_index);
                taken[tracked_index] = true;
            }
        }
        let lone_mic_voice = kind == DeviceKind::Mic && locals.len() == 1;
        let mut assignment = Assignment::default();
        for (local_index, (local, vector, seconds)) in locals.iter().enumerate() {
            let tracked_index = if let Some(index) = matched[local_index] {
                let tracked = &mut scope.speakers[index];
                let total = tracked.weight + seconds;
                if total > 0.0 {
                    let mixed: Vec<f32> = tracked
                        .centroid
                        .iter()
                        .zip(vector.iter())
                        .map(|(old, new)| (old * tracked.weight + new * seconds) / total)
                        .collect();
                    if let Some(centroid) = normalized(mixed) {
                        tracked.centroid = centroid;
                    }
                }
                tracked.weight = total.min(MAX_WEIGHT);
                index
            } else {
                let ordinal = scope.next_ordinal;
                scope.next_ordinal = scope.next_ordinal.saturating_add(1);
                scope.speakers.push(Tracked {
                    key: SpeakerKey::Scoped { scope: scope.token, ordinal },
                    kind,
                    centroid: vector.to_vec(),
                    weight: seconds.min(MAX_WEIGHT),
                    is_self: false,
                    remembered: self.config.remember,
                });
                scope.speakers.len() - 1
            };
            if lone_mic_voice && !scope.has_self() {
                scope.speakers[tracked_index].is_self = true;
            }
            let tracked = &scope.speakers[tracked_index];
            let mut embedding = Box::new([0.0_f32; crate::types::SPEAKER_EMBEDDING_DIM]);
            if vector.len() == embedding.len() {
                embedding.copy_from_slice(vector);
            }
            assignment.local.insert(*local, assignment.speakers.len());
            assignment.speakers.push(ChunkSpeaker {
                key: tracked.key,
                kind,
                meeting,
                is_self: tracked.is_self,
                remembered: tracked.remembered,
                embedding,
            });
        }
        assignment
    }

    fn open(&self, remembered: impl FnOnce() -> Vec<RememberedVoice>) -> Scope {
        let mut speakers = Vec::new();
        let mut next_ordinal = 1;
        if self.config.remember {
            for voice in remembered() {
                let Some(centroid) = normalized(voice.centroid) else {
                    continue;
                };
                next_ordinal = next_ordinal.max(voice.ordinal.saturating_add(1));
                speakers.push(Tracked {
                    key: SpeakerKey::Known(voice.id),
                    kind: voice.kind,
                    centroid,
                    weight: MAX_WEIGHT,
                    is_self: voice.is_self && voice.kind == DeviceKind::Mic,
                    remembered: true,
                });
            }
        }
        Scope { token: Self::token(), speakers, next_ordinal, last_used: Instant::now() }
    }

    /// Ends the scopes that are over and returns their tokens, for the store
    /// to delete their voiceprints: every meeting scope but `current`'s, and
    /// the ambient scope once unused for [`TrackerConfig::ambient_idle`].
    /// Call it only when no chunk is waiting, so a meeting's last chunks are
    /// tracked before its scope ends.
    pub fn end_stale(&self, current: Option<MeetingId>, now: Instant) -> Vec<i64> {
        let mut scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = self.config.ambient_idle;
        let over: Vec<Option<MeetingId>> = scopes
            .iter()
            .filter(|(meeting, scope)| match meeting {
                Some(_) => **meeting != current,
                None => now.saturating_duration_since(scope.last_used) >= idle,
            })
            .map(|(meeting, _)| *meeting)
            .collect();
        over.into_iter().filter_map(|meeting| scopes.remove(&meeting)).map(|s| s.token).collect()
    }

    /// Ends every scope (audio was turned off). Returns their tokens.
    pub fn end_all(&self) -> Vec<i64> {
        let mut scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        scopes.drain().map(|(_, scope)| scope.token).collect()
    }
}

#[cfg(test)]
mod tests {
    use aftersight_core::SpeakerId;

    use super::*;
    use crate::types::SPEAKER_EMBEDDING_DIM;

    /// A unit voiceprint pointing mostly along axis `axis`.
    fn voice(axis: usize, wobble: f32) -> Box<[f32; SPEAKER_EMBEDDING_DIM]> {
        let mut values = [0.01_f32; SPEAKER_EMBEDDING_DIM];
        values[axis] = 1.0;
        values[(axis + 1) % SPEAKER_EMBEDDING_DIM] = wobble;
        let unit = normalized(values.to_vec()).unwrap();
        let mut out = Box::new([0.0; SPEAKER_EMBEDDING_DIM]);
        out.copy_from_slice(&unit);
        out
    }

    fn turn(local: u32, start_ms: u64, end_ms: u64, axis: usize) -> Turn {
        Turn { start_ms, end_ms, local_speaker: local, embedding: voice(axis, 0.1) }
    }

    fn keys(assignment: &Assignment) -> Vec<SpeakerKey> {
        assignment.speakers.iter().map(|speaker| speaker.key).collect()
    }

    fn ordinal(key: SpeakerKey) -> u32 {
        match key {
            SpeakerKey::Scoped { ordinal, .. } => ordinal,
            SpeakerKey::Known(_) => 0,
        }
    }

    #[test]
    fn the_same_voice_keeps_its_number_across_chunks() {
        let tracker = SpeakerTracker::new(TrackerConfig::default());
        let now = Instant::now();
        let first = tracker.assign(
            DeviceKind::System,
            None,
            &[turn(0, 0, 4_000, 1), turn(1, 4_000, 9_000, 2)],
            now,
            Vec::new,
        );
        // Next chunk: the diarizer numbers them the other way round.
        let second = tracker.assign(
            DeviceKind::System,
            None,
            &[turn(0, 0, 3_000, 2), turn(1, 3_000, 8_000, 1), turn(2, 8_000, 9_000, 3)],
            now,
            Vec::new,
        );
        assert_eq!(keys(&first).iter().map(|k| ordinal(*k)).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(keys(&second).iter().map(|k| ordinal(*k)).collect::<Vec<_>>(), [2, 1, 3]);
        assert_eq!(second.local[&1], 1);
        assert!(second.speakers.iter().all(|speaker| !speaker.is_self), "remote, never self");
    }

    #[test]
    fn the_one_voice_of_a_mic_chunk_is_the_user_and_pools_stay_apart() {
        let tracker = SpeakerTracker::new(TrackerConfig::default());
        let now = Instant::now();
        let mic = tracker.assign(DeviceKind::Mic, None, &[turn(0, 0, 5_000, 7)], now, Vec::new);
        assert!(mic.speakers[0].is_self);
        // Two voices at the mic: neither is newly marked; the user stays the user.
        let room = tracker.assign(
            DeviceKind::Mic,
            None,
            &[turn(0, 0, 5_000, 7), turn(1, 5_000, 9_000, 8)],
            now,
            Vec::new,
        );
        assert_eq!(room.speakers.iter().map(|s| s.is_self).collect::<Vec<_>>(), [true, false]);
        // The same voice over system audio is a different (remote) speaker.
        let remote =
            tracker.assign(DeviceKind::System, None, &[turn(0, 0, 5_000, 7)], now, Vec::new);
        assert!(!remote.speakers[0].is_self);
        assert_ne!(remote.speakers[0].key, mic.speakers[0].key);
    }

    #[test]
    fn meetings_have_their_own_scopes_and_end_when_over() {
        let tracker = SpeakerTracker::new(TrackerConfig::default());
        let now = Instant::now();
        let one = MeetingId::from(1);
        let two = MeetingId::from(2);
        let a =
            tracker.assign(DeviceKind::System, Some(one), &[turn(0, 0, 5_000, 1)], now, Vec::new);
        let b =
            tracker.assign(DeviceKind::System, Some(two), &[turn(0, 0, 5_000, 1)], now, Vec::new);
        assert_ne!(a.speakers[0].key, b.speakers[0].key, "labels do not carry over");
        assert_eq!(ordinal(b.speakers[0].key), 1);
        let ambient =
            tracker.assign(DeviceKind::System, None, &[turn(0, 0, 5_000, 1)], now, Vec::new);
        let ended = tracker.end_stale(Some(two), now);
        assert_eq!(ended.len(), 1, "meeting one is over; ambient is not idle yet");
        let SpeakerKey::Scoped { scope, .. } = a.speakers[0].key else { panic!() };
        assert_eq!(ended, [scope]);
        let later = now + Duration::from_mins(11);
        let ended = tracker.end_stale(Some(two), later);
        let SpeakerKey::Scoped { scope, .. } = ambient.speakers[0].key else { panic!() };
        assert_eq!(ended, [scope]);
        assert_eq!(tracker.end_all().len(), 1);
    }

    #[test]
    fn remembered_speakers_are_matched_again_only_when_remembering() {
        let id = SpeakerId::from(42);
        let seed = || {
            vec![RememberedVoice {
                id,
                kind: DeviceKind::System,
                is_self: false,
                ordinal: 4,
                centroid: voice(3, 0.1).to_vec(),
            }]
        };
        let now = Instant::now();
        let on = SpeakerTracker::new(TrackerConfig { remember: true, ..TrackerConfig::default() });
        let hit = on.assign(
            DeviceKind::System,
            None,
            &[turn(0, 0, 5_000, 3), turn(1, 5_000, 9_000, 9)],
            now,
            seed,
        );
        assert_eq!(hit.speakers[0].key, SpeakerKey::Known(id));
        assert_eq!(ordinal(hit.speakers[1].key), 5, "new numbers follow the remembered ones");
        assert!(hit.speakers.iter().all(|speaker| speaker.remembered));

        let off = SpeakerTracker::new(TrackerConfig::default());
        let mut asked = false;
        let miss = off.assign(DeviceKind::System, None, &[turn(0, 0, 5_000, 3)], now, || {
            asked = true;
            seed()
        });
        assert!(!asked, "remembered voiceprints are not even read");
        assert!(matches!(miss.speakers[0].key, SpeakerKey::Scoped { ordinal: 1, .. }));
        assert!(!miss.speakers[0].remembered);
    }

    #[test]
    fn remembering_needs_the_setting_and_the_biometric_notice() {
        let on = AudioSettings { remember_speakers: true, ..AudioSettings::default() };
        let acknowledged = ConsentSettings {
            biometric_notice_version: BIOMETRIC_NOTICE_VERSION,
            ..ConsentSettings::default()
        };
        assert!(TrackerConfig::from_settings(&on, &acknowledged).remember);
        assert!(!TrackerConfig::from_settings(&on, &ConsentSettings::default()).remember);
        assert!(!TrackerConfig::from_settings(&AudioSettings::default(), &acknowledged).remember);
    }

    #[test]
    fn debug_never_prints_a_voiceprint() {
        let tracker = SpeakerTracker::new(TrackerConfig::default());
        let got = tracker.assign(
            DeviceKind::Mic,
            None,
            &[turn(0, 0, 5_000, 5)],
            Instant::now(),
            Vec::new,
        );
        let printed = format!("{got:?} {tracker:?}");
        assert!(!printed.contains("0.0"), "{printed}");
    }
}
