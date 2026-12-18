// SPDX-License-Identifier: BSD-3-Clause
//! The interrupt descriptor table. Exceptions (vectors 0..32) print the
//! register state and halt: a fault in the hypervisor is fatal, and the
//! dump is what debugging it starts from. The host timer's interrupt and
//! the kick between processors are only acknowledged: they exist to wake
//! the processor or end a guest's run (see [`super::timer`]). Other hardware interrupts are
//! acknowledged, counted and ignored. Interrupts only arrive where the
//! kernel lets them in: after a VM exit (see [`crate::vm`]) or in a timer
//! sleep. All processors share the table.
//!
//! Every vector has a 16-byte stub in `isr_stubs`: push an error code if
//! the CPU did not, then `call` the common entry, which saves the
//! registers and calls [`dispatch`]. The return address the call pushed
//! names the stub, hence the vector; no immediate is encoded per stub.

use alloc::boxed::Box;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use super::gdt;
use crate::cpu::{self, DescriptorTablePointer};
use crate::println;

/// Saved by the common stub, lowest address first.
#[repr(C)]
#[derive(Debug)]
pub struct Frame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    /// The return address into the stub (see [`Frame::vector`]).
    pub stub: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

global_asm!(
    // One stub per vector, 16 bytes each, so the IDT can be built from
    // the base address alone. Vectors 8, 10-14, 17, 21 and 29-30 come
    // with an error code; the others get a 0 pushed for a uniform frame.
    ".macro isr_stub has_err",
    "  .balign 16",
    "  .if \\has_err == 0",
    "    push 0",
    "  .endif",
    "  call isr_common",
    ".endm",
    // The label itself must be aligned: the IDT and `Frame::vector`
    // count from it in 16-byte steps.
    ".balign 16",
    ".globl isr_stubs",
    "isr_stubs:",
    ".set v, 0",
    ".rept 256",
    "  .if v == 8 || v == 10 || v == 11 || v == 12 || v == 13 || v == 14 || v == 17 || v == 21 || v == 29 || v == 30",
    "    isr_stub 1",
    "  .else",
    "    isr_stub 0",
    "  .endif",
    "  .set v, v + 1",
    ".endr",
    "isr_common:",
    "  push rax",
    "  push rcx",
    "  push rdx",
    "  push rbx",
    "  push rbp",
    "  push rsi",
    "  push rdi",
    "  push r8",
    "  push r9",
    "  push r10",
    "  push r11",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  mov rdi, rsp",
    "  cld",
    "  call {dispatch}",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop r11",
    "  pop r10",
    "  pop r9",
    "  pop r8",
    "  pop rdi",
    "  pop rsi",
    "  pop rbp",
    "  pop rbx",
    "  pop rdx",
    "  pop rcx",
    "  pop rax",
    "  add rsp, 16",
    "  iretq",
    dispatch = sym dispatch,
);

extern "sysv64" {
    fn isr_stubs();
}

#[repr(C, align(16))]
struct Idt {
    entries: [[u64; 2]; 256],
}

/// A present 64-bit interrupt gate in the kernel code segment.
fn gate(handler: u64, ist: u8) -> [u64; 2] {
    let low = (handler & 0xffff)
        | (u64::from(gdt::CODE) << 16)
        | (u64::from(ist & 7) << 32)
        | (0x8e << 40)
        | (((handler >> 16) & 0xffff) << 48);
    [low, handler >> 32]
}

/// Where [`init`] put the table, for [`load`].
static IDT_BASE: AtomicU64 = AtomicU64::new(0);

const IDT_LIMIT: u16 = (core::mem::size_of::<Idt>() - 1) as u16;

