// SPDX-License-Identifier: BSD-3-Clause
//! The host timer: the local APIC timer, fired once at a TSC deadline.
//!
//! The kernel needs an interrupt for two things: to take the CPU back
//! from a guest when one of its devices is due (a guest busy in its own
//! code makes no exits), and to wake from `hlt` while the guest idles.
//! Both want the same thing, "interrupt me at TSC value T", which is
//! exactly what TSC-deadline mode does. CPUs without it get a one-shot
//! count, calibrated against the TSC at start-up.
//!
//! The vector is [`VECTOR`]; [`super::idt`] calls [`fired`] for it.

use alloc::string::String;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use super::pic::{self, Apic};
use crate::cpu;

pub const VECTOR: u8 = 0xf0;
/// Spurious-interrupt vector: the APIC sends it without wanting an EOI.
pub const SPURIOUS: u8 = 0xff;

const LAPIC_TPR: u32 = 0x80;
const LAPIC_SVR: u32 = 0xf0;
const LAPIC_LVT_TIMER: u32 = 0x320;
const LAPIC_INITIAL_COUNT: u32 = 0x380;
const LAPIC_CURRENT_COUNT: u32 = 0x390;
const LAPIC_DIVIDE: u32 = 0x3e0;
const SVR_ENABLE: u32 = 1 << 8;
const DIVIDE_BY_1: u32 = 0xb;
const LVT_TSC_DEADLINE: u32 = 0b10 << 17;
const IA32_TSC_DEADLINE: u32 = 0x6e0;

const NONE: u8 = 0;
const DEADLINE: u8 = 1;
const ONE_SHOT: u8 = 2;

static KIND: AtomicU8 = AtomicU8::new(NONE);
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
/// One-shot mode: timer ticks per second (divide by 1).
static LAPIC_HZ: AtomicU64 = AtomicU64::new(0);
/// The deadline the hardware holds and has not fired yet; 0 if none.
static ARMED: AtomicU64 = AtomicU64::new(0);

/// Turn the local APIC on with the timer ready (and not armed). Call
/// after [`pic::silence`] and with the IDT loaded. Returns a line for
/// the log.
pub fn init(tsc_hz: u64) -> String {
    TSC_HZ.store(tsc_hz, Ordering::Relaxed);
    if pic::apic() == Apic::None || tsc_hz == 0 {
        return String::from("no local APIC timer: the guest's devices are polled");
    }
    pic::lapic_write(LAPIC_TPR, 0);
    pic::lapic_write(LAPIC_SVR, SVR_ENABLE | u32::from(SPURIOUS));
    if cpu::cpuid(1, 0).ecx & (1 << 24) != 0 {
        pic::lapic_write(LAPIC_LVT_TIMER, u32::from(VECTOR) | LVT_TSC_DEADLINE);
        KIND.store(DEADLINE, Ordering::Relaxed);
        return String::from("local APIC timer in TSC-deadline mode");
    }
    // One-shot: count down from the top for 10 ms of TSC.
    pic::lapic_write(LAPIC_DIVIDE, DIVIDE_BY_1);
    pic::lapic_write(LAPIC_LVT_TIMER, u32::from(VECTOR) | pic::LVT_MASKED);
    pic::lapic_write(LAPIC_INITIAL_COUNT, u32::MAX);
    let start = cpu::rdtsc();
    cpu::spin_cycles(tsc_hz / 100);
    let counted = u64::from(u32::MAX - pic::lapic_read(LAPIC_CURRENT_COUNT));
    let elapsed = cpu::rdtsc().wrapping_sub(start).max(1);
    pic::lapic_write(LAPIC_INITIAL_COUNT, 0);
    let lapic_hz = (u128::from(counted) * u128::from(tsc_hz) / u128::from(elapsed)) as u64;
    if lapic_hz == 0 {
        return String::from("local APIC timer does not count: the guest's devices are polled");
    }
    LAPIC_HZ.store(lapic_hz, Ordering::Relaxed);
    pic::lapic_write(LAPIC_LVT_TIMER, u32::from(VECTOR));
    KIND.store(ONE_SHOT, Ordering::Relaxed);
    alloc::format!("local APIC timer one-shot at {} MHz", lapic_hz / 1_000_000)
}

/// Interrupt at TSC value `deadline` (now, if it has passed), or never.
/// Programs the hardware only when the deadline changes or the last one
/// fired.
pub fn arm(deadline: Option<u64>) {
    let want = deadline.map_or(0, |t| t.max(1));
    if ARMED.load(Ordering::Relaxed) == want {
        return;
    }
    ARMED.store(want, Ordering::Relaxed);
    match KIND.load(Ordering::Relaxed) {
        // SAFETY: CPUID said the MSR exists; 0 disarms the timer.
        DEADLINE => unsafe { cpu::wrmsr(IA32_TSC_DEADLINE, want) },
        ONE_SHOT => {
            let count = if want == 0 {
                0
            } else {
                let delta = u128::from(want.saturating_sub(cpu::rdtsc()));
                let hz = u128::from(TSC_HZ.load(Ordering::Relaxed).max(1));
                let ticks = (delta * u128::from(LAPIC_HZ.load(Ordering::Relaxed))).div_ceil(hz);
                u32::try_from(ticks).unwrap_or(u32::MAX).max(1)
            };
            pic::lapic_write(LAPIC_INITIAL_COUNT, count);
        }
        _ => {}
    }
}

/// Wait with the CPU halted until the TSC reaches `deadline`.
pub fn sleep_until(deadline: u64) {
    while cpu::rdtsc() < deadline {
        if KIND.load(Ordering::Relaxed) == NONE {
            core::hint::spin_loop();
            continue;
        }
        arm(Some(deadline));
        // SAFETY: the IDT handles every vector; `sti; hlt` cannot miss
        // an interrupt (the one-instruction shadow of `sti` covers
        // `hlt`), and `cli` restores the kernel's interrupts-off state.
        // The handler preserves the general registers; anything else a
        // sysv64 callee may touch is declared clobbered.
        unsafe { core::arch::asm!("sti", "hlt", "cli", clobber_abi("sysv64")) };
    }
}

/// The timer interrupt: the armed deadline is spent.
pub fn fired() {
    ARMED.store(0, Ordering::Relaxed);
    pic::lapic_eoi();
}
