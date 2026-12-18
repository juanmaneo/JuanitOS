// SPDX-License-Identifier: BSD-3-Clause
//! The guest's control registers under shadow paging. The guest sees the
//! values it wrote (CR0, CR3, CR4 and EFER are intercepted); the CPU runs
//! with values of ours: paging always on, write protection always on (a
//! read-only shadow entry is how a first write is caught, to set the
//! guest's dirty bit), PAE always on (the shadow tables are PAE or
//! four-level), and none of the TLB features the shadow tables do not
//! use (global pages, PCIDs: the guest's PCIDs select shadow tables
//! instead, see [`pcid`]).
//!
//! The checks are the architectural ones for `mov cr0`/`mov cr4` (SDM
//! vol. 3, 2.5; APM vol. 2, 3.1): a write that would #GP on hardware is
//! refused here, since the CPU never sees it.

use crate::msr::{self, CR0_PE, CR0_PG, CR4_OSXSAVE, CR4_PAE, EFER_LMA, EFER_LME, EFER_NXE};
use crate::walk::{Paging, CR4_LA57, CR4_PSE};

pub const CR0_TS: u64 = 1 << 3;
pub const CR0_ET: u64 = 1 << 4;
pub const CR0_NE: u64 = 1 << 5;
pub const CR0_WP: u64 = 1 << 16;
pub const CR0_NW: u64 = 1 << 29;
pub const CR0_CD: u64 = 1 << 30;

pub const CR4_VME: u64 = 1;
pub const CR4_PVI: u64 = 1 << 1;
pub const CR4_TSD: u64 = 1 << 2;
pub const CR4_DE: u64 = 1 << 3;
pub const CR4_MCE: u64 = 1 << 6;
pub const CR4_PGE: u64 = 1 << 7;
pub const CR4_PCE: u64 = 1 << 8;
pub const CR4_OSFXSR: u64 = 1 << 9;
pub const CR4_OSXMMEXCPT: u64 = 1 << 10;
pub const CR4_UMIP: u64 = 1 << 11;
pub const CR4_FSGSBASE: u64 = 1 << 16;
pub const CR4_PCIDE: u64 = 1 << 17;
pub const CR4_SMEP: u64 = 1 << 20;
pub const CR4_SMAP: u64 = 1 << 21;

/// CR3 bit 63 with PCIDs: do not flush the new PCID's translations.
const CR3_NO_FLUSH: u64 = 1 << 63;
/// CR3 bits no CPU implements (above the 52-bit physical address).
const CR3_RESERVED: u64 = 0x7ff0_0000_0000_0000;

/// The CR4 bits a guest may ever set (if the CPU has them). Not LA57
/// (the shadow tables have four levels), protection keys or the
/// VMX/SMX enables.
const GUEST_CR4: u64 = CR4_VME
    | CR4_PVI
    | CR4_TSD
    | CR4_DE
    | CR4_PSE
    | CR4_PAE
    | CR4_MCE
    | CR4_PGE
    | CR4_PCE
    | CR4_OSFXSR
    | CR4_OSXMMEXCPT
    | CR4_UMIP
    | CR4_FSGSBASE
    | CR4_PCIDE
    | CR4_OSXSAVE
    | CR4_SMEP
    | CR4_SMAP;

/// The guest's CR4 bits the CPU runs with as they are. SMEP and SMAP
/// are added only while the guest pages (the identity map of a guest
/// without paging is user-accessible).
const PASSED_CR4: u64 = CR4_VME
    | CR4_PVI
    | CR4_TSD
    | CR4_DE
    | CR4_MCE
    | CR4_PCE
    | CR4_OSFXSR
    | CR4_OSXMMEXCPT
    | CR4_UMIP
    | CR4_FSGSBASE
    | CR4_OSXSAVE;

