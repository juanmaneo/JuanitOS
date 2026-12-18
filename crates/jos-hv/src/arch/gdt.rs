// SPDX-License-Identifier: BSD-3-Clause
//! The kernel's GDT: a 64-bit code segment, a data segment and a TSS.
//! The firmware's tables would do for running, but entering VMX needs a
//! task register that points at a real TSS (the host state is checked at
//! every VM entry), and the TSS gives the double-fault handler its own
//! stack.

use alloc::boxed::Box;
use core::arch::asm;

use crate::cpu::{self, DescriptorTablePointer};

pub const CODE: u16 = 0x08;
pub const DATA: u16 = 0x10;
pub const TSS: u16 = 0x18;

/// IST slot of the double-fault stack (1-based in the IDT entry).
pub const DOUBLE_FAULT_IST: u8 = 1;
const IST_STACK_BYTES: usize = 32 * 1024;

#[repr(C, packed)]
struct Tss {
    _reserved0: u32,
    rsp: [u64; 3],
    _reserved1: u64,
    ist: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    iomap_base: u16,
}

#[repr(C, align(16))]
struct Gdt {
    entries: [u64; 5],
}

/// What is loaded, kept for the VMCS/VMCB host fields.
#[derive(Debug, Clone, Copy)]
pub struct Loaded {
    pub gdt_base: u64,
    pub tss_base: u64,
}

/// A 64-bit code or data descriptor: base 0, limit 4G (ignored in long
/// mode but required by the VMX host-state checks), present, DPL 0.
const fn flat(code: bool) -> u64 {
    let typ: u64 = if code { 0xa } else { 0x2 };
    let long: u64 = if code { 1 << 53 } else { 0 };
    0x0000_ffff // limit 15:0
        | (0xf << 48) // limit 19:16
        | (typ << 40)
        | (1 << 44) // S: code/data
        | (1 << 47) // P
        | long
        | (1 << 55) // G
        | (if code { 0 } else { 1 << 54 }) // D/B for data
        | (1 << 40) // accessed
}

/// Build the tables, load them, reload every segment register and the
/// task register.
pub fn init() -> Loaded {
    let stack = Box::leak(Box::new([0u8; IST_STACK_BYTES]));
    let stack_top = stack.as_ptr() as u64 + IST_STACK_BYTES as u64;
    let tss = Box::leak(Box::new(Tss {
        _reserved0: 0,
        rsp: [stack_top; 3],
        _reserved1: 0,
        ist: [stack_top, 0, 0, 0, 0, 0, 0],
        _reserved2: 0,
        _reserved3: 0,
        iomap_base: core::mem::size_of::<Tss>() as u16,
    }));
    let tss_base = tss as *const Tss as u64;
    let tss_limit = (core::mem::size_of::<Tss>() - 1) as u64;
    // System descriptor, 64-bit available TSS (type 9), present.
    let tss_low = (tss_limit & 0xffff)
        | ((tss_base & 0xff_ffff) << 16)
        | (0x9 << 40)
        | (1 << 47)
        | (((tss_limit >> 16) & 0xf) << 48)
        | (((tss_base >> 24) & 0xff) << 56);
    let tss_high = tss_base >> 32;

    let gdt = Box::leak(Box::new(Gdt {
        entries: [0, flat(true), flat(false), tss_low, tss_high],
    }));
    let gdt_base = gdt as *const Gdt as u64;
    let ptr = DescriptorTablePointer {
        limit: (core::mem::size_of::<Gdt>() - 1) as u16,
        base: gdt_base,
    };
    // SAFETY: the tables are leaked (live forever) and describe flat
    // segments identical in effect to the firmware's; the far return
    // reloads CS and the moves reload the data segments before anything
    // else runs.
    unsafe {
        cpu::lgdt(&ptr);
        asm!(
            "push {code}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov ss, {data:x}",
            "mov fs, {data:x}",
            "mov gs, {data:x}",
            code = const CODE as u64,
            data = in(reg) DATA,
            tmp = out(reg) _,
        );
        cpu::ltr(TSS);
    }
    Loaded { gdt_base, tss_base }
}
