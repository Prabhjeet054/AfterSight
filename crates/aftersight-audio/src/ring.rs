//! Lock-free single-producer, single-consumer ring of interleaved f32
//! samples, one per device, sized for 10 seconds.
//!
//! The producer runs inside the OS audio callback. [`RingProducer::push`]
//! only loads and stores atomics: it never allocates, locks, logs, or makes
//! a system call, and it never waits. When the consumer falls behind, the
//! producer overwrites the oldest samples and adds them to an atomic overrun
//! counter, so loss is always counted.
//!
//! Samples live in `AtomicU32` slots (f32 bits), so a sample being
//! overwritten while the consumer copies it is not a data race. The oldest
//! unread index, `read`, is moved by compare-and-swap from both sides: the
//! producer advances it past the samples it is about to overwrite (and counts
//! exactly those), and the consumer commits its copy only if `read` did not
//! move underneath it; otherwise it discards what the producer took. Neither
//! side ever waits for the other.
//!
//! This module must not import a lock type or a logging macro; a test checks.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// Seconds of audio a ring holds.
pub const RING_SECONDS: u32 = 10;

struct Shared {
    slots: Box<[AtomicU32]>,
    capacity: u64,
    channels: u16,
    sample_rate: u32,
    /// End of the samples the producer has finished writing.
    write: AtomicU64,
    /// End of the samples the consumer has taken.
    read: AtomicU64,
    overrun_samples: AtomicU64,
    overrun_events: AtomicU64,
    callbacks: AtomicU64,
}

/// The writing end, owned by the OS callback. Not `Clone`: one producer.
pub struct RingProducer {
    shared: Arc<Shared>,
}

/// The reading end, owned by the pipeline's capture thread.
pub struct RingConsumer {
    shared: Arc<Shared>,
    read: u64,
}

/// What one [`RingConsumer::drain`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Drained {
    /// Interleaved samples copied out.
    pub samples: usize,
    /// Interleaved samples lost to overwrite since the previous drain.
    pub lost: u64,
}

/// A ring for 10 seconds of `channels`-channel audio at `sample_rate`.
///
/// # Panics
///
/// Never for real device formats; `sample_rate` and `channels` are clamped to
/// at least 1.
#[must_use]
pub fn ring_for(sample_rate: u32, channels: u16) -> (RingProducer, RingConsumer) {
    let frames = u64::from(sample_rate.max(1)) * u64::from(RING_SECONDS);
    ring_with_frames(sample_rate, channels, frames)
}

/// A ring holding `frames` frames. For tests and odd devices.
#[must_use]
pub fn ring_with_frames(
    sample_rate: u32,
    channels: u16,
    frames: u64,
) -> (RingProducer, RingConsumer) {
    let channels = channels.max(1);
    let capacity = frames.max(1) * u64::from(channels);
    let slots: Box<[AtomicU32]> =
        (0..capacity).map(|_| AtomicU32::new(0)).collect::<Vec<_>>().into_boxed_slice();
    let shared = Arc::new(Shared {
        slots,
        capacity,
        channels,
        sample_rate: sample_rate.max(1),
        write: AtomicU64::new(0),
        read: AtomicU64::new(0),
        overrun_samples: AtomicU64::new(0),
        overrun_events: AtomicU64::new(0),
        callbacks: AtomicU64::new(0),
    });
    (RingProducer { shared: Arc::clone(&shared) }, RingConsumer { shared, read: 0 })
}

impl Shared {
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // The remainder is below `capacity`, a slice length.
    fn slot(&self, index: u64) -> &AtomicU32 {
        &self.slots[(index % self.capacity) as usize]
    }
}

impl RingProducer {
    /// Appends interleaved samples. Real-time safe: atomics only, never
    /// blocks. A trailing partial frame is ignored, so channels never shift.
    #[inline]
    pub fn push(&mut self, interleaved: &[f32]) {
        let shared = &*self.shared;
        let channels = usize::from(shared.channels);
        let whole = interleaved.len() - interleaved.len() % channels;
        let samples = &interleaved[..whole];
        let count = samples.len() as u64;
        let start = shared.write.load(Ordering::Relaxed);
        let end = start + count;

        // Make room: move `read` past what this push overwrites, before any
        // slot is touched, and count exactly the samples taken. The loop only
        // repeats if the consumer committed a read in between; it never waits.
        let needed = end.saturating_sub(shared.capacity);
        let mut read = shared.read.load(Ordering::Acquire);
        while needed > read {
            match shared.read.compare_exchange_weak(
                read,
                needed,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    shared.overrun_samples.fetch_add(needed - read, Ordering::Relaxed);
                    shared.overrun_events.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                Err(actual) => read = actual,
            }
        }
        // More than a full ring in one call: only the newest samples fit.
        let skip = count.saturating_sub(shared.capacity);
        let newest = &samples[usize::try_from(skip).unwrap_or(whole)..];
        for (index, value) in (start + skip..).zip(newest) {
            shared.slot(index).store(value.to_bits(), Ordering::Relaxed);
        }
        shared.write.store(end, Ordering::Release);
        shared.callbacks.fetch_add(1, Ordering::Release);
    }

    /// Channels per frame.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.shared.channels
    }

    /// Sample rate the ring was sized for.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate
    }
}

