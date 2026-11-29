//! Allocation check for grab and diff. `harness = false` so the counter is the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aftersight_capture::{grab_and_diff, BufferPool, MockScreen};

struct Counting {
    allocs: AtomicUsize,
}

#[global_allocator]
static ALLOC: Counting = Counting { allocs: AtomicUsize::new(0) };

// SAFETY: `System` is the process allocator. The counter is atomic and does
// not alias the allocation. Each method forwards the pointer and layout that
// this allocator created.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.allocs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `layout` is the size the caller asked to allocate.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by `System::alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        self.allocs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `ptr` was returned by this allocator and `new_size` is the
        // requested size.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn main() -> ExitCode {
    let screen = MockScreen::new(1, 64, 36, 40);
    let pool = BufferPool::new(1);
    let mut previous = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    if grab_and_diff(&screen, &pool, &mut previous, 1, deadline).is_err() {
        return ExitCode::from(2);
    }
    ALLOC.allocs.store(0, Ordering::Relaxed);
    for _ in 0..10_000 {
        if grab_and_diff(&screen, &pool, &mut previous, 1, deadline).is_err() {
            return ExitCode::from(2);
        }
    }
    let allocations = ALLOC.allocs.load(Ordering::Relaxed);
    println!("allocations_per_10k_after_warmup {allocations}");
    if allocations == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
