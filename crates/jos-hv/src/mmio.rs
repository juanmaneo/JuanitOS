// SPDX-License-Identifier: BSD-3-Clause
//! Memory-mapped I/O: the guest touched a physical address that is not
//! its RAM, the second-level tables faulted, and the exit says where but
//! not what. This module decodes the instruction (the moves compilers
//! emit for `readl`/`writel` and friends) so the access can be emulated
//! and the guest moved past it.
//!
//! Covered: `mov` between a register and memory (88, 89, 8A, 8B), `mov`
//! of an immediate to memory (C6, C7), the accumulator forms with a
//! direct address (A0-A3), and `movzx`/`movsx` from memory (0F B6, B7,
//! BE, BF), with every legacy prefix and REX, in 16-, 32- and 64-bit
//! code; and the arithmetic and logic instructions that read or
//! read-modify-write a device register in place (`add`, `or`, `and`,
//! `sub`, `xor`, `cmp` in both directions and with immediates, `test`),
//! with the flags they leave ([`alu`]). Anything else is reported, not
//! guessed at.

use alloc::string::String;

/// The code the guest runs: its default operand and address size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Real mode, or a 16-bit protected-mode code segment.
    Bits16,
    Bits32,
    /// Long mode, 64-bit code segment.
    Bits64,
}

/// A general-purpose register operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reg {
    /// 0 = rax ... 15 = r15, in the encoding's numbering.
    pub index: u8,
    /// AH, CH, DH or BH: bits 15:8 of register `index`.
    pub high_byte: bool,
}

/// What the instruction does with the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Read `size` bytes into `dst`, which is `dst_size` bytes wide;
    /// `sign` extends the sign bit instead of zeros.
    Read {
        dst: Reg,
        size: u8,
        dst_size: u8,
        sign: bool,
    },
    /// Write the low `size` bytes of `src`.
    WriteReg { src: Reg, size: u8 },
    /// Write `size` bytes of an immediate.
    WriteImm { value: u64, size: u8 },
    /// `op` on `size` bytes of the device register and `other`: into the
    /// device register (`to_memory`) or into `other`, which is then a
    /// register; `cmp` and `test` only set the flags.
    Alu {
        op: AluOp,
        size: u8,
        other: Operand,
        to_memory: bool,
    },
}

/// The arithmetic and logic operations emulated on device memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AluOp {
    Add,
    Or,
    And,
    Sub,
    Xor,
    Cmp,
    Test,
}

impl AluOp {
    /// Group 1 (opcodes 00-3B, 80-83) by its 3-bit number; `adc` and
    /// `sbb` (which read the carry) are not emulated.
    fn group1(n: u8) -> Result<Self, String> {
        match n {
            0 => Ok(AluOp::Add),
            1 => Ok(AluOp::Or),
            4 => Ok(AluOp::And),
            5 => Ok(AluOp::Sub),
            6 => Ok(AluOp::Xor),
            7 => Ok(AluOp::Cmp),
            _ => Err(alloc::format!("adc/sbb (group 1 /{n})")),
        }
    }

    /// Whether the result goes anywhere (`cmp` and `test` only set flags).
    pub fn writes(self) -> bool {
        !matches!(self, AluOp::Cmp | AluOp::Test)
    }
}

/// The operand next to the device register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Reg(Reg),
    Imm(u64),
}

/// The status flags of RFLAGS the ALU sets: CF, PF, AF, ZF, SF, OF.
pub const STATUS_FLAGS: u64 = 1 | (1 << 2) | (1 << 4) | (1 << 6) | (1 << 7) | (1 << 11);

