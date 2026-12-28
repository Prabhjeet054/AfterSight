//! The outbound pipeline's audio payload, for cloud speech-to-text (P2-14,
//! ADR 0049).
//!
//! Audio is the one data class that cannot be redacted: a spoken secret is
//! in the waveform. So the builder does the rest of what it can:
//! - It refuses a chunk with no meeting. Only an opted-in meeting's chunks
//!   are ever sent, and only the caller knows the opt-in; the builder makes
//!   "no meeting" impossible to send.
//! - It sends speech only: the audio is cut to the VAD's speech, plus a short
//!   pad, and every sample outside a speech span (and its pad) is silenced.
//!   No non-speech audio leaves.
//! - It encodes in memory: 16 kHz mono 16-bit PCM in a WAV container, as
//!   the request body itself or as one part of a `multipart/form-data` body.
//!   Nothing is written to disk. The bytes are wiped when the payload drops.
//!
//! The returned `offset_ms` maps the provider's timestamps (relative to the
//! audio sent) back to the chunk.

use std::fmt;

use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use super::{class, OutboundError, MAX_OUTBOUND_BYTES};

/// The sample rate of every chunk the audio pipeline keeps.
pub const AUDIO_SAMPLE_RATE: u32 = 16_000;
/// Audio kept before and after each speech span, milliseconds: enough not
/// to clip a word the VAD cut close.
pub const SPEECH_PAD_MS: u32 = 200;
/// Largest audio payload, bytes: under the smallest provider limit (OpenAI,
/// 25 MB) with room for the multipart framing.
pub const MAX_AUDIO_BYTES: usize = 24 * 1024 * 1024;

/// One decrypted, decoded chunk, borrowed for as long as the payload is
/// built.
#[derive(Clone, Copy)]
pub struct AudioSource<'a> {
    /// The meeting the chunk belongs to. `None` is refused.
    pub meeting_id: Option<i64>,
    /// `audio_chunks.id`.
    pub chunk_id: i64,
    /// 16 kHz mono samples.
    pub samples: &'a [f32],
    /// Where the VAD heard speech: `(start, end)` milliseconds from the
    /// chunk start.
    pub speech_spans: &'a [(u32, u32)],
}

impl fmt::Debug for AudioSource<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioSource")
            .field("meeting_id", &self.meeting_id)
            .field("chunk_id", &self.chunk_id)
            .field("samples", &self.samples.len())
            .field("speech_spans", &self.speech_spans.len())
            .finish()
    }
}

/// How the provider takes the audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioContainer {
    /// The WAV file is the request body (`audio/wav`).
    Wav,
    /// A `multipart/form-data` body: the text fields, then the WAV file.
    Multipart {
        /// Plain form fields, in order (the model, the response format).
        fields: Vec<(String, String)>,
        /// The file part's field name.
        file_field: String,
        /// The file name sent with it (the provider reads the extension).
        file_name: String,
    },
}

/// An audio payload, ready to send. Not `Clone`; the bytes are wiped on drop.
pub struct OutboundAudio {
    bytes: Vec<u8>,
    content_type: String,
    audio_ms: u64,
    offset_ms: u64,
    meeting_id: i64,
    chunk_id: i64,
}

impl fmt::Debug for OutboundAudio {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutboundAudio")
            .field("len", &self.bytes.len())
            .field("audio_ms", &self.audio_ms)
            .field("meeting_id", &self.meeting_id)
            .field("chunk_id", &self.chunk_id)
            .finish_non_exhaustive()
    }
}

impl Drop for OutboundAudio {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

impl OutboundAudio {
    /// The exact bytes to send.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Body length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True when there are no bytes (never, for a built payload).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The `Content-Type` header value.
    #[must_use]
    pub fn content_type(&self) -> &str {
        &self.content_type
    }

    /// Milliseconds of audio sent.
    #[must_use]
    pub fn audio_ms(&self) -> u64 {
        self.audio_ms
    }

    /// Where the audio sent starts, milliseconds from the chunk start: add
    /// it to the provider's timestamps.
    #[must_use]
    pub fn offset_ms(&self) -> u64 {
        self.offset_ms
    }

    /// The meeting.
    #[must_use]
    pub fn meeting_id(&self) -> i64 {
        self.meeting_id
    }

    /// The chunk.
    #[must_use]
    pub fn chunk_id(&self) -> i64 {
        self.chunk_id
    }

    /// Data classes: audio only.
    #[must_use]
    pub fn data_classes(&self) -> u32 {
        class::AUDIO
    }

    /// SHA-256 of the bytes.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(&self.bytes).into()
    }
}

