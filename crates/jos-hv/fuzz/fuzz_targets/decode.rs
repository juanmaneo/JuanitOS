// SPDX-License-Identifier: BSD-3-Clause
//! The MMIO instruction decoder on arbitrary bytes, in all three code
//! sizes, checked against iced-x86: every instruction it accepts must be
//! the one the reference decodes (length, operands, sizes, immediate),
//! and every load, store or arithmetic on memory it claims to cover must
//! be accepted. The register arithmetic of the emulated access runs on
//! what it decoded, and the flags of emulated arithmetic are checked
//! against Rust's own overflowing operations.
//! Also: the exit qualifications of I/O and control-register exits.

#![no_main]

use arbitrary::Arbitrary;
use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind, Register};
use jos_hv::decode::{self, CrAccess, CrAccessKind, IoAccess};
use jos_hv::mmio::{self, Access, AluOp, Mode, Operand, Reg};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    mode: u8,
    /// The destination or source register's value.
    full: u64,
    /// What the device returns.
    value: u64,
    qualification: u64,
    bytes: Vec<u8>,
}

fuzz_target!(|input: Input| {
    exits(input.qualification);
    let (mode, bitness) = match input.mode % 3 {
        0 => (Mode::Bits16, 16),
        1 => (Mode::Bits32, 32),
        _ => (Mode::Bits64, 64),
    };
    let reference = reference(&input.bytes, bitness);
    match mmio::decode(&input.bytes, mode) {
        Ok(insn) => {
            check(&input, mode, insn);
            if let Some(r) = &reference {
                compare(insn, r);
            }
        }
        Err(e) => assert!(
            !reference.as_ref().is_some_and(covered),
            "{e}: the reference decodes {:?}",
            reference.map(|r| r.code())
        ),
    }
});

fn exits(q: u64) {
    let io = IoAccess::from_vmx(q);
    assert_eq!(io.port, (q >> 16) as u16);
    assert!((1..=8).contains(&io.size));
    assert!(matches!(io.mask(), 0xff | 0xffff | 0xffff_ffff));
    let io = IoAccess::from_svm(q);
    assert!(matches!(io.size, 1 | 2 | 4));
    let cr = CrAccess::from_vmx(q);
    assert!(cr.cr < 16 && cr.reg < 16);
    if let CrAccessKind::Lmsw(v) = cr.kind {
        assert_eq!(v, (q >> 16) as u16);
    }
    assert!(!decode::vmx_exit_name(q as u16).is_empty());
    assert!(!decode::svm_exit_name(q).is_empty());
}

fn mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

