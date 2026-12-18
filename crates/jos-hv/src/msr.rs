// SPDX-License-Identifier: BSD-3-Clause
//! Model-specific registers as a guest sees them.
//!
//! Three kinds:
//!
//! - **passed through** ([`PASS_THROUGH`]): the syscall and segment-base
//!   MSRs. The CPU switches them itself (VMLOAD/VMSAVE on AMD, the VMCS
//!   guest-state area on Intel) or the host never uses them, so the guest
//!   reads and writes the real registers without an exit;
//! - **vendor state**: EFER and PAT live in the VMCB or the VMCS; the
//!   backend handles them, with the rules of [`efer_write`],
//!   [`cr0_write`] and [`pat_valid`];
//! - **devices**: the local APIC's base, TSC deadline and x2APIC MSRs
//!   belong to the guest's platform
//!   ([`crate::interrupts::Interrupts::msr`]), which gives an [`Answer`];
//! - **virtual** ([`VirtualMsrs`]): a few the guest expects to find (the
//!   TSC, MISC_ENABLE). Everything else reads as zero and ignores writes,
//!   and is remembered so the log can say what a guest went looking for.
//!
//! Also here: where an MSR's bits sit in AMD's MSR permission map and in
//! Intel's MSR bitmap, and which XCR0 values XSETBV may load.

use alloc::vec::Vec;

pub const TSC: u32 = 0x10;
pub const APIC_BASE: u32 = 0x1b;
pub const SYSENTER_CS: u32 = 0x174;
pub const SYSENTER_ESP: u32 = 0x175;
pub const SYSENTER_EIP: u32 = 0x176;
pub const MISC_ENABLE: u32 = 0x1a0;
pub const PAT: u32 = 0x277;
pub const TSC_DEADLINE: u32 = 0x6e0;
pub const EFER: u32 = 0xc000_0080;
pub const STAR: u32 = 0xc000_0081;
pub const LSTAR: u32 = 0xc000_0082;
pub const CSTAR: u32 = 0xc000_0083;
pub const SFMASK: u32 = 0xc000_0084;
pub const FS_BASE: u32 = 0xc000_0100;
pub const GS_BASE: u32 = 0xc000_0101;
pub const KERNEL_GS_BASE: u32 = 0xc000_0102;
pub const TSC_AUX: u32 = 0xc000_0103;

/// MSRs the guest owns outright: no exit on either vendor.
pub const PASS_THROUGH: [u32; 11] = [
    SYSENTER_CS,
    SYSENTER_ESP,
    SYSENTER_EIP,
    STAR,
    LSTAR,
    CSTAR,
    SFMASK,
    FS_BASE,
    GS_BASE,
    KERNEL_GS_BASE,
    TSC_AUX,
];

pub const EFER_SCE: u64 = 1;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_NXE: u64 = 1 << 11;
pub const EFER_SVME: u64 = 1 << 12;
/// The EFER bits a guest may set: SCE, LME, LMA (ignored), NXE, and AMD's
/// LMSLE, FFXSR and TCE.
const EFER_GUEST_BITS: u64 = EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE | (7 << 13);

pub const CR0_PE: u64 = 1;
pub const CR0_PG: u64 = 1 << 31;
pub const CR4_PAE: u64 = 1 << 5;
pub const CR4_OSXSAVE: u64 = 1 << 18;

/// How a device answers an MSR access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// `rdmsr` reads this.
    Read(u64),
    /// `wrmsr` took the value.
    Written,
    /// The access raises a #GP.
    Fault,
    /// Not one of the device's MSRs.
    NotMine,
}

/// MISC_ENABLE at reset: fast strings on, branch-trace and PEBS
/// unavailable.
pub const MISC_ENABLE_VALUE: u64 = 1 | (1 << 11) | (1 << 12);

/// How many distinct unknown MSRs are remembered for the log.
const UNKNOWN_KEPT: usize = 32;

/// The MSRs this kernel emulates for a guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualMsrs {
    misc_enable: u64,
    unknown: Vec<u32>,
}

impl Default for VirtualMsrs {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualMsrs {
    pub fn new() -> Self {
        VirtualMsrs {
            misc_enable: MISC_ENABLE_VALUE,
            unknown: Vec::new(),
        }
    }

    /// `rdmsr`; `tsc` is the guest's time-stamp counter now.
    pub fn read(&mut self, msr: u32, tsc: u64) -> u64 {
        match msr {
            TSC => tsc,
            MISC_ENABLE => self.misc_enable,
            _ => {
                self.note(msr);
                0
            }
        }
    }

