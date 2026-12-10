//! Counts heap allocations across grab and diff.
//!
//! Only the measuring thread is counted. The allocator is process-wide, and
//! the test harness's own threads allocate on their own schedule (on Linux
//! they did, inside the measured window), which says nothing about grab and
//! diff.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aftersight_capture::{grab_and_diff, BufferPool, MockScreen};

struct Counting {
    allocs: AtomicUsize,
}

#[global_allocator]
static ALLOC: Counting = Counting { allocs: AtomicUsize::new(0) };

thread_local! {
    // `const` and not `Drop`: reading it never allocates or registers a
    // destructor, so the allocator can consult it.
    static MEASURING: Cell<bool> = const { Cell::new(false) };
}

fn count(counter: &AtomicUsize) {
    if MEASURING.try_with(Cell::get).unwrap_or(false) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: `System` is the process allocator. The counter is atomic and does
// not alias the allocation. Each method forwards the pointer and layout that
// this allocator created.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(&self.allocs);
        // SAFETY: `layout` is the size the caller asked to allocate.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by `System::alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(&self.allocs);
        // SAFETY: `ptr` was returned by this allocator and `new_size` is the
        // requested size.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[test]
fn ten_thousand_grabs_allocate_nothing_after_warmup() {
    let screen = MockScreen::new(1, 64, 36, 40);
    let pool = BufferPool::new(1);
    let mut previous = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    grab_and_diff(&screen, &pool, &mut previous, 1, deadline).expect("warm-up grab");
    ALLOC.allocs.store(0, Ordering::Relaxed);
    MEASURING.with(|on| on.set(true));
    for _ in 0..10_000 {
        grab_and_diff(&screen, &pool, &mut previous, 1, deadline).expect("grab");
    }
    MEASURING.with(|on| on.set(false));
    let allocations = ALLOC.allocs.load(Ordering::Relaxed);
    assert_eq!(allocations, 0);
}