/// The CR4 bits this CPU implements, from CPUID leaf 1 (ecx, edx) and
/// leaf 7 subleaf 0 (ebx, ecx).
pub fn cr4_supported(leaf1_ecx: u32, leaf1_edx: u32, leaf7_ebx: u32, leaf7_ecx: u32) -> u64 {
    let bit = |reg: u32, n: u32, cr4: u64| if reg & (1 << n) != 0 { cr4 } else { 0 };
    CR4_TSD
        | CR4_PCE
        | bit(leaf1_edx, 1, CR4_VME | CR4_PVI)
        | bit(leaf1_edx, 2, CR4_DE)
        | bit(leaf1_edx, 3, CR4_PSE)
        | bit(leaf1_edx, 6, CR4_PAE)
        | bit(leaf1_edx, 7, CR4_MCE)
        | bit(leaf1_edx, 13, CR4_PGE)
        | bit(leaf1_edx, 24, CR4_OSFXSR)
        | bit(leaf1_edx, 25, CR4_OSXMMEXCPT)
        | bit(leaf1_ecx, 17, CR4_PCIDE)
        | bit(leaf1_ecx, 26, CR4_OSXSAVE)
        | bit(leaf7_ebx, 0, CR4_FSGSBASE)
        | bit(leaf7_ebx, 7, CR4_SMEP)
        | bit(leaf7_ebx, 20, CR4_SMAP)
        | bit(leaf7_ecx, 2, CR4_UMIP)
}

/// `mov cr0`: the new CR0 and EFER (LMA follows PG while LME is set), or
/// `None` for a #GP. ET reads as one, as on every CPU since the 486.
pub fn cr0_write(p: &Paging, value: u64) -> Option<(u64, u64)> {
    if value >> 32 != 0 || (value & CR0_NW != 0 && value & CR0_CD == 0) {
        return None;
    }
    if p.cr4 & CR4_PCIDE != 0 && value & CR0_PG == 0 && p.cr0 & CR0_PG != 0 {
        return None;
    }
    let efer = msr::cr0_write(p.efer, p.cr4, value)?;
    Some((value | CR0_ET, efer))
}

/// `mov cr4`, given the bits the CPU implements: the new CR4 or `None`
/// for a #GP.
pub fn cr4_write(p: &Paging, value: u64, supported: u64) -> Option<u64> {
    if value & !(GUEST_CR4 & supported) != 0 {
        return None;
    }
    let long = p.efer & EFER_LMA != 0;
    if long && value & CR4_PAE == 0 {
        return None;
    }
    let pcide_on = value & CR4_PCIDE != 0 && p.cr4 & CR4_PCIDE == 0;
    if pcide_on && (!long || p.cr3 & 0xfff != 0) {
        return None;
    }
    Some(value)
}

/// `mov cr3`: what the guest reads back (the no-flush bit is not kept),
/// or `None` for a #GP.
pub fn cr3_write(p: &Paging, value: u64) -> Option<u64> {
    let cr3 = if p.cr4 & CR4_PCIDE != 0 {
        value & !CR3_NO_FLUSH
    } else {
        value
    };
    (cr3 & (CR3_RESERVED | CR3_NO_FLUSH) == 0).then_some(cr3)
}

/// Does `mov cr3` with `value` keep the new PCID's translations?
pub fn no_flush(p: &Paging, value: u64) -> bool {
    p.cr4 & CR4_PCIDE != 0 && value & CR3_NO_FLUSH != 0
}

/// The guest's current PCID: CR3's low 12 bits while CR4.PCIDE is set,
/// 0 otherwise.
pub fn pcid(p: &Paging) -> u16 {
    if p.cr4 & CR4_PCIDE != 0 {
        (p.cr3 & 0xfff) as u16
    } else {
        0
    }
}

/// `lmsw`: loads PE, MP, EM and TS, but cannot clear PE.
pub fn lmsw(cr0: u64, source: u16) -> u64 {
    (cr0 & !0xf) | u64::from(source & 0xf) | (cr0 & CR0_PE)
}

