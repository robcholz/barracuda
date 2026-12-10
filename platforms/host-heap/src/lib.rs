//! Host accounting for the ordinary heap.
//!
//! Device Platforms split the ordinary heap (internal RAM) from the bulk-memory
//! domain (for example PSRAM). [`HostHeap`] lets the host Platforms mirror that
//! split, so runs approximate what a device must hold in internal RAM: as the
//! global allocator it counts ordinary allocations and can enforce a budget,
//! while `BulkVec`/`BulkBox` use the system allocator directly and are not
//! counted.
//!
//! Host-only machinery that never reaches firmware, such as the virtual
//! hardware models, allocates inside a [`HostOnly`] scope and is not counted
//! either, wherever the allocation is later freed. The count still includes
//! the host's I/O reactor, logger, and TUN driver, so it is an upper bound on
//! the device figure.

use portable_atomic::{AtomicUsize, Ordering};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::marker::PhantomData;

/// The prefix before every allocation that records whether it was counted.
const TAG_BYTES: usize = 16;

thread_local! {
    static HOST_ONLY: Cell<usize> = const { Cell::new(0) };
}

/// The ordinary-heap global allocator of a host Platform.
pub struct HostHeap {
    allocated: AtomicUsize,
    peak: AtomicUsize,
    limit: AtomicUsize,
}

/// The ordinary heap already holds more than the requested budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverBudget;

impl HostHeap {
    /// An unbounded heap.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            allocated: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            limit: AtomicUsize::new(usize::MAX),
        }
    }

    /// Counted bytes now allocated.
    pub fn allocated(&self) -> usize {
        self.allocated.load(Ordering::Relaxed)
    }

    /// The most counted bytes ever allocated at once.
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// Fails every counted allocation that would exceed `limit` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OverBudget`], leaving the heap unbounded, when more than
    /// `limit` bytes are already allocated.
    pub fn set_limit(&self, limit: usize) -> Result<(), OverBudget> {
        if self.allocated() > limit {
            return Err(OverBudget);
        }
        self.limit.store(limit, Ordering::Relaxed);
        Ok(())
    }

    fn reserve(&self, bytes: usize) -> bool {
        let limit = self.limit.load(Ordering::Relaxed);
        let reserved =
            self.allocated
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |allocated| {
                    allocated.checked_add(bytes).filter(|total| *total <= limit)
                });
        match reserved {
            Ok(previous) => {
                self.peak.fetch_max(previous + bytes, Ordering::Relaxed);
                true
            }
            Err(_allocated) => false,
        }
    }

    fn release(&self, bytes: usize) {
        self.allocated.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// The tagged block around a `layout` allocation, and the offset of the
    /// caller's bytes in it.
    fn tagged(layout: Layout) -> Option<(Layout, usize)> {
        let offset = layout.align().max(TAG_BYTES);
        let size = layout.size().checked_add(offset)?;
        Some((Layout::from_size_align(size, layout.align()).ok()?, offset))
    }

    /// # Safety
    ///
    /// `allocate` returns a null pointer or a block fitting `tagged`.
    unsafe fn allocate(&self, layout: Layout, allocate: impl FnOnce(Layout) -> *mut u8) -> *mut u8 {
        let Some((tagged, offset)) = Self::tagged(layout) else {
            return std::ptr::null_mut();
        };
        let counted = !in_host_only_scope();
        if counted && !self.reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        let block = allocate(tagged);
        if block.is_null() {
            if counted {
                self.release(layout.size());
            }
            return block;
        }
        // SAFETY: the block holds `offset` tag bytes before the caller's.
        unsafe {
            let bytes = block.add(offset);
            bytes.sub(1).write(u8::from(counted));
            bytes
        }
    }

    /// # Safety
    ///
    /// `bytes` was returned by this heap for `layout`.
    unsafe fn counted(bytes: *mut u8) -> bool {
        // SAFETY: the caller's bytes follow their tag.
        unsafe { bytes.sub(1).read() != 0 }
    }
}

