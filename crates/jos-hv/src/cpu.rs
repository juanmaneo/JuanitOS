// SPDX-License-Identifier: BSD-3-Clause
//! The processor: CPUID, model-specific and control registers, I/O
//! ports, descriptor-table registers. Thin wrappers around single
//! instructions; the callers own the invariants.

use alloc::string::String;
use core::arch::asm;
use core::arch::x86_64::{__cpuid_count, CpuidResult};

use jos_hv::cpuid::Regs;
use jos_hv::Vendor;

pub fn cpuid(leaf: u32, subleaf: u32) -> Regs {
    // SAFETY: CPUID exists on every x86_64 CPU and has no side effects.
    let CpuidResult { eax, ebx, ecx, edx } = __cpuid_count(leaf, subleaf);
    Regs { eax, ebx, ecx, edx }
}

pub fn vendor() -> Vendor {
    let r = cpuid(0, 0);
    Vendor::from_cpuid(r.ebx, r.edx, r.ecx)
}

/// The processor brand string (extended leaves 2..=4), trimmed.
pub fn brand_string() -> String {
    if cpuid(0x8000_0000, 0).eax < 0x8000_0004 {
        return String::from("unknown processor");
    }
    let mut bytes = alloc::vec::Vec::with_capacity(48);
    for leaf in 0x8000_0002..=0x8000_0004 {
        let r = cpuid(leaf, 0);
        for w in [r.eax, r.ebx, r.ecx, r.edx] {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
    }
    let text: String = bytes
        .iter()
        .take_while(|b| **b != 0)
        .map(|b| char::from(*b))
        .collect();
    text.split_whitespace()
        .collect::<alloc::vec::Vec<_>>()
        .join(" ")
}

/// Physical address bits the CPU implements (leaf 0x80000008), 36 if
/// the leaf is missing.
pub fn physical_address_bits() -> u32 {
    if cpuid(0x8000_0000, 0).eax >= 0x8000_0008 {
        cpuid(0x8000_0008, 0).eax & 0xff
    } else {
        36
    }
}

/// # Safety
/// `msr` must exist on this CPU, else #GP.
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    (u64::from(hi) << 32) | u64::from(lo)
}

/// # Safety
/// `msr` must exist and the value be legal for it, else #GP.
pub unsafe fn wrmsr(msr: u32, value: u64) {
    let lo = value as u32;
    let hi = (value >> 32) as u32;
    asm!("wrmsr", in("ecx") msr, in("eax") lo, in("edx") hi, options(nomem, nostack, preserves_flags));
}

/// # Safety
/// CR4.OSXSAVE must be set and `value` an XCR0 the CPU accepts
/// ([`jos_hv::msr::xcr0_valid`]), else #GP.
pub unsafe fn xsetbv(xcr: u32, value: u64) {
    let lo = value as u32;
    let hi = (value >> 32) as u32;
    asm!("xsetbv", in("ecx") xcr, in("eax") lo, in("edx") hi, options(nomem, nostack, preserves_flags));
}

pub fn read_cr0() -> u64 {
    let v: u64;
    // SAFETY: reading a control register has no side effects.
    unsafe { asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// CR2, the last page-fault address. VMX does not switch it: while a
/// guest runs it is the guest's.
pub fn read_cr2() -> u64 {
    let v: u64;
    // SAFETY: as above.
    unsafe { asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub fn write_cr2(v: u64) {
    // SAFETY: CR2 controls nothing; it is only what a page-fault handler
    // reads, and this kernel takes no page faults.
    unsafe { asm!("mov cr2, {}", in(reg) v, options(nomem, nostack, preserves_flags)) };
}

pub fn read_cr3() -> u64 {
    let v: u64;
    // SAFETY: as above.
    unsafe { asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub fn read_cr4() -> u64 {
    let v: u64;
    // SAFETY: as above.
    unsafe { asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// # Safety
/// The caller keeps the machine consistent with the new value.
pub unsafe fn write_cr0(v: u64) {
    asm!("mov cr0, {}", in(reg) v, options(nostack, preserves_flags));
}

/// # Safety
/// `v` must point at page tables that map the running code and stack.
pub unsafe fn write_cr3(v: u64) {
    asm!("mov cr3, {}", in(reg) v, options(nostack, preserves_flags));
}

/// # Safety
/// The caller keeps the machine consistent with the new value.
pub unsafe fn write_cr4(v: u64) {
    asm!("mov cr4, {}", in(reg) v, options(nostack, preserves_flags));
}

pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: rdtsc has no side effects.
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    };
    (u64::from(hi) << 32) | u64::from(lo)
}

/// # Safety
/// Port I/O talks to hardware; the caller knows what listens on `port`.
pub unsafe fn outb(port: u16, v: u8) {
    asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack, preserves_flags));
}

/// # Safety
/// As [`outb`].
pub unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack, preserves_flags));
    v
}

pub fn disable_interrupts() {
    // SAFETY: cli only clears IF; the kernel never relies on interrupts.
    unsafe { asm!("cli", options(nomem, nostack)) };
}

/// Halt forever (interrupts stay disabled, so nothing wakes the CPU).
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: hlt pauses the CPU; with IF clear it never resumes.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

/// Spin for about `cycles` TSC ticks.
pub fn spin_cycles(cycles: u64) {
    let start = rdtsc();
    while rdtsc().wrapping_sub(start) < cycles {
        core::hint::spin_loop();
    }
}

/// A descriptor-table register (GDTR/IDTR) image.
#[repr(C, packed)]
pub struct DescriptorTablePointer {
    pub limit: u16,
    pub base: u64,
}

/// # Safety
/// `gdt` must describe a valid GDT that stays alive; the caller reloads
/// the segment registers afterwards.
pub unsafe fn lgdt(gdt: &DescriptorTablePointer) {
    asm!("lgdt [{}]", in(reg) gdt, options(readonly, nostack, preserves_flags));
}

/// # Safety
/// `idt` must describe a valid IDT that stays alive.
pub unsafe fn lidt(idt: &DescriptorTablePointer) {
    asm!("lidt [{}]", in(reg) idt, options(readonly, nostack, preserves_flags));
}

/// # Safety
/// `selector` must index an available TSS descriptor in the current GDT.
pub unsafe fn ltr(selector: u16) {
    asm!("ltr {0:x}", in(reg) selector, options(nomem, nostack, preserves_flags));
}

pub fn sidt() -> DescriptorTablePointer {
    let mut p = DescriptorTablePointer { limit: 0, base: 0 };
    // SAFETY: sidt writes ten bytes to the pointed-at structure.
    unsafe { asm!("sidt [{}]", in(reg) &mut p, options(nostack, preserves_flags)) };
    p
}
