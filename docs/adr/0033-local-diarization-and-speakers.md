# ADR 0033: Local diarization, speaker tracking, and voiceprints

## Status

Accepted (Phase 1, Prompt 10).

## Context

Transcripts need "who said it". Prompt 10 had to settle:
- which models diarize, and how they run;
- how speakers are matched across 30 s chunks;
- how voiceprints are kept, since they are biometric data;
- what the user can do with speakers.

## Decision

### Models

Both models are in the signed manifest. They are loaded only from a `VerifiedModelPath`, on the shared ONNX Runtime, on the CPU:
- **Segmentation:** pyannote segmentation-3.0, in the sherpa-onnx export (MIT).
  - Input is raw 16 kHz audio in 10 s windows.
  - Output is one powerset class per 270-sample frame: up to 3 local speakers, at most 2 at once.
- **Speaker embedding:** 3D-Speaker CAM++ trained on VoxCeleb (Apache-2.0). It gives 512 values from 80-bin Kaldi filterbanks.
  - `aftersight-audio` computes the filterbanks itself (`fbank.rs`): Kaldi's defaults, no dither, with each bin's mean removed, as the model's metadata asks.

The loader checks both models' input and output names and their metadata (window size, frame step, receptive field, class count, embedding size). A model that does not match is refused.

### Within a chunk (`LocalDiarizer`)

1. **Windows.** Segmentation windows of 10 s, one every 2.5 s. A chunk up to 10 s gets one padded window.
2. **Pieces.** A local speaker's solo speech in a window is split at pauses of 100 ms or more, and into pieces of at most 3 s. Each piece of 500 ms or more gets its own voiceprint.
   - The segmentation model can give two similar voices one local label within a window. On the eval's two synthetic female voices it did, which put the dev DER at 40% with one voiceprint per local speaker.
3. **Clustering.** Average-linkage agglomerative clustering on cosine similarity, threshold 0.55.
   - Two local speakers of one window never join.
   - A cluster with under 4 s of speech in the chunk joins the most similar larger cluster.
4. **Turns.** Each segmentation frame votes for the cluster of its speaker's nearest piece. Per 270-sample bin, the number of people talking is the mean count over the covering windows, rounded; that many clusters, most votes first, are active (pyannote's reconstruction).
   - Gaps under 500 ms are joined; turns under 250 ms are dropped.
   - Each turn carries its cluster's mean voiceprint.

The thresholds were tuned on the eval's dev clips only (see `evals/diarization`).

### Across chunks (`SpeakerTracker`)

- **Scopes.** One scope per meeting, and one for audio outside meetings ("ambient").
  - Each chunk carries the meeting that was in progress when it was cut.
  - Each scope has a random 63-bit token. It is not a secret, only unique: an earlier clock-plus-counter token gave two test runs the same scope and silently merged their speakers.
  - Its speakers are rows keyed by (scope, ordinal) and shown as "Speaker N". The rows are created with an upsert, so concurrent STT workers cannot duplicate them.
- **Matching.** Greedy and one-to-one per chunk: most similar pair first, cosine of at least 0.6 against the scope speaker's centroid. The centroid is a duration-weighted mean, capped at 120 s so it can still adapt. Anything left over is a new speaker.
- **Pools.** Mic and system-audio speakers are separate pools. A remote voice played through the speakers is never merged with the person at the mic.
- **Device prior.** The one voice of a mic chunk is the user (`is_self`), unless the scope already has one. System-audio speakers are never the user. A segment with no speaker is the user if it came from the mic.
- **Deadline.** Diarization runs after STT, with its own deadline of 2× the chunk length. If it fails or times out, the transcript is stored with every speaker unknown (`speaker_id` NULL) and `diarize_failed` / `diarize_timeouts` count it. A chunk with no words is not diarized.

### Voiceprints

- **Storage.** Written only to `speaker_embeddings`, inside SQLCipher: one per speaker per chunk, little-endian f32.
- **Who can touch them.** Only `speaker_sql.rs` has SQL that names the table; a test scans the workspace for any other. No route, MCP tool, export, or log reads them.
- **Debug output.** Every type that carries one (`Turn`, `ChunkSpeaker`, `RememberedVoice`, `ChunkSpeakerWrite`, `RememberedSpeaker`) leaves it out of `Debug`.
- **`audio.remember_speakers`** defaults to `false`.
  - **Off.** A scope's voiceprints are deleted when it ends: a meeting's once its chunks are transcribed, the ambient scope after 10 idle minutes, and all of them when audio stops. Labels stay, but they belong to that meeting only. At every start, any voiceprint left over is deleted (`forget_speaker_embeddings(all = true)`).
  - **On.** New speakers are marked `remembered`, their voiceprints are kept, and every new scope starts from the remembered speakers' mean voiceprints, so a voice gets the same row in the next meeting. At start, only non-remembered leftovers are deleted.
- **Turning it on** needs `consent.biometric_notice_version` at the current notice version (1). Config validation refuses it otherwise (AS-CONFIG-050), and `TrackerConfig::from_settings` checks again. Environment variables can turn it off but never on, and cannot set the notice version.

### Speakers in the DB API

| Function | What it does |
| --- | --- |
| `rename_speaker(id, name)` | Scrubs the name at strict level (`scrub_title`) and cuts it to 64 characters. Refuses NUL and names over 4 KiB. An empty result clears the name. Markup is kept as text: the UI renders names as text. |
| `merge_speakers(keep, merge)` | Moves turns and voiceprints to `keep`. `keep` keeps its name, or takes `merge`'s if it has none. |
| `reassign_turn(turn, speaker)` | Sets who said a turn; `None` makes it unknown. |
| `delete_speaker(id)` | Deletes the speaker and, by cascade, its voiceprints. Its turns become unknown. |

Names come only from the user, never from screen content or calendars.

## Consequences

- **Measured DER** on the synthetic clips, with no collar: 14.7% for two speakers (target 20%) and 17.4% for four. With a 0.25 s collar: 6.9% and 8.2%. The rest is mostly turn edges and voices of the same gender.
- **Speed.** About 0.03× real time on an M3 Pro, so the 2× deadline is far off.
- **Synthetic voices are not people.** Real meetings, with crosstalk and laptop microphones, will be worse. The four-speaker set over-counts speakers (5 found where there are 4) in most clips.
- **Merging and deleting mid-meeting can be partly undone.** A later chunk of the same scope can recreate a merged or deleted "Speaker N" row. Merge again after the meeting.
- **Voiceprints exist during a meeting** even with the setting off (THREAT_MODEL T32).
- **Left for later prompts.** The biometric notice in the app is Prompt 12's consent screens. Speaker routes and the meeting UI are Prompt 13. Meetings and `set_meeting` are Prompt 11.
