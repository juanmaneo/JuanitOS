// SPDX-License-Identifier: BSD-3-Clause
//! The instructions behind the control-register and INVLPG intercepts.
//! Intel's exit qualification describes them; AMD's EXITINFO1 does only
//! with the decode-assist feature, which older CPUs (and nested
//! hypervisors) lack. So they are decoded here from the bytes at the
//! guest's RIP: `mov crN, reg` (0F 22), `mov reg, crN` (0F 20), `clts`
//! (0F 06), `smsw`/`lmsw` with a register operand (0F 01 /4, /6) and
//! `invlpg` (0F 01 /7), whose memory operand is turned into the linear
//! address it names.
//!
//! Real mode run as virtual-8086 mode (VT-x without unrestricted guest)
//! traps every privileged instruction as #GP, so the few a real-mode
//! program uses are decoded too: `hlt` (F4), `rdmsr`/`wrmsr` (0F 32,
//! 0F 30), `invd`/`wbinvd` (0F 08, 0F 09) and `lgdt`/`lidt` (0F 01 /2,
//! /3).

use alloc::string::String;

use crate::mmio::Mode;

/// A segment register, for the segment an address is relative to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seg {
    Es,
    Cs,
    Ss,
    Ds,
    Fs,
    Gs,
}

/// A memory operand: `seg:[base + index * scale + disp]`, or
/// `[rip + disp]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub seg: Seg,
    pub base: Option<u8>,
    pub index: Option<u8>,
    pub scale: u8,
    pub disp: i64,
    pub rip_relative: bool,
    /// Address size in bytes: 2, 4 or 8.
    pub addr_size: u8,
}

