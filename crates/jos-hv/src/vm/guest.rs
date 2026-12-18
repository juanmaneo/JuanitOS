// SPDX-License-Identifier: BSD-3-Clause
//! The built-in guest, loaded at 0x7C00 like a boot sector. It walks the
//! path every PC operating system takes from the reset state:
//!
//! 1. **real mode**: talks to its serial port, asks CPUID who runs it,
//!    reads a port and an MSR;
//! 2. **protected mode**: loads a GDT, sets CR0.PE and jumps to 32-bit
//!    code;
//! 3. **long mode**: builds page tables identity-mapping 16 MiB, sets
//!    CR4.PAE, CR3, EFER.LME and CR0.PG, jumps to 64-bit code, checks
//!    EFER.LMA, and halts.
//!
//! Each stage prints a line, so the log shows how far it got. It is
//! assembled into the kernel image by the compiler's assembler, so the
//! bytes are never hand-encoded, except where the assembler refuses a
//! label difference as an instruction operand: then the opcode is
//! spelled out and the operand given as data.
//!
//! A file `\EFI\JUANITOS\GUEST.BIN` on the boot volume replaces it: any
//! flat binary for 0000:7C00 (`nasm -f bin -o GUEST.BIN guest.asm` with
//! `org 0x7c00`) runs the same way.

use core::arch::global_asm;

global_asm!(
    // `mov si, imm16` (16-bit code) with the run-time (0000:7C00)
    // address of a label: BE iw.
    ".macro jos_hv_guest_si label",
    "  .byte 0xbe",
    "  .word 0x7c00 + (\\label - jos_hv_guest_start)",
    ".endm",
    // `mov esi, imm32` (32- and 64-bit code alike): BE id.
    ".macro jos_hv_guest_esi label",
    "  .byte 0xbe",
    "  .long 0x7c00 + (\\label - jos_hv_guest_start)",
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
    "  jos_hv_guest_si .Ljos_hv_guest_real_done",
    "  call 9f",
    // Protected mode: `lgdt [gdt_ptr]` (0F 01 /2 with a disp16), PE,
    // then `jmp dword 0x08:pm32` (66 EA id iw).
    "  .byte 0x0f, 0x01, 0x16",
    "  .word 0x7c00 + (.Ljos_hv_guest_gdt_ptr - jos_hv_guest_start)",
    "  mov eax, cr0",
    "  or al, 1",
    "  mov cr0, eax",
    "  .byte 0x66, 0xea",
    "  .long 0x7c00 + (.Ljos_hv_guest_pm32 - jos_hv_guest_start)",
    "  .word 0x08",
    // Print the NUL-terminated string at ds:si (esi, rsi) to port dx.
    // The bytes are the same in all three modes; `call` pushes, and
    // `ret` pops, the mode's address size.
    "9:",
    "  lodsb",
    "  test al, al",
    "  jz 8f",
    "  out dx, al",
    "  jmp 9b",
    "8:",
    "  ret",
    ".code32",
    ".Ljos_hv_guest_pm32:",
    "  mov ax, 0x10",
    "  mov ds, ax",
    "  mov es, ax",
    "  mov ss, ax",
    "  mov esp, 0x7c00",
    "  mov dx, 0x3f8",
    "  jos_hv_guest_esi .Ljos_hv_guest_pm_hello",
    "  call 9b",
    // Page tables: PML4 at 0x1000 -> PDPT at 0x2000 -> PD at 0x3000,
    // whose first 8 entries map 16 MiB in 2 MiB pages.
    "  mov edi, 0x1000",
    "  xor eax, eax",
    "  mov ecx, 0xc00",
    "  rep stosd",
    "  mov dword ptr [0x1000], 0x2003",
    "  mov dword ptr [0x2000], 0x3003",
    "  mov edi, 0x3000",
    "  mov eax, 0x83",
    "  mov ecx, 8",
    "3:",
    "  mov [edi], eax",
    "  add eax, 0x200000",
    "  add edi, 8",
    "  loop 3b",
    "  mov eax, cr4",
    "  or eax, 0x20",
    "  mov cr4, eax",
    "  mov eax, 0x1000",
    "  mov cr3, eax",
    "  mov ecx, 0xc0000080",
    "  rdmsr",
    "  or eax, 0x100",
    "  wrmsr",
    "  mov eax, cr0",
    "  or eax, 0x80000000",
    "  mov cr0, eax",
    // `jmp 0x18:lm64` (EA id iw).
    "  .byte 0xea",
    "  .long 0x7c00 + (.Ljos_hv_guest_lm64 - jos_hv_guest_start)",
    "  .word 0x18",
    ".code64",
    ".Ljos_hv_guest_lm64:",
    "  mov ax, 0x10",
    "  mov ds, ax",
    "  mov es, ax",
    "  mov ss, ax",
    "  mov ecx, 0xc0000080",
    "  rdmsr",
    "  mov dx, 0x3f8",
    "  test eax, 0x400",
    "  jos_hv_guest_esi .Ljos_hv_guest_lm_yes",
    "  jnz 6f",
    "  jos_hv_guest_esi .Ljos_hv_guest_lm_no",
    "6:",
    "  call 9b",
    "  cli",
    "  hlt",
    ".balign 8",
    // Null, 32-bit code, data, 64-bit code.
    ".Ljos_hv_guest_gdt:",
    "  .quad 0",
    "  .quad 0x00cf9a000000ffff",
    "  .quad 0x00cf92000000ffff",
    "  .quad 0x00af9a000000ffff",
    ".Ljos_hv_guest_gdt_ptr:",
    "  .word 31",
    "  .long 0x7c00 + (.Ljos_hv_guest_gdt - jos_hv_guest_start)",
    ".Ljos_hv_guest_hello: .asciz \"Hello from a real-mode guest on \"",
    ".Ljos_hv_guest_hv_yes: .asciz \"CPUID says a hypervisor is present\\n\"",
    ".Ljos_hv_guest_hv_no: .asciz \"CPUID does not show a hypervisor\\n\"",
    ".Ljos_hv_guest_real_done: .asciz \"Port and MSR reads done, entering protected mode\\n\"",
    ".Ljos_hv_guest_pm_hello: .asciz \"Protected mode: 32-bit code, building page tables\\n\"",
    ".Ljos_hv_guest_lm_yes: .asciz \"Long mode: 64-bit code, EFER.LMA set, halting\\n\"",
    ".Ljos_hv_guest_lm_no: .asciz \"Paging on, but EFER.LMA is clear: no long mode\\n\"",
    "jos_hv_guest_end:",
    ".purgem jos_hv_guest_si",
    ".purgem jos_hv_guest_esi",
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
