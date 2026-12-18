// SPDX-License-Identifier: BSD-3-Clause
//! Real mode on VT-x without the unrestricted-guest control (the Core 2
//! of the first MacBook Airs). Such a CPU only runs guests with CR0.PE
//! and CR0.PG set, so a guest in real mode runs in virtual-8086 mode, on
//! the identity shadow tables of a guest without paging, as KVM and
//! VirtualBox did before Westmere:
//!
//! - **segments** have base `selector << 4`, a 64 KiB limit and access
//!   rights 0xF3, which is all vm86 mode knows. A real-mode segment whose
//!   base is not a paragraph below 1 MiB ("unreal mode") has no vm86
//!   equivalent ([`vm86_segment`]); a limit beyond 64 KiB is cut to it;
//! - **RFLAGS** has VM set and IOPL 3, so `cli`, `sti`, `pushf`, `popf`
//!   and `iret` run natively on the real IF; the guest's own IOPL is kept
//!   aside ([`enter_flags`], [`guest_flags`]);
//! - **CR4.VME and a TSS** ([`install_tss`]) whose interrupt-redirection
//!   bitmap is all zero send every `int n` through the real-mode
//!   interrupt table at linear 0, natively. Its I/O bitmap is all zero
//!   too: every port is allowed, so port I/O reaches VMX's I/O exiting
//!   instead of faulting;
//! - **privileged instructions** (`hlt`, `mov cr`, `lgdt`, `rdmsr`...)
//!   fault with #GP at CPL 3; the hypervisor decodes ([`super::insn`])
//!   and emulates them;
//! - **exceptions and interrupts** are delivered as real mode would
//!   ([`deliver`]): FLAGS, CS and IP pushed on SS:SP, IF, TF and AC
//!   cleared, CS:IP taken from the interrupt table;
//! - **setting CR0.PE** leaves vm86 mode: the segments keep their bases
//!   and get the access rights of protected-mode segments that VM entry
//!   accepts ([`protected_segment`]) until the guest reloads them.

use super::GuestRam;
use crate::seg::{Segment, TableRegister, AR_CODE, AR_DATA};

pub const RFLAGS_VM: u64 = 1 << 17;
pub const RFLAGS_IOPL: u64 = 3 << 12;
const RFLAGS_TF: u64 = 1 << 8;
const RFLAGS_IF: u64 = 1 << 9;
const RFLAGS_RF: u64 = 1 << 16;
const RFLAGS_AC: u64 = 1 << 18;

/// Present, DPL 3, read/write data, accessed: every vm86 segment.
pub const AR_VM86: u32 = 0xf3;

const CR0_AM: u64 = 1 << 18;
const CR4_VME: u64 = 1;
const CR4_PVI: u64 = 1 << 1;
const CR4_TSD: u64 = 1 << 2;
const CR4_UMIP: u64 = 1 << 11;

/// The 104-byte 32-bit TSS, the 32-byte interrupt-redirection bitmap,
/// the 8 KiB I/O bitmap and the byte of ones that ends it.
const TSS_IOMAP: u16 = 0x68 + 32;
pub const TSS_SIZE: u64 = TSS_IOMAP as u64 + 0x2000 + 1;
/// Where the TSS keeps the offset of its I/O bitmap.
const TSS_IOMAP_FIELD: u64 = 0x66;

/// Write the vm86 TSS at guest-physical `at`; `false` if that is not
/// RAM.
pub fn install_tss(mem: &mut dyn GuestRam, at: u64) -> bool {
    let zero = [0u8; 512];
    let mut done = 0;
    while done < TSS_SIZE - 1 {
        let n = (TSS_SIZE - 1 - done).min(zero.len() as u64);
        if !mem.write(at + done, zero.get(..n as usize).unwrap_or(&[])) {
            return false;
        }
        done += n;
    }
    mem.write(at + TSS_IOMAP_FIELD, &TSS_IOMAP.to_le_bytes()) && mem.write(at + done, &[0xff])
}

/// The vm86 segment for a real-mode segment register, if its base is a
/// paragraph below 1 MiB.
pub fn vm86_segment(seg: &Segment) -> Option<Segment> {
    (seg.base & 0xf == 0 && seg.base <= 0xf_fff0).then_some(Segment {
        selector: (seg.base >> 4) as u16,
        base: seg.base,
        limit: 0xffff,
        ar: AR_VM86,
    })
}

/// Which segment register a [`protected_segment`] is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Code,
    Stack,
    Data,
}

