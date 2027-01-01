//! Counting allocator for tests that assert a per-frame allocation is gone.
//!
//! It counts allocations of at least [`NOISE_MESSAGE_MAX_BYTES`] on the calling
//! thread, so a test reading the count while others run on their own threads
//! sees only its own frames. Tests using it run on Tokio's current-thread
//! runtime so the whole stream stays on the test's thread.

use std::alloc::{
    GlobalAlloc,
    Layout,
    System,
};
use std::cell::Cell;

use crate::messaging::network::NOISE_MESSAGE_MAX_BYTES;

thread_local! {
    static LARGE_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn note(size: usize) {
    if size >= NOISE_MESSAGE_MAX_BYTES {
        LARGE_ALLOCATIONS.with(|count| count.set(count.get() + 1));
    }
}

// SAFETY: every method forwards to `System` with the layout and pointer it was
// given; `note` only updates a const-initialised `Cell`, which allocates
// nothing, so the allocator never re-enters itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: `layout` is forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: `layout` is forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        // SAFETY: `ptr`, `layout` and `new_size` are forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` are forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// Number of allocations of at least [`NOISE_MESSAGE_MAX_BYTES`] made on this
/// thread so far.
pub(crate) fn large_allocations() -> usize {
    LARGE_ALLOCATIONS.with(Cell::get)
}