/// Builds the payload for one chunk.
///
/// # Errors
///
/// - [`OutboundError::AudioOutsideMeeting`]: the chunk has no meeting.
/// - [`OutboundError::Empty`]: no speech span lies inside the chunk.
/// - [`OutboundError::TooLarge`]: over [`MAX_AUDIO_BYTES`].
/// - [`OutboundError::Binary`]: a multipart field or file name that is not
///   a plain header-safe value.
pub fn build_audio(
    source: AudioSource<'_>,
    container: &AudioContainer,
) -> Result<OutboundAudio, OutboundError> {
    let meeting_id =
        source.meeting_id.filter(|id| *id > 0).ok_or(OutboundError::AudioOutsideMeeting)?;
    let rate = u64::from(AUDIO_SAMPLE_RATE);
    let total = source.samples.len();
    let at = |ms: u64| usize::try_from(ms * rate / 1000).unwrap_or(usize::MAX).min(total);
    // Speech spans inside the chunk, padded, in samples.
    let mut spans: Vec<(usize, usize)> = source
        .speech_spans
        .iter()
        .filter(|(start, end)| end > start)
        .map(|&(start, end)| {
            let start = u64::from(start.saturating_sub(SPEECH_PAD_MS));
            let end = u64::from(end.saturating_add(SPEECH_PAD_MS));
            (at(start), at(end))
        })
        .filter(|(start, end)| end > start)
        .collect();
    spans.sort_unstable();
    let (Some(first), Some(last)) =
        (spans.first().map(|span| span.0), spans.iter().map(|span| span.1).max())
    else {
        return Err(OutboundError::Empty);
    };
    let pcm_bytes = (last - first).checked_mul(2).ok_or(OutboundError::TooLarge)?;
    if pcm_bytes + 44 > MAX_AUDIO_BYTES {
        return Err(OutboundError::TooLarge);
    }
    let mut wav = Vec::with_capacity(pcm_bytes + 44);
    wav_header(&mut wav, u32::try_from(pcm_bytes).map_err(|_| OutboundError::TooLarge)?);
    let mut span = 0;
    for (index, &value) in (first..last).zip(&source.samples[first..last]) {
        while span < spans.len() && spans[span].1 <= index {
            span += 1;
        }
        let speech = spans[span..].iter().take_while(|s| s.0 <= index).any(|s| index < s.1);
        let sample = if speech { pcm16(value) } else { 0 };
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    let audio_ms = ((last - first) as u64) * 1000 / rate;
    let offset_ms = (first as u64) * 1000 / rate;
    let (bytes, content_type) = match container {
        AudioContainer::Wav => (wav, "audio/wav".to_owned()),
        AudioContainer::Multipart { fields, file_field, file_name } => {
            let body = multipart(fields, file_field, file_name, &wav);
            wav.zeroize();
            body?
        }
    };
    // The multipart framing adds well under a kilobyte.
    if bytes.len() > MAX_AUDIO_BYTES + 4096 || bytes.len() > MAX_OUTBOUND_BYTES {
        return Err(OutboundError::TooLarge);
    }
    Ok(OutboundAudio {
        bytes,
        content_type,
        audio_ms,
        offset_ms,
        meeting_id,
        chunk_id: source.chunk_id,
    })
}

fn pcm16(sample: f32) -> i16 {
    let clamped = if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
    // In range by the clamp.
    #[allow(clippy::cast_possible_truncation)]
    let value = (clamped * f32::from(i16::MAX)).round() as i16;
    value
}

fn wav_header(out: &mut Vec<u8>, data_len: u32) {
    let byte_rate = AUDIO_SAMPLE_RATE * 2;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&AUDIO_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
}

/// A header-safe field value: printable ASCII, no quotes or backslashes.
fn header_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value.bytes().all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\')
}