/// What holds for any instruction the decoder accepts, and for the
/// emulation of its access.
fn check(input: &Input, mode: Mode, insn: mmio::Instruction) {
    let len = usize::from(insn.len);
    assert!((1..=mmio::MAX_LEN).contains(&len), "length {len}");
    // Self-delimiting: the bytes after it change nothing.
    let own = input.bytes.get(..len);
    assert!(own.is_some(), "length {len} past the bytes");
    assert_eq!(mmio::decode(own.unwrap_or_default(), mode), Ok(insn));
    let valid_reg = |r: Reg, size: u8| {
        assert!(r.index < 16);
        assert!(
            !r.high_byte || (r.index < 4 && size == 1),
            "{r:?} of size {size}"
        );
    };
    let full = input.full;
    match insn.access {
        Access::Read {
            dst,
            size,
            dst_size,
            sign,
        } => {
            assert!(matches!(size, 1 | 2 | 4 | 8) && matches!(dst_size, 1 | 2 | 4 | 8));
            assert!(size <= dst_size);
            valid_reg(dst, dst_size);
            let new = mmio::load(full, dst, input.value, size, dst_size, sign);
            let loaded = if dst.high_byte {
                assert_eq!(new & !0xff00, full & !0xff00, "only AH..BH change");
                (new >> 8) & 0xff
            } else {
                match dst_size {
                    // 32-bit results clear the upper half.
                    4 => assert_eq!(new >> 32, 0),
                    8 => {}
                    _ => assert_eq!(new & !mask(dst_size), full & !mask(dst_size)),
                }
                new & mask(dst_size)
            };
            let value = input.value & mask(size);
            let sign_bit = value >> (8 * u32::from(size) - 1) & 1 == 1;
            let fill = if sign && sign_bit { !mask(size) } else { 0 };
            assert_eq!(loaded, (value | fill) & mask(dst_size));
        }
        Access::WriteReg { src, size } => {
            assert!(matches!(size, 1 | 2 | 4 | 8));
            valid_reg(src, size);
            let v = mmio::reg_value(full, src, size);
            if src.high_byte {
                assert_eq!(v, (full >> 8) & 0xff);
            } else {
                assert_eq!(v, full & mask(size));
            }
        }
        Access::WriteImm { value, size } => {
            assert!(matches!(size, 1 | 2 | 4 | 8));
            assert!(size == 8 || value <= mask(size));
        }
        Access::Alu {
            op,
            size,
            other,
            to_memory,
        } => {
            assert!(matches!(size, 1 | 2 | 4 | 8));
            match other {
                Operand::Reg(r) => valid_reg(r, size),
                Operand::Imm(_) => assert!(to_memory, "an immediate destination"),
            }
            let e = mmio::alu_effect(op, size, other, to_memory, input.value, full);
            let b = match other {
                Operand::Reg(r) => mmio::reg_value(full, r, size),
                Operand::Imm(v) => v,
            };
            let (x, y) = if to_memory {
                (input.value, b)
            } else {
                (b, input.value)
            };
            let (result, flags) = reference_alu(op, size, x, y);
            assert_eq!(e.flags, flags, "{op:?} {size} {x:#x} {y:#x}");
            assert_eq!(e.flags & !mmio::STATUS_FLAGS, 0);
            match (op.writes(), to_memory, other) {
                (false, _, _) => assert_eq!((e.memory, e.register), (None, None)),
                (true, true, _) => assert_eq!((e.memory, e.register), (Some(result), None)),
                (true, false, Operand::Reg(r)) => {
                    assert_eq!(e.memory, None);
                    let new = mmio::load(full, r, result, size, size, false);
                    assert_eq!(e.register, Some((r.index, new)));
                    assert_eq!(mmio::reg_value(new, r, size), result);
                }
                (true, false, Operand::Imm(_)) => {}
            }
        }
    }
}

/// `x op y` on `size` bytes and its status flags, from Rust's
/// overflowing arithmetic at that width.
fn reference_alu(op: AluOp, size: u8, x: u64, y: u64) -> (u64, u64) {
    let bits = 8 * u32::from(size);
    let (x, y) = (x & mask(size), y & mask(size));
    // Signed values of the width, for the overflow flag.
    let signed = |v: u64| ((v << (64 - bits)) as i64) >> (64 - bits);
    let in_range = |v: i128| v >= -(1i128 << (bits - 1)) && v < (1i128 << (bits - 1));
    let (result, cf, of, af) = match op {
        AluOp::Add => {
            let wide = u128::from(x) + u128::from(y);
            let sum = i128::from(signed(x)) + i128::from(signed(y));
            (
                wide as u64 & mask(size),
                wide >> bits != 0,
                !in_range(sum),
                (x & 0xf) + (y & 0xf) > 0xf,
            )
        }
        AluOp::Sub | AluOp::Cmp => {
            let diff = i128::from(signed(x)) - i128::from(signed(y));
            (
                x.wrapping_sub(y) & mask(size),
                x < y,
                !in_range(diff),
                (x & 0xf) < (y & 0xf),
            )
        }
        AluOp::Or => (x | y, false, false, false),
        AluOp::And | AluOp::Test => (x & y, false, false, false),
        AluOp::Xor => (x ^ y, false, false, false),
    };
    let pf = (result & 0xff).count_ones() % 2 == 0;
    let zf = result == 0;
    let sf = signed(result) < 0;
    let flags = [(cf, 0), (pf, 2), (af, 4), (zf, 6), (sf, 7), (of, 11)]
        .iter()
        .fold(0, |f, &(set, bit)| f | (u64::from(set) << bit));
    (result, flags)
}

/// The reference decoding, if the bytes are a valid instruction.
fn reference(bytes: &[u8], bitness: u32) -> Option<Instruction> {
    let bytes = bytes.get(..mmio::MAX_LEN).unwrap_or(bytes);
    let insn = Decoder::new(bitness, bytes, DecoderOptions::NONE).decode();
    (!insn.is_invalid()).then_some(insn)
}

fn is_gpr(r: Register) -> bool {
    r.is_gpr8() || r.is_gpr16() || r.is_gpr32() || r.is_gpr64()
}