/// `clts`.
pub fn clts(cr0: u64) -> u64 {
    cr0 & !CR0_TS
}

/// The CR0 the CPU runs with: paging and write protection on.
pub fn hw_cr0(guest: u64) -> u64 {
    guest | CR0_PG | CR0_WP
}

/// The CR4 the CPU runs with.
pub fn hw_cr4(p: &Paging) -> u64 {
    let paging = if p.cr0 & CR0_PG != 0 {
        CR4_SMEP | CR4_SMAP
    } else {
        0
    };
    (p.cr4 & (PASSED_CR4 | paging)) | CR4_PAE
}

/// The EFER the CPU runs with: long mode only while the guest is in it
/// (a guest that set LME but not yet PG runs on PAE tables).
pub fn hw_efer(guest: u64) -> u64 {
    if guest & EFER_LMA != 0 {
        guest | EFER_LME
    } else {
        guest & !(EFER_LME | EFER_LMA)
    }
}

/// What, in the guest's paging registers, the shadow tables depend on.
/// Two states with the same key can share them.
pub fn key(p: &Paging) -> u64 {
    if p.cr0 & CR0_PG == 0 {
        return 0;
    }
    let cr4 = CR4_PAE | CR4_PSE | CR4_PGE | CR4_PCIDE | CR4_SMEP | CR4_SMAP | CR4_LA57;
    CR0_PG | (p.cr0 & CR0_WP) | (p.cr4 & cr4) | (p.efer & (EFER_LMA | EFER_NXE))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: Paging = Paging {
        cr0: CR0_ET,
        cr3: 0,
        cr4: 0,
        efer: 0,
    };

    #[test]
    fn cr0_rules() {
        assert_eq!(cr0_write(&REAL, CR0_PE), Some((CR0_PE | CR0_ET, 0)));
        assert_eq!(cr0_write(&REAL, 1 << 32), None);
        assert_eq!(cr0_write(&REAL, CR0_NW), None);
        assert!(cr0_write(&REAL, CR0_NW | CR0_CD).is_some());
        assert_eq!(cr0_write(&REAL, CR0_PG), None);
        // Into long mode.
        let p = Paging {
            cr0: CR0_PE,
            cr4: CR4_PAE,
            efer: EFER_LME,
            ..REAL
        };
        assert_eq!(
            cr0_write(&p, CR0_PE | CR0_PG),
            Some((CR0_PE | CR0_PG | CR0_ET, EFER_LME | EFER_LMA))
        );
        // Paging cannot go off with PCIDs on.
        let p = Paging {
            cr0: CR0_PE | CR0_PG,
            cr4: CR4_PAE | CR4_PCIDE,
            efer: EFER_LME | EFER_LMA,
            ..REAL
        };
        assert_eq!(cr0_write(&p, CR0_PE), None);
        assert!(cr0_write(&p, CR0_PE | CR0_PG | CR0_WP).is_some());
    }

    #[test]
    fn cr4_rules() {
        let all = u64::MAX;
        assert_eq!(cr4_write(&REAL, CR4_PAE | CR4_PSE, all), Some(0x30));
        assert_eq!(cr4_write(&REAL, CR4_LA57, all), None);
        assert_eq!(cr4_write(&REAL, CR4_SMEP, CR4_PAE), None);
        assert_eq!(cr4_write(&REAL, CR4_PCIDE, all), None);
        let long = Paging {
            cr0: CR0_PE | CR0_PG,
            cr3: 0x1000,
            cr4: CR4_PAE,
            efer: EFER_LME | EFER_LMA,
        };
        assert_eq!(cr4_write(&long, 0, all), None);
        assert!(cr4_write(&long, CR4_PAE | CR4_PCIDE, all).is_some());
        let tagged = Paging {
            cr3: 0x1001,
            ..long
        };
        assert_eq!(cr4_write(&tagged, CR4_PAE | CR4_PCIDE, all), None);
        // Already on: CR3's PCID does not matter.
        let on = Paging {
            cr4: CR4_PAE | CR4_PCIDE,
            ..tagged
        };
        assert!(cr4_write(&on, CR4_PAE | CR4_PCIDE, all).is_some());
    }

    #[test]
    fn cr3_lmsw_clts() {
        let p = Paging {
            cr4: CR4_PCIDE,
            ..REAL
        };
        assert_eq!(cr3_write(&p, (1 << 63) | 0x1005), Some(0x1005));
        assert_eq!(cr3_write(&REAL, (1 << 63) | 0x1005), None);
        assert_eq!(cr3_write(&p, (1 << 52) | 0x1005), None);
        assert_eq!(
            cr3_write(&REAL, 0xf_ffff_ffff_f018),
            Some(0xf_ffff_ffff_f018)
        );
        assert!(no_flush(&p, (1 << 63) | 0x1005));
        assert!(!no_flush(&p, 0x1005));
        assert!(!no_flush(&REAL, (1 << 63) | 0x1005));
        let p = Paging { cr3: 0x1005, ..p };
        assert_eq!(pcid(&p), 5);
        assert_eq!(
            pcid(&Paging {
                cr3: 0x1005,
                ..REAL
            }),
            0
        );
        assert_eq!(lmsw(0x11, 0xe), 0x1f);
        assert_eq!(lmsw(0x10, 0x1), 0x11);
        assert_eq!(lmsw(0x1f, 0), 0x11);
        assert_eq!(clts(0x19), 0x11);
    }

    #[test]
    fn hardware_values() {
        assert_eq!(hw_cr0(CR0_PE), CR0_PE | CR0_PG | CR0_WP);
        let off = Paging {
            cr4: CR4_SMEP | CR4_PGE | CR4_OSXSAVE | CR4_PSE,
            ..REAL
        };
        assert_eq!(hw_cr4(&off), CR4_OSXSAVE | CR4_PAE);
        let on = Paging {
            cr0: CR0_PE | CR0_PG,
            cr4: CR4_SMEP | CR4_PCIDE | CR4_PAE,
            ..REAL
        };
        assert_eq!(hw_cr4(&on), CR4_SMEP | CR4_PAE);
        assert_eq!(hw_efer(EFER_LME | EFER_NXE), EFER_NXE);
        assert_eq!(hw_efer(EFER_LMA | EFER_NXE), EFER_LME | EFER_LMA | EFER_NXE);
    }

    #[test]
    fn keys() {
        assert_eq!(key(&REAL), 0);
        let off = Paging {
            cr0: CR0_WP | CR0_PE,
            cr4: CR4_PAE,
            ..REAL
        };
        assert_eq!(key(&off), 0);
        let on = Paging {
            cr0: CR0_PG | CR0_PE,
            cr4: CR4_PAE | CR4_OSXSAVE,
            efer: EFER_NXE | EFER_LME,
            ..REAL
        };
        assert_eq!(key(&on), CR0_PG | CR4_PAE | EFER_NXE);
    }

    #[test]
    fn supported_cr4() {
        assert_eq!(cr4_supported(0, 0, 0, 0), CR4_TSD | CR4_PCE);
        let core2 = cr4_supported(
            1 << 26,
            (1 << 1) | (1 << 2) | (1 << 3) | (1 << 6) | (1 << 7) | (1 << 13) | (3 << 24),
            0,
            0,
        );
        assert_eq!(core2 & CR4_SMEP, 0);
        assert_ne!(core2 & CR4_OSXSAVE, 0);
        assert_ne!(core2 & CR4_PGE, 0);
        let modern = cr4_supported(1 << 17, 0, 1 | (1 << 7) | (1 << 20), 1 << 2);
        assert_eq!(
            modern,
            CR4_TSD | CR4_PCE | CR4_PCIDE | CR4_FSGSBASE | CR4_SMEP | CR4_SMAP | CR4_UMIP
        );
    }
}
