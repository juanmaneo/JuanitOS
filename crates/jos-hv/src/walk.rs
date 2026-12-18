// SPDX-License-Identifier: BSD-3-Clause
//! Walking the guest's own page tables: guest-virtual (linear) to
//! guest-physical, the way the guest's CPU would. The hypervisor needs it
//! to read the instruction behind an exit that does not describe itself,
//! an access to emulated device memory.
//!
//! All four x86 paging modes are covered: none (CR0.PG clear), 32-bit
//! (4 KiB and, with CR4.PSE, 4 MiB pages), PAE (4 KiB and 2 MiB), and
//! long mode with four or, with CR4.LA57, five levels (4 KiB, 2 MiB,
//! 1 GiB). Access rights are not checked: the guest already made the
//! access, and only the address is wanted.

use crate::msr::{CR0_PG, CR4_PAE, EFER_LMA};

/// CR4.PSE: 4 MiB pages in 32-bit paging.
pub const CR4_PSE: u64 = 1 << 4;
/// CR4.LA57: five-level paging in long mode.
pub const CR4_LA57: u64 = 1 << 12;

const PRESENT: u64 = 1;
const PAGE_SIZE_BIT: u64 = 1 << 7;
/// Physical-address bits 51:12 of a 64-bit entry.
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// Guest-physical memory, as far as the walker reads it.
pub trait GuestPhys {
    /// Fill `buf` from guest-physical `gpa`; `false` if any of it is not
    /// guest RAM.
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool;
}

/// The registers that decide how the guest translates addresses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Paging {
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
}

fn read_u32(mem: &dyn GuestPhys, gpa: u64) -> Option<u64> {
    let mut b = [0u8; 4];
    mem.read(gpa, &mut b)
        .then(|| u64::from(u32::from_le_bytes(b)))
}

fn read_u64(mem: &dyn GuestPhys, gpa: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    mem.read(gpa, &mut b).then(|| u64::from_le_bytes(b))
}

/// The guest-physical address of `linear`, or `None` if the guest's
/// tables do not map it (or live outside guest RAM).
pub fn translate(mem: &dyn GuestPhys, paging: &Paging, linear: u64) -> Option<u64> {
    if paging.cr0 & CR0_PG == 0 {
        return Some(linear & 0xffff_ffff);
    }
    if paging.efer & EFER_LMA != 0 {
        let levels = if paging.cr4 & CR4_LA57 != 0 { 5 } else { 4 };
        return walk_64(mem, paging.cr3 & ADDR_MASK, levels, linear);
    }
    if paging.cr4 & CR4_PAE != 0 {
        let linear = linear & 0xffff_ffff;
        let pdpte = read_u64(mem, (paging.cr3 & 0xffff_ffe0) + 8 * ((linear >> 30) & 3))?;
        if pdpte & PRESENT == 0 {
            return None;
        }
        return walk_64(mem, pdpte & ADDR_MASK, 2, linear);
    }
    walk_32(mem, paging, linear & 0xffff_ffff)
}

/// `levels` levels of 512 eight-byte entries, the top one at `table`.
fn walk_64(mem: &dyn GuestPhys, mut table: u64, levels: u32, linear: u64) -> Option<u64> {
    for level in (0..levels).rev() {
        let shift = 12 + 9 * level;
        let entry = read_u64(mem, table + 8 * ((linear >> shift) & 511))?;
        if entry & PRESENT == 0 {
            return None;
        }
        // Large pages: 1 GiB at level 2, 2 MiB at level 1.
        if (level == 1 || level == 2) && entry & PAGE_SIZE_BIT != 0 {
            let offset_mask = (1u64 << shift) - 1;
            return Some((entry & ADDR_MASK & !offset_mask) | (linear & offset_mask));
        }
        table = entry & ADDR_MASK;
    }
    Some(table | (linear & 0xfff))
}

fn walk_32(mem: &dyn GuestPhys, paging: &Paging, linear: u64) -> Option<u64> {
    let pde = read_u32(mem, (paging.cr3 & 0xffff_f000) + 4 * (linear >> 22))?;
    if pde & PRESENT == 0 {
        return None;
    }
    if paging.cr4 & CR4_PSE != 0 && pde & PAGE_SIZE_BIT != 0 {
        // PSE-36: bits 20:13 of the entry are physical bits 39:32.
        let high = ((pde >> 13) & 0xff) << 32;
        return Some(high | (pde & 0xffc0_0000) | (linear & 0x3f_ffff));
    }
    let pte = read_u32(mem, (pde & 0xffff_f000) + 4 * ((linear >> 12) & 1023))?;
    if pte & PRESENT == 0 {
        return None;
    }
    Some((pte & 0xffff_f000) | (linear & 0xfff))
}

