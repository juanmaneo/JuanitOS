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
//! code. Anything else is reported, not guessed at.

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
            let value = if size == 8 {
                raw as u32 as i32 as i64 as u64
            } else {
                raw
            };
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
        assert!(decode(&[0x01, 0x00], Mode::Bits64).is_err(), "add");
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
