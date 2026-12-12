//! A small WAV reader and writer for test fixtures and the mock source.
//! Reads PCM 16-bit, PCM 32-bit, and IEEE float 32-bit, mono or multichannel.

use crate::error::AudioError;

/// Decoded audio: interleaved f32 in [-1, 1].
#[derive(Debug, Clone, PartialEq)]
pub struct Wav {
    /// Samples per second.
    pub sample_rate: u32,
    /// Channels; samples are interleaved.
    pub channels: u16,
    /// Interleaved samples.
    pub samples: Vec<f32>,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

impl Wav {
    /// Parses a RIFF/WAVE file.
    ///
    /// # Errors
    ///
    /// [`AudioError::Format`] for anything but the formats named above.
    pub fn parse(bytes: &[u8]) -> Result<Self, AudioError> {
        const BAD: AudioError = AudioError::Format("not a supported WAV file");
        if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
            return Err(BAD);
        }
        let mut at = 12;
        let mut format = None;
        while at + 8 <= bytes.len() {
            let id = &bytes[at..at + 4];
            let len = usize::try_from(u32_at(bytes, at + 4).ok_or(BAD)?).map_err(|_| BAD)?;
            let body = bytes.get(at + 8..at + 8 + len).ok_or(BAD)?;
            if id == b"fmt " {
                let mut tag = u16_at(body, 0).ok_or(BAD)?;
                let channels = u16_at(body, 2).ok_or(BAD)?;
                let sample_rate = u32_at(body, 4).ok_or(BAD)?;
                let bits = u16_at(body, 14).ok_or(BAD)?;
                if tag == 0xFFFE {
                    tag = u16_at(body, 24).ok_or(BAD)?;
                }
                format = Some((tag, channels, sample_rate, bits));
            } else if id == b"data" {
                let (tag, channels, sample_rate, bits) = format.ok_or(BAD)?;
                if channels == 0 || sample_rate == 0 {
                    return Err(BAD);
                }
                let samples = match (tag, bits) {
                    (1, 16) => body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0)
                        .collect(),
                    #[allow(clippy::cast_precision_loss)]
                    (1, 32) => body
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| i32::from_le_bytes(*b) as f32 / 2_147_483_648.0)
                        .collect(),
                    (3, 32) => {
                        body.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
                    }
                    _ => return Err(BAD),
                };
                return Ok(Self { sample_rate, channels, samples });
            }
            at += 8 + len + len % 2;
        }
        Err(BAD)
    }

    /// Encodes as 16-bit PCM WAV.
    #[must_use]
    pub fn to_pcm16(&self) -> Vec<u8> {
        let data_len = u32::try_from(self.samples.len() * 2).unwrap_or(u32::MAX);
        let block = u32::from(self.channels) * 2;
        let mut out = Vec::with_capacity(44 + self.samples.len() * 2);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&self.channels.to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&(self.sample_rate * block).to_le_bytes());
        out.extend_from_slice(&u16::try_from(block).unwrap_or(2).to_le_bytes());
        out.extend_from_slice(&16_u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in &self.samples {
            #[allow(clippy::cast_possible_truncation)] // Clamped to the i16 range first.
            let value = (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_round_trips() {
        let wav = Wav { sample_rate: 48_000, channels: 2, samples: vec![0.0, 0.5, -0.5, 1.0] };
        let back = Wav::parse(&wav.to_pcm16()).unwrap();
        assert_eq!((back.sample_rate, back.channels), (48_000, 2));
        for (a, b) in back.samples.iter().zip(&wav.samples) {
            assert!((a - b).abs() < 1e-3, "{a} {b}");
        }
    }

    #[test]
    fn junk_is_refused() {
        assert!(Wav::parse(b"RIFF\0\0\0\0WAVEjunk").is_err());
        assert!(Wav::parse(b"not a wav").is_err());
    }
}
