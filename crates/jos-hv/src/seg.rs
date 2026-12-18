// SPDX-License-Identifier: BSD-3-Clause
//! Guest segment registers for a start in real mode, as after a reset:
//! every segment has base `selector << 4`, a 64 KiB limit and the access
//! rights of a present, accessed 16-bit segment. Intel's VMCS stores the
//! access rights in the format of the hidden descriptor cache (with an
//! "unusable" bit 16); AMD's VMCB packs the same bits into 12.

/// A segment register with its hidden part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub selector: u16,
    pub base: u64,
    pub limit: u32,
    /// Access rights in VMCS format.
    pub ar: u32,
}

/// Present, code, execute/read, accessed.
pub const AR_CODE: u32 = 0x9b;
/// Present, data, read/write, accessed.
pub const AR_DATA: u32 = 0x93;
/// Present, system, 32-bit busy TSS.
pub const AR_TSS_BUSY: u32 = 0x8b;
/// Present, system, LDT.
pub const AR_LDT: u32 = 0x82;
/// VMCS: the segment is not loaded (the selector/base/limit are ignored).
pub const AR_UNUSABLE: u32 = 1 << 16;

impl Segment {
    /// A real-mode segment for `selector`.
    pub fn real_mode(selector: u16, ar: u32) -> Self {
        Segment {
            selector,
            base: u64::from(selector) << 4,
            limit: 0xffff,
            ar,
        }
    }

    /// The access rights as the VMCB wants them: bits 7:0 and 15:12 of
    /// the descriptor, packed. An unusable segment is one that is not
    /// present.
    pub fn svm_attrib(&self) -> u16 {
        if self.ar & AR_UNUSABLE != 0 {
            return 0;
        }
        ((self.ar & 0xff) | ((self.ar >> 4) & 0xf00)) as u16
    }
}

/// All segment registers of a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segments {
    pub cs: Segment,
    pub ds: Segment,
    pub es: Segment,
    pub fs: Segment,
    pub gs: Segment,
    pub ss: Segment,
    pub tr: Segment,
    pub ldtr: Segment,
}

impl Segments {
    /// The reset state, except that CS is selector 0 (base 0) rather
    /// than the reset vector's F000: the guest image is loaded low.
    pub fn real_mode_start() -> Self {
        Segments {
            cs: Segment::real_mode(0, AR_CODE),
            ds: Segment::real_mode(0, AR_DATA),
            es: Segment::real_mode(0, AR_DATA),
            fs: Segment::real_mode(0, AR_DATA),
            gs: Segment::real_mode(0, AR_DATA),
            ss: Segment::real_mode(0, AR_DATA),
            tr: Segment::real_mode(0, AR_TSS_BUSY),
            ldtr: Segment::real_mode(0, AR_LDT | AR_UNUSABLE),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_mode_segment() {
        let s = Segment::real_mode(0x7c0, AR_CODE);
        assert_eq!(s.base, 0x7c00);
        assert_eq!(s.limit, 0xffff);
        assert_eq!(s.ar, 0x9b);
        assert_eq!(s.svm_attrib(), 0x9b);
    }

    #[test]
    fn svm_attrib_packs_high_nibble() {
        // 32-bit code segment with G and D/B set: AR 0xc09b -> 0xc9b.
        let s = Segment {
            selector: 8,
            base: 0,
            limit: 0xffff_ffff,
            ar: 0xc09b,
        };
        assert_eq!(s.svm_attrib(), 0xc9b);
        let unusable = Segment::real_mode(0, AR_LDT | AR_UNUSABLE);
        assert_eq!(unusable.svm_attrib(), 0);
    }

    #[test]
    fn start_state() {
        let s = Segments::real_mode_start();
        assert_eq!(s.cs.selector, 0);
        assert_eq!(s.cs.base, 0);
        assert_eq!(s.tr.ar, AR_TSS_BUSY);
        assert_ne!(s.ldtr.ar & AR_UNUSABLE, 0);
        for seg in [s.ds, s.es, s.fs, s.gs, s.ss] {
            assert_eq!(seg.ar, AR_DATA);
        }
    }
}
