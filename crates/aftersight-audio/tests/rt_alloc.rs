//! Testing prompt 05, item 2: the producer path (what the OS callback runs)
//! makes zero heap allocations over 100,000 callbacks, with a draining
//! consumer and with a stalled one (the overwrite path), and it names no lock
//! type.
//!
//! A counting global allocator counts allocations made on the thread playing
//! the OS callback while a thread-local flag is set.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use aftersight_audio::{ring_for, RingProducer};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

// SAFETY: forwards every call to the system allocator unchanged; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.with(Cell::get) {
            ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.with(Cell::get) {
            ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const CALLBACKS: usize = 100_000;
/// 10 ms of 48 kHz stereo per callback.
const BLOCK: usize = 480 * 2;

/// Runs `CALLBACKS` pushes with counting on; returns the allocations seen.
fn callbacks(producer: &mut RingProducer, block: &[f32]) -> u64 {
    let before = ALLOCATIONS.load(Ordering::SeqCst);
    COUNTING.with(|flag| flag.set(true));
    for _ in 0..CALLBACKS {
        producer.push(block);
    }
    COUNTING.with(|flag| flag.set(false));
    ALLOCATIONS.load(Ordering::SeqCst) - before
}

#[test]
fn the_counter_sees_an_allocation() {
    // Proves the hook works, so zero below means zero.
    COUNTING.with(|flag| flag.set(true));
    let before = ALLOCATIONS.load(Ordering::SeqCst);
    let boxed = std::hint::black_box(Box::new([0_u8; 64]));
    let after = ALLOCATIONS.load(Ordering::SeqCst);
    COUNTING.with(|flag| flag.set(false));
    drop(boxed);
    assert!(after > before);
}

#[test]
fn one_hundred_thousand_callbacks_allocate_nothing_while_the_consumer_drains() {
    let (mut producer, mut consumer) = ring_for(48_000, 2);
    let stop = Arc::new(AtomicBool::new(false));
    let stopper = Arc::clone(&stop);
    let drainer = std::thread::spawn(move || {
        let mut out = Vec::with_capacity(consumer.capacity());
        let mut taken = 0_u64;
        while !stopper.load(Ordering::SeqCst) {
            taken += consumer.drain(&mut out).samples as u64;
            std::thread::yield_now();
        }
        taken += consumer.drain(&mut out).samples as u64;
        (taken, consumer.overrun_samples())
    });
    let block = vec![0.25_f32; BLOCK];
    let allocations = callbacks(&mut producer, &block);
    stop.store(true, Ordering::SeqCst);
    let (taken, lost) = drainer.join().unwrap();
    assert_eq!(allocations, 0);
    assert_eq!(taken + lost, (CALLBACKS * BLOCK) as u64, "every sample was read or counted");
}

#[test]
fn one_hundred_thousand_overwriting_callbacks_allocate_nothing() {
    let (mut producer, consumer) = ring_for(48_000, 2);
    let block = vec![0.25_f32; BLOCK];
    let allocations = callbacks(&mut producer, &block);
    assert_eq!(allocations, 0);
    // The ring holds 10 s = 1,000 callbacks; every later one overwrote.
    assert_eq!(consumer.overrun_events(), (CALLBACKS - 1_000) as u64);
}

#[test]
fn the_callback_module_names_no_lock_type() {
    let source = include_str!("../src/ring.rs");
    let code = source.split("#[cfg(test)]").next().unwrap();
    let imports: Vec<&str> = code.lines().filter(|line| line.starts_with("use ")).collect();
    assert_eq!(
        imports,
        ["use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};", "use std::sync::Arc;"],
        "ring.rs may import atomics and Arc only"
    );
    for banned in [
        "Mutex",
        "RwLock",
        "Condvar",
        "parking_lot",
        "Barrier",
        "spin",
        "tracing",
        "log::",
        "print",
    ] {
        assert!(!code.contains(banned), "ring.rs mentions {banned}");
    }
}
