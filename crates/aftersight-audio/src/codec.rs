//! Ogg/Opus for stored speech (RFC 6716 inside RFC 7845): 16 kHz mono,
//! 24 kbps VBR, 20 ms frames, the `audio` application (waveform-preserving),
//! built in memory in a pooled buffer.
//!
//! The plaintext Ogg stream exists only in a [`PooledBuffer`]: it is
//! encrypted straight from memory, and the buffer is zeroed before it goes
//! back to the pool. Nothing here touches the disk.

use std::io::Cursor;
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError};

use ogg::{PacketReader, PacketWriteEndInfo, PacketWriter};
use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use zeroize::Zeroize;

use crate::error::AudioError;
use crate::types::SAMPLE_RATE;

/// Target bitrate, bits per second.
pub const OPUS_BITRATE: i32 = 24_000;
/// Samples per Opus frame (20 ms at 16 kHz).
pub const OPUS_FRAME_SAMPLES: usize = 320;
/// Ogg granule positions count 48 kHz samples (RFC 7845 section 4).
const GRANULE_PER_SAMPLE: u64 = 48_000 / SAMPLE_RATE as u64;
/// Largest packet we accept on decode (RFC 6716 allows 1275 bytes per frame).
const MAX_PACKET: usize = 1_500;
/// Opus packets per Ogg page (one second of audio).
const PACKETS_PER_PAGE: usize = 50;
/// Largest decoded stream: 2 minutes, well past the 30 s chunk limit.
const MAX_DECODED_SAMPLES: usize = 120 * SAMPLE_RATE as usize;
const VENDOR: &[u8] = b"aftersight";

/// Buffers for plaintext Ogg streams. Each returned buffer is zeroed, then
/// kept for reuse (up to `keep` of them).
#[derive(Clone)]
pub struct BufferPool {
    free: Arc<Mutex<Vec<Vec<u8>>>>,
    keep: usize,
}

impl BufferPool {
    /// A pool that keeps at most `keep` idle buffers.
    #[must_use]
    pub fn new(keep: usize) -> Self {
        Self { free: Arc::new(Mutex::new(Vec::new())), keep }
    }

    /// An empty buffer, reused when one is idle.
    #[must_use]
    pub fn take(&self) -> PooledBuffer {
        let reused = self.free.lock().unwrap_or_else(PoisonError::into_inner).pop();
        PooledBuffer { bytes: reused.unwrap_or_default(), pool: self.clone() }
    }

    /// Idle buffers now.
    #[must_use]
    pub fn idle(&self) -> usize {
        self.free.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// A buffer from a [`BufferPool`]. Zeroed (its whole capacity) on drop.
pub struct PooledBuffer {
    bytes: Vec<u8>,
    pool: BufferPool,
}

impl PooledBuffer {
    pub(crate) fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        &mut self.bytes
    }
}

impl Deref for PooledBuffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.bytes);
        // Zeroes the length, then clears; `Vec::zeroize` also wipes the spare
        // capacity, so no plaintext survives in a reused buffer.
        bytes.zeroize();
        let mut free = self.pool.free.lock().unwrap_or_else(PoisonError::into_inner);
        if free.len() < self.pool.keep {
            free.push(bytes);
        }
    }
}

/// Encodes 16 kHz mono samples as an Ogg/Opus stream into a pooled buffer.
///
/// `serial` is the Ogg stream serial number (not secret; the stream is
/// encrypted before it is stored).
///
/// # Errors
///
/// [`AudioError::Format`] for empty input; [`AudioError::Engine`] when
/// libopus fails.
pub fn encode_ogg_opus(
    samples: &[f32],
    serial: u32,
    pool: &BufferPool,
) -> Result<PooledBuffer, AudioError> {
    if samples.is_empty() {
        return Err(AudioError::Format("no audio to encode"));
    }
    // `Audio` (CELT) keeps the waveform: about 22 dB SNR on recorded speech at
    // 24 kbps, against about 10 dB for `Voip` (SILK, which keeps how speech
    // sounds, not its waveform). System audio is often music under speech.
    let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Audio)
        .map_err(|_| AudioError::Engine("the Opus encoder could not start"))?;
    // The voice hint lifts waveform SNR on speech over music from about 16 to
    // about 21 dB at 24 kbps, at no cost on clean speech (ADR 0031).
    encoder
        .set_bitrate(Bitrate::Bits(OPUS_BITRATE))
        .and_then(|()| encoder.set_vbr(true))
        .and_then(|()| encoder.set_signal(Signal::Voice))
        .map_err(|_| AudioError::Engine("the Opus encoder refused its settings"))?;
    let lookahead = encoder
        .get_lookahead()
        .ok()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or(AudioError::Engine("the Opus encoder has no lookahead"))?;
    let pre_skip = lookahead * GRANULE_PER_SAMPLE;
    let pre_skip_header =
        u16::try_from(pre_skip).map_err(|_| AudioError::Engine("Opus pre-skip out of range"))?;

    let mut out = pool.take();
    let mut writer = PacketWriter::new(out.as_mut_vec());
    let write_err = |_| AudioError::Engine("the Ogg stream could not be written");
    writer
        .write_packet(opus_head(pre_skip_header), serial, PacketWriteEndInfo::EndPage, 0)
        .map_err(write_err)?;
    writer.write_packet(opus_tags(), serial, PacketWriteEndInfo::EndPage, 0).map_err(write_err)?;

    // Encode the samples plus the encoder's lookahead in zeros, so the last
    // real sample is decodable; the final granule trims the padding.
    let total = samples.len() + usize::try_from(lookahead).unwrap_or(0);
    let frames = total.div_ceil(OPUS_FRAME_SAMPLES);
    let end_granule = pre_skip + samples.len() as u64 * GRANULE_PER_SAMPLE;
    let mut frame = [0_f32; OPUS_FRAME_SAMPLES];
    let mut packet = [0_u8; MAX_PACKET];
    for index in 0..frames {
        let start = index * OPUS_FRAME_SAMPLES;
        frame.fill(0.0);
        if start < samples.len() {
            let end = (start + OPUS_FRAME_SAMPLES).min(samples.len());
            frame[..end - start].copy_from_slice(&samples[start..end]);
        }
        let len = encoder
            .encode_float(&frame, &mut packet)
            .map_err(|_| AudioError::Engine("the Opus encoder failed"))?;
        let last = index + 1 == frames;
        let granule = if last {
            end_granule
        } else {
            ((index + 1) * OPUS_FRAME_SAMPLES) as u64 * GRANULE_PER_SAMPLE
        };
        let end = if last {
            PacketWriteEndInfo::EndStream
        } else if (index + 1) % PACKETS_PER_PAGE == 0 {
            PacketWriteEndInfo::EndPage
        } else {
            PacketWriteEndInfo::NormalPacket
        };
        writer.write_packet(packet[..len].to_vec(), serial, end, granule).map_err(write_err)?;
    }
    packet.zeroize();
    frame.zeroize();
    drop(writer);
    Ok(out)
}