impl Memory {
    /// The linear address, given the general-purpose registers (0 = rax
    /// ... 15 = r15), the address of the next instruction, and the base
    /// of each segment. In 64-bit code only FS and GS have one.
    pub fn linear(
        &self,
        mode: Mode,
        gpr: &dyn Fn(u8) -> u64,
        next_rip: u64,
        seg_base: &dyn Fn(Seg) -> u64,
    ) -> u64 {
        let mut ea = self.disp as u64;
        if self.rip_relative {
            ea = ea.wrapping_add(next_rip);
        }
        if let Some(b) = self.base {
            ea = ea.wrapping_add(gpr(b));
        }
        if let Some(i) = self.index {
            ea = ea.wrapping_add(gpr(i).wrapping_mul(u64::from(self.scale)));
        }
        ea &= match self.addr_size {
            2 => 0xffff,
            4 => 0xffff_ffff,
            _ => u64::MAX,
        };
        match mode {
            Mode::Bits64 if matches!(self.seg, Seg::Fs | Seg::Gs) => {
                ea.wrapping_add(seg_base(self.seg))
            }
            Mode::Bits64 => ea,
            _ => ea.wrapping_add(seg_base(self.seg)) & 0xffff_ffff,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `mov crN, reg`.
    MovToCr {
        cr: u8,
        gpr: u8,
    },
    /// `mov reg, crN`.
    MovFromCr {
        cr: u8,
        gpr: u8,
    },
    Clts,
    /// `lmsw reg`.
    Lmsw {
        gpr: u8,
    },
    /// `smsw reg`.
    Smsw {
        gpr: u8,
    },
    Invlpg(Memory),
    Hlt,
    Rdmsr,
    Wrmsr,
    /// `invd` or `wbinvd`: nothing to do for a guest.
    CacheFlush,
    /// `lgdt m`: the operand size says how much of the base it loads.
    Lgdt(Memory),
    /// `lidt m`.
    Lidt(Memory),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub len: u8,
    pub op: Op,
    /// Operand size in bytes (a control-register move is 8 in 64-bit
    /// code, 4 elsewhere; `smsw`, `lgdt` and `lidt` follow the
    /// operand-size prefix).
    pub size: u8,
}

fn byte(bytes: &[u8], at: &mut usize) -> Result<u8, String> {
    let b = bytes
        .get(*at)
        .copied()
        .ok_or_else(|| String::from("instruction runs past the bytes fetched"))?;
    *at += 1;
    Ok(b)
}

fn disp(bytes: &[u8], at: &mut usize, size: usize) -> Result<i64, String> {
    let mut v = 0u64;
    for i in 0..size {
        v |= u64::from(byte(bytes, at)?) << (8 * i);
    }
    let shift = 64 - 8 * size as u32;
    Ok(((v << shift) as i64) >> shift)
}

const BX: u8 = 3;
const SP: u8 = 4;
const BP: u8 = 5;
const SI: u8 = 6;
const DI: u8 = 7;

/// The memory operand after ModRM byte `modrm` (mod is not 3).
fn memory(
    bytes: &[u8],
    at: &mut usize,
    modrm: u8,
    addr_size: u8,
    rex: u8,
    seg: Option<Seg>,
) -> Result<Memory, String> {
    let md = modrm >> 6;
    let rm = modrm & 7;
    let mut m = Memory {
        seg: Seg::Ds,
        base: None,
        index: None,
        scale: 1,
        disp: 0,
        rip_relative: false,
        addr_size,
    };
    if addr_size == 2 {
        let (base, index) = match rm {
            0 => (Some(BX), Some(SI)),
            1 => (Some(BX), Some(DI)),
            2 => (Some(BP), Some(SI)),
            3 => (Some(BP), Some(DI)),
            4 => (Some(SI), None),
            5 => (Some(DI), None),
            6 if md == 0 => (None, None),
            6 => (Some(BP), None),
            _ => (Some(BX), None),
        };
        m.base = base;
        m.index = index;
        m.disp = match (md, rm) {
            (0, 6) | (2, _) => disp(bytes, at, 2)?,
            (1, _) => disp(bytes, at, 1)?,
            _ => 0,
        };
        if base == Some(BP) {
            m.seg = Seg::Ss;
        }
    } else {
        let rex_b = (rex & 1) << 3;
        let rex_x = (rex & 2) << 2;
        if rm == 4 {
            let sib = byte(bytes, at)?;
            let index = ((sib >> 3) & 7) | rex_x;
            m.index = (index != SP).then_some(index);
            m.scale = 1 << (sib >> 6);
            m.base = if md == 0 && sib & 7 == 5 {
                m.disp = disp(bytes, at, 4)?;
                None
            } else {
                Some((sib & 7) | rex_b)
            };
        } else if md == 0 && rm == 5 {
            m.disp = disp(bytes, at, 4)?;
            m.rip_relative = addr_size == 8;
        } else {
            m.base = Some(rm | rex_b);
        }
        m.disp = match md {
            1 => disp(bytes, at, 1)?,
            2 => disp(bytes, at, 4)?,
            _ => m.disp,
        };
        if matches!(m.base.map(|b| b & 7), Some(SP | BP)) {
            m.seg = Seg::Ss;
        }
    }
    if let Some(s) = seg {
        m.seg = s;
    }
    Ok(m)
}

/// The address size of a memory operand.
fn addr_size(mode: Mode, prefix: bool) -> u8 {
    match (mode, prefix) {
        (Mode::Bits64, false) => 8,
        (Mode::Bits64, true) | (Mode::Bits32, false) | (Mode::Bits16, true) => 4,
        (Mode::Bits32, true) | (Mode::Bits16, false) => 2,
    }
}

/// Decode the instruction at the start of `bytes`.
pub fn decode(bytes: &[u8], mode: Mode) -> Result<Insn, String> {
    let mut at = 0;
    let mut seg = None;
    let mut opsize_prefix = false;
    let mut addrsize_prefix = false;
    let mut lock = false;
    let mut rex = 0u8;
    let mut b = loop {
        let b = byte(bytes, &mut at)?;
        match b {
            0x26 => seg = Some(Seg::Es),
            0x2e => seg = Some(Seg::Cs),
            0x36 => seg = Some(Seg::Ss),
            0x3e => seg = Some(Seg::Ds),
            0x64 => seg = Some(Seg::Fs),
            0x65 => seg = Some(Seg::Gs),
            0x66 => opsize_prefix = true,
            0x67 => addrsize_prefix = true,
            0xf0 => lock = true,
            0xf2 | 0xf3 => {}
            _ => break b,
        }
        if at >= crate::mmio::MAX_LEN {
            return Err(String::from("too many prefixes"));
        }
    };
    if mode == Mode::Bits64 && b & 0xf0 == 0x40 {
        rex = b;
        b = byte(bytes, &mut at)?;
    }
    let wide = mode == Mode::Bits64;
    let cr_size = if wide { 8 } else { 4 };
    let simple = |len: usize, op| {
        Ok(Insn {
            len: len as u8,
            op,
            size: cr_size,
        })
    };
    match b {
        0xf4 => return simple(at, Op::Hlt),
        0x0f => {}
        _ => return Err(alloc::format!("opcode {b:#04x}")),
    }
    let op2 = byte(bytes, &mut at)?;
    match op2 {
        0x06 => return simple(at, Op::Clts),
        0x08 | 0x09 => return simple(at, Op::CacheFlush),
        0x30 => return simple(at, Op::Wrmsr),
        0x32 => return simple(at, Op::Rdmsr),
        _ => {}
    }
    let modrm = byte(bytes, &mut at)?;
    let reg = (modrm >> 3) & 7;
    let rm = (modrm & 7) | ((rex & 1) << 3);
    let op = match op2 {
        0x20 | 0x22 => {
            let mut cr = reg | ((rex & 4) << 1);
            // AMD's alternative encoding of CR8 outside 64-bit code.
            if lock && cr == 0 {
                cr = 8;
            }
            if op2 == 0x20 {
                Op::MovFromCr { cr, gpr: rm }
            } else {
                Op::MovToCr { cr, gpr: rm }
            }
        }
        0x01 if modrm >> 6 == 3 && reg == 4 => Op::Smsw { gpr: rm },
        0x01 if modrm >> 6 == 3 && reg == 6 => Op::Lmsw { gpr: rm },
        0x01 if modrm >> 6 != 3 && matches!(reg, 2 | 3 | 7) => {
            let size = addr_size(mode, addrsize_prefix);
            let m = memory(bytes, &mut at, modrm, size, rex, seg)?;
            match reg {
                2 => Op::Lgdt(m),
                3 => Op::Lidt(m),
                _ => Op::Invlpg(m),
            }
        }
        _ => return Err(alloc::format!("opcode 0x0f {op2:#04x} /{reg}")),
    };
    let size = match op {
        Op::Smsw { .. } if wide && rex & 8 != 0 => 8,
        Op::Lgdt(_) | Op::Lidt(_) if wide => 8,
        Op::Smsw { .. } | Op::Lgdt(_) | Op::Lidt(_) if (mode == Mode::Bits16) != opsize_prefix => 2,
        Op::Smsw { .. } | Op::Lgdt(_) | Op::Lidt(_) => 4,
        _ => cr_size,
    };
    Ok(Insn {
        len: at as u8,
        op,
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(bytes: &[u8], mode: Mode) -> (u8, Op, u8) {
        let i = decode(bytes, mode).unwrap();
        (i.len, i.op, i.size)
    }

    fn memory_of(op: Op) -> Option<Memory> {
        match op {
            Op::Lgdt(m) | Op::Lidt(m) | Op::Invlpg(m) => Some(m),
            _ => None,
        }
    }

    #[test]
    fn truncated_instructions() {
        let full: [(&[u8], Mode); 9] = [
            // lgdt [0x7c40], invlpg [bx + 0x10], invlpg [esp],
            // invlpg [0x1000 + eax*1] via SIB, invlpg [0x100],
            // invlpg [eax + 0x100], invlpg [rax] with REX, and prefixes.
            (&[0x0f, 0x01, 0x16, 0x40, 0x7c], Mode::Bits16),
            (&[0x0f, 0x01, 0x7f, 0x10], Mode::Bits16),
            (&[0x0f, 0x01, 0x3c, 0x24], Mode::Bits32),
            (&[0x0f, 0x01, 0x3c, 0x05, 0, 0x10, 0, 0], Mode::Bits32),
            (&[0x0f, 0x01, 0x3d, 0, 1, 0, 0], Mode::Bits32),
            (&[0x0f, 0x01, 0xb8, 0, 1, 0, 0], Mode::Bits32),
            (&[0x48, 0x0f, 0x01, 0x38], Mode::Bits64),
            (&[0x66, 0x0f, 0x32], Mode::Bits16),
            (&[0x2e, 0x0f, 0x01, 0x38], Mode::Bits32),
        ];
        for (bytes, mode) in full {
            assert_eq!(usize::from(decode(bytes, mode).unwrap().len), bytes.len());
            for n in 0..bytes.len() {
                assert!(decode(&bytes[..n], mode).is_err());
            }
        }
    }

    #[test]
    fn control_register_moves() {
        // mov cr3, rax / mov rax, cr3 / mov cr4, r9 / mov r12, cr0.
        assert_eq!(
            op(&[0x0f, 0x22, 0xd8], Mode::Bits64),
            (3, Op::MovToCr { cr: 3, gpr: 0 }, 8)
        );
        assert_eq!(
            op(&[0x0f, 0x20, 0xd8], Mode::Bits32),
            (3, Op::MovFromCr { cr: 3, gpr: 0 }, 4)
        );
        assert_eq!(
            op(&[0x41, 0x0f, 0x22, 0xe1], Mode::Bits64),
            (4, Op::MovToCr { cr: 4, gpr: 9 }, 8)
        );
        assert_eq!(
            op(&[0x41, 0x0f, 0x20, 0xc4], Mode::Bits64),
            (4, Op::MovFromCr { cr: 0, gpr: 12 }, 8)
        );
        // REX.R: mov cr8, rax; lock mov cr0 is CR8 too.
        assert_eq!(
            op(&[0x44, 0x0f, 0x22, 0xc0], Mode::Bits64),
            (4, Op::MovToCr { cr: 8, gpr: 0 }, 8)
        );
        assert_eq!(
            op(&[0xf0, 0x0f, 0x20, 0xc1], Mode::Bits32),
            (4, Op::MovFromCr { cr: 8, gpr: 1 }, 4)
        );
        // A REX byte outside 64-bit code is `inc`/`dec`.
        assert!(decode(&[0x41, 0x0f, 0x22, 0xe1], Mode::Bits32).is_err());
    }

    #[test]
    fn clts_smsw_lmsw() {
        assert_eq!(op(&[0x0f, 0x06], Mode::Bits16), (2, Op::Clts, 4));
        assert_eq!(
            op(&[0x0f, 0x01, 0xe0], Mode::Bits16),
            (3, Op::Smsw { gpr: 0 }, 2)
        );
        assert_eq!(
            op(&[0x66, 0x0f, 0x01, 0xe3], Mode::Bits16),
            (4, Op::Smsw { gpr: 3 }, 4)
        );
        assert_eq!(
            op(&[0x0f, 0x01, 0xe3], Mode::Bits32),
            (3, Op::Smsw { gpr: 3 }, 4)
        );
        assert_eq!(
            op(&[0x66, 0x0f, 0x01, 0xe3], Mode::Bits32),
            (4, Op::Smsw { gpr: 3 }, 2)
        );
        assert_eq!(
            op(&[0x48, 0x0f, 0x01, 0xe3], Mode::Bits64),
            (4, Op::Smsw { gpr: 3 }, 8)
        );
        assert_eq!(
            op(&[0x0f, 0x01, 0xf0], Mode::Bits32),
            (3, Op::Lmsw { gpr: 0 }, 4)
        );
        // smsw/lmsw to memory, invlpg of a register, other opcodes.
        assert!(decode(&[0x0f, 0x01, 0x30], Mode::Bits32).is_err());
        assert!(decode(&[0x0f, 0x01, 0xf8], Mode::Bits64).is_err());
        assert!(decode(&[0x0f, 0x31], Mode::Bits64).is_err());
        assert!(decode(&[0x90], Mode::Bits64).is_err());
        assert!(decode(&[0x0f], Mode::Bits64).is_err());
        assert!(decode(&[0x66; 20], Mode::Bits64).is_err());
    }

    #[test]
    fn real_mode_privileged() {
        assert_eq!(op(&[0xf4], Mode::Bits16), (1, Op::Hlt, 4));
        assert_eq!(op(&[0x0f, 0x32], Mode::Bits16), (2, Op::Rdmsr, 4));
        assert_eq!(op(&[0x66, 0x0f, 0x30], Mode::Bits16), (3, Op::Wrmsr, 4));
        assert_eq!(op(&[0x0f, 0x08], Mode::Bits16), (2, Op::CacheFlush, 4));
        assert_eq!(op(&[0x0f, 0x09], Mode::Bits64), (2, Op::CacheFlush, 8));
        // lgdt [0x7c40]: 16-bit operand (24 bits of base) unless 66.
        let i = decode(&[0x0f, 0x01, 0x16, 0x40, 0x7c], Mode::Bits16).unwrap();
        let m = memory_of(i.op).unwrap();
        assert_eq!(i.op, Op::Lgdt(m));
        assert_eq!((i.len, i.size, m.base, m.disp), (5, 2, None, 0x7c40));
        let i = decode(&[0x66, 0x0f, 0x01, 0x1f], Mode::Bits16).unwrap();
        let m = memory_of(i.op).unwrap();
        assert_eq!(i.op, Op::Lidt(m));
        assert_eq!((i.len, i.size, m.base, m.addr_size), (4, 4, Some(3), 2));
        let i = decode(&[0x0f, 0x01, 0x18], Mode::Bits32).unwrap();
        let m = memory_of(i.op).unwrap();
        assert_eq!((i.op, i.size, m.addr_size), (Op::Lidt(m), 4, 4));
        let i = decode(&[0x0f, 0x01, 0x10], Mode::Bits64).unwrap();
        let m = memory_of(i.op).unwrap();
        assert_eq!((i.op, i.size, m.addr_size), (Op::Lgdt(m), 8, 8));
        assert_eq!(memory_of(Op::Hlt), None);
        // smsw keeps 4 bytes in 64-bit code without REX.W; lgdt of a
        // register is not an instruction.
        assert_eq!(op(&[0x0f, 0x01, 0xe3], Mode::Bits64).2, 4);
        assert!(decode(&[0x0f, 0x01, 0xd0], Mode::Bits16).is_err());
        assert!(decode(&[0xf3, 0xf4], Mode::Bits16).is_ok());
    }

    fn regs(n: u8) -> u64 {
        0x1000 * (u64::from(n) + 1)
    }

    fn bases(s: Seg) -> u64 {
        match s {
            Seg::Fs => 0x7000_0000,
            Seg::Gs => 0x8000_0000,
            Seg::Ss => 0x30,
            _ => 0x10,
        }
    }

    fn invlpg(bytes: &[u8], mode: Mode) -> (u8, Memory, u64) {
        let i = decode(bytes, mode).unwrap();
        let m = memory_of(i.op).unwrap();
        assert_eq!(i.op, Op::Invlpg(m));
        (i.len, m, m.linear(mode, &regs, 0x10_0000, &bases))
    }

    #[test]
    fn invlpg_64() {
        // invlpg [rdi]: rdi = 0x8000.
        let (len, m, lin) = invlpg(&[0x0f, 0x01, 0x3f], Mode::Bits64);
        assert_eq!((len, m.base, m.seg, lin), (3, Some(7), Seg::Ds, 0x8000));
        // invlpg [r8 + 0x10]: REX.B.
        let (len, _, lin) = invlpg(&[0x41, 0x0f, 0x01, 0x78, 0x10], Mode::Bits64);
        assert_eq!((len, lin), (5, 0x9010));
        // invlpg gs:[rax + rcx*8 - 8].
        let (len, m, lin) = invlpg(&[0x65, 0x0f, 0x01, 0x7c, 0xc8, 0xf8], Mode::Bits64);
        assert_eq!(len, 6);
        assert_eq!((m.index, m.scale, m.disp), (Some(1), 8, -8));
        assert_eq!(lin, 0x8000_0000 + 0x1000 + 0x2000 * 8 - 8);
        // invlpg [rip + 0x100].
        let (len, m, lin) = invlpg(&[0x0f, 0x01, 0x3d, 0, 1, 0, 0], Mode::Bits64);
        assert!(m.rip_relative);
        assert_eq!((len, lin), (7, 0x10_0100));
        // invlpg [rsp + 0x1000]: SIB with no index, SS (no base in 64-bit).
        let (len, m, lin) = invlpg(&[0x0f, 0x01, 0xbc, 0x24, 0, 0x10, 0, 0], Mode::Bits64);
        assert_eq!((len, m.seg, m.index, lin), (8, Seg::Ss, None, 0x6000));
        // REX.X: index r9; [disp32 + r9*2] with no base.
        let (len, m, lin) = invlpg(&[0x42, 0x0f, 0x01, 0x3c, 0x4d, 0, 0, 1, 0], Mode::Bits64);
        assert_eq!((len, m.base, m.index), (9, None, Some(9)));
        assert_eq!(lin, 0x1_0000 + 0xa000 * 2);
        // A 32-bit address in 64-bit code.
        let (_, m, _) = invlpg(&[0x67, 0x0f, 0x01, 0x3f], Mode::Bits64);
        assert_eq!(m.addr_size, 4);
    }

    #[test]
    fn invlpg_32_and_16() {
        // invlpg [ebp - 4]: SS-relative, segment base added, 32 bits.
        let (len, m, lin) = invlpg(&[0x0f, 0x01, 0x7d, 0xfc], Mode::Bits32);
        assert_eq!((len, m.seg), (4, Seg::Ss));
        assert_eq!(lin, 0x6000 - 4 + 0x30);
        // invlpg es:[disp32].
        let (len, m, lin) = invlpg(
            &[0x26, 0x0f, 0x01, 0x3d, 0x00, 0xf0, 0xff, 0xff],
            Mode::Bits32,
        );
        assert_eq!((len, m.seg, m.rip_relative), (8, Seg::Es, false));
        assert_eq!(lin, 0xffff_f010);
        // 16-bit forms: [bx+si], [bp+di+0x10], [disp16], [si], [bp+disp16].
        let (_, m, lin) = invlpg(&[0x0f, 0x01, 0x38], Mode::Bits16);
        assert_eq!((m.addr_size, lin), (2, 0x4000 + 0x7000 + 0x10));
        let (_, m, _) = invlpg(&[0x0f, 0x01, 0x7b, 0x10], Mode::Bits16);
        assert_eq!(
            (m.base, m.index, m.seg, m.disp),
            (Some(5), Some(7), Seg::Ss, 0x10)
        );
        let (len, m, _) = invlpg(&[0x0f, 0x01, 0x3e, 0x34, 0x12], Mode::Bits16);
        assert_eq!((len, m.base, m.disp), (5, None, 0x1234));
        let (_, m, _) = invlpg(&[0x0f, 0x01, 0x3c], Mode::Bits16);
        assert_eq!(m.base, Some(6));
        let (len, m, _) = invlpg(&[0x0f, 0x01, 0xbe, 0x00, 0x80], Mode::Bits16);
        assert_eq!((len, m.base, m.disp), (5, Some(5), -0x8000));
        for (rm, base, index) in [
            (1, Some(3), Some(7)),
            (2, Some(5), Some(6)),
            (5, Some(7), None),
            (7, Some(3), None),
        ] {
            let (_, m, _) = invlpg(&[0x0f, 0x01, 0x38 | rm], Mode::Bits16);
            assert_eq!((m.base, m.index), (base, index));
        }
        // 16-bit address wrap; a 32-bit address in 16-bit code.
        let (_, _, lin) = invlpg(&[0x0f, 0x01, 0xbf, 0x00, 0xf0], Mode::Bits16);
        assert_eq!(lin, ((0x4000u64 + 0xf000) & 0xffff) + 0x10);
        let (_, m, _) = invlpg(&[0x67, 0x0f, 0x01, 0x38], Mode::Bits16);
        assert_eq!(m.addr_size, 4);
        let (_, m, _) = invlpg(&[0x67, 0x0f, 0x01, 0x38], Mode::Bits32);
        assert_eq!(m.addr_size, 2);
        // Cut short.
        assert!(decode(&[0x0f, 0x01, 0x7d], Mode::Bits32).is_err());
        // Every segment prefix.
        for (p, s) in [
            (0x2e, Seg::Cs),
            (0x36, Seg::Ss),
            (0x3e, Seg::Ds),
            (0x64, Seg::Fs),
        ] {
            let (_, m, _) = invlpg(&[p, 0xf3, 0x0f, 0x01, 0x38], Mode::Bits32);
            assert_eq!(m.seg, s);
        }
        let (_, _, lin) = invlpg(&[0x64, 0x0f, 0x01, 0x3f], Mode::Bits64);
        assert_eq!(lin, 0x7000_8000);
    }
}