    /// `wrmsr`. The TSC keeps its value.
    pub fn write(&mut self, msr: u32, value: u64) {
        match msr {
            MISC_ENABLE => self.misc_enable = value,
            TSC => {}
            _ => self.note(msr),
        }
    }

    fn note(&mut self, msr: u32) {
        if !self.unknown.contains(&msr) && self.unknown.len() < UNKNOWN_KEPT {
            self.unknown.push(msr);
        }
    }

    /// The unknown MSRs the guest touched, first seen first.
    pub fn unknown(&self) -> &[u32] {
        &self.unknown
    }
}

/// A guest's `wrmsr EFER`: the new value, or `None` for a #GP. LMA is
/// the processor's to set, so it keeps its current value; LME cannot
/// change while paging is on.
pub fn efer_write(current: u64, value: u64, paging: bool) -> Option<u64> {
    if value & !EFER_GUEST_BITS != 0 {
        return None;
    }
    if paging && (value ^ current) & EFER_LME != 0 {
        return None;
    }
    Some((value & !EFER_LMA) | (current & EFER_LMA))
}

/// A guest's write of CR0 when paging changes: the EFER that results
/// (LMA follows PG while LME is set), or `None` for a #GP (paging
/// without protection, or long mode without PAE).
pub fn cr0_write(efer: u64, cr4: u64, cr0: u64) -> Option<u64> {
    if cr0 & CR0_PG != 0 && cr0 & CR0_PE == 0 {
        return None;
    }
    let long = cr0 & CR0_PG != 0 && efer & EFER_LME != 0;
    if long && cr4 & CR4_PAE == 0 {
        return None;
    }
    Some(if long {
        efer | EFER_LMA
    } else {
        efer & !EFER_LMA
    })
}

/// Is `value` a PAT a guest may load? Every entry must be a defined
/// memory type: UC, WC, WT, WP, WB or UC-.
pub fn pat_valid(value: u64) -> bool {
    value
        .to_le_bytes()
        .iter()
        .all(|t| matches!(t, 0 | 1 | 4 | 5 | 6 | 7))
}

/// Is `value` an XCR0 a guest may load with XSETBV, given the bits the
/// CPU supports (CPUID leaf 0xD)? x87 is mandatory, AVX needs SSE, the
/// two MPX bits go together, and the three AVX-512 bits go together and
/// need AVX.
pub fn xcr0_valid(value: u64, supported: u64) -> bool {
    const X87: u64 = 1;
    const SSE: u64 = 1 << 1;
    const AVX: u64 = 1 << 2;
    const MPX: u64 = 3 << 3;
    const AVX512: u64 = 7 << 5;
    let all_or_none = |bits: u64| value & bits == 0 || value & bits == bits;
    value & X87 != 0
        && value & !supported == 0
        && (value & AVX == 0 || value & SSE != 0)
        && all_or_none(MPX)
        && all_or_none(AVX512)
        && (value & AVX512 == 0 || value & AVX != 0)
}

/// AMD's MSR permission map (APM vol. 2, 15.11): the byte and bit of the
/// read intercept of `msr` (the write intercept is the next bit), or
/// `None` for an MSR outside the three ranges the map covers (those
/// always exit).
pub fn svm_msrpm_position(msr: u32) -> Option<(usize, u8)> {
    let (base, index) = match msr {
        0..=0x1fff => (0, msr),
        0xc000_0000..=0xc000_1fff => (0x800, msr - 0xc000_0000),
        0xc001_0000..=0xc001_1fff => (0x1000, msr - 0xc001_0000),
        _ => return None,
    };
    let bit = index as usize * 2;
    Some((base + bit / 8, (bit % 8) as u8))
}

/// Intel's MSR bitmap (SDM vol. 3, 25.6.9): the bytes of the read and of
/// the write bit of `msr`, and the bit, or `None` outside the two ranges
/// it covers (those always exit).
pub fn vmx_msr_bitmap_position(msr: u32) -> Option<(usize, usize, u8)> {
    let (base, index) = match msr {
        0..=0x1fff => (0, msr),
        0xc000_0000..=0xc000_1fff => (0x400, msr - 0xc000_0000),
        _ => return None,
    };
    let byte = base + index as usize / 8;
    Some((byte, byte + 0x800, (index % 8) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_msrs() {
        let mut m = VirtualMsrs::default();
        assert_eq!(m.read(TSC, 1234), 1234);

        assert_eq!(m.read(MISC_ENABLE, 0), MISC_ENABLE_VALUE);
        m.write(MISC_ENABLE, 1);
        assert_eq!(m.read(MISC_ENABLE, 0), 1);
        m.write(TSC, 5);
        assert_eq!(m.read(TSC, 7), 7);
        assert!(m.unknown().is_empty());
        assert_eq!(m.read(0x8b, 0), 0);
        m.write(0x8b, 1);
        m.write(0xc001_0015, 1);
        assert_eq!(m.unknown(), [0x8b, 0xc001_0015]);
        for msr in 0..100 {
            m.write(0x1000 + msr, 0);
        }
        assert_eq!(m.unknown().len(), UNKNOWN_KEPT);
    }

    #[test]
    fn efer_rules() {
        // Long mode enabled before paging: LME goes in, LMA stays clear.
        assert_eq!(efer_write(0, EFER_LME | EFER_NXE, false), Some(0x900));
        // A write cannot set LMA itself...
        assert_eq!(efer_write(0, EFER_LMA, false), Some(0));
        // ...nor clear it.
        let lm = EFER_LME | EFER_LMA;
        assert_eq!(efer_write(lm, EFER_LME | EFER_SCE, true), Some(lm | 1));
        // LME is frozen while paging is on.
        assert_eq!(efer_write(lm, 0, true), None);
        assert_eq!(efer_write(0, EFER_LME, true), None);
        // SVME and reserved bits are not the guest's.
        assert_eq!(efer_write(0, EFER_SVME, false), None);
        assert_eq!(efer_write(0, 1 << 20, false), None);
    }

    #[test]
    fn cr0_rules() {
        let pg_pe = CR0_PG | CR0_PE;
        assert_eq!(
            cr0_write(EFER_LME, CR4_PAE, pg_pe),
            Some(EFER_LME | EFER_LMA)
        );
        assert_eq!(
            cr0_write(EFER_LME | EFER_LMA, CR4_PAE, CR0_PE),
            Some(EFER_LME)
        );
        // Legacy paging: no LMA.
        assert_eq!(cr0_write(0, 0, pg_pe), Some(0));
        assert_eq!(cr0_write(EFER_LME, CR4_PAE, CR0_PG), None);
        assert_eq!(cr0_write(EFER_LME, 0, pg_pe), None);
    }

    #[test]
    fn pat_and_xcr0() {
        assert!(pat_valid(0x0007_0406_0007_0406));
        assert!(!pat_valid(0x0007_0406_0007_0402));
        assert!(!pat_valid(0x0807_0406_0007_0406));
        let host = 0xe7;
        assert!(xcr0_valid(1, host));
        assert!(xcr0_valid(7, host));
        assert!(xcr0_valid(0xe7, host));
        assert!(!xcr0_valid(0, host));
        assert!(!xcr0_valid(5, host), "AVX without SSE");
        assert!(!xcr0_valid(0x27, host), "part of AVX-512");
        assert!(!xcr0_valid(0xe3, host), "AVX-512 without AVX");
        assert!(!xcr0_valid(0x9, 0x1f), "half of MPX");
        assert!(xcr0_valid(0x19, 0x1f));
        assert!(!xcr0_valid(0x1f, 0x7), "not supported");
    }

    #[test]
    fn permission_maps() {
        assert_eq!(svm_msrpm_position(0), Some((0, 0)));
        assert_eq!(svm_msrpm_position(SYSENTER_CS), Some((0x5d, 0)));
        assert_eq!(svm_msrpm_position(0x1fff), Some((0x7ff, 6)));
        assert_eq!(svm_msrpm_position(EFER), Some((0x820, 0)));
        assert_eq!(svm_msrpm_position(FS_BASE), Some((0x840, 0)));
        assert_eq!(svm_msrpm_position(0xc001_0015), Some((0x1005, 2)));
        assert_eq!(svm_msrpm_position(0x4000_0000), None);
        assert_eq!(vmx_msr_bitmap_position(0), Some((0, 0x800, 0)));
        assert_eq!(vmx_msr_bitmap_position(PAT), Some((0x4e, 0x84e, 7)));
        assert_eq!(vmx_msr_bitmap_position(LSTAR), Some((0x410, 0xc10, 2)));
        assert_eq!(vmx_msr_bitmap_position(0xc001_0015), None);
        for msr in PASS_THROUGH {
            assert!(svm_msrpm_position(msr).is_some());
            assert!(vmx_msr_bitmap_position(msr).is_some());
        }
    }
}
