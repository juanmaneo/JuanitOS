// SPDX-License-Identifier: BSD-3-Clause
//! The state a guest's virtual CPU starts in: its segment registers,
//! descriptor tables, CR0 and the few general registers that matter.
//!
//! Two starts exist. A boot-sector guest starts in real mode, as after a
//! reset: every segment has base `selector << 4`, a 64 KiB limit and the
//! access rights of a present, accessed 16-bit segment. A Linux kernel
//! starts in flat 32-bit protected mode, as its boot protocol asks.
//!
//! Intel's VMCS stores the access rights in the format of the hidden
//! descriptor cache (with an "unusable" bit 16); AMD's VMCB packs the
//! same bits into 12.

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
/// Granularity 4 KiB and default operand size 32 bits.
const AR_G_DB: u32 = 0xc000;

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

    /// A flat 4 GiB 32-bit segment.
    pub fn flat(selector: u16, ar: u32) -> Self {
        Segment {
            selector,
            base: 0,
            limit: 0xffff_ffff,
            ar: ar | AR_G_DB,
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

/// A descriptor-table register (GDTR or IDTR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRegister {
    pub base: u64,
    pub limit: u32,
}

/// The GDT a protected-mode start needs: Linux's boot protocol wants a
/// flat code segment at selector 0x10 and a flat data segment at 0x18.
pub const FLAT_GDT: [u64; 4] = [0, 0, 0x00cf_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
pub const FLAT_CODE: u16 = 0x10;
pub const FLAT_DATA: u16 = 0x18;

/// CR0 after a reset: CD, NW, ET.
const CR0_RESET: u64 = 0x6000_0010;
/// CR0 for protected mode without paging: PE, ET.
const CR0_PROTECTED: u64 = 0x11;

/// The guest's first state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartState {
    pub segments: Segments,
    pub gdtr: TableRegister,
    pub idtr: TableRegister,
    pub cr0: u64,
    pub rip: u64,
    pub rsp: u64,
    /// Linux takes the address of its boot parameters here.
    pub rsi: u64,
}

impl StartState {
    /// The reset state, except that CS is selector 0 (base 0) rather
    /// than the reset vector's F000: the guest image is loaded low.
    pub fn real_mode(ip: u64, sp: u64) -> Self {
        let real = TableRegister {
            base: 0,
            limit: 0xffff,
        };
        StartState {
            segments: Segments {
                cs: Segment::real_mode(0, AR_CODE),
                ds: Segment::real_mode(0, AR_DATA),
                es: Segment::real_mode(0, AR_DATA),
                fs: Segment::real_mode(0, AR_DATA),
                gs: Segment::real_mode(0, AR_DATA),
                ss: Segment::real_mode(0, AR_DATA),
                tr: Segment::real_mode(0, AR_TSS_BUSY),
                ldtr: Segment::real_mode(0, AR_LDT | AR_UNUSABLE),
            },
            gdtr: real,
            idtr: real,
            cr0: CR0_RESET,
            rip: ip,
            rsp: sp,
            rsi: 0,
        }
    }

    /// The real-mode state after an application processor accepts SIPI
    /// with `vector`. The startup address is `vector * 4096` in CS.base,
    /// with IP zero, as specified by the x86 INIT/SIPI sequence.
    pub fn sipi(vector: u8) -> Self {
        let mut state = Self::real_mode(0, 0);
        let selector = u16::from(vector) << 8;
        state.segments.cs = Segment::real_mode(selector, AR_CODE);
        state.rip = 0;
        state
    }

    /// Flat 32-bit protected mode, paging off, interrupts off, with
    /// [`FLAT_GDT`] at `gdt` in guest memory (the caller puts it there).
    pub fn protected_flat(eip: u32, esp: u32, esi: u32, gdt: u64) -> Self {
        let data = Segment::flat(FLAT_DATA, AR_DATA);
        StartState {
            segments: Segments {
                cs: Segment::flat(FLAT_CODE, AR_CODE),
                ds: data,
                es: data,
                fs: data,
                gs: data,
                ss: data,
                tr: Segment {
                    selector: 0,
                    base: 0,
                    limit: 0xffff,
                    ar: AR_TSS_BUSY,
                },
                ldtr: Segment::real_mode(0, AR_LDT | AR_UNUSABLE),
            },
            gdtr: TableRegister {
                base: gdt,
                limit: (FLAT_GDT.len() * 8 - 1) as u32,
            },
            idtr: TableRegister { base: 0, limit: 0 },
            cr0: CR0_PROTECTED,
            rip: u64::from(eip),
            rsp: u64::from(esp),
            rsi: u64::from(esi),
        }
    }
}

/// [`FLAT_GDT`] as the bytes that go into guest memory.
pub fn flat_gdt_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for (chunk, d) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(FLAT_GDT) {
        *chunk = d.to_le_bytes();
    }
    bytes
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
        let s = Segment::flat(8, AR_CODE);
        assert_eq!(s.ar, 0xc09b);
        assert_eq!(s.svm_attrib(), 0xc9b);
        let unusable = Segment::real_mode(0, AR_LDT | AR_UNUSABLE);
        assert_eq!(unusable.svm_attrib(), 0);
    }

    #[test]
    fn real_mode_start() {
        let s = StartState::real_mode(0x7c00, 0x7000);
        assert_eq!(s.segments.cs.selector, 0);
        assert_eq!(s.segments.cs.base, 0);
        assert_eq!(s.segments.tr.ar, AR_TSS_BUSY);
        assert_ne!(s.segments.ldtr.ar & AR_UNUSABLE, 0);
        let g = s.segments;
        for seg in [g.ds, g.es, g.fs, g.gs, g.ss] {
            assert_eq!(seg.ar, AR_DATA);
        }
        assert_eq!((s.rip, s.rsp, s.rsi), (0x7c00, 0x7000, 0));
        assert_eq!(s.cr0, 0x6000_0010);
        assert_eq!(s.gdtr.limit, 0xffff);
    }

    #[test]
    fn sipi_start_uses_the_vector_as_cs_base() {
        let state = StartState::sipi(0x7f);
        assert_eq!(state.segments.cs.selector, 0x7f00);
        assert_eq!(state.segments.cs.base, 0x7f000);
        assert_eq!(state.rip, 0);
        assert_eq!(state.cr0, 0x6000_0010);
        assert_eq!(state.rsp, 0);
    }

    #[test]
    fn protected_start_matches_its_gdt() {
        let s = StartState::protected_flat(0x10_0000, 0x7000, 0x7000, 0x6000);
        assert_eq!(s.cr0 & 1, 1);
        assert_eq!(s.rip, 0x10_0000);
        assert_eq!(s.rsi, 0x7000);
        assert_eq!(
            s.gdtr,
            TableRegister {
                base: 0x6000,
                limit: 31
            }
        );
        // The hidden parts are what the descriptors say: access byte in
        // bits 47:40, flags in 55:52.
        let g = s.segments;
        for (seg, index) in [(g.cs, 2), (g.ds, 3), (g.ss, 3)] {
            assert_eq!(usize::from(seg.selector) / 8, index);
            let d = FLAT_GDT.get(index).copied().unwrap_or(0);
            assert_eq!(seg.ar & 0xff, ((d >> 40) & 0xff) as u32);
            assert_eq!(seg.ar >> 12, ((d >> 52) & 0xf) as u32);
            assert_eq!(seg.limit, 0xffff_ffff);
        }
        let bytes = flat_gdt_bytes();
        assert_eq!(bytes.get(16..24), Some(&FLAT_GDT[2].to_le_bytes()[..]));
    }
}
