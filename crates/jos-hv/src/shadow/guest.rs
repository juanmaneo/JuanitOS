// SPDX-License-Identifier: BSD-3-Clause
//! The guest's page tables walked the way its CPU would on a page fault:
//! unlike [`crate::walk`], which only wants an address, this walk keeps
//! the access rights of every level, the size of the page, and where
//! each entry lives so the accessed and dirty bits can be set.
//!
//! Covered: 32-bit paging (4 KiB pages, 4 MiB ones with CR4.PSE), PAE
//! (4 KiB, 2 MiB) and four-level long mode (4 KiB, 2 MiB, 1 GiB).
//! Reserved bits are not checked: a guest that sets them gets the
//! mapping instead of a reserved-bit fault.

use crate::msr::{CR4_PAE, EFER_LMA, EFER_NXE};
use crate::walk::{GuestPhys, Paging, CR4_PSE};

pub const PRESENT: u64 = 1;
pub const WRITABLE: u64 = 1 << 1;
pub const USER: u64 = 1 << 2;
pub const ACCESSED: u64 = 1 << 5;
pub const DIRTY: u64 = 1 << 6;
pub const LARGE: u64 = 1 << 7;
pub const GLOBAL: u64 = 1 << 8;
pub const NO_EXECUTE: u64 = 1 << 63;
/// Physical-address bits 51:12 of a 64-bit entry.
pub const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// The size of the guest page that maps an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    K4,
    M2,
    M4,
    G1,
}

impl Size {
    pub fn bytes(self) -> u64 {
        match self {
            Size::K4 => 0x1000,
            Size::M2 => 0x20_0000,
            Size::M4 => 0x40_0000,
            Size::G1 => 0x4000_0000,
        }
    }
}

/// One paging-structure entry the walk used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Its guest-physical address.
    pub gpa: u64,
    pub value: u64,
    /// Has an accessed bit (PAE's page-directory-pointer entries do not).
    pub has_accessed: bool,
}

/// A successful walk: the page, and the rights of the whole path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Walk {
    /// Guest-physical base of the page, aligned to its size.
    pub base: u64,
    pub size: Size,
    /// Writable and user-accessible at every level.
    pub writable: bool,
    pub user: bool,
    /// Execute-disabled at some level (only with EFER.NXE).
    pub nx: bool,
    pub global: bool,
    pub dirty: bool,
    entries: [Option<Entry>; 4],
}

impl Walk {
    /// The entries from the top level down; the last one is the leaf.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().flatten()
    }

    /// The guest-physical address `linear` translates to.
    pub fn gpa(&self, linear: u64) -> u64 {
        self.base | (linear & (self.size.bytes() - 1))
    }
}

/// Why a walk stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// An entry on the path is not present.
    NotPresent,
    /// A table on the path is not in guest RAM.
    Outside { gpa: u64 },
}

struct Builder {
    entries: [Option<Entry>; 4],
    count: usize,
    writable: bool,
    user: bool,
    nx: bool,
}

impl Builder {
    fn new() -> Self {
        Builder {
            entries: [None; 4],
            count: 0,
            writable: true,
            user: true,
            nx: false,
        }
    }

    /// Read the entry at `gpa` (4 or 8 bytes wide) and add it to the path
    /// (`has_accessed`: whether it has an accessed bit).
    fn read(
        &mut self,
        mem: &dyn GuestPhys,
        gpa: u64,
        wide: bool,
        has_accessed: bool,
    ) -> Result<u64, Miss> {
        let value = if wide {
            let mut b = [0u8; 8];
            mem.read(gpa, &mut b).then(|| u64::from_le_bytes(b))
        } else {
            let mut b = [0u8; 4];
            mem.read(gpa, &mut b)
                .then(|| u64::from(u32::from_le_bytes(b)))
        };
        let value = value.ok_or(Miss::Outside { gpa })?;
        if value & PRESENT == 0 {
            return Err(Miss::NotPresent);
        }
        if let Some(slot) = self.entries.get_mut(self.count) {
            *slot = Some(Entry {
                gpa,
                value,
                has_accessed,
            });
            self.count += 1;
        }
        Ok(value)
    }

    /// Fold the rights of `value` into the path's; `nx` honours bit 63.
    fn rights(&mut self, value: u64, nx: bool) {
        self.writable &= value & WRITABLE != 0;
        self.user &= value & USER != 0;
        self.nx |= nx && value & NO_EXECUTE != 0;
    }

    fn done(self, base: u64, size: Size, leaf: u64) -> Walk {
        Walk {
            base,
            size,
            writable: self.writable,
            user: self.user,
            nx: self.nx,
            global: leaf & GLOBAL != 0,
            dirty: leaf & DIRTY != 0,
            entries: self.entries,
        }
    }
}