/// `a op b` on `size` bytes: the result (masked to `size`) and the
/// status flags it sets (the bits of [`STATUS_FLAGS`]; logic operations
/// clear CF, OF and the undefined AF).
pub fn alu(op: AluOp, size: u8, a: u64, b: u64) -> (u64, u64) {
    let mask = size_mask(size);
    let sign = 1u64 << (8 * u32::from(size) - 1);
    let (a, b) = (a & mask, b & mask);
    let (result, carry, overflow) = match op {
        AluOp::Add => {
            let r = a.wrapping_add(b) & mask;
            (r, r < a, (a ^ r) & (b ^ r) & sign != 0)
        }
        AluOp::Sub | AluOp::Cmp => {
            let r = a.wrapping_sub(b) & mask;
            (r, a < b, (a ^ b) & (a ^ r) & sign != 0)
        }
        AluOp::Or => (a | b, false, false),
        AluOp::And | AluOp::Test => (a & b, false, false),
        AluOp::Xor => (a ^ b, false, false),
    };
    let arith = matches!(op, AluOp::Add | AluOp::Sub | AluOp::Cmp);
    let mut flags = 0;
    flags |= u64::from(carry);
    flags |= u64::from((result as u8).count_ones().is_multiple_of(2)) << 2;
    flags |= u64::from(arith && (a ^ b ^ result) & 0x10 != 0) << 4;
    flags |= u64::from(result == 0) << 6;
    flags |= u64::from(result & sign != 0) << 7;
    flags |= u64::from(overflow) << 11;
    (result, flags)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instruction {
    /// Bytes from the first prefix to the end of the immediate.
    pub len: u8,
    pub access: Access,
}

/// The longest x86 instruction.
pub const MAX_LEN: usize = 15;

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn next(&mut self) -> Result<u8, String> {
        let b = self
            .bytes
            .get(self.at)
            .copied()
            .ok_or_else(|| String::from("instruction runs past the bytes fetched"))?;
        self.at += 1;
        Ok(b)
    }

    fn skip(&mut self, n: usize) -> Result<(), String> {
        if self.at + n > self.bytes.len() {
            return Err(String::from("instruction runs past the bytes fetched"));
        }
        self.at += n;
        Ok(())
    }

    fn imm(&mut self, size: usize) -> Result<u64, String> {
        let mut v = 0u64;
        for i in 0..size {
            v |= u64::from(self.next()?) << (8 * i);
        }
        Ok(v)
    }
}

/// Skip the ModRM byte (already read as `modrm`), its SIB and its
/// displacement; a register operand is an error (no memory to emulate).
fn skip_memory_operand(c: &mut Cursor, modrm: u8, addr_size: u8) -> Result<(), String> {
    let md = modrm >> 6;
    let rm = modrm & 7;
    if md == 3 {
        return Err(String::from("register operand where memory was accessed"));
    }
    if addr_size == 2 {
        let disp = match (md, rm) {
            (0, 6) | (2, _) => 2,
            (1, _) => 1,
            _ => 0,
        };
        return c.skip(disp);
    }
    let mut disp = match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    if rm == 4 {
        let sib = c.next()?;
        if md == 0 && sib & 7 == 5 {
            disp = 4;
        }
    } else if md == 0 && rm == 5 {
        // disp32, or RIP-relative in 64-bit code.
        disp = 4;
    }
    c.skip(disp)
}