/// A segment as it is right after CR0.PE is set: its real-mode base and
/// limit, with access rights VM entry accepts without unrestricted guest
/// (CS and SS at privilege 0 with selector RPL 0, data segments with DPL
/// equal to their RPL).
pub fn protected_segment(seg: &Segment, kind: Kind) -> Segment {
    let (selector, ar) = match kind {
        Kind::Code => (seg.selector & !3, AR_CODE),
        Kind::Stack => (seg.selector & !3, AR_DATA),
        Kind::Data => (seg.selector, AR_DATA | (u32::from(seg.selector & 3) << 5)),
    };
    Segment {
        selector,
        base: seg.base,
        limit: 0xffff,
        ar,
    }
}

/// The RFLAGS vm86 mode runs with for the guest's `rflags`, and the
/// guest's IOPL, to keep aside.
pub fn enter_flags(rflags: u64) -> (u64, u64) {
    (rflags | RFLAGS_VM | RFLAGS_IOPL, rflags & RFLAGS_IOPL)
}

/// The guest's RFLAGS from the CPU's in vm86 mode and the IOPL kept
/// aside.
pub fn guest_flags(hw: u64, iopl: u64) -> u64 {
    (hw & !(RFLAGS_VM | RFLAGS_IOPL)) | (iopl & RFLAGS_IOPL)
}

/// The CPU's RFLAGS once an interrupt is delivered: IF, TF, AC (and RF)
/// clear.
pub fn delivered_flags(hw: u64) -> u64 {
    hw & !(RFLAGS_IF | RFLAGS_TF | RFLAGS_AC | RFLAGS_RF)
}

/// The CR0 the CPU runs vm86 mode with: no alignment checks, which
/// would apply at CPL 3 but never in real mode.
pub fn hw_cr0(cr0: u64) -> u64 {
    cr0 & !CR0_AM
}

/// The CR4 the CPU runs vm86 mode with: VME on (for the interrupt
/// redirection), and nothing that treats CPL 3 differently from real
/// mode's CPL 0 (time-stamp disable, UMIP, protected-mode virtual
/// interrupts).
pub fn hw_cr4(cr4: u64) -> u64 {
    (cr4 & !(CR4_TSD | CR4_UMIP | CR4_PVI)) | CR4_VME
}

/// The 6-byte operand of `lgdt`/`lidt` with operand size `size`: a
/// 16-bit operand loads 24 bits of base.
pub fn table_register(bytes: [u8; 6], size: u8) -> TableRegister {
    let [l0, l1, b0, b1, b2, b3] = bytes;
    let base = u32::from_le_bytes([b0, b1, b2, b3]);
    TableRegister {
        base: u64::from(if size == 2 { base & 0x00ff_ffff } else { base }),
        limit: u32::from(u16::from_le_bytes([l0, l1])),
    }
}

/// What real-mode interrupt delivery reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealCpu {
    pub cs: u16,
    /// Where the handler returns to.
    pub ip: u16,
    pub ss_base: u64,
    pub sp: u16,
    /// FLAGS as the guest sees them.
    pub flags: u16,
    pub ivt: TableRegister,
}

/// Where delivery leaves the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delivered {
    pub cs: u16,
    pub ip: u16,
    pub sp: u16,
}