/// Build and load the table (on the boot processor).
pub fn init() {
    let base = isr_stubs as *const () as usize as u64;
    let idt = Box::leak(Box::new(Idt {
        entries: [[0; 2]; 256],
    }));
    for (vector, entry) in idt.entries.iter_mut().enumerate() {
        let ist = if vector == 8 {
            gdt::DOUBLE_FAULT_IST
        } else {
            0
        };
        *entry = gate(base + 16 * vector as u64, ist);
    }
    IDT_BASE.store(idt as *const Idt as u64, Ordering::Release);
    load();
}

/// Load the table [`init`] built (on every processor; they share it).
pub fn load() {
    let ptr = DescriptorTablePointer {
        limit: IDT_LIMIT,
        base: IDT_BASE.load(Ordering::Acquire),
    };
    // SAFETY: the table is leaked and every entry points at a stub.
    unsafe { cpu::lidt(&ptr) };
}

static EXCEPTION_NAMES: [&str; 32] = [
    "divide error",
    "debug",
    "NMI",
    "breakpoint",
    "overflow",
    "bound range",
    "invalid opcode",
    "device not available",
    "double fault",
    "coprocessor segment overrun",
    "invalid TSS",
    "segment not present",
    "stack fault",
    "general protection",
    "page fault",
    "reserved",
    "x87 floating point",
    "alignment check",
    "machine check",
    "SIMD floating point",
    "virtualization",
    "control protection",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "hypervisor injection",
    "VMM communication",
    "security",
    "reserved",
];

/// Stray hardware interrupts seen (they are acknowledged and ignored).
static STRAY_INTERRUPTS: AtomicU64 = AtomicU64::new(0);

pub fn stray_interrupts() -> u64 {
    STRAY_INTERRUPTS.load(Ordering::Relaxed)
}

impl Frame {
    /// The vector, from which stub the common entry was called from.
    pub fn vector(&self) -> u64 {
        let base = isr_stubs as *const () as usize as u64;
        self.stub.wrapping_sub(base) / 16
    }
}

extern "sysv64" fn dispatch(frame: &Frame) {
    let vector = frame.vector();
    if vector == u64::from(super::timer::VECTOR) || vector == u64::from(super::timer::KICK) {
        super::pic::lapic_eoi();
        return;
    }
    if vector == u64::from(super::timer::SPURIOUS) {
        return;
    }
    if vector >= 32 {
        STRAY_INTERRUPTS.fetch_add(1, Ordering::Relaxed);
        super::pic::end_of_interrupt(vector);
        return;
    }
    let name = EXCEPTION_NAMES.get(vector as usize).copied().unwrap_or("?");
    println!();
    println!("FATAL: {name} (#{vector}) error code {:#x}", frame.error);
    println!(
        "  rip={:#018x} cs={:#x} rflags={:#x}",
        frame.rip, frame.cs, frame.rflags
    );
    println!("  rsp={:#018x} ss={:#x}", frame.rsp, frame.ss);
    println!(
        "  rax={:#018x} rbx={:#018x} rcx={:#018x} rdx={:#018x}",
        frame.rax, frame.rbx, frame.rcx, frame.rdx
    );
    println!(
        "  rsi={:#018x} rdi={:#018x} rbp={:#018x}",
        frame.rsi, frame.rdi, frame.rbp
    );
    println!(
        "  r8 ={:#018x} r9 ={:#018x} r10={:#018x} r11={:#018x}",
        frame.r8, frame.r9, frame.r10, frame.r11
    );
    println!(
        "  r12={:#018x} r13={:#018x} r14={:#018x} r15={:#018x}",
        frame.r12, frame.r13, frame.r14, frame.r15
    );
    if vector == 14 {
        let cr2: u64;
        // SAFETY: reading CR2 has no side effects.
        unsafe {
            core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags))
        };
        println!("  cr2={:#018x}", cr2);
    }
    println!(
        "  cr0={:#x} cr3={:#x} cr4={:#x}",
        cpu::read_cr0(),
        cpu::read_cr3(),
        cpu::read_cr4()
    );
    println!("The hypervisor has stopped.");
    cpu::halt_forever();
}