/// Decode the instruction at the start of `bytes`.
pub fn decode(bytes: &[u8], mode: Mode) -> Result<Instruction, String> {
    let bytes = bytes.get(..MAX_LEN).unwrap_or(bytes);
    let mut c = Cursor { bytes, at: 0 };
    let mut opsize_prefix = false;
    let mut addrsize_prefix = false;
    let mut rex = 0u8;
    let opcode = loop {
        let b = c.next()?;
        match b {
            0x66 => opsize_prefix = true,
            0x67 => addrsize_prefix = true,
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0xf0 | 0xf2 | 0xf3 => {}
            0x40..=0x4f if mode == Mode::Bits64 => {
                rex = b;
                // REX counts only right before the opcode.
                let op = c.next()?;
                if matches!(op, 0x40..=0x4f) {
                    rex = 0;
                    c.at -= 1;
                    continue;
                }
                if is_legacy_prefix(op) {
                    rex = 0;
                    c.at -= 1;
                    continue;
                }
                break op;
            }
            _ => break b,
        }
    };
    let rex_w = rex & 8 != 0;
    let rex_r = (rex >> 2) & 1;
    let opsize: u8 = match mode {
        Mode::Bits64 if rex_w => 8,
        Mode::Bits64 | Mode::Bits32 if opsize_prefix => 2,
        Mode::Bits64 | Mode::Bits32 => 4,
        Mode::Bits16 if opsize_prefix => 4,
        Mode::Bits16 => 2,
    };
    let addr_size: u8 = match (mode, addrsize_prefix) {
        (Mode::Bits64, false) => 8,
        (Mode::Bits64, true) | (Mode::Bits32, false) | (Mode::Bits16, true) => 4,
        (Mode::Bits32, true) | (Mode::Bits16, false) => 2,
    };
    let reg_of = |modrm: u8, size: u8| -> Reg {
        let index = ((modrm >> 3) & 7) | (rex_r << 3);
        // Without REX, byte registers 4-7 are AH, CH, DH, BH.
        if size == 1 && rex == 0 && (4..8).contains(&index) {
            Reg {
                index: index - 4,
                high_byte: true,
            }
        } else {
            Reg {
                index,
                high_byte: false,
            }
        }
    };
    let rax = Reg {
        index: 0,
        high_byte: false,
    };

    let access = match opcode {
        0x88..=0x8b => {
            let size = if opcode & 1 == 0 { 1 } else { opsize };
            let modrm = c.next()?;
            skip_memory_operand(&mut c, modrm, addr_size)?;
            let reg = reg_of(modrm, size);
            if opcode & 2 == 0 {
                Access::WriteReg { src: reg, size }
            } else {
                Access::Read {
                    dst: reg,
                    size,
                    dst_size: size,
                    sign: false,
                }
            }
        }
        0xc6 | 0xc7 => {
            let size = if opcode == 0xc6 { 1 } else { opsize };
            let modrm = c.next()?;
            if (modrm >> 3) & 7 != 0 {
                return Err(alloc::format!("opcode {opcode:#x} /{}", (modrm >> 3) & 7));
            }
            skip_memory_operand(&mut c, modrm, addr_size)?;
            // A 64-bit move takes a sign-extended 32-bit immediate.
            let imm_size = size.min(4);
            let raw = c.imm(usize::from(imm_size))?;
            let value = if size == 8 { sign_extend(raw, 4) } else { raw };
            Access::WriteImm { value, size }
        }
        0xa0..=0xa3 => {
            c.skip(usize::from(addr_size))?;
            let size = if opcode & 1 == 0 { 1 } else { opsize };
            if opcode & 2 == 0 {
                Access::Read {
                    dst: rax,
                    size,
                    dst_size: size,
                    sign: false,
                }
            } else {
                Access::WriteReg { src: rax, size }
            }
        }
        // Group 1 with a register: op Eb,Gb / Ev,Gv (to memory), op
        // Gb,Eb / Gv,Ev (to the register).
        0x00..=0x3b if opcode & 7 < 4 => {
            let op = AluOp::group1(opcode >> 3)?;
            let size = if opcode & 1 == 0 { 1 } else { opsize };
            let modrm = c.next()?;
            skip_memory_operand(&mut c, modrm, addr_size)?;
            Access::Alu {
                op,
                size,
                other: Operand::Reg(reg_of(modrm, size)),
                to_memory: opcode & 2 == 0,
            }
        }
        // Group 1 with an immediate: 80 Eb,Ib; 81 Ev,Iz; 83 Ev,Ib; and
        // 82, 80's alias outside 64-bit code.
        0x80..=0x83 if opcode != 0x82 || mode != Mode::Bits64 => {
            let size = if opcode & 1 == 0 { 1 } else { opsize };
            let modrm = c.next()?;
            let op = AluOp::group1((modrm >> 3) & 7)?;
            skip_memory_operand(&mut c, modrm, addr_size)?;
            let imm_size = if opcode == 0x81 { size.min(4) } else { 1 };
            Access::Alu {
                op,
                size,
                other: Operand::Imm(sign_extend(c.imm(usize::from(imm_size))?, imm_size)),
                to_memory: true,
            }
        }
        // test Eb,Gb / Ev,Gv.
        0x84 | 0x85 => {
            let size = if opcode == 0x84 { 1 } else { opsize };
            let modrm = c.next()?;
            skip_memory_operand(&mut c, modrm, addr_size)?;
            Access::Alu {
                op: AluOp::Test,
                size,
                other: Operand::Reg(reg_of(modrm, size)),
                to_memory: true,
            }
        }
        // Group 3 /0 (and its alias /1): test Eb,Ib / Ev,Iz.
        0xf6 | 0xf7 => {
            let size = if opcode == 0xf6 { 1 } else { opsize };
            let modrm = c.next()?;
            if (modrm >> 3) & 6 != 0 {
                return Err(alloc::format!("opcode {opcode:#x} /{}", (modrm >> 3) & 7));
            }
            skip_memory_operand(&mut c, modrm, addr_size)?;
            let imm_size = size.min(4);
            Access::Alu {
                op: AluOp::Test,
                size,
                other: Operand::Imm(sign_extend(c.imm(usize::from(imm_size))?, imm_size)),
                to_memory: true,
            }
        }
        0x0f => {
            let op2 = c.next()?;
            let (size, sign) = match op2 {
                0xb6 => (1, false),
                0xb7 => (2, false),
                0xbe => (1, true),
                0xbf => (2, true),
                other => return Err(alloc::format!("opcode 0x0f {other:#04x}")),
            };
            let modrm = c.next()?;
            skip_memory_operand(&mut c, modrm, addr_size)?;
            Access::Read {
                dst: reg_of(modrm, opsize),
                size,
                dst_size: opsize,
                sign,
            }
        }
        other => return Err(alloc::format!("opcode {other:#04x}")),
    };
    Ok(Instruction {
        len: c.at as u8,
        access,
    })
}