/// Decodes an Ogg/Opus stream written by [`encode_ogg_opus`] back to 16 kHz
/// mono samples, honouring pre-skip and the end trim.
///
/// # Errors
///
/// [`AudioError::Format`] when the stream is not mono Opus as written here,
/// or is truncated or too long.
pub fn decode_ogg_opus(stream: &[u8]) -> Result<Vec<f32>, AudioError> {
    let bad = |_| AudioError::Format("the audio is not a valid Ogg/Opus stream");
    let mut reader = PacketReader::new(Cursor::new(stream));
    let head =
        reader.read_packet().map_err(bad)?.ok_or(AudioError::Format("the Ogg stream is empty"))?;
    let pre_skip = parse_head(&head.data)?;
    let tags = reader
        .read_packet()
        .map_err(bad)?
        .ok_or(AudioError::Format("the Ogg stream has no tags"))?;
    if !tags.data.starts_with(b"OpusTags") {
        return Err(AudioError::Format("the Ogg stream has no Opus tags"));
    }
    let mut decoder = Decoder::new(SAMPLE_RATE, Channels::Mono)
        .map_err(|_| AudioError::Engine("the Opus decoder could not start"))?;
    let mut pcm = Vec::new();
    let mut frame = vec![0_f32; 6 * OPUS_FRAME_SAMPLES];
    let mut end_granule = None;
    while let Some(packet) = reader.read_packet().map_err(bad)? {
        if packet.data.len() > MAX_PACKET {
            return Err(AudioError::Format("an Opus packet is too large"));
        }
        let got = decoder
            .decode_float(&packet.data, &mut frame, false)
            .map_err(|_| AudioError::Format("an Opus packet did not decode"))?;
        pcm.extend_from_slice(&frame[..got]);
        if pcm.len() > MAX_DECODED_SAMPLES {
            return Err(AudioError::Format("the audio stream is too long"));
        }
        if packet.last_in_stream() {
            end_granule = Some(packet.absgp_page());
            break;
        }
    }
    let end_granule = end_granule.ok_or(AudioError::Format("the Ogg stream is truncated"))?;
    let skip = usize::try_from(u64::from(pre_skip) / GRANULE_PER_SAMPLE).unwrap_or(usize::MAX);
    let keep = end_granule
        .checked_sub(u64::from(pre_skip))
        .and_then(|granules| usize::try_from(granules / GRANULE_PER_SAMPLE).ok())
        .ok_or(AudioError::Format("the Ogg end position is before the pre-skip"))?;
    if skip.saturating_add(keep) > pcm.len() {
        return Err(AudioError::Format("the Ogg end position is past the audio"));
    }
    pcm.drain(..skip);
    pcm.truncate(keep);
    Ok(pcm)
}

fn opus_head(pre_skip: u16) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(1); // channels
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&SAMPLE_RATE.to_le_bytes()); // input sample rate
    head.extend_from_slice(&0_i16.to_le_bytes()); // output gain
    head.push(0); // channel mapping family 0: mono or stereo
    head
}

fn opus_tags() -> Vec<u8> {
    let mut tags = Vec::with_capacity(8 + 4 + VENDOR.len() + 4);
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&u32::try_from(VENDOR.len()).unwrap_or(0).to_le_bytes());
    tags.extend_from_slice(VENDOR);
    tags.extend_from_slice(&0_u32.to_le_bytes()); // no comments
    tags
}

fn parse_head(head: &[u8]) -> Result<u16, AudioError> {
    let bad = AudioError::Format("the Ogg stream has no mono OpusHead");
    if head.len() != 19
        || !head.starts_with(b"OpusHead")
        || head[8] != 1
        || head[9] != 1
        || head[18] != 0
    {
        return Err(bad);
    }
    Ok(u16::from_le_bytes([head[10], head[11]]))
}