/// Walk the guest's tables for `linear` (paging must be on).
pub fn walk(mem: &dyn GuestPhys, paging: &Paging, linear: u64) -> Result<Walk, Miss> {
    let mut b = Builder::new();
    if paging.efer & EFER_LMA != 0 {
        let nx = paging.efer & EFER_NXE != 0;
        let mut table = paging.cr3 & ADDR_MASK;
        for level in (0..4u32).rev() {
            let shift = 12 + 9 * level;
            let e = b.read(mem, table + 8 * ((linear >> shift) & 511), true, true)?;
            b.rights(e, nx);
            if level == 0 {
                return Ok(b.done(e & ADDR_MASK, Size::K4, e));
            }
            if (level == 1 || level == 2) && e & LARGE != 0 {
                let size = if level == 2 { Size::G1 } else { Size::M2 };
                return Ok(b.done(e & ADDR_MASK & !(size.bytes() - 1), size, e));
            }
            table = e & ADDR_MASK;
        }
    }
    let linear = linear & 0xffff_ffff;
    if paging.cr4 & CR4_PAE != 0 {
        let nx = paging.efer & EFER_NXE != 0;
        // PAE's PDPTEs have no accessed bit.
        let pdpte = b.read(
            mem,
            (paging.cr3 & 0xffff_ffe0) + 8 * (linear >> 30),
            true,
            false,
        )?;
        let pde = b.read(
            mem,
            (pdpte & ADDR_MASK) + 8 * ((linear >> 21) & 511),
            true,
            true,
        )?;
        b.rights(pde, nx);
        if pde & LARGE != 0 {
            return Ok(b.done(pde & ADDR_MASK & !0x1f_ffff, Size::M2, pde));
        }
        let pte = b.read(
            mem,
            (pde & ADDR_MASK) + 8 * ((linear >> 12) & 511),
            true,
            true,
        )?;
        b.rights(pte, nx);
        return Ok(b.done(pte & ADDR_MASK, Size::K4, pte));
    }
    let pde = b.read(
        mem,
        (paging.cr3 & 0xffff_f000) + 4 * (linear >> 22),
        false,
        true,
    )?;
    b.rights(pde, false);
    if paging.cr4 & CR4_PSE != 0 && pde & LARGE != 0 {
        // PSE-36: bits 20:13 of the entry are physical bits 39:32.
        let base = (pde & 0xffc0_0000) | (((pde >> 13) & 0xff) << 32);
        return Ok(b.done(base, Size::M4, pde));
    }
    let pte = b.read(
        mem,
        (pde & 0xffff_f000) + 4 * ((linear >> 12) & 1023),
        false,
        true,
    )?;
    b.rights(pte, false);
    Ok(b.done(pte & 0xffff_f000, Size::K4, pte))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::msr::{CR0_PE, CR0_PG, EFER_LME};
    use alloc::vec;
    use alloc::vec::Vec;

    /// 16 MiB of guest RAM.
    pub struct Ram(pub Vec<u8>);

    impl Ram {
        pub fn new() -> Self {
            Ram(vec![0; 16 << 20])
        }
        pub fn put32(&mut self, at: u64, v: u64) {
            let at = at as usize;
            self.0[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
        pub fn put64(&mut self, at: u64, v: u64) {
            let at = at as usize;
            self.0[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        pub fn get64(&self, at: u64) -> u64 {
            let at = at as usize;
            u64::from_le_bytes(self.0[at..at + 8].try_into().unwrap())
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

    pub const LONG: Paging = Paging {
        cr0: CR0_PG | CR0_PE,
        cr3: 0x1000,
        cr4: CR4_PAE,
        efer: EFER_LME | EFER_LMA | EFER_NXE,
    };
    pub const PAE: Paging = Paging {
        cr0: CR0_PG | CR0_PE,
        cr3: 0x1000,
        cr4: CR4_PAE,
        efer: EFER_NXE,
    };
    pub const LEGACY: Paging = Paging {
        cr0: CR0_PG | CR0_PE,
        cr3: 0x1000,
        cr4: CR4_PSE,
        efer: 0,
    };

    #[test]
    fn long_mode_rights_fold() {
        let mut ram = Ram::new();
        ram.put64(0x1000, 0x2000 | 7);
        ram.put64(0x2000, 0x3000 | 7);
        ram.put64(0x3000, 0x4000 | 5);
        ram.put64(0x4000 + 8 * 5, 0x9000 | 7 | GLOBAL | DIRTY | NO_EXECUTE);
        let w = walk(&ram, &LONG, 0x5123).unwrap();
        assert_eq!(w.base, 0x9000);
        assert_eq!(w.size, Size::K4);
        assert_eq!(w.gpa(0x5123), 0x9123);
        assert!(!w.writable && w.user && w.nx && w.global && w.dirty);
        let gpas: Vec<u64> = w.entries().map(|e| e.gpa).collect();
        assert_eq!(gpas, [0x1000, 0x2000, 0x3000, 0x4028]);
        assert!(w.entries().all(|e| e.has_accessed));
        // Without NXE, bit 63 means nothing.
        let p = Paging {
            efer: EFER_LMA,
            ..LONG
        };
        assert!(!walk(&ram, &p, 0x5123).unwrap().nx);
    }

    #[test]
    fn long_mode_large_pages() {
        let mut ram = Ram::new();
        ram.put64(0x1000, 0x2000 | 7);
        ram.put64(0x2000, 0x3000 | 7);
        ram.put64(0x3000 + 8, 0x0060_0000 | 0x83);
        let w = walk(&ram, &LONG, 0x20_1234).unwrap();
        assert_eq!((w.base, w.size), (0x60_0000, Size::M2));
        assert_eq!(w.gpa(0x20_1234), 0x60_1234);
        assert!(w.writable && !w.user);
        ram.put64(0x2000 + 8, 0x4000_0000 | 0x87);
        let w = walk(&ram, &LONG, 0x4123_4567).unwrap();
        assert_eq!((w.base, w.size), (0x4000_0000, Size::G1));
        assert_eq!(w.gpa(0x4123_4567), 0x4123_4567);
        assert_eq!(w.entries().count(), 2);
    }

    #[test]
    fn misses() {
        let mut ram = Ram::new();
        assert_eq!(walk(&ram, &LONG, 0), Err(Miss::NotPresent));
        ram.put64(0x1000, 0x1_0000_0000 | 7);
        assert_eq!(
            walk(&ram, &LONG, 0),
            Err(Miss::Outside { gpa: 0x1_0000_0000 })
        );
        ram.put32(0x1000, 0x100_0000 | 7);
        assert_eq!(
            walk(&ram, &LEGACY, 0),
            Err(Miss::Outside { gpa: 0x100_0000 })
        );
    }

    #[test]
    fn pae_paths() {
        let mut ram = Ram::new();
        // 0xc0400123: PDPTE 3, PDE 2, PTE 0.
        ram.put64(0x1000 + 24, 0x2000 | 1);
        ram.put64(0x2000 + 16, 0x3000 | 7);
        ram.put64(0x3000, 0x9000 | 3 | NO_EXECUTE);
        let w = walk(&ram, &PAE, 0xc040_0123).unwrap();
        assert_eq!((w.base, w.size), (0x9000, Size::K4));
        assert!(w.writable && !w.user && w.nx && !w.dirty);
        let has: Vec<bool> = w.entries().map(|e| e.has_accessed).collect();
        assert_eq!(has, [false, true, true]);
        // A missing PDE (PDE 3), a missing PTE (PTE 1).
        assert_eq!(walk(&ram, &PAE, 0xc060_0000), Err(Miss::NotPresent));
        assert_eq!(walk(&ram, &PAE, 0xc040_1000), Err(Miss::NotPresent));
        ram.put64(0x2000 + 16, 0x0080_0000 | 0xc7);
        let w = walk(&ram, &PAE, 0xc045_0123).unwrap();
        assert_eq!((w.base, w.size), (0x80_0000, Size::M2));
        assert!(w.dirty && w.user);
        assert_eq!(walk(&ram, &PAE, 0x0040_0123), Err(Miss::NotPresent));
        // The linear address is 32 bits.
        assert!(walk(&ram, &PAE, 0x1_c045_0123).is_ok());
    }

    #[test]
    fn legacy_paths() {
        let mut ram = Ram::new();
        // 0xc0001234: PDE 768, PTE 1.
        ram.put32(0x1000 + 4 * 768, 0x2000 | 7);
        ram.put32(0x2004, 0x5000 | 5 | GLOBAL);
        let w = walk(&ram, &LEGACY, 0xc000_1234).unwrap();
        assert_eq!((w.base, w.size), (0x5000, Size::K4));
        assert!(!w.writable && w.user && w.global && !w.nx);
        assert_eq!(walk(&ram, &LEGACY, 0xc000_2234), Err(Miss::NotPresent));
        // A 4 MiB page with PSE-36 bits; without CR4.PSE it is a table.
        ram.put32(0x1000 + 4 * 768, 0x0040_0000 | (0x3 << 13) | 0xc3);
        let w = walk(&ram, &LEGACY, 0xc012_3456).unwrap();
        assert_eq!((w.base, w.size), (0x3_0040_0000, Size::M4));
        assert_eq!(w.gpa(0xc012_3456), 0x3_0052_3456);
        assert!(w.dirty);
        let p = Paging { cr4: 0, ..LEGACY };
        assert_eq!(walk(&ram, &p, 0xc000_1234), Err(Miss::NotPresent));
        assert_eq!(Size::M4.bytes(), 4 << 20);
    }

    #[test]
    fn a_path_keeps_four_entries() {
        let mut ram = Ram::new();
        ram.put64(0, 1);
        let mut b = Builder::new();
        for _ in 0..5 {
            assert_eq!(b.read(&ram, 0, true, true), Ok(1));
        }
        assert_eq!(b.count, 4);
    }
}
