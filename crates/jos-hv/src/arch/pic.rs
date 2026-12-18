// SPDX-License-Identifier: BSD-3-Clause
//! The interrupt controllers. The two legacy PICs are fully masked and
//! every local-vector-table entry of the local APIC is masked; the only
//! interrupt the kernel arms is its own timer ([`super::timer`]).
//! Whatever else arrives (an I/O APIC redirection the firmware left
//! armed) is acknowledged by [`end_of_interrupt`] and counted.
//!
//! The local APIC's mode (xAPIC registers in memory, or x2APIC MSRs) is
//! read once by [`silence`] and kept, since every end of interrupt needs
//! it. The other processors must be in the same mode ([`silence_ap`]);
//! the boot processor wakes them with [`send_ipi`].

use core::sync::atomic::{AtomicU64, Ordering};

use crate::cpu::{self, outb};

const PIC1_CMD: u16 = 0x20;
const PIC1_DATA: u16 = 0x21;
const PIC2_CMD: u16 = 0xa0;
const PIC2_DATA: u16 = 0xa1;

const IA32_APIC_BASE: u32 = 0x1b;
const APIC_BASE_X2APIC: u64 = 1 << 10;
const APIC_BASE_ENABLE: u64 = 1 << 11;

/// Local APIC registers (MMIO offsets; x2APIC MSR = 0x800 + offset / 16).
const LAPIC_ID: u32 = 0x20;
const LAPIC_EOI: u32 = 0xb0;
const LAPIC_ICR_LOW: u32 = 0x300;
const LAPIC_ICR_HIGH: u32 = 0x310;
const X2APIC_ICR: u32 = 0x830;
const ICR_PENDING: u32 = 1 << 12;
const LAPIC_LVTS: [u32; 7] = [0x2f0, 0x320, 0x330, 0x340, 0x350, 0x360, 0x370];
pub const LVT_MASKED: u32 = 1 << 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apic {
    None,
    Mmio(u64),
    X2,
}

/// The mode [`silence`] found: 0 = none, 1 = x2APIC, else the xAPIC's
/// page address.
static MODE: AtomicU64 = AtomicU64::new(0);

fn detect() -> Apic {
    if cpu::cpuid(1, 0).edx & (1 << 9) == 0 {
        return Apic::None;
    }
    // SAFETY: the APIC base MSR exists on every CPU with an APIC.
    let base = unsafe { cpu::rdmsr(IA32_APIC_BASE) };
    if base & APIC_BASE_ENABLE == 0 {
        Apic::None
    } else if base & APIC_BASE_X2APIC != 0 {
        Apic::X2
    } else {
        Apic::Mmio(base & 0x000f_ffff_ffff_f000)
    }
}

/// The local APIC as [`silence`] found it.
pub fn apic() -> Apic {
    match MODE.load(Ordering::Relaxed) {
        0 => Apic::None,
        1 => Apic::X2,
        base => Apic::Mmio(base),
    }
}

pub fn lapic_read(reg: u32) -> u32 {
    match apic() {
        Apic::None => 0,
        // SAFETY: the LAPIC MMIO page is identity-mapped and `reg` is a
        // documented register offset.
        Apic::Mmio(base) => unsafe {
            core::ptr::read_volatile((base + u64::from(reg)) as *const u32)
        },
        // SAFETY: x2APIC mode is on, so the MSR exists.
        Apic::X2 => unsafe { cpu::rdmsr(0x800 + reg / 16) as u32 },
    }
}

pub fn lapic_write(reg: u32, value: u32) {
    match apic() {
        Apic::None => {}
        // SAFETY: as in `lapic_read`.
        Apic::Mmio(base) => unsafe {
            core::ptr::write_volatile((base + u64::from(reg)) as *mut u32, value)
        },
        // SAFETY: as in `lapic_read`.
        Apic::X2 => unsafe { cpu::wrmsr(0x800 + reg / 16, u64::from(value)) },
    }
}

/// This processor's local APIC ID (0 before [`silence`] or without an
/// APIC).
pub fn apic_id() -> u32 {
    match apic() {
        Apic::None => 0,
        Apic::Mmio(_) => lapic_read(LAPIC_ID) >> 24,
        Apic::X2 => lapic_read(LAPIC_ID),
    }
}

fn mask_lvts() {
    for reg in LAPIC_LVTS {
        lapic_write(reg, lapic_read(reg) | LVT_MASKED);
    }
}

/// Mask everything. Returns a description for the log.
pub fn silence() -> &'static str {
    // SAFETY: the PIC data ports take the interrupt mask.
    unsafe {
        outb(PIC1_DATA, 0xff);
        outb(PIC2_DATA, 0xff);
    }
    let found = detect();
    MODE.store(
        match found {
            Apic::None => 0,
            Apic::X2 => 1,
            Apic::Mmio(base) => base,
        },
        Ordering::Relaxed,
    );
    mask_lvts();
    match found {
        Apic::None => "PICs masked; no local APIC",
        Apic::Mmio(_) => "PICs masked; local APIC LVTs masked (xAPIC)",
        Apic::X2 => "PICs masked; local APIC LVTs masked (x2APIC)",
    }
}

/// On another processor: check its local APIC is in the boot
/// processor's mode (INIT keeps the mode the firmware chose, which is
/// the same on every processor), then mask its LVTs.
pub fn silence_ap() -> Result<(), &'static str> {
    if detect() != apic() {
        return Err("its local APIC is not in the boot processor's mode");
    }
    mask_lvts();
    Ok(())
}

/// Send the inter-processor interrupt `icr` (the low ICR word: vector,
/// delivery mode, level) to the processor with local APIC ID `id`, and
/// wait until the APIC has sent it.
pub fn send_ipi(id: u32, icr: u32) {
    match apic() {
        Apic::None => {}
        Apic::Mmio(_) => {
            lapic_write(LAPIC_ICR_HIGH, id << 24);
            lapic_write(LAPIC_ICR_LOW, icr);
            for _ in 0..1_000_000 {
                if lapic_read(LAPIC_ICR_LOW) & ICR_PENDING == 0 {
                    break;
                }
                core::hint::spin_loop();
            }
        }
        // SAFETY: x2APIC mode is on, so the 64-bit ICR MSR exists; it
        // sends on write.
        Apic::X2 => unsafe { cpu::wrmsr(X2APIC_ICR, (u64::from(id) << 32) | u64::from(icr)) },
    }
}

/// Acknowledge an interrupt the local APIC delivered.
pub fn lapic_eoi() {
    lapic_write(LAPIC_EOI, 0);
}

/// Acknowledge a hardware interrupt at whichever controller sent it.
pub fn end_of_interrupt(vector: u64) {
    lapic_eoi();
    // The PIC's vectors are whatever the firmware programmed; a non-
    // specific EOI to both is harmless when nothing is in service.
    // SAFETY: command ports of the PICs.
    unsafe {
        if vector >= 40 {
            outb(PIC2_CMD, 0x20);
        }
        outb(PIC1_CMD, 0x20);
    }
}
