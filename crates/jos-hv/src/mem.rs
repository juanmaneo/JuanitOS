// SPDX-License-Identifier: BSD-3-Clause
//! Physical memory after the firmware: the frames it reported free, and
//! the kernel's own identity map of the whole physical address space in
//! 2 MiB pages. Everything the kernel does runs with physical = virtual
//! addresses, so a table can be written through its physical address.

use jos_hv::layout::{self, FrameMap, Region, GIB, PAGE, PAGE_2M};
use uefi::mem::memory_map::{MemoryMap, MemoryMapOwned, MemoryType};

pub struct PhysMemory {
    map: FrameMap,
}

impl PhysMemory {
    /// The conventional memory of the final firmware memory map. Boot
    /// services code and data are left alone: the firmware's page
    /// tables and this kernel's stack live there.
    pub fn from_uefi(mm: &MemoryMapOwned) -> Self {
        let mut map = FrameMap::new();
        for d in mm.entries() {
            if d.ty == MemoryType::CONVENTIONAL {
                map.add(Region {
                    start: d.phys_start,
                    len: d.page_count.saturating_mul(PAGE),
                });
            }
        }
        PhysMemory { map }
    }

    /// `pages` zeroed pages, `align`-byte aligned.
    pub fn alloc_zeroed(&mut self, pages: u64, align: u64) -> Result<u64, &'static str> {
        let phys = self
            .map
            .alloc(pages, align)
            .ok_or("out of physical memory")?;
        let bytes = usize::try_from(pages * PAGE).map_err(|_| "allocation too large")?;
        // SAFETY: the frames are ours and identity-mapped.
        unsafe { core::ptr::write_bytes(phys as *mut u8, 0, bytes) };
        Ok(phys)
    }

    /// A pool of its own for another processor: `bytes` of contiguous
    /// frames taken from this one, below 4 GiB if possible (a 32-bit
    /// guest's shadow page tables are rooted there).
    pub fn carve(&mut self, bytes: u64) -> Result<Self, &'static str> {
        let pages = bytes.div_ceil(PAGE);
        let start = self
            .map
            .alloc_below(pages, PAGE, 4 * GIB)
            .or_else(|| self.map.alloc(pages, PAGE))
            .ok_or("out of physical memory")?;
        let mut map = FrameMap::new();
        map.add(Region {
            start,
            len: pages * PAGE,
        });
        Ok(PhysMemory { map })
    }

    pub fn alloc_page(&mut self) -> Result<u64, &'static str> {
        self.alloc_zeroed(1, PAGE)
    }

    pub fn allocated(&self) -> u64 {
        self.map.allocated()
    }

    pub fn top(&self) -> u64 {
        self.map.top()
    }
}

/// A page table (any level) at a physical address.
///
/// # Safety
/// `phys` must be a page the caller allocated for a table.
pub unsafe fn table(phys: u64) -> &'static mut [u64; 512] {
    &mut *(phys as *mut [u64; 512])
}

/// Entry `index` of the table at `phys`. The index is masked to the
/// table's 512 entries, as the `layout` index functions already do.
///
/// # Safety
/// As for [`table`].
pub unsafe fn slot(phys: u64, index: usize) -> &'static mut u64 {
    &mut *(phys as *mut u64).add(index & 0x1ff)
}

/// Build the identity map of `[0, top)` and return its CR3 value.
pub fn build_identity_map(pm: &mut PhysMemory, top: u64) -> Result<u64, &'static str> {
    let pml4 = pm.alloc_page()?;
    let mut addr = 0u64;
    while addr < top {
        // SAFETY: freshly allocated tables, identity-mapped.
        let pdpt = unsafe {
            let pml4_entry = slot(pml4, layout::pml4_index(addr));
            if *pml4_entry == 0 {
                *pml4_entry = layout::host_table_entry(pm.alloc_page()?);
            }
            layout::entry_addr(*pml4_entry)
        };
        let pd = pm.alloc_page()?;
        // SAFETY: as above.
        unsafe {
            *slot(pdpt, layout::pdpt_index(addr)) = layout::host_table_entry(pd);
            for (i, entry) in table(pd).iter_mut().enumerate() {
                *entry = layout::host_leaf_2m(addr + i as u64 * PAGE_2M);
            }
        }
        addr += GIB;
    }
    Ok(pml4)
}
