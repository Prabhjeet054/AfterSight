//! Testing prompt 05, item 3: with the consumer stalled, every callback past
//! the ring's 10 s overwrites the oldest audio and is counted, and the
//! producer never blocks: callback time p99 < 200 µs, with the consumer
//! stalled and with it draining concurrently. A shared runner has measured
//! 78 µs; a callback that waited on a lock would be milliseconds.
//!
//! One test in its own binary, so no other test shares the process while it
//! measures.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::{ring_for, RingProducer};

const CALLBACKS: usize = 100_000;
const BLOCK: usize = 480 * 2;
const P99_LIMIT: Duration = Duration::from_micros(200);

fn timed(producer: &mut RingProducer, block: &[f32]) -> Vec<Duration> {
    let mut times = Vec::with_capacity(CALLBACKS);
    for _ in 0..CALLBACKS {
        let started = Instant::now();
        producer.push(block);
        times.push(started.elapsed());
    }
    times.sort_unstable();
    times
}

fn report(label: &str, times: &[Duration]) -> Duration {
    let p50 = times[times.len() / 2];
    let p99 = times[times.len() * 99 / 100];
    let max = times[times.len() - 1];
    println!("{label}: p50 {p50:?}, p99 {p99:?}, max {max:?}");
    p99
}

#[test]
fn a_stalled_consumer_costs_counted_overwrites_never_a_blocked_callback() {
    let block = vec![0.1_f32; BLOCK];

    // Stalled: nobody drains.
    let (mut producer, consumer) = ring_for(48_000, 2);
    let stalled = timed(&mut producer, &block);
    assert_eq!(consumer.overrun_events(), (CALLBACKS - 1_000) as u64);
    assert_eq!(consumer.overrun_samples(), ((CALLBACKS - 1_000) * BLOCK) as u64);
    assert_eq!(consumer.callbacks(), CALLBACKS as u64);
    let stalled_p99 = report("stalled consumer", &stalled);

    // Draining concurrently, competing for the read index.
    let (mut producer, mut consumer) = ring_for(48_000, 2);
    let stop = Arc::new(AtomicBool::new(false));
    let stopper = Arc::clone(&stop);
    let drainer = std::thread::spawn(move || {
        let mut out = Vec::with_capacity(consumer.capacity());
        while !stopper.load(Ordering::SeqCst) {
            consumer.drain(&mut out);
        }
    });
    let busy = timed(&mut producer, &block);
    stop.store(true, Ordering::SeqCst);
    drainer.join().unwrap();
    let busy_p99 = report("draining consumer", &busy);

    assert!(stalled_p99 < P99_LIMIT, "stalled p99 {stalled_p99:?}");
    assert!(busy_p99 < P99_LIMIT, "draining p99 {busy_p99:?}");
}
