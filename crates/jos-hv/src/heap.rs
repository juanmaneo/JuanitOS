// SPDX-License-Identifier: BSD-3-Clause
//! The kernel heap behind `alloc`. The firmware's pool allocator stops
//! existing with the boot services, so the kernel takes one large block
//! of pages from the firmware while it still can and runs its own
//! allocator on it from the very first allocation.

use linked_list_allocator::LockedHeap;
use uefi::boot::{self, AllocateType, MemoryType};

#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

/// The heap: enough for the console's shadow frame buffer (a 4K display
/// is 32 MiB), the font rasteriser and the memory map.
pub const HEAP_BYTES: usize = 96 << 20;

/// Take the pages from the firmware and start the allocator on them.
/// Must run before anything allocates.
pub fn init() -> Result<(), &'static str> {
    let pages = HEAP_BYTES / 4096;
    let ptr = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
        .map_err(|_| "cannot allocate the kernel heap")?;
    // SAFETY: the pages are ours for good (LOADER_DATA survives exiting
    // boot services), unused by anything else, and this runs once.
    unsafe { HEAP.lock().init(ptr.as_ptr(), HEAP_BYTES) };
    Ok(())
}

/// Bytes in use and bytes free, for the summary.
pub fn usage() -> (usize, usize) {
    let h = HEAP.lock();
    (h.used(), h.free())
}