fn multipart(
    fields: &[(String, String)],
    file_field: &str,
    file_name: &str,
    wav: &[u8],
) -> Result<(Vec<u8>, String), OutboundError> {
    if !header_safe(file_field)
        || !header_safe(file_name)
        || fields.iter().any(|(name, value)| !header_safe(name) || !header_safe(value))
    {
        return Err(OutboundError::Binary);
    }
    // A boundary that does not occur in the audio: derived from its hash,
    // and checked (a second salt in the impossible case it does).
    let boundary = (0u8..=255)
        .map(|salt| {
            let mut hash = Sha256::new();
            hash.update([salt]);
            hash.update(wav);
            let digest = hash.finalize();
            let mut text = String::from("aftersight-");
            for byte in &digest[..16] {
                text.push_str(&format!("{byte:02x}"));
            }
            text
        })
        .find(|boundary| !wav.windows(boundary.len()).any(|w| w == boundary.as_bytes()))
        .ok_or(OutboundError::Binary)?;
    let mut body = Vec::with_capacity(wav.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; \
             filename=\"{file_name}\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Ok((body, format!("multipart/form-data; boundary={boundary}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: usize) -> Vec<f32> {
        (0..ms * 16).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect()
    }

    fn samples_of(wav: &[u8]) -> Vec<i16> {
        wav[44..].as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)).collect()
    }

    #[test]
    fn a_chunk_without_a_meeting_is_refused() {
        let samples = tone(1_000);
        let source = AudioSource {
            meeting_id: None,
            chunk_id: 1,
            samples: &samples,
            speech_spans: &[(0, 1_000)],
        };
        assert_eq!(
            build_audio(source, &AudioContainer::Wav).expect_err("no meeting"),
            OutboundError::AudioOutsideMeeting
        );
        let source = AudioSource { meeting_id: Some(0), ..source };
        assert!(build_audio(source, &AudioContainer::Wav).is_err());
    }

    #[test]
    fn only_speech_is_sent_and_silence_is_cut_or_zeroed() {
        // 10 s; speech at 2.0-3.0 s and 6.0-7.0 s.
        let samples = tone(10_000);
        let source = AudioSource {
            meeting_id: Some(4),
            chunk_id: 9,
            samples: &samples,
            speech_spans: &[(2_000, 3_000), (6_000, 7_000)],
        };
        let audio = build_audio(source, &AudioContainer::Wav).expect("audio");
        assert_eq!(audio.content_type(), "audio/wav");
        assert_eq!(audio.offset_ms(), 1_800, "cut to the first span, less the pad");
        assert_eq!(audio.audio_ms(), 5_400, "to the last span, plus the pad");
        assert_eq!(audio.data_classes(), class::AUDIO);
        let bytes = audio.bytes();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().expect("rate")), 16_000);
        let pcm = samples_of(bytes);
        assert_eq!(pcm.len(), 5_400 * 16);
        let at = |ms: usize| pcm[(ms - 1_800) * 16];
        // Speech (and its pad) kept; the gap between spans silenced.
        assert!(pcm[(2_500 - 1_800) * 16..(2_600 - 1_800) * 16].iter().any(|s| *s != 0));
        assert!(pcm[(4_000 - 1_800) * 16..(5_000 - 1_800) * 16].iter().all(|s| *s == 0));
        assert_eq!(at(3_300), 0, "past the pad");
        let empty = AudioSource { speech_spans: &[], ..source };
        assert_eq!(
            build_audio(empty, &AudioContainer::Wav).expect_err("no speech"),
            OutboundError::Empty
        );
        let outside = AudioSource { speech_spans: &[(20_000, 21_000)], ..source };
        assert_eq!(
            build_audio(outside, &AudioContainer::Wav).expect_err("outside"),
            OutboundError::Empty
        );
    }

    #[test]
    fn a_multipart_body_frames_the_fields_and_the_wav() {
        let samples = tone(1_000);
        let source = AudioSource {
            meeting_id: Some(4),
            chunk_id: 9,
            samples: &samples,
            speech_spans: &[(0, 1_000)],
        };
        let container = AudioContainer::Multipart {
            fields: vec![
                ("model".to_owned(), "gpt-transcribe".to_owned()),
                ("response_format".to_owned(), "json".to_owned()),
            ],
            file_field: "file".to_owned(),
            file_name: "chunk.wav".to_owned(),
        };
        let audio = build_audio(source, &container).expect("audio");
        let boundary =
            audio.content_type().strip_prefix("multipart/form-data; boundary=").expect("type");
        let text = String::from_utf8_lossy(audio.bytes());
        assert!(text.starts_with(&format!("--{boundary}\r\n")));
        assert!(text.contains("name=\"model\"\r\n\r\ngpt-transcribe\r\n"));
        assert!(text.contains("name=\"file\"; filename=\"chunk.wav\"\r\nContent-Type: audio/wav"));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        assert_eq!(text.matches(boundary).count(), 4);
        let bad = AudioContainer::Multipart {
            fields: vec![("model".to_owned(), "x\"\r\nInjected: 1".to_owned())],
            file_field: "file".to_owned(),
            file_name: "chunk.wav".to_owned(),
        };
        assert_eq!(build_audio(source, &bad).expect_err("unsafe"), OutboundError::Binary);
    }

    #[test]
    fn samples_are_clamped_and_non_finite_ones_are_silent() {
        assert_eq!(pcm16(2.0), i16::MAX);
        assert_eq!(pcm16(-2.0), -i16::MAX);
        assert_eq!(pcm16(f32::NAN), 0);
        assert_eq!(pcm16(0.0), 0);
    }

    #[test]
    fn too_long_audio_is_refused() {
        // 14 minutes of speech at 32 kB/s is over 24 MiB.
        let samples = vec![0.1f32; 16_000 * 60 * 14];
        let source = AudioSource {
            meeting_id: Some(1),
            chunk_id: 1,
            samples: &samples,
            speech_spans: &[(0, 14 * 60_000)],
        };
        assert_eq!(
            build_audio(source, &AudioContainer::Wav).expect_err("big"),
            OutboundError::TooLarge
        );
    }
}
