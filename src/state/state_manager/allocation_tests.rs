//! Allocation regression test: notify_update must not clone AppState when
//! there are no subscribers. Uses a counting global allocator to measure
//! allocation traffic during the notification window.

use super::*;

// ── Counting Allocator ────────────────────────────────────────────────────────
//
// Wraps the system allocator (libc malloc/free) and tracks bytes allocated
// when armed. Uses thread-local storage with try_with to avoid reentrancy
// panics during teardown.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOC_BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Arm the allocation counter on the current thread.
pub(crate) fn arm_alloc_counter() {
    ALLOC_BYTES.with(|c| c.set(Some(0)));
}

/// Disarm and return the bytes allocated since arming.
pub(crate) fn disarm_alloc_counter() -> usize {
    ALLOC_BYTES.with(|c| c.take().unwrap_or(0))
}

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let _ = ALLOC_BYTES.try_with(|c| {
                if let Some(bytes) = c.get() {
                    c.set(Some(bytes + layout.size()));
                }
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            let _ = ALLOC_BYTES.try_with(|c| {
                if let Some(bytes) = c.get() {
                    c.set(Some(bytes + layout.size()));
                }
            });
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old_size = layout.size();
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() && new_size > old_size {
            let _ = ALLOC_BYTES.try_with(|c| {
                if let Some(bytes) = c.get() {
                    c.set(Some(bytes + (new_size - old_size)));
                }
            });
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// ── Test ──────────────────────────────────────────────────────────────────────

#[test]
fn notify_update_with_no_subscribers_does_not_clone_app_state() {
    // Build StateManager with no subscribers.
    let sm = StateManager::new();

    // Seed fixture: 64 ChatMessages with 8 KiB content each (~512 KiB total).
    let content = "x".repeat(8192);
    for i in 0..64 {
        sm.add_user_message(format!("msg {}", i) + &content);
    }

    // Verify fixture size outside the counted region.
    {
        let state = sm.get_state();
        assert_eq!(
            state.chat.messages.len(),
            64,
            "fixture should have 64 messages"
        );
        let total_content: usize = state.chat.messages.iter().map(|m| m.content.len()).sum();
        assert!(
            total_content >= 512 * 1024,
            "fixture content should be >= 512 KiB, got {} bytes",
            total_content
        );
    }

    // Record revision before.
    let rev_before = sm.revision();

    // Arm counter, trigger notify_update via a state mutation, disarm.
    arm_alloc_counter();
    {
        let state = sm.state.read().unwrap();
        sm.notify_update(&state);
    }
    let allocated = disarm_alloc_counter();

    // Record revision after.
    let rev_after = sm.revision();

    // The bug: notify_update clones state unconditionally (line 1530), even
    // when there are no subscribers. With our 512 KiB fixture, this produces
    // a measurable allocation. The fix adds an early return before clone
    // when the subscriber set is empty.
    assert!(
        allocated < 4096,
        "notify_update allocated {} bytes with no subscribers; \
         expected <4096 if it only bumps revision",
        allocated
    );

    assert_eq!(
        rev_after,
        rev_before + 1,
        "revision should advance exactly once per notify_update"
    );
}