/// Read `buf.len()` bytes of guest-virtual memory at `linear`, page by
/// page. Returns how many bytes could be read (a fetch may run into an
/// unmapped page and still have a whole instruction before it).
pub fn read_virtual(mem: &dyn GuestPhys, paging: &Paging, linear: u64, buf: &mut [u8]) -> usize {
    let mut done = 0;
    let mut rest = buf;
    while !rest.is_empty() {
        let at = linear.wrapping_add(done as u64);
        let Some(gpa) = translate(mem, paging, at) else {
            break;
        };
        let in_page = (0x1000 - (at & 0xfff)) as usize;
        let n = in_page.min(rest.len());
        let (chunk, tail) = core::mem::take(&mut rest).split_at_mut(n);
        if !mem.read(gpa, chunk) {
            break;
        }
        done += chunk.len();
        rest = tail;
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    use crate::msr::EFER_LME;

    /// 16 MiB of guest RAM.
    struct Ram(Vec<u8>);

    impl Ram {
        fn new() -> Self {
            Ram(vec![0; 16 << 20])
        }
        fn put32(&mut self, at: u64, v: u64) {
            let at = at as usize;
            self.0[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
        fn put64(&mut self, at: u64, v: u64) {
            let at = at as usize;
            self.0[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
    }

    impl GuestPhys for Ram {
        fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
            let at = gpa as usize;
            match self.0.get(at..at + buf.len()) {
                Some(src) => {
                    buf.copy_from_slice(src);
                    true
                }
                None => false,
            }
        }
    }

    const LONG: Paging = Paging {
        cr0: CR0_PG | 1,
        cr3: 0x1000,
        cr4: CR4_PAE,
        efer: EFER_LME | EFER_LMA,
    };

    #[test]
    fn no_paging_is_identity() {
        let ram = Ram::new();
        let p = Paging::default();
        assert_eq!(translate(&ram, &p, 0x1_2345_6789), Some(0x2345_6789));
    }

    #[test]
    fn long_mode_4k_2m_1g() {
        let mut ram = Ram::new();
        // Kernel address 0xffffffff81000000: PML4 511, PDPT 510, PD 8.
        let lin = 0xffff_ffff_8100_0123u64;
        ram.put64(0x1000 + 8 * 511, 0x2000 | 3);
        ram.put64(0x2000 + 8 * 510, 0x3000 | 3);
        ram.put64(0x3000 + 8 * 8, 0x4000 | 3);
        ram.put64(0x4000, 0x0050_0000 | 3);
        assert_eq!(translate(&ram, &LONG, lin), Some(0x50_0123));
        // The same PD entry as a 2 MiB page.
        ram.put64(0x3000 + 8 * 8, 0x0060_0000 | 0x83);
        assert_eq!(translate(&ram, &LONG, lin + 0x1000), Some(0x60_1123));
        // The PDPT entry as a 1 GiB page.
        ram.put64(0x2000 + 8 * 510, 0x4000_0000 | 0x83);
        assert_eq!(translate(&ram, &LONG, lin), Some(0x4100_0123));
        // Not present at the top.
        assert_eq!(translate(&ram, &LONG, 0x1000), None);
        // A table outside RAM.
        ram.put64(0x1000, 0x1_0000_0000 | 3);
        assert_eq!(translate(&ram, &LONG, 0x1000), None);
    }

    #[test]
    fn long_mode_page_table_entry_absent() {
        let mut ram = Ram::new();
        ram.put64(0x1000, 0x2000 | 3);
        ram.put64(0x2000, 0x3000 | 3);
        ram.put64(0x3000, 0x4000 | 3);
        assert_eq!(translate(&ram, &LONG, 0x5000), None);
        ram.put64(0x4000 + 8 * 5, 0x7000 | 1);
        assert_eq!(translate(&ram, &LONG, 0x5abc), Some(0x7abc));
    }

    #[test]
    fn five_levels() {
        let mut ram = Ram::new();
        let p = Paging {
            cr4: CR4_PAE | CR4_LA57,
            ..LONG
        };
        ram.put64(0x1000, 0x2000 | 3);
        ram.put64(0x2000, 0x3000 | 3);
        ram.put64(0x3000, 0x4000 | 3);
        ram.put64(0x4000, 0x0020_0000 | 0x83);
        assert_eq!(translate(&ram, &p, 0x1_2345), Some(0x21_2345));
    }

    #[test]
    fn pae() {
        let mut ram = Ram::new();
        let p = Paging {
            cr0: CR0_PG | 1,
            cr3: 0x1020,
            cr4: CR4_PAE,
            efer: 0,
        };
        // 0xc0400123: PDPTE 3, PDE 2, PTE 0.
        ram.put64(0x1020 + 24, 0x2000 | 1);
        ram.put64(0x2000 + 16, 0x3000 | 3);
        ram.put64(0x3000, 0x9000 | 3);
        assert_eq!(translate(&ram, &p, 0xc040_0123), Some(0x9123));
        ram.put64(0x2000 + 16, 0x0080_0000 | 0x83);
        assert_eq!(translate(&ram, &p, 0xc040_0123), Some(0x80_0123));
        assert_eq!(translate(&ram, &p, 0x0040_0123), None);
        // The PDPT outside RAM.
        let p = Paging {
            cr3: 0xffff_f000,
            ..p
        };
        assert_eq!(translate(&ram, &p, 0xc040_0123), None);
    }

    #[test]
    fn thirty_two_bit() {
        let mut ram = Ram::new();
        let mut p = Paging {
            cr0: CR0_PG | 1,
            cr3: 0x1000,
            cr4: 0,
            efer: 0,
        };
        // 0xc0001234: PDE 768, PTE 1.
        ram.put32(0x1000 + 4 * 768, 0x2000 | 3);
        ram.put32(0x2004, 0x5000 | 3);
        assert_eq!(translate(&ram, &p, 0xc000_1234), Some(0x5234));
        assert_eq!(translate(&ram, &p, 0xc000_2234), None);
        assert_eq!(translate(&ram, &p, 0x1234), None);
        // A 4 MiB page, with PSE-36 bits; without CR4.PSE it is a table.
        ram.put32(0x1000 + 4 * 768, 0x0040_0000 | (0x3 << 13) | 0x83);
        assert_eq!(translate(&ram, &p, 0xc000_1234), None);
        p.cr4 = CR4_PSE;
        assert_eq!(translate(&ram, &p, 0xc000_1234), Some(0x3_0040_1234));
        // The page table, then the directory, outside RAM.
        ram.put32(0x1000 + 4 * 768, 0xffff_f000 | 3);
        assert_eq!(translate(&ram, &p, 0xc000_1234), None);
        p.cr3 = 0xffff_f000;
        assert_eq!(translate(&ram, &p, 0xc000_1234), None);
    }

    #[test]
    fn reads_across_pages() {
        let mut ram = Ram::new();
        ram.put64(0x1000, 0x2000 | 3);
        ram.put64(0x2000, 0x3000 | 3);
        ram.put64(0x3000, 0x4000 | 3);
        // Virtual pages 0x10 and 0x11 are physical 0x9000 and 0x7000.
        ram.put64(0x4000 + 8 * 0x10, 0x9000 | 3);
        ram.put64(0x4000 + 8 * 0x11, 0x7000 | 3);
        ram.put64(0x9ff8, 0x0807_0605_0403_0201);
        ram.put64(0x7000, 0x100f_0e0d_0c0b_0a09);
        let mut buf = [0u8; 16];
        assert_eq!(read_virtual(&ram, &LONG, 0x10ff8, &mut buf), 16);
        assert_eq!(buf, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        // The second page unmapped: half the bytes.
        ram.put64(0x4000 + 8 * 0x11, 0);
        assert_eq!(read_virtual(&ram, &LONG, 0x10ff8, &mut buf), 8);
        // Mapped outside RAM.
        ram.put64(0x4000 + 8 * 0x10, 0x8000_0000 | 3);
        assert_eq!(read_virtual(&ram, &LONG, 0x10ff8, &mut buf), 0);
    }
}
