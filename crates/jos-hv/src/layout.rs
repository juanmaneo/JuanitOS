// SPDX-License-Identifier: BSD-3-Clause
//! Physical memory: the frames the firmware leaves us, the arithmetic of
//! four-level page tables, and the entries of the host identity map, of
//! Intel's EPT and of AMD's nested page tables. Plus where the guest
//! lives in its own address space.

use alloc::vec::Vec;

pub const PAGE: u64 = 4096;
pub const PAGE_2M: u64 = 2 << 20;
pub const GIB: u64 = 1 << 30;

/// Below this, memory belongs to legacy: the real-mode IVT, the EBDA,
/// video and option ROMs. Never allocated from, even if reported free.
pub const LOW_MEMORY_LIMIT: u64 = 1 << 20;

/// The architectural limit of physical addresses (52 bits). Memory the
/// firmware reports above it cannot be mapped and is ignored.
pub const PHYS_LIMIT: u64 = 1 << 52;

/// Guest physical memory: where the first guest lives and how much it gets.
pub const GUEST_MEM_BYTES: u64 = 16 << 20;
/// A guest starts like a BIOS boot: its image at 0x7C00, CS:IP = 0000:7C00,
/// SS:SP = 0000:7C00 (the stack grows down below the image).
pub const GUEST_LOAD_ADDR: u64 = 0x7c00;
pub const GUEST_ENTRY_IP: u64 = 0x7c00;
pub const GUEST_STACK_SP: u64 = 0x7c00;
/// The largest guest image: from the load address up to the EBDA.
pub const GUEST_IMAGE_MAX: u64 = 0x8_0000 - GUEST_LOAD_ADDR;

/// A run of physical pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub len: u64,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.len)
    }
}

/// The physical frames free for the kernel: a bump allocator over the
/// regions the firmware reported as conventional memory, highest region
/// first (so the low megabytes, which a guest's firmware may want to see
/// identity-mapped one day, go last).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FrameMap {
    regions: Vec<Region>,
    allocated: u64,
}

impl FrameMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer a region of free memory. Anything below
    /// [`LOW_MEMORY_LIMIT`] and above [`PHYS_LIMIT`] is cut off; what is
    /// left is kept page-aligned.
    pub fn add(&mut self, region: Region) {
        let start = region
            .start
            .clamp(LOW_MEMORY_LIMIT, PHYS_LIMIT)
            .next_multiple_of(PAGE);
        let end = region.end().min(PHYS_LIMIT) & !(PAGE - 1);
        if end > start {
            self.regions.push(Region {
                start,
                len: end - start,
            });
            // Highest first; stable so equal starts keep their order.
            self.regions.sort_by_key(|r| core::cmp::Reverse(r.start));
        }
    }

    /// Bytes still free.
    pub fn free(&self) -> u64 {
        // Overlapping firmware regions may add up past 2^64.
        self.regions
            .iter()
            .fold(0, |sum, r| sum.saturating_add(r.len))
    }

    /// Bytes handed out so far.
    pub fn allocated(&self) -> u64 {
        self.allocated
    }

    /// The highest address of any region ever offered (plus one).
    pub fn top(&self) -> u64 {
        self.regions.iter().map(Region::end).max().unwrap_or(0)
    }

    /// `pages` contiguous pages whose start is a multiple of `align`
    /// bytes (a power of two, at least a page). Never freed: the kernel
    /// keeps what it takes for as long as it runs.
    pub fn alloc(&mut self, pages: u64, align: u64) -> Option<u64> {
        self.alloc_below(pages, align, u64::MAX)
    }

    /// As [`FrameMap::alloc`], but the pages must end at or below
    /// `limit` (shadow page tables for 32-bit PAE guests need a root
    /// below 4 GiB). Still the highest region that fits.
    pub fn alloc_below(&mut self, pages: u64, align: u64, limit: u64) -> Option<u64> {
        let align = align.max(PAGE);
        let bytes = pages.checked_mul(PAGE)?;
        if bytes == 0 {
            return None;
        }
        for r in &mut self.regions {
            let start = r.start.next_multiple_of(align);
            let Some(end) = start.checked_add(bytes) else {
                continue;
            };
            if end <= r.end() && end <= limit {
                let taken = end - r.start;
                r.start = end;
                r.len -= taken;
                self.allocated += bytes;
                return Some(start);
            }
        }
        None
    }
}

