// SPDX-License-Identifier: BSD-3-Clause
//! The built-in guest: a 16-bit real-mode program, loaded at 0x7C00 like
//! a boot sector, that talks to its serial port, asks CPUID who runs it,
//! and halts. It is assembled into the kernel image by the compiler's
//! assembler, so the bytes are never hand-encoded.
//!
//! A file `\EFI\JUANITOS\GUEST.BIN` on the boot volume replaces it: any
//! flat binary for 0000:7C00 (`nasm -f bin -o GUEST.BIN guest.asm` with
//! `org 0x7c00`) runs the same way.

use core::arch::global_asm;

global_asm!(
    // `mov si, imm16` with the run-time (0000:7C00) address of a label.
    // The assembler refuses a symbol difference as an instruction
    // immediate but takes it in a data directive, so the opcode (BE iw)
    // is spelled out.
    ".macro jos_hv_guest_si label",
    "  .byte 0xbe",
    "  .word 0x7c00 + (\\label - jos_hv_guest_start)",
    ".endm",
    ".globl jos_hv_guest_start",
    ".globl jos_hv_guest_end",
    ".balign 16",
    "jos_hv_guest_start:",
    ".code16",
    "  cli",
    "  xor ax, ax",
    "  mov ds, ax",
    "  mov es, ax",
    "  mov ss, ax",
    "  mov sp, 0x7c00",
    "  mov dx, 0x3f8",
    "  jos_hv_guest_si .Ljos_hv_guest_hello",
    "  call 9f",
    // Who runs us? The hypervisor leaf's signature, printed as text.
    "  mov eax, 0x40000000",
    "  cpuid",
    "  push edx",
    "  push ecx",
    "  push ebx",
    "  mov dx, 0x3f8",
    "  mov si, sp",
    "  mov cx, 12",
    "2:",
    "  lodsb",
    "  out dx, al",
    "  loop 2b",
    "  add sp, 12",
    "  mov al, 10",
    "  out dx, al",
    // The hypervisor-present bit of leaf 1.
    "  mov eax, 1",
    "  cpuid",
    "  mov dx, 0x3f8",
    "  test ecx, 0x80000000",
    "  jos_hv_guest_si .Ljos_hv_guest_hv_yes",
    "  jnz 5f",
    "  jos_hv_guest_si .Ljos_hv_guest_hv_no",
    "5:",
    "  call 9f",
    // A port read (the line status register) and a model-specific
    // register, to exercise both exits.
    "  mov dx, 0x3fd",
    "  in al, dx",
    "  mov ecx, 0x1b",
    "  rdmsr",
    "  mov dx, 0x3f8",
    "  jos_hv_guest_si .Ljos_hv_guest_done",
    "  call 9f",
    "  hlt",
    // Print the NUL-terminated string at ds:si to port dx.
    "9:",
    "  lodsb",
    "  test al, al",
    "  jz 8f",
    "  out dx, al",
    "  jmp 9b",
    "8:",
    "  ret",
    ".Ljos_hv_guest_hello: .asciz \"Hello from a real-mode guest on \"",
    ".Ljos_hv_guest_hv_yes: .asciz \"CPUID says a hypervisor is present\\n\"",
    ".Ljos_hv_guest_hv_no: .asciz \"CPUID does not show a hypervisor\\n\"",
    ".Ljos_hv_guest_done: .asciz \"Port and MSR reads done, halting\\n\"",
    "jos_hv_guest_end:",
    ".code64",
    ".purgem jos_hv_guest_si",
);

extern "C" {
    static jos_hv_guest_start: u8;
    static jos_hv_guest_end: u8;
}

/// The built-in guest image.
pub fn builtin() -> &'static [u8] {
    // SAFETY: both symbols are defined above in the kernel image; the
    // bytes between them are the assembled program.
    unsafe {
        let start = core::ptr::addr_of!(jos_hv_guest_start);
        let end = core::ptr::addr_of!(jos_hv_guest_end);
        let len = end as usize - start as usize;
        core::slice::from_raw_parts(start, len)
    }
}