impl RingConsumer {
    /// Moves every available sample into `out` (cleared first). `out` should
    /// have [`RingConsumer::capacity`] reserved so this never reallocates.
    pub fn drain(&mut self, out: &mut Vec<f32>) -> Drained {
        let shared = &*self.shared;
        out.clear();
        // `read` before `write`: loaded the other way round, an overrunning
        // producer could move `read` past a stale `write`, and committing
        // that `write` would move `read` backwards.
        let mut from = shared.read.load(Ordering::Acquire);
        let write = shared.write.load(Ordering::Acquire);
        if from >= write {
            // Nothing unread (or a push larger than the ring is mid-flight).
            let lost = from.saturating_sub(self.read);
            self.read = self.read.max(from);
            return Drained { samples: 0, lost };
        }
        for index in from..write {
            out.push(f32::from_bits(shared.slot(index).load(Ordering::Relaxed)));
        }
        // Commit only if the producer did not take samples during the copy.
        // If it did, the copied samples before its new `read` may be
        // overwritten: drop them (the producer already counted them).
        let consumed_to = loop {
            match shared.read.compare_exchange(from, write, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break write,
                Err(actual) if actual >= write => {
                    out.clear();
                    break actual;
                }
                Err(actual) => {
                    out.drain(..usize::try_from(actual - from).unwrap_or(out.len()));
                    from = actual;
                }
            }
        };
        let lost = consumed_to - self.read - out.len() as u64;
        self.read = consumed_to;
        Drained { samples: out.len(), lost }
    }

    /// Interleaved samples the ring holds.
    #[must_use]
    pub fn capacity(&self) -> usize {
        usize::try_from(self.shared.capacity).unwrap_or(usize::MAX)
    }

    /// Channels per frame.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.shared.channels
    }

    /// Native sample rate.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate
    }

    /// Samples the producer overwrote before they were read, in total.
    #[must_use]
    pub fn overrun_samples(&self) -> u64 {
        self.shared.overrun_samples.load(Ordering::Relaxed)
    }

    /// Callbacks that overwrote unread samples, in total.
    #[must_use]
    pub fn overrun_events(&self) -> u64 {
        self.shared.overrun_events.load(Ordering::Relaxed)
    }

    /// Producer calls so far, including all-zero buffers. Health uses this:
    /// silence is still a buffer.
    #[must_use]
    pub fn callbacks(&self) -> u64 {
        self.shared.callbacks.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_lossless,
        clippy::cast_sign_loss
    )] // Test arithmetic on small, known values.

    use super::*;

    #[test]
    fn samples_come_out_in_order() {
        let (mut producer, mut consumer) = ring_with_frames(16_000, 2, 8);
        producer.push(&[1.0, 2.0, 3.0, 4.0]);
        producer.push(&[5.0, 6.0]);
        let mut out = Vec::with_capacity(consumer.capacity());
        assert_eq!(consumer.drain(&mut out), Drained { samples: 6, lost: 0 });
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        assert_eq!(consumer.drain(&mut out), Drained { samples: 0, lost: 0 });
        assert_eq!(consumer.callbacks(), 2);
    }

    #[test]
    fn overflow_keeps_the_newest_and_counts_the_rest() {
        let (mut producer, mut consumer) = ring_with_frames(16_000, 1, 4);
        for value in 0..10 {
            producer.push(&[value as f32]);
        }
        let mut out = Vec::with_capacity(consumer.capacity());
        let drained = consumer.drain(&mut out);
        assert_eq!(out, [6.0, 7.0, 8.0, 9.0]);
        assert_eq!(drained.lost, 6);
        assert_eq!(consumer.overrun_samples(), 6);
        assert_eq!(consumer.overrun_events(), 6);
    }

    #[test]
    fn a_partial_frame_is_dropped_so_channels_never_shift() {
        let (mut producer, mut consumer) = ring_with_frames(16_000, 2, 4);
        producer.push(&[1.0, 2.0, 3.0]);
        producer.push(&[4.0, 5.0]);
        let mut out = Vec::with_capacity(consumer.capacity());
        consumer.drain(&mut out);
        assert_eq!(out, [1.0, 2.0, 4.0, 5.0]);
    }

    #[test]
    fn one_push_larger_than_the_ring_keeps_its_newest_samples() {
        let (mut producer, mut consumer) = ring_with_frames(16_000, 1, 3);
        producer.push(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        let mut out = Vec::with_capacity(consumer.capacity());
        let drained = consumer.drain(&mut out);
        assert_eq!(out, [3.0, 4.0, 5.0]);
        assert_eq!(drained.lost, 2);
        assert_eq!(consumer.overrun_samples(), 2);
    }

    #[test]
    fn concurrent_producer_and_slow_consumer_never_see_torn_or_reordered_data() {
        // The producer writes an increasing counter; every drained run must be
        // strictly increasing by one, and every gap must be counted as lost.
        let (mut producer, mut consumer) = ring_with_frames(16_000, 1, 256);
        let writer = std::thread::spawn(move || {
            let mut next = 0_u32;
            let mut block = [0.0_f32; 37];
            for _ in 0..20_000 {
                for value in &mut block {
                    *value = f32::from_bits(next);
                    next += 1;
                }
                producer.push(&block);
            }
            next
        });
        let mut out = Vec::with_capacity(consumer.capacity());
        let mut expected = 0_u64;
        let mut lost = 0_u64;
        loop {
            let finished = writer.is_finished();
            let drained = consumer.drain(&mut out);
            expected += drained.lost;
            lost += drained.lost;
            for value in &out {
                assert_eq!(u64::from(value.to_bits()), expected, "torn or reordered sample");
                expected += 1;
            }
            if finished && drained.samples == 0 {
                break;
            }
        }
        let total = writer.join().unwrap();
        assert_eq!(expected, u64::from(total));
        assert!(lost > 0, "the consumer never fell behind; the test proves nothing");
        assert_eq!(lost, consumer.overrun_samples(), "every lost sample is counted exactly once");
    }
}