/// The arithmetic the decoder emulates on memory, by mnemonic.
fn alu_op(m: Mnemonic) -> Option<AluOp> {
    Some(match m {
        Mnemonic::Add => AluOp::Add,
        Mnemonic::Or => AluOp::Or,
        Mnemonic::And => AluOp::And,
        Mnemonic::Sub => AluOp::Sub,
        Mnemonic::Xor => AluOp::Xor,
        Mnemonic::Cmp => AluOp::Cmp,
        Mnemonic::Test => AluOp::Test,
        _ => return None,
    })
}

/// A move or arithmetic between a general-purpose register (or an
/// immediate) and memory: what the decoder promises to cover.
fn covered(r: &Instruction) -> bool {
    let mov = matches!(
        r.mnemonic(),
        Mnemonic::Mov | Mnemonic::Movzx | Mnemonic::Movsx
    );
    (mov || alu_op(r.mnemonic()).is_some())
        && r.op_count() == 2
        && match (r.op0_kind(), r.op1_kind()) {
            (OpKind::Memory, OpKind::Register) => is_gpr(r.op1_register()),
            (OpKind::Register, OpKind::Memory) => is_gpr(r.op0_register()),
            (OpKind::Memory, k) => is_immediate(k),
            _ => false,
        }
}

fn is_immediate(k: OpKind) -> bool {
    matches!(
        k,
        OpKind::Immediate8
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate32to64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
    )
}

/// The decoder's view of a register: number (rax = 0) and whether it is
/// AH, CH, DH or BH.
fn gpr(r: Register) -> Reg {
    Reg {
        index: r.full_register().number() as u8,
        high_byte: matches!(r, Register::AH | Register::CH | Register::DH | Register::BH),
    }
}

fn compare(insn: mmio::Instruction, r: &Instruction) {
    let code = r.code();
    assert_eq!(usize::from(insn.len), r.len(), "{code:?}");
    let mem_size = r.memory_size().size();
    match insn.access {
        Access::Read {
            dst,
            size,
            dst_size,
            sign,
        } => {
            assert_eq!(r.op0_kind(), OpKind::Register, "{code:?}");
            assert_eq!(r.op1_kind(), OpKind::Memory, "{code:?}");
            assert_eq!(usize::from(size), mem_size, "{code:?}");
            assert_eq!(usize::from(dst_size), r.op0_register().size(), "{code:?}");
            assert_eq!(dst, gpr(r.op0_register()), "{code:?}");
            assert_eq!(sign, r.mnemonic() == Mnemonic::Movsx, "{code:?}");
        }
        Access::WriteReg { src, size } => {
            assert_eq!(r.mnemonic(), Mnemonic::Mov, "{code:?}");
            assert_eq!(r.op0_kind(), OpKind::Memory, "{code:?}");
            assert_eq!(r.op1_kind(), OpKind::Register, "{code:?}");
            assert_eq!(usize::from(size), mem_size, "{code:?}");
            assert_eq!(usize::from(size), r.op1_register().size(), "{code:?}");
            assert_eq!(src, gpr(r.op1_register()), "{code:?}");
        }
        Access::WriteImm { value, size } => {
            assert_eq!(r.mnemonic(), Mnemonic::Mov, "{code:?}");
            assert_eq!(r.op0_kind(), OpKind::Memory, "{code:?}");
            assert!(is_immediate(r.op1_kind()), "{code:?}");
            assert_eq!(usize::from(size), mem_size, "{code:?}");
            assert_eq!(value, r.immediate(1), "{code:?}");
        }
        Access::Alu {
            op,
            size,
            other,
            to_memory,
        } => {
            assert_eq!(Some(op), alu_op(r.mnemonic()), "{code:?}");
            assert_eq!(usize::from(size), mem_size, "{code:?}");
            let (mem, reg) = if to_memory { (0, 1) } else { (1, 0) };
            assert_eq!(r.op_kind(mem), OpKind::Memory, "{code:?}");
            match other {
                Operand::Reg(o) => {
                    assert_eq!(r.op_kind(reg), OpKind::Register, "{code:?}");
                    assert_eq!(usize::from(size), r.op_register(reg).size(), "{code:?}");
                    assert_eq!(o, gpr(r.op_register(reg)), "{code:?}");
                }
                Operand::Imm(v) => {
                    assert!(is_immediate(r.op1_kind()), "{code:?}");
                    assert_eq!(v & mask(size), r.immediate(1) & mask(size), "{code:?}");
                }
            }
        }
    }
}