/// Deliver interrupt `vector` as real mode does; `None` when the table
/// does not have it, or the table or stack is not RAM (a real CPU would
/// fault on, which ends in a shutdown).
pub fn deliver(mem: &mut dyn GuestRam, cpu: &RealCpu, vector: u8) -> Option<Delivered> {
    let entry = u64::from(vector) * 4;
    if entry + 3 > u64::from(cpu.ivt.limit) {
        return None;
    }
    let mut handler = [0u8; 4];
    if !mem.read(cpu.ivt.base + entry, &mut handler) {
        return None;
    }
    let mut sp = cpu.sp;
    for word in [cpu.flags, cpu.cs, cpu.ip] {
        sp = sp.wrapping_sub(2);
        if !mem.write(cpu.ss_base + u64::from(sp), &word.to_le_bytes()) {
            return None;
        }
    }
    let [i0, i1, c0, c1] = handler;
    Some(Delivered {
        cs: u16::from_le_bytes([c0, c1]),
        ip: u16::from_le_bytes([i0, i1]),
        sp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::shadow::guest::tests::Ram;
    use crate::walk::GuestPhys;

    #[test]
    fn tss_allows_every_port_and_redirects_every_interrupt() {
        let mut ram = Ram::new();
        ram.0[0x10000..0x13000].fill(0xaa);
        assert!(install_tss(&mut ram, 0x10000));
        assert_eq!(&ram.0[0x10066..0x10068], &[0x88, 0]);
        // Redirection bitmap and I/O bitmap clear, then the end marker.
        assert!(ram.0[0x10068..0x10088].iter().all(|b| *b == 0));
        assert!(ram.0[0x10088..0x12088].iter().all(|b| *b == 0));
        assert_eq!(ram.0[0x12088], 0xff);
        assert_eq!(ram.0[0x12089], 0xaa);
        assert_eq!(TSS_SIZE, 0x2089);
        // Not RAM: at the end, and past it.
        let end = ram.0.len() as u64;
        assert!(!install_tss(&mut ram, end - 0x1000));
        assert!(!install_tss(&mut ram, end));
    }

    #[test]
    fn segments_in_and_out_of_vm86() {
        let real = Segment::real_mode(0x7c0, AR_CODE);
        let v = vm86_segment(&real).unwrap();
        assert_eq!(
            (v.selector, v.base, v.limit, v.ar),
            (0x7c0, 0x7c00, 0xffff, 0xf3)
        );
        // From protected mode: the selector follows the base.
        let flat = Segment::flat(0x10, AR_DATA);
        assert_eq!(vm86_segment(&flat).unwrap().selector, 0);
        let top = Segment {
            base: 0xf_fff0,
            ..flat
        };
        assert_eq!(vm86_segment(&top).unwrap().selector, 0xffff);
        for base in [0x7c08, 0x10_0000] {
            assert_eq!(vm86_segment(&Segment { base, ..flat }), None);
        }

        let seg = Segment::real_mode(0x7c3, AR_VM86);
        let cs = protected_segment(&seg, Kind::Code);
        assert_eq!((cs.selector, cs.base, cs.ar), (0x7c0, 0x7c30, AR_CODE));
        let ss = protected_segment(&seg, Kind::Stack);
        assert_eq!((ss.selector, ss.ar), (0x7c0, AR_DATA));
        let ds = protected_segment(&seg, Kind::Data);
        assert_eq!((ds.selector, ds.ar, ds.limit), (0x7c3, 0xf3, 0xffff));
    }

    #[test]
    fn flags_and_control_registers() {
        let (hw, iopl) = enter_flags(0x1202);
        assert_eq!((hw, iopl), (0x2_3202, 0x1000));
        assert_eq!(guest_flags(hw | 0x40, iopl), 0x1242);
        assert_eq!(guest_flags(hw, 0), 0x202);
        assert_eq!(delivered_flags(0x5_3302), 0x3002);
        assert_eq!(hw_cr0(0x8005_0033), 0x8001_0033);
        assert_eq!(hw_cr4(0x0806), 0x0001);
        assert_eq!(hw_cr4(0x20), 0x21);
    }

    #[test]
    fn descriptor_table_operands() {
        let bytes = [0x1f, 0x00, 0x40, 0x7c, 0x12, 0xab];
        assert_eq!(
            table_register(bytes, 2),
            TableRegister {
                base: 0x12_7c40,
                limit: 0x1f
            }
        );
        assert_eq!(table_register(bytes, 4).base, 0xab12_7c40);
    }

    fn cpu() -> RealCpu {
        RealCpu {
            cs: 0x1234,
            ip: 0x5678,
            ss_base: 0x9000,
            sp: 0x100,
            flags: 0x3202,
            ivt: TableRegister {
                base: 0,
                limit: 0x3ff,
            },
        }
    }

    #[test]
    fn real_mode_delivery() {
        let mut ram = Ram::new();
        ram.put32(8 * 4, 0xf000_e987);
        let d = deliver(&mut ram, &cpu(), 8).unwrap();
        assert_eq!(
            d,
            Delivered {
                cs: 0xf000,
                ip: 0xe987,
                sp: 0xfa
            }
        );
        let mut frame = [0u8; 6];
        assert!(ram.read(0x90fa, &mut frame));
        assert_eq!(frame, [0x78, 0x56, 0x34, 0x12, 0x02, 0x32]);
        // SP wraps inside its segment.
        let wrap = RealCpu { sp: 2, ..cpu() };
        assert_eq!(deliver(&mut ram, &wrap, 8).unwrap().sp, 0xfffc);
        assert_eq!(ram.get64(0x1_8ff8) >> 32, 0x1234_5678);
    }

    #[test]
    fn delivery_failures() {
        let mut ram = Ram::new();
        let short = RealCpu {
            ivt: TableRegister { base: 0, limit: 31 },
            ..cpu()
        };
        assert_eq!(
            deliver(&mut ram, &short, 7),
            Some(deliver(&mut ram, &cpu(), 7).unwrap())
        );
        assert_eq!(deliver(&mut ram, &short, 8), None);
        let end = ram.0.len() as u64;
        let far_table = RealCpu {
            ivt: TableRegister {
                base: end,
                limit: 0x3ff,
            },
            ..cpu()
        };
        assert_eq!(deliver(&mut ram, &far_table, 0), None);
        let far_stack = RealCpu {
            ss_base: end,
            ..cpu()
        };
        assert_eq!(deliver(&mut ram, &far_stack, 0), None);
    }
}