/// How many bytes of physical address space the host identity map must
/// cover: all of memory, the frame buffer and the local APIC, rounded up
/// to a whole gigabyte, and never less than 4 GiB (where the firmware
/// keeps its own MMIO) nor more than [`PHYS_LIMIT`].
pub fn identity_map_top(memory_top: u64, framebuffer_end: u64) -> u64 {
    const LAPIC_END: u64 = 0xfee0_1000;
    memory_top
        .max(framebuffer_end)
        .max(LAPIC_END)
        .clamp(4 * GIB, PHYS_LIMIT)
        .next_multiple_of(GIB)
}

pub fn pml4_index(addr: u64) -> usize {
    ((addr >> 39) & 0x1ff) as usize
}

pub fn pdpt_index(addr: u64) -> usize {
    ((addr >> 30) & 0x1ff) as usize
}

pub fn pd_index(addr: u64) -> usize {
    ((addr >> 21) & 0x1ff) as usize
}

pub fn pt_index(addr: u64) -> usize {
    ((addr >> 12) & 0x1ff) as usize
}

const PRESENT: u64 = 1;
const WRITE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const HUGE: u64 = 1 << 7;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// An entry of the host page tables pointing at the next-level table.
pub fn host_table_entry(phys: u64) -> u64 {
    (phys & ADDR_MASK) | PRESENT | WRITE
}

/// A 2 MiB leaf of the host identity map.
pub fn host_leaf_2m(phys: u64) -> u64 {
    (phys & !(PAGE_2M - 1)) | PRESENT | WRITE | HUGE
}

/// EPT (Intel): read, write and execute allowed.
const EPT_RWX: u64 = 0b111;
/// EPT memory type write-back, in bits 5:3 of a leaf.
const EPT_WB: u64 = 6 << 3;

/// An EPT entry pointing at the next-level table.
pub fn ept_table_entry(phys: u64) -> u64 {
    (phys & ADDR_MASK) | EPT_RWX
}

/// An EPT 4 KiB leaf: guest-physical `gpa` backed by host `phys`, cached.
pub fn ept_leaf_4k(phys: u64) -> u64 {
    (phys & ADDR_MASK) | EPT_RWX | EPT_WB
}

/// An EPT 2 MiB leaf (a page-directory entry with bit 7 set).
pub fn ept_leaf_2m(phys: u64) -> u64 {
    (phys & ADDR_MASK & !(PAGE_2M - 1)) | EPT_RWX | EPT_WB | HUGE
}

/// The EPT pointer: PML4 address, four-level walk (3 = length minus one),
/// write-back paging structures.
pub fn eptp(pml4_phys: u64) -> u64 {
    (pml4_phys & ADDR_MASK) | (3 << 3) | 6
}

/// A nested page-table (AMD) entry pointing at the next-level table. The
/// nested walk treats every guest access as a user access, so U/S is set.
pub fn npt_table_entry(phys: u64) -> u64 {
    (phys & ADDR_MASK) | PRESENT | WRITE | USER
}

/// A nested page-table 2 MiB leaf.
pub fn npt_leaf_2m(phys: u64) -> u64 {
    (phys & ADDR_MASK & !(PAGE_2M - 1)) | PRESENT | WRITE | USER | HUGE
}