impl Default for HostHeap {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: every block comes from `System` with room for its tag in front, and
// is returned to `System` with the layout it was allocated with.
unsafe impl GlobalAlloc for HostHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `System::alloc` returns null or a block fitting the layout.
        unsafe { self.allocate(layout, |tagged| System.alloc(tagged)) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as for `alloc`.
        unsafe { self.allocate(layout, |tagged| System.alloc_zeroed(tagged)) }
    }

    unsafe fn dealloc(&self, bytes: *mut u8, layout: Layout) {
        let Some((tagged, offset)) = Self::tagged(layout) else {
            return;
        };
        // SAFETY: `bytes` came from `alloc` for `layout`, `offset` bytes into
        // a `tagged` block.
        unsafe {
            if Self::counted(bytes) {
                self.release(layout.size());
            }
            System.dealloc(bytes.sub(offset), tagged);
        }
    }

    unsafe fn realloc(&self, bytes: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let (Some((tagged, offset)), Some(new_tagged)) = (
            Self::tagged(layout),
            new_size.checked_add(layout.align().max(TAG_BYTES)),
        ) else {
            return std::ptr::null_mut();
        };
        // SAFETY: `bytes` came from `alloc` for `layout`.
        let counted = unsafe { Self::counted(bytes) };
        let grown = new_size.saturating_sub(layout.size());
        if counted && !self.reserve(grown) {
            return std::ptr::null_mut();
        }
        // SAFETY: the block is `tagged`; the new one keeps the same offset and
        // `System::realloc` copies the tag with the caller's bytes.
        let block = unsafe { System.realloc(bytes.sub(offset), tagged, new_tagged) };
        if block.is_null() {
            if counted {
                self.release(grown);
            }
            return block;
        }
        if counted {
            self.release(layout.size().saturating_sub(new_size));
        }
        // SAFETY: the new block holds `offset` tag bytes before the caller's.
        unsafe { block.add(offset) }
    }
}

/// While alive, this thread's allocations are host-only and not counted.
///
/// Scopes nest; a thread that holds one for its whole life never counts.
#[must_use = "allocations are uncounted only while the scope is alive"]
pub struct HostOnly(PhantomData<*const ()>);

impl HostOnly {
    /// Opens a host-only scope on this thread.
    pub fn enter() -> Self {
        HOST_ONLY.with(|depth| depth.set(depth.get() + 1));
        Self(PhantomData)
    }
}

impl Drop for HostOnly {
    fn drop(&mut self) {
        HOST_ONLY.with(|depth| depth.set(depth.get() - 1));
    }
}

fn in_host_only_scope() -> bool {
    HOST_ONLY.try_with(|depth| depth.get() > 0).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_ordinary_allocations_but_not_host_only_ones() {
        let heap = HostHeap::new();
        let layout = Layout::from_size_align(100, 64).unwrap_or(Layout::new::<u8>());
        // SAFETY: each block is freed with the layout it was allocated with.
        unsafe {
            let counted = heap.alloc(layout);
            assert_eq!(counted as usize % 64, 0);
            assert_eq!(heap.allocated(), 100);
            let scope = HostOnly::enter();
            let host = heap.alloc(layout);
            let counted = heap.realloc(counted, layout, 300);
            drop(scope);
            assert_eq!(heap.allocated(), 300);
            assert_eq!(heap.peak(), 300);
            heap.dealloc(host, layout);
            assert_eq!(heap.allocated(), 300);
            let shrunk = Layout::from_size_align(300, 64).unwrap_or(layout);
            heap.dealloc(counted, shrunk);
            assert_eq!(heap.allocated(), 0);
            assert_eq!(heap.peak(), 300);
        }
    }

    #[test]
    fn a_limit_fails_counted_allocations_only() {
        let heap = HostHeap::new();
        assert_eq!(heap.set_limit(64), Ok(()));
        let layout = Layout::new::<[u8; 128]>();
        // SAFETY: the host-only block is freed with its layout.
        unsafe {
            assert!(heap.alloc(layout).is_null());
            let _scope = HostOnly::enter();
            let host = heap.alloc(layout);
            assert!(!host.is_null());
            heap.dealloc(host, layout);
        }
        assert_eq!(heap.allocated(), 0);
    }
}