fn is_legacy_prefix(b: u8) -> bool {
    matches!(
        b,
        0x66 | 0x67 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0xf0 | 0xf2 | 0xf3
    )
}

/// What an [`Access::Alu`] does, once the device register has been read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AluEffect {
    /// The value to write back to the device register.
    pub memory: Option<u64>,
    /// The register to load, and its new full 64-bit value.
    pub register: Option<(u8, u64)>,
    /// The new status flags (the [`STATUS_FLAGS`] bits of RFLAGS).
    pub flags: u64,
}

/// The effect of `op` between the device register (which read `mem`)
/// and `other`, whose register holds `reg_full` (if it is one).
pub fn alu_effect(
    op: AluOp,
    size: u8,
    other: Operand,
    to_memory: bool,
    mem: u64,
    reg_full: u64,
) -> AluEffect {
    let (value, reg) = match other {
        Operand::Reg(r) => (reg_value(reg_full, r, size), Some(r)),
        Operand::Imm(v) => (v, None),
    };
    let (a, b) = if to_memory {
        (mem, value)
    } else {
        (value, mem)
    };
    let (result, flags) = alu(op, size, a, b);
    let (memory, register) = match (op.writes(), to_memory, reg) {
        (false, _, _) => (None, None),
        (true, true, _) => (Some(result), None),
        (true, false, Some(r)) => (
            None,
            Some((r.index, load(reg_full, r, result, size, size, false))),
        ),
        (true, false, None) => (None, None),
    };
    AluEffect {
        memory,
        register,
        flags,
    }
}

/// An immediate of `size` bytes, sign-extended to 64 bits.
fn sign_extend(value: u64, size: u8) -> u64 {
    let shift = 64 - 8 * u32::from(size);
    (((value << shift) as i64) >> shift) as u64
}

fn size_mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

/// The low `size` bytes of `reg`, whose full 64-bit value is `full`.
pub fn reg_value(full: u64, reg: Reg, size: u8) -> u64 {
    if reg.high_byte {
        (full >> 8) & 0xff
    } else {
        full & size_mask(size)
    }
}