/// The physical address an entry points at.
pub fn entry_addr(entry: u64) -> u64 {
    entry & ADDR_MASK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_map_cuts_low_memory_and_aligns() {
        let mut m = FrameMap::new();
        m.add(Region {
            start: 0,
            len: 2 << 20,
        });
        assert_eq!(m.free(), 1 << 20);
        m.add(Region {
            start: 0x10_0001,
            len: 0x3fff,
        });
        // 0x101000..0x104000.
        assert_eq!(m.free(), (1 << 20) + 0x3000);
        m.add(Region { start: 5, len: 10 });
        assert_eq!(m.free(), (1 << 20) + 0x3000);
        assert_eq!(m.top(), 0x20_0000);
        assert_eq!(FrameMap::new().top(), 0);
    }

    #[test]
    fn frame_map_allocates_highest_first() {
        let mut m = FrameMap::new();
        m.add(Region {
            start: 0x10_0000,
            len: 0x10_0000,
        });
        m.add(Region {
            start: 0x1_0000_0000,
            len: 0x5000,
        });
        assert_eq!(m.alloc(1, PAGE), Some(0x1_0000_0000));
        assert_eq!(m.alloc(4, PAGE), Some(0x1_0000_1000));
        // The high region is exhausted: fall through to the low one.
        assert_eq!(m.alloc(1, PAGE), Some(0x10_0000));
        // Aligned allocation skips to the boundary and wastes the gap.
        assert_eq!(m.alloc(1, 0x10000), Some(0x11_0000));
        assert_eq!(m.allocated(), 7 * PAGE);
        assert_eq!(m.free(), 0x10_0000 - 0x1_1000);
        assert_eq!(m.alloc(0x1000, PAGE), None);
        assert_eq!(m.alloc(0, PAGE), None);
        assert_eq!(m.alloc(u64::MAX, PAGE), None);
    }

    /// Found by fuzzing (`memmap`): a region at the top of the address
    /// space overflowed when it was page-aligned.
    #[test]
    fn regions_beyond_physical_addresses() {
        let mut m = FrameMap::new();
        m.add(Region {
            start: u64::MAX,
            len: 7,
        });
        m.add(Region {
            start: PHYS_LIMIT - PAGE,
            len: u64::MAX,
        });
        assert_eq!(m.free(), PAGE);
        assert_eq!(m.top(), PHYS_LIMIT);
        assert_eq!(m.alloc(1, 1 << 63), None);
        assert_eq!(m.alloc(u64::MAX / PAGE, PAGE), None, "end overflows");
        assert_eq!(m.alloc(1, PAGE), Some(PHYS_LIMIT - PAGE));
        assert_eq!(identity_map_top(u64::MAX, 0), PHYS_LIMIT);
        assert_eq!(identity_map_top(0, u64::MAX), PHYS_LIMIT);
        for _ in 0..=4096 {
            m.add(Region {
                start: 0,
                len: u64::MAX,
            });
        }
        assert_eq!(m.free(), u64::MAX);
    }

    #[test]
    fn frame_map_allocates_below_a_limit() {
        let mut m = FrameMap::new();
        m.add(Region {
            start: 0x10_0000,
            len: 0x10_0000,
        });
        m.add(Region {
            start: 0x1_0000_0000,
            len: 0x5000,
        });
        assert_eq!(m.alloc_below(2, PAGE, 0x1_0000_0000), Some(0x10_0000));
        assert_eq!(m.alloc_below(1, PAGE, 0x10_3000), Some(0x10_2000));
        assert_eq!(m.alloc_below(1, PAGE, 0x10_3000), None);
        assert_eq!(m.alloc(1, PAGE), Some(0x1_0000_0000));
    }

    #[test]
    fn identity_top() {
        assert_eq!(identity_map_top(0, 0), 4 * GIB);
        assert_eq!(identity_map_top(8 * GIB + 1, 0), 9 * GIB);
        assert_eq!(identity_map_top(0, 6 * GIB), 6 * GIB);
    }

    #[test]
    fn indices() {
        let a = (3u64 << 39) | (5 << 30) | (7 << 21) | (9 << 12) | 0x123;
        assert_eq!(pml4_index(a), 3);
        assert_eq!(pdpt_index(a), 5);
        assert_eq!(pd_index(a), 7);
        assert_eq!(pt_index(a), 9);
    }

    #[test]
    fn entries() {
        assert_eq!(host_table_entry(0x1234_5000 | 0xfff), 0x1234_5003);
        assert_eq!(host_leaf_2m(0x40_1234), 0x40_0083);
        assert_eq!(ept_table_entry(0x5000), 0x5007);
        assert_eq!(ept_leaf_4k(0x6000), 0x6037);
        assert_eq!(ept_leaf_2m(0x40_1000), 0x40_00b7);
        assert_eq!(eptp(0x7000), 0x701e);
        assert_eq!(npt_table_entry(0x8000), 0x8007);
        assert_eq!(npt_leaf_2m(0x60_9000), 0x60_0087);
        assert_eq!(entry_addr(0x9007), 0x9000);
    }
}