/// The new 64-bit value of a register after the CPU loads `value` (of
/// `size` bytes, extended to `dst_size`) into it: 32-bit results clear
/// the upper half, 8- and 16-bit ones leave the rest alone.
pub fn load(full: u64, reg: Reg, value: u64, size: u8, dst_size: u8, sign: bool) -> u64 {
    let value = value & size_mask(size);
    let extended = if sign && size < 8 {
        let shift = 64 - 8 * u32::from(size);
        (((value << shift) as i64) >> shift) as u64
    } else {
        value
    };
    if reg.high_byte {
        return (full & !0xff00) | ((extended & 0xff) << 8);
    }
    match dst_size {
        4 => extended & 0xffff_ffff,
        8 => extended,
        _ => (full & !size_mask(dst_size)) | (extended & size_mask(dst_size)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAX: Reg = Reg {
        index: 0,
        high_byte: false,
    };

    fn reg(index: u8) -> Reg {
        Reg {
            index,
            high_byte: false,
        }
    }

    fn read(dst: Reg, size: u8, dst_size: u8, sign: bool) -> Access {
        Access::Read {
            dst,
            size,
            dst_size,
            sign,
        }
    }

    /// What a failed decode compares as: no instruction has length 0.
    const FAILED: Instruction = Instruction {
        len: 0,
        access: Access::WriteImm { value: 0, size: 0 },
    };

    fn ok(bytes: &[u8], mode: Mode) -> Instruction {
        decode(bytes, mode).unwrap_or(FAILED)
    }

    #[test]
    fn linux_readl_writel() {
        // mov eax, [rsi]
        assert_eq!(
            ok(&[0x8b, 0x06], Mode::Bits64),
            Instruction {
                len: 2,
                access: read(RAX, 4, 4, false)
            }
        );
        // mov [rdi+0x10], ecx
        assert_eq!(
            ok(&[0x89, 0x4f, 0x10], Mode::Bits64),
            Instruction {
                len: 3,
                access: Access::WriteReg {
                    src: reg(1),
                    size: 4
                }
            }
        );
        // mov r9, [rax+rbx*8+0x12345678]
        assert_eq!(
            ok(
                &[0x4c, 0x8b, 0x8c, 0xd8, 0x78, 0x56, 0x34, 0x12],
                Mode::Bits64
            ),
            Instruction {
                len: 8,
                access: read(reg(9), 8, 8, false)
            }
        );
        // mov [rip+disp32], ax (66 prefix)
        assert_eq!(
            ok(&[0x66, 0x89, 0x05, 1, 2, 3, 4], Mode::Bits64),
            Instruction {
                len: 7,
                access: Access::WriteReg { src: RAX, size: 2 }
            }
        );
    }

    #[test]
    fn byte_registers() {
        // mov [rbx], ah: no REX, register 4 is AH.
        let i = ok(&[0x88, 0x23], Mode::Bits64);
        assert_eq!(
            i.access,
            Access::WriteReg {
                src: Reg {
                    index: 0,
                    high_byte: true
                },
                size: 1
            }
        );
        // With an empty REX it is SPL.
        let i = ok(&[0x40, 0x88, 0x23], Mode::Bits64);
        assert_eq!(
            i.access,
            Access::WriteReg {
                src: reg(4),
                size: 1
            }
        );
        // mov r10b, [rsp+8] (SIB with rsp base, disp8)
        let i = ok(&[0x44, 0x8a, 0x54, 0x24, 0x08], Mode::Bits64);
        assert_eq!(i.len, 5);
        assert_eq!(i.access, read(reg(10), 1, 1, false));
    }

    #[test]
    fn immediates() {
        // mov dword [rax], 0x12345678
        let i = ok(&[0xc7, 0x00, 0x78, 0x56, 0x34, 0x12], Mode::Bits64);
        assert_eq!(i.len, 6);
        assert_eq!(
            i.access,
            Access::WriteImm {
                value: 0x1234_5678,
                size: 4
            }
        );
        // mov qword [rax], -1 (imm32 sign-extended)
        let i = ok(&[0x48, 0xc7, 0x00, 0xff, 0xff, 0xff, 0xff], Mode::Bits64);
        assert_eq!(
            i.access,
            Access::WriteImm {
                value: u64::MAX,
                size: 8
            }
        );
        // mov byte [rbp+disp32], 0x5a
        let i = ok(&[0xc6, 0x85, 0, 1, 0, 0, 0x5a], Mode::Bits64);
        assert_eq!(i.len, 7);
        assert_eq!(
            i.access,
            Access::WriteImm {
                value: 0x5a,
                size: 1
            }
        );
        // mov word [eax], 0x1234 in 32-bit code
        let i = ok(&[0x66, 0xc7, 0x00, 0x34, 0x12], Mode::Bits32);
        assert_eq!(
            i.access,
            Access::WriteImm {
                value: 0x1234,
                size: 2
            }
        );
        assert!(decode(&[0xc7, 0x08, 0, 0, 0, 0], Mode::Bits64).is_err());
    }

    #[test]
    fn extensions_and_moffs() {
        // movzx ecx, byte [rdx]
        let i = ok(&[0x0f, 0xb6, 0x0a], Mode::Bits64);
        assert_eq!(i.access, read(reg(1), 1, 4, false));
        // movsx rax, word [rdx]
        let i = ok(&[0x48, 0x0f, 0xbf, 0x02], Mode::Bits64);
        assert_eq!(i.access, read(RAX, 2, 8, true));
        let i = ok(&[0x0f, 0xbe, 0x02], Mode::Bits32);
        assert_eq!(i.access, read(RAX, 1, 4, true));
        let i = ok(&[0x0f, 0xb7, 0x02], Mode::Bits16);
        assert_eq!(i.access, read(RAX, 2, 2, false));
        assert!(decode(&[0x0f, 0x0b], Mode::Bits64).is_err());
        // mov eax, [moffs64]
        let i = ok(&[0xa1, 0, 0, 0xd0, 0xfe, 0, 0, 0, 0], Mode::Bits64);
        assert_eq!((i.len, i.access), (9, read(RAX, 4, 4, false)));
        // mov [moffs32], al with 67
        let i = ok(&[0x67, 0xa2, 0, 0, 0xd0, 0xfe], Mode::Bits64);
        assert_eq!(i.len, 6);
        assert_eq!(i.access, Access::WriteReg { src: RAX, size: 1 });
        // mov al, [moffs16] in real mode
        let i = ok(&[0xa0, 0x34, 0x12], Mode::Bits16);
        assert_eq!((i.len, i.access), (3, read(RAX, 1, 1, false)));
        let i = ok(&[0xa3, 0x34, 0x12], Mode::Bits16);
        assert_eq!(i.access, Access::WriteReg { src: RAX, size: 2 });
    }

    #[test]
    fn sixteen_bit_addressing() {
        // mov ax, [bx+si]; mov ax, [0x1234]; [bp+8]; [bx+0x1234]
        assert_eq!(ok(&[0x8b, 0x00], Mode::Bits16).len, 2);
        assert_eq!(ok(&[0x8b, 0x06, 0x34, 0x12], Mode::Bits16).len, 4);
        assert_eq!(ok(&[0x8b, 0x46, 0x08], Mode::Bits16).len, 3);
        assert_eq!(ok(&[0x8b, 0x87, 0x34, 0x12], Mode::Bits16).len, 4);
        // 66: a 32-bit operand in 16-bit code; 67: 32-bit addressing.
        let i = ok(&[0x66, 0x67, 0x8b, 0x05, 1, 2, 3, 4], Mode::Bits16);
        assert_eq!((i.len, i.access), (8, read(RAX, 4, 4, false)));
        // 32-bit code with 67: 16-bit addressing.
        assert_eq!(ok(&[0x67, 0x8b, 0x06, 0x34, 0x12], Mode::Bits32).len, 5);
        // SIB with no base: disp32.
        assert_eq!(
            ok(&[0x8b, 0x04, 0x25, 0, 0, 0xd0, 0xfe], Mode::Bits32).len,
            7
        );
    }

    #[test]
    fn prefixes() {
        // fs: mov eax, [rax]; lock; rep (ignored here).
        assert_eq!(ok(&[0x64, 0x8b, 0x00], Mode::Bits64).len, 3);
        assert_eq!(ok(&[0xf0, 0x89, 0x00], Mode::Bits64).len, 3);
        // A REX before a legacy prefix does not count.
        let i = ok(&[0x48, 0x66, 0x8b, 0x00], Mode::Bits64);
        assert_eq!((i.len, i.access), (4, read(RAX, 2, 2, false)));
        // Two REX: the last one counts.
        let i = ok(&[0x48, 0x41, 0x8b, 0x00], Mode::Bits64);
        assert_eq!(i.access, read(RAX, 4, 4, false));
        let i = ok(&[0x4c, 0x8b, 0x00], Mode::Bits64);
        assert_eq!(i.access, read(reg(8), 8, 8, false));
        // 0x48 in 32-bit code is `dec eax`, not REX.
        assert!(decode(&[0x48, 0x8b, 0x00], Mode::Bits32).is_err());
        // REX.W beats 66.
        let i = ok(&[0x66, 0x48, 0x8b, 0x00], Mode::Bits64);
        assert_eq!(i.access, read(RAX, 8, 8, false));
    }

    #[test]
    fn rejects() {
        assert!(decode(&[], Mode::Bits64).is_err());
        assert!(decode(&[0x8b], Mode::Bits64).is_err());
        assert!(
            decode(&[0x8b, 0xc0], Mode::Bits64).is_err(),
            "register form"
        );
        assert!(
            decode(&[0x8b, 0x80, 0, 0], Mode::Bits64).is_err(),
            "short disp"
        );
        assert!(decode(&[0x8b, 0x04], Mode::Bits64).is_err(), "no SIB");
        assert!(decode(&[0x48], Mode::Bits64).is_err());
        assert!(decode(&[0xc6, 0x00], Mode::Bits64).is_err(), "no imm");
        assert!(decode(&[0x0f], Mode::Bits64).is_err());
        assert!(decode(&[0xa1, 0, 0], Mode::Bits64).is_err());
        assert!(decode(&[0xd1, 0x20], Mode::Bits64).is_err(), "shl");
        assert!(decode(&[0x66; 20], Mode::Bits64).is_err(), "too long");
        // Cut off before or inside the memory operand.
        for cut in [
            &[0xc7][..],
            &[0xc7, 0x80, 0],
            &[0x0f, 0xb6],
            &[0x0f, 0xb7, 0x80],
        ] {
            assert!(decode(cut, Mode::Bits64).is_err(), "{cut:x?}");
        }
    }

    fn alu_access(op: AluOp, size: u8, other: Operand, to_memory: bool) -> Access {
        Access::Alu {
            op,
            size,
            other,
            to_memory,
        }
    }

    #[test]
    fn alu_decoding() {
        use AluOp::*;
        // FreeBSD's lapic_init: and edx, [rcx+0xf0].
        let i = ok(&[0x23, 0x91, 0xf0, 0, 0, 0], Mode::Bits64);
        assert_eq!(i.len, 6);
        assert_eq!(i.access, alu_access(And, 4, Operand::Reg(reg(2)), false));
        // or [rax], ecx; add [rax], r9b; sub r10, [rax]; xor [rax], dh;
        // cmp ax, [rax].
        let i = ok(&[0x09, 0x08], Mode::Bits64);
        assert_eq!(i.access, alu_access(Or, 4, Operand::Reg(reg(1)), true));
        let i = ok(&[0x44, 0x00, 0x08], Mode::Bits64);
        assert_eq!(i.access, alu_access(Add, 1, Operand::Reg(reg(9)), true));
        let i = ok(&[0x4c, 0x2b, 0x10], Mode::Bits64);
        assert_eq!(i.access, alu_access(Sub, 8, Operand::Reg(reg(10)), false));
        let dh = Reg {
            index: 2,
            high_byte: true,
        };
        let i = ok(&[0x30, 0x30], Mode::Bits64);
        assert_eq!(i.access, alu_access(Xor, 1, Operand::Reg(dh), true));
        let i = ok(&[0x66, 0x3b, 0x00], Mode::Bits64);
        assert_eq!(i.access, alu_access(Cmp, 2, Operand::Reg(RAX), false));
        // lock or dword [rax+0x10], 0x80000000; and qword [rax], -16
        // (83 /4 ib); cmp byte [rax], 0xff; or word [rax], 0x1234.
        let i = ok(&[0xf0, 0x81, 0x48, 0x10, 0, 0, 0, 0x80], Mode::Bits64);
        assert_eq!(i.len, 8);
        assert_eq!(
            i.access,
            alu_access(Or, 4, Operand::Imm(0xffff_ffff_8000_0000), true)
        );
        let i = ok(&[0x48, 0x83, 0x20, 0xf0], Mode::Bits64);
        assert_eq!(
            i.access,
            alu_access(And, 8, Operand::Imm(u64::MAX - 15), true)
        );
        let i = ok(&[0x80, 0x38, 0xff], Mode::Bits64);
        assert_eq!(i.access, alu_access(Cmp, 1, Operand::Imm(u64::MAX), true));
        let i = ok(&[0x82, 0x38, 0xff], Mode::Bits32);
        assert_eq!(i.access, alu_access(Cmp, 1, Operand::Imm(u64::MAX), true));
        assert!(decode(&[0x82, 0x38, 0xff], Mode::Bits64).is_err());
        let i = ok(&[0x66, 0x81, 0x08, 0x34, 0x12], Mode::Bits64);
        assert_eq!(
            (i.len, i.access),
            (5, alu_access(Or, 2, Operand::Imm(0x1234), true))
        );
        // test [rax], ecx; test [rax], bl; test dword [rax+0x300], 0x1000;
        // test byte [rax], 1.
        let i = ok(&[0x85, 0x08], Mode::Bits64);
        assert_eq!(i.access, alu_access(Test, 4, Operand::Reg(reg(1)), true));
        let i = ok(&[0x84, 0x18], Mode::Bits64);
        assert_eq!(i.access, alu_access(Test, 1, Operand::Reg(reg(3)), true));
        let i = ok(&[0xf7, 0x80, 0, 3, 0, 0, 0, 0x10, 0, 0], Mode::Bits64);
        assert_eq!(
            (i.len, i.access),
            (10, alu_access(Test, 4, Operand::Imm(0x1000), true))
        );
        let i = ok(&[0xf6, 0x00, 0x01], Mode::Bits32);
        assert_eq!(i.access, alu_access(Test, 1, Operand::Imm(1), true));
        let i = ok(&[0xf6, 0x08, 0x01], Mode::Bits32);
        assert_eq!(i.access, alu_access(Test, 1, Operand::Imm(1), true), "/1");
        // adc, sbb, not, neg; operands or immediates cut off.
        for bad in [
            &[0x11, 0x00][..],
            &[0x1b, 0x00],
            &[0x83, 0x10, 0x01],
            &[0xf7, 0x10],
            &[0x81, 0x00, 0, 0],
            &[0x83],
            &[0x83, 0xc0, 1],
            &[0x09],
            &[0x09, 0xc0],
            &[0x85],
            &[0x85, 0xc0],
            &[0xf7, 0xc0, 0, 0, 0, 0],
            &[0xf7, 0x00, 1],
            &[0xf7],
        ] {
            assert!(decode(bad, Mode::Bits64).is_err(), "{bad:x?}");
        }
        assert!(AluOp::Add.writes() && !AluOp::Cmp.writes() && !AluOp::Test.writes());
    }

    #[test]
    fn alu_flags() {
        use AluOp::*;
        const CF: u64 = 1;
        const PF: u64 = 1 << 2;
        const AF: u64 = 1 << 4;
        const ZF: u64 = 1 << 6;
        const SF: u64 = 1 << 7;
        const OF: u64 = 1 << 11;
        // 0xff + 1 in a byte: zero, carry, half carry, even parity.
        assert_eq!(alu(Add, 1, 0xff, 1), (0, CF | PF | AF | ZF));
        // 0x7fff + 1 in a word: signed overflow.
        assert_eq!(alu(Add, 2, 0x7fff, 1), (0x8000, PF | AF | SF | OF));
        // 0 - 1: borrow, all ones.
        assert_eq!(alu(Sub, 4, 0, 1), (0xffff_ffff, CF | PF | AF | SF));
        // i64::MIN - 1 overflows; cmp computes the same flags.
        let (_, f) = alu(Cmp, 8, 1 << 63, 1);
        assert_eq!(f, OF | PF | AF);
        assert_eq!(alu(Cmp, 4, 5, 5), (0, PF | ZF));
        // Logic: no CF, OF or AF.
        assert_eq!(
            alu(And, 4, 0xffff_fc01, 0xffff_fc00),
            (0xffff_fc00, PF | SF)
        );
        assert_eq!(alu(Or, 1, 0x01, 0x02), (0x03, PF));
        assert_eq!(alu(Xor, 2, 0x1234, 0x1234), (0, PF | ZF));
        assert_eq!(alu(Test, 4, 0x1000, 0x0fff), (0, PF | ZF));
        assert_eq!(alu(Or, 1, 0, 1), (1, 0));
        assert_eq!(STATUS_FLAGS, CF | PF | AF | ZF | SF | OF);
    }

    #[test]
    fn alu_effects() {
        use AluOp::*;
        let full = 0x1122_3344_5566_7788;
        // and edx, [mem]: the register gets the result, zero-extended.
        let e = alu_effect(And, 4, Operand::Reg(reg(2)), false, 0x0000_ff00, full);
        assert_eq!(e.memory, None);
        assert_eq!(e.register, Some((2, 0x7700)));
        assert_eq!(e.flags, 1 << 2);
        // or [mem], 0x100: the device register gets it.
        let e = alu_effect(Or, 4, Operand::Imm(0x100), true, 0x1ff, 0);
        assert_eq!((e.memory, e.register), (Some(0x1ff), None));
        // sub [mem], cl.
        let e = alu_effect(Sub, 1, Operand::Reg(reg(1)), true, 0x90, full);
        assert_eq!(e.memory, Some(0x08));
        // cmp and test write nothing.
        let e = alu_effect(Cmp, 4, Operand::Reg(RAX), false, 1, 1);
        assert_eq!(
            (e.memory, e.register, e.flags),
            (None, None, (1 << 2) | (1 << 6))
        );
        let e = alu_effect(Test, 4, Operand::Imm(0x1000), true, 0x1000, 0);
        assert_eq!((e.memory, e.register, e.flags), (None, None, 1 << 2));
        // Never decoded: an immediate as the destination.
        let e = alu_effect(Add, 4, Operand::Imm(1), false, 1, 0);
        assert_eq!((e.memory, e.register), (None, None));
    }

    #[test]
    fn register_values() {
        let full = 0x1122_3344_5566_7788;
        assert_eq!(reg_value(full, RAX, 1), 0x88);
        assert_eq!(reg_value(full, RAX, 2), 0x7788);
        assert_eq!(reg_value(full, RAX, 4), 0x5566_7788);
        assert_eq!(reg_value(full, RAX, 8), full);
        let ah = Reg {
            index: 0,
            high_byte: true,
        };
        assert_eq!(reg_value(full, ah, 1), 0x77);
    }

    #[test]
    fn loads() {
        let full = 0x1122_3344_5566_7788;
        assert_eq!(load(full, RAX, 0xaabb_ccdd, 4, 4, false), 0xaabb_ccdd);
        assert_eq!(load(full, RAX, 0xff, 1, 1, false), 0x1122_3344_5566_77ff);
        assert_eq!(load(full, RAX, 0xabcd, 2, 2, false), 0x1122_3344_5566_abcd);
        assert_eq!(load(full, RAX, u64::MAX, 8, 8, false), u64::MAX);
        let ah = Reg {
            index: 0,
            high_byte: true,
        };
        assert_eq!(load(full, ah, 0xee, 1, 1, false), 0x1122_3344_5566_ee88);
        // movzx / movsx.
        assert_eq!(load(full, RAX, 0x80, 1, 4, false), 0x80);
        assert_eq!(load(full, RAX, 0x80, 1, 4, true), 0xffff_ff80);
        assert_eq!(load(full, RAX, 0x8000, 2, 8, true), 0xffff_ffff_ffff_8000);
        assert_eq!(load(full, RAX, 0x80, 1, 2, true), 0x1122_3344_5566_ff80);
        assert_eq!(load(full, RAX, 0x7f, 1, 8, true), 0x7f);
    }
}
