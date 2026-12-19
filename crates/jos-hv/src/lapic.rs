// SPDX-License-Identifier: BSD-3-Clause
//! A virtual CPU's local APIC, in xAPIC mode: the 4 KiB of registers at
//! [`DEFAULT_BASE`] that the guest reaches through device memory, plus
//! the APIC base and TSC-deadline MSRs.
//!
//! Modelled: the ID, version, task and processor priority (TPR, PPR),
//! end of interrupt with its broadcast to the I/O APICs for
//! level-triggered vectors, the request, in-service and trigger-mode
//! registers (IRR, ISR, TMR), the spurious-vector register with software
//! enable, the logical destination (flat and cluster), the error status,
//! the interrupt command register (decoded into a [`Message`] that the
//! platform routes, back to this APIC for a self-IPI), the six LVT
//! entries of an integrated xAPIC (timer, thermal, performance counters,
//! LINT0, LINT1, error), and the timer in its three modes: one-shot and
//! periodic counting at [`TIMER_HZ`] through the divider, and
//! TSC-deadline. Time is the host's TSC, which is also the guest's.
//!
//! x2APIC is not offered: Linux does not turn it on in a guest without
//! interrupt remapping, xAPIC is what every OS starts in, and the MADT
//! points there. The x2APIC MSRs fault as they do in xAPIC mode.
//!
//! At power-on the APIC is enabled in the base MSR and disabled in
//! software, with LINT0 in ExtINT mode and LINT1 in NMI mode: the
//! virtual-wire setup a PC BIOS leaves, so the 8259's interrupts reach
//! a guest that never touches the APIC (a boot sector, say).

/// The architectural address of the registers.
pub const DEFAULT_BASE: u64 = 0xfee0_0000;
/// The timer's input clock, before the divider (bhyve and QEMU use
/// similar round numbers; guests calibrate it).
pub const TIMER_HZ: u64 = 100_000_000;

/// IA32_APIC_BASE bits: bootstrap processor, x2APIC mode, global enable.
pub const BASE_BSP: u64 = 1 << 8;
pub const BASE_EXTD: u64 = 1 << 10;
pub const BASE_ENABLE: u64 = 1 << 11;
/// The base address field (up to 52 physical address bits).
const BASE_ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// The x2APIC MSRs, which fault in xAPIC mode.
pub const X2APIC_MSRS: core::ops::RangeInclusive<u32> = 0x800..=0x8ff;

// Register offsets.
const ID: u32 = 0x20;
const VERSION: u32 = 0x30;
const TPR: u32 = 0x80;
const APR: u32 = 0x90;
const PPR: u32 = 0xa0;
const EOI: u32 = 0xb0;
const LDR: u32 = 0xd0;
const DFR: u32 = 0xe0;
const SVR: u32 = 0xf0;
const ISR: u32 = 0x100;
const TMR: u32 = 0x180;
const IRR: u32 = 0x200;
const ESR: u32 = 0x280;
const ICR_LOW: u32 = 0x300;
const ICR_HIGH: u32 = 0x310;
const LVT_TIMER: u32 = 0x320;
const LVT_THERMAL: u32 = 0x330;
const LVT_PERF: u32 = 0x340;
const LVT_LINT0: u32 = 0x350;
const LVT_LINT1: u32 = 0x360;
const LVT_ERROR: u32 = 0x370;
const TIMER_INITIAL: u32 = 0x380;
const TIMER_CURRENT: u32 = 0x390;
const TIMER_DIVIDE: u32 = 0x3e0;

/// Version 0x14 (an integrated xAPIC), six LVT entries.
const VERSION_VALUE: u32 = 0x14 | (5 << 16);

const SVR_ENABLE: u32 = 1 << 8;
/// Vector, enable, focus-processor checking.
const SVR_WRITABLE: u32 = 0x3ff;

const LVT_MASKED: u32 = 1 << 16;
/// Delivery modes in an LVT entry (bits 10:8).
const LVT_EXTINT: u32 = 7 << 8;
const LVT_NMI: u32 = 4 << 8;
/// What a write may change in each kind of LVT entry.
const LVT_TIMER_BITS: u32 = 0xff | LVT_MASKED | (3 << 17);
const LVT_DELIVERY_BITS: u32 = 0x7ff | LVT_MASKED;
const LVT_LINT_BITS: u32 = 0x7ff | (1 << 13) | (1 << 15) | LVT_MASKED;
const LVT_ERROR_BITS: u32 = 0xff | LVT_MASKED;

/// Error status bits.
const ESR_SEND_ILLEGAL: u32 = 1 << 5;
const ESR_RECEIVE_ILLEGAL: u32 = 1 << 6;

/// How a message is delivered (the three delivery-mode bits of the ICR,
/// an I/O APIC redirection entry or an MSI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Fixed,
    LowestPriority,
    Smi,
    Nmi,
    Init,
    StartUp,
    ExtInt,
    Reserved,
}

impl Delivery {
    /// From the field's value (bits 10:8, shifted down).
    pub fn from_bits(bits: u32) -> Self {
        match bits & 7 {
            0 => Delivery::Fixed,
            1 => Delivery::LowestPriority,
            2 => Delivery::Smi,
            4 => Delivery::Nmi,
            5 => Delivery::Init,
            6 => Delivery::StartUp,
            7 => Delivery::ExtInt,
            _ => Delivery::Reserved,
        }
    }
}

/// Which local APICs a message is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// The APIC with this ID (0xFF: all of them).
    Physical(u8),
    /// The APICs whose logical destination matches.
    Logical(u8),
    /// The sender only (shorthand 01).
    Sender(u8),
    /// Everyone, sender included (shorthand 10).
    All,
    /// Everyone but the sender (shorthand 11).
    AllBut(u8),
}

/// An interrupt message on the APIC bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message {
    pub vector: u8,
    pub delivery: Delivery,
    /// Level-triggered: its end of interrupt goes back to the I/O APIC.
    pub level: bool,
    /// The ICR level-assert bit, used by INIT delivery.
    pub level_assert: bool,
    pub destination: Destination,
}

/// What a register write did beyond the APIC's own state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    None,
    /// A level-triggered interrupt of this vector ended: the I/O APICs
    /// must hear of it.
    Eoi(u8),
    /// An inter-processor interrupt to route.
    Send(Message),
}

/// 256 bits, one per vector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Vectors {
    low: u128,
    high: u128,
}

impl Vectors {
    fn half(&mut self, v: u8) -> &mut u128 {
        if v < 128 {
            &mut self.low
        } else {
            &mut self.high
        }
    }

    fn set(&mut self, v: u8, on: bool) {
        let bit = 1u128 << (v & 127);
        let half = self.half(v);
        if on {
            *half |= bit;
        } else {
            *half &= !bit;
        }
    }

    fn get(&self, v: u8) -> bool {
        let half = if v < 128 { self.low } else { self.high };
        half & (1u128 << (v & 127)) != 0
    }

    fn highest(&self) -> Option<u8> {
        if self.high != 0 {
            Some(255 - self.high.leading_zeros() as u8)
        } else if self.low != 0 {
            Some(127 - self.low.leading_zeros() as u8)
        } else {
            None
        }
    }

    /// Bits `32 * i` to `32 * i + 31`, as the eight registers show them.
    fn word(&self, i: u32) -> u32 {
        let half = if i < 4 { self.low } else { self.high };
        (half >> (32 * (i % 4))) as u32
    }
}

/// The timer's mode, from LVT timer bits 18:17.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerMode {
    OneShot,
    Periodic,
    Deadline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lapic {
    id: u8,
    tsc_hz: u64,
    base: u64,
    tpr: u8,
    svr: u32,
    ldr: u32,
    dfr: u32,
    irr: Vectors,
    isr: Vectors,
    tmr: Vectors,
    /// Errors since the last write of the ESR, and as of it.
    esr_pending: u32,
    esr: u32,
    icr_high: u32,
    icr_low: u32,
    lvt_timer: u32,
    lvt_thermal: u32,
    lvt_perf: u32,
    lvt_lint0: u32,
    lvt_lint1: u32,
    lvt_error: u32,
    initial: u32,
    divide: u32,
    /// Count modes: the TSC value at which the count reaches zero.
    due: Option<u64>,
    /// TSC-deadline mode: the deadline, 0 when disarmed.
    deadline: u64,
}

impl Lapic {
    /// The APIC of the processor with APIC ID `id` (0 is the bootstrap
    /// processor), on a TSC of `tsc_hz`, in its power-on state.
    pub fn new(id: u8, tsc_hz: u64) -> Self {
        let mut lapic = Lapic {
            id,
            tsc_hz,
            base: DEFAULT_BASE | BASE_ENABLE | if id == 0 { BASE_BSP } else { 0 },
            tpr: 0,
            svr: 0,
            ldr: 0,
            dfr: 0,
            irr: Vectors::default(),
            isr: Vectors::default(),
            tmr: Vectors::default(),
            esr_pending: 0,
            esr: 0,
            icr_high: 0,
            icr_low: 0,
            lvt_timer: 0,
            lvt_thermal: 0,
            lvt_perf: 0,
            lvt_lint0: 0,
            lvt_lint1: 0,
            lvt_error: 0,
            initial: 0,
            divide: 0,
            due: None,
            deadline: 0,
        };
        lapic.reset();
        if id == 0 {
            // The firmware's virtual wire, on the bootstrap processor.
            lapic.lvt_lint0 = LVT_EXTINT;
            lapic.lvt_lint1 = LVT_NMI;
        }
        lapic
    }

    /// Reset this processor's local APIC after an asserted INIT IPI.
    pub(crate) fn reset_for_init(&mut self) {
        self.reset();
    }

    /// Every register to its reset value (the ID and base stay).
    fn reset(&mut self) {
        *self = Lapic {
            id: self.id,
            tsc_hz: self.tsc_hz,
            base: self.base,
            tpr: 0,
            svr: 0xff,
            ldr: 0,
            dfr: u32::MAX,
            irr: Vectors::default(),
            isr: Vectors::default(),
            tmr: Vectors::default(),
            esr_pending: 0,
            esr: 0,
            icr_high: 0,
            icr_low: 0,
            lvt_timer: LVT_MASKED,
            lvt_thermal: LVT_MASKED,
            lvt_perf: LVT_MASKED,
            lvt_lint0: LVT_MASKED,
            lvt_lint1: LVT_MASKED,
            lvt_error: LVT_MASKED,
            initial: 0,
            divide: 0,
            due: None,
            deadline: 0,
        };
    }

    pub fn id(&self) -> u8 {
        self.id
    }

    /// The current processor priority used for lowest-priority routing.
    pub fn priority(&self) -> u8 {
        self.ppr()
    }

    /// Enabled in the base MSR: off, it neither answers nor delivers,
    /// and the 8259 reaches the processor directly.
    pub fn enabled(&self) -> bool {
        self.base & BASE_ENABLE != 0
    }

    fn software_enabled(&self) -> bool {
        self.svr & SVR_ENABLE != 0
    }

    /// The guest-physical page of the registers, while enabled.
    pub fn page(&self) -> Option<u64> {
        self.enabled().then_some(self.base & BASE_ADDRESS)
    }

    /// `rdmsr IA32_APIC_BASE`.
    pub fn base_msr(&self) -> u64 {
        self.base
    }

    /// `wrmsr IA32_APIC_BASE`; `false` for a #GP (reserved bits, or
    /// x2APIC mode, which is not offered). The BSP flag is read-only.
    pub fn set_base_msr(&mut self, value: u64) -> bool {
        if value & !(BASE_ADDRESS | BASE_ENABLE | BASE_BSP) != 0 {
            return false;
        }
        let was_enabled = self.enabled();
        self.base = (value & (BASE_ADDRESS | BASE_ENABLE)) | (self.base & BASE_BSP);
        if was_enabled && !self.enabled() {
            self.reset();
        }
        true
    }

    /// Does `destination` include this APIC?
    pub fn matches(&self, destination: Destination) -> bool {
        match destination {
            Destination::Physical(id) => id == 0xff || id == self.id,
            Destination::Logical(mask) => {
                let ldr = (self.ldr >> 24) as u8;
                if self.dfr >> 28 == 0xf {
                    // Flat: one bit per processor.
                    mask & ldr != 0
                } else {
                    // Cluster: a cluster number and four processor bits.
                    mask == 0xff || (mask >> 4 == ldr >> 4 && mask & ldr & 0xf != 0)
                }
            }
            Destination::Sender(id) => id == self.id,
            Destination::All => true,
            Destination::AllBut(id) => id != self.id,
        }
    }

    /// Take a message addressed to this APIC. Fixed and lowest-priority
    /// interrupts are requested; SMI, NMI, INIT and start-up are for the
    /// virtual CPU, which does not take them yet; ExtINT comes from the
    /// 8259 by its own path.
    pub fn receive(&mut self, message: &Message) {
        if !self.enabled() {
            return;
        }
        if let Delivery::Fixed | Delivery::LowestPriority = message.delivery {
            self.request(message.vector, message.level);
        }
    }

    /// A fixed interrupt of `vector` arrives.
    fn request(&mut self, vector: u8, level: bool) {
        if vector < 16 {
            self.esr_pending |= ESR_RECEIVE_ILLEGAL;
            return;
        }
        self.irr.set(vector, true);
        self.tmr.set(vector, level);
    }

    /// The processor priority: the task priority, or the class of the
    /// interrupt in service if that is higher.
    fn ppr(&self) -> u8 {
        let isr = self.isr.highest().unwrap_or(0) & 0xf0;
        if self.tpr & 0xf0 >= isr {
            self.tpr
        } else {
            isr
        }
    }

    /// The vector the processor would take now, if any: the highest
    /// requested one, if its class is above the processor priority.
    pub fn pending(&self) -> Option<u8> {
        if !self.enabled() || !self.software_enabled() {
            return None;
        }
        let vector = self.irr.highest()?;
        (vector & 0xf0 > self.ppr() & 0xf0).then_some(vector)
    }

    /// The processor takes the pending interrupt: it goes in service.
    pub fn acknowledge(&mut self) -> Option<u8> {
        let vector = self.pending()?;
        self.irr.set(vector, false);
        self.isr.set(vector, true);
        Some(vector)
    }

    /// Does LINT0 pass the 8259's interrupts on (ExtINT, unmasked)?
    pub fn lint0_extint(&self) -> bool {
        self.enabled() && self.lvt_lint0 & (LVT_MASKED | (7 << 8)) == LVT_EXTINT
    }

    fn timer_mode(&self) -> TimerMode {
        match (self.lvt_timer >> 17) & 3 {
            1 => TimerMode::Periodic,
            2 => TimerMode::Deadline,
            _ => TimerMode::OneShot,
        }
    }

    /// The divider: 2, 4, ... 128, or 1.
    fn divisor(&self) -> u64 {
        match (self.divide & 3) | ((self.divide >> 1) & 4) {
            7 => 1,
            n => 2 << n,
        }
    }

    /// TSC ticks for `ticks` of the timer's input clock, rounded up.
    fn tsc_for(&self, ticks: u64) -> u64 {
        let tsc = (u128::from(ticks) * u128::from(self.tsc_hz)).div_ceil(u128::from(TIMER_HZ));
        u64::try_from(tsc).unwrap_or(u64::MAX).max(1)
    }

    /// The TSC ticks of a whole count.
    fn period(&self) -> u64 {
        self.tsc_for(u64::from(self.initial) * self.divisor())
    }

    fn current_count(&self, tsc: u64) -> u32 {
        let Some(due) = self.due else { return 0 };
        let remaining = u128::from(due.saturating_sub(tsc)) * u128::from(TIMER_HZ);
        let per_count = u128::from(self.tsc_hz) * u128::from(self.divisor());
        let count = remaining.div_ceil(per_count.max(1));
        u32::try_from(count).unwrap_or(u32::MAX).min(self.initial)
    }

    /// Bring the timer up to `tsc`: an expiry that is due requests its
    /// interrupt (once, however many periods were missed).
    pub fn update(&mut self, tsc: u64) {
        match self.timer_mode() {
            TimerMode::Deadline => {
                if self.deadline != 0 && tsc >= self.deadline {
                    self.deadline = 0;
                    self.fire();
                }
            }
            mode => {
                let Some(due) = self.due.filter(|due| tsc >= *due) else {
                    return;
                };
                self.fire();
                self.due = if mode == TimerMode::Periodic {
                    let period = self.period();
                    let missed = (tsc - due) / period;
                    Some(due + (missed + 1) * period)
                } else {
                    None
                };
            }
        }
    }

    fn fire(&mut self) {
        if self.lvt_timer & LVT_MASKED == 0 {
            self.request(self.lvt_timer as u8, false);
        }
    }

    /// The TSC value of the timer's next interrupt.
    pub fn next_event(&self) -> Option<u64> {
        if !self.enabled() || self.lvt_timer & LVT_MASKED != 0 {
            return None;
        }
        match self.timer_mode() {
            TimerMode::Deadline => (self.deadline != 0).then_some(self.deadline),
            _ => self.due,
        }
    }

    /// `rdmsr IA32_TSC_DEADLINE`: zero outside TSC-deadline mode.
    pub fn tsc_deadline(&self) -> u64 {
        match self.timer_mode() {
            TimerMode::Deadline => self.deadline,
            _ => 0,
        }
    }

    /// `wrmsr IA32_TSC_DEADLINE` (ignored outside TSC-deadline mode; 0
    /// disarms).
    pub fn set_tsc_deadline(&mut self, value: u64, tsc: u64) {
        if self.timer_mode() == TimerMode::Deadline {
            self.deadline = value;
            self.update(tsc);
        }
    }

    /// Read register `offset` at TSC value `tsc`.
    pub fn read(&mut self, offset: u32, tsc: u64) -> u32 {
        self.update(tsc);
        match offset {
            ID => u32::from(self.id) << 24,
            VERSION => VERSION_VALUE,
            TPR => u32::from(self.tpr),
            APR => 0,
            PPR => u32::from(self.ppr()),
            LDR => self.ldr,
            DFR => self.dfr,
            SVR => self.svr,
            0x100..=0x170 => self.isr.word((offset - ISR) >> 4),
            0x180..=0x1f0 => self.tmr.word((offset - TMR) >> 4),
            0x200..=0x270 => self.irr.word((offset - IRR) >> 4),
            ESR => self.esr,
            // Delivery is instant: the status bit (12) is always idle.
            ICR_LOW => self.icr_low,
            ICR_HIGH => self.icr_high,
            LVT_TIMER => self.lvt_timer,
            LVT_THERMAL => self.lvt_thermal,
            LVT_PERF => self.lvt_perf,
            LVT_LINT0 => self.lvt_lint0,
            LVT_LINT1 => self.lvt_lint1,
            LVT_ERROR => self.lvt_error,
            TIMER_INITIAL => self.initial,
            TIMER_CURRENT => self.current_count(tsc),
            TIMER_DIVIDE => self.divide,
            _ => 0,
        }
    }

    /// Write `value` to register `offset` at TSC value `tsc`.
    pub fn write(&mut self, offset: u32, value: u32, tsc: u64) -> Effect {
        self.update(tsc);
        // A software-disabled APIC keeps every LVT entry masked.
        let masked = if self.software_enabled() {
            0
        } else {
            LVT_MASKED
        };
        let lvt = |bits: u32| (value & bits) | masked;
        match offset {
            TPR => self.tpr = value as u8,
            EOI => return self.eoi(),
            LDR => self.ldr = value & 0xff00_0000,
            DFR => self.dfr = value | 0x0fff_ffff,
            SVR => {
                self.svr = value & SVR_WRITABLE;
                if !self.software_enabled() {
                    for entry in [
                        &mut self.lvt_timer,
                        &mut self.lvt_thermal,
                        &mut self.lvt_perf,
                        &mut self.lvt_lint0,
                        &mut self.lvt_lint1,
                        &mut self.lvt_error,
                    ] {
                        *entry |= LVT_MASKED;
                    }
                }
            }
            ESR => {
                self.esr = self.esr_pending;
                self.esr_pending = 0;
            }
            ICR_LOW => {
                self.icr_low = value & !(1 << 12);
                return self.send();
            }
            ICR_HIGH => self.icr_high = value & 0xff00_0000,
            LVT_TIMER => {
                let old = self.timer_mode();
                self.lvt_timer = lvt(LVT_TIMER_BITS);
                if self.timer_mode() != old {
                    // Changing modes disarms the timer.
                    self.due = None;
                    self.deadline = 0;
                }
            }
            LVT_THERMAL => self.lvt_thermal = lvt(LVT_DELIVERY_BITS),
            LVT_PERF => self.lvt_perf = lvt(LVT_DELIVERY_BITS),
            LVT_LINT0 => self.lvt_lint0 = lvt(LVT_LINT_BITS),
            LVT_LINT1 => self.lvt_lint1 = lvt(LVT_LINT_BITS),
            LVT_ERROR => self.lvt_error = lvt(LVT_ERROR_BITS),
            TIMER_INITIAL if self.timer_mode() != TimerMode::Deadline => {
                self.initial = value;
                self.due = (value != 0).then(|| tsc.saturating_add(self.period()));
            }
            TIMER_DIVIDE => {
                // The count goes on at the new rate.
                let count = self.current_count(tsc);
                self.divide = value & 0xb;
                if self.due.is_some() {
                    self.due =
                        Some(tsc.saturating_add(self.tsc_for(u64::from(count) * self.divisor())));
                }
            }
            _ => {}
        }
        Effect::None
    }

    /// End of interrupt: the highest vector in service is done.
    fn eoi(&mut self) -> Effect {
        let Some(vector) = self.isr.highest() else {
            return Effect::None;
        };
        self.isr.set(vector, false);
        if self.tmr.get(vector) {
            Effect::Eoi(vector)
        } else {
            Effect::None
        }
    }

    /// The ICR was written: the message it describes.
    fn send(&mut self) -> Effect {
        let icr = self.icr_low;
        let vector = icr as u8;
        let delivery = Delivery::from_bits(icr >> 8);
        if vector < 16 && matches!(delivery, Delivery::Fixed | Delivery::LowestPriority) {
            self.esr_pending |= ESR_SEND_ILLEGAL;
            return Effect::None;
        }
        let dest = (self.icr_high >> 24) as u8;
        let destination = match (icr >> 18) & 3 {
            1 => Destination::Sender(self.id),
            2 => Destination::All,
            3 => Destination::AllBut(self.id),
            _ if icr & (1 << 11) != 0 => Destination::Logical(dest),
            _ => Destination::Physical(dest),
        };
        Effect::Send(Message {
            vector,
            delivery,
            level: icr & (1 << 15) != 0,
            level_assert: icr & (1 << 14) != 0,
            destination,
        })
    }

    /// A load of `size` bytes at `offset` in the register page.
    pub fn mmio_read(&mut self, offset: u64, size: u8, tsc: u64) -> u64 {
        // Registers are 32 bits wide on 16-byte boundaries.
        if offset & 0xf >= 4 {
            return 0;
        }
        let value = u64::from(self.read((offset & 0xff0) as u32, tsc));
        let value = value >> (8 * (offset & 3));
        match size {
            1 => value & 0xff,
            2 => value & 0xffff,
            _ => value,
        }
    }

    /// A store of `size` bytes at `offset` in the register page. Only
    /// aligned 32-bit stores reach a register; others are dropped.
    pub fn mmio_write(&mut self, offset: u64, size: u8, value: u64, tsc: u64) -> Effect {
        if offset & 0xf != 0 || size < 4 {
            return Effect::None;
        }
        self.write((offset & 0xff0) as u32, value as u32, tsc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1 GHz TSC: ten TSC ticks per timer tick.
    const HZ: u64 = 1_000_000_000;

    /// An APIC as an OS sets it up: enabled, spurious vector 0xFF.
    fn on() -> Lapic {
        let mut a = Lapic::new(0, HZ);
        a.write(SVR, 0x1ff, 0);
        a
    }

    #[test]
    fn power_on_state() {
        let mut a = Lapic::new(0, HZ);
        assert_eq!(a.base_msr(), 0xfee0_0900);
        assert_eq!(a.page(), Some(DEFAULT_BASE));
        assert_eq!(a.read(ID, 0), 0);
        assert_eq!(a.read(VERSION, 0), 0x0005_0014);
        assert_eq!(a.read(SVR, 0), 0xff);
        assert_eq!(a.read(DFR, 0), u32::MAX);
        assert_eq!(a.read(LVT_LINT0, 0), 0x700);
        assert_eq!(a.read(LVT_LINT1, 0), 0x400);
        assert_eq!(a.read(LVT_TIMER, 0), LVT_MASKED);
        assert!(a.lint0_extint());
        let mut ap = Lapic::new(3, HZ);
        assert_eq!(ap.base_msr(), 0xfee0_0800);
        assert_eq!(ap.read(ID, 0), 3 << 24);
        assert_eq!(ap.id(), 3);
        assert!(!ap.lint0_extint());
        // Unknown and reserved registers read as zero.
        assert_eq!(a.read(APR, 0), 0);
        assert_eq!(a.read(0x2f0, 0), 0);
        assert_eq!(a.write(0x2f0, 1, 0), Effect::None);
    }

    #[test]
    fn priorities_and_eoi() {
        let mut a = on();
        // Software-disabled: requests wait.
        let mut off = Lapic::new(0, HZ);
        off.receive(&fixed(0x40));
        assert_eq!(off.pending(), None);

        a.receive(&fixed(0x41));
        a.receive(&fixed(0x80));
        assert_eq!(a.read(IRR + 0x20, 0), 1 << 1);
        assert_eq!(a.read(IRR + 0x40, 0), 1);
        assert_eq!(a.pending(), Some(0x80));
        assert_eq!(a.acknowledge(), Some(0x80));
        assert_eq!(a.read(ISR + 0x40, 0), 1);
        assert_eq!(a.read(PPR, 0), 0x80);
        // 0x41 is of a lower class than the one in service.
        assert_eq!(a.pending(), None);
        assert_eq!(a.acknowledge(), None);
        assert_eq!(a.write(EOI, 0, 0), Effect::None);
        assert_eq!(a.pending(), Some(0x41));
        // The task priority holds it back too.
        a.write(TPR, 0x45, 0);
        assert_eq!(a.read(TPR, 0), 0x45);
        assert_eq!(a.read(PPR, 0), 0x45);
        assert_eq!(a.pending(), None);
        a.write(TPR, 0x30, 0);
        assert_eq!(a.acknowledge(), Some(0x41));
        assert_eq!(a.read(PPR, 0), 0x40);
        // A level-triggered vector's EOI is broadcast.
        a.receive(&Message {
            level: true,
            ..fixed(0xa0)
        });
        assert_eq!(a.read(TMR + 0x50, 0), 1);
        assert_eq!(a.acknowledge(), Some(0xa0));
        assert_eq!(a.write(EOI, 0, 0), Effect::Eoi(0xa0));
        assert_eq!(a.write(EOI, 0, 0), Effect::None);
        assert_eq!(a.write(EOI, 0, 0), Effect::None, "nothing in service");
    }

    fn fixed(vector: u8) -> Message {
        Message {
            vector,
            delivery: Delivery::Fixed,
            level: false,
            level_assert: false,
            destination: Destination::Physical(0),
        }
    }

    #[test]
    fn illegal_vectors_and_esr() {
        let mut a = on();
        a.receive(&fixed(5));
        assert_eq!(a.pending(), None);
        // The ESR shows errors as of its last write.
        assert_eq!(a.read(ESR, 0), 0);
        a.write(ESR, 0, 0);
        assert_eq!(a.read(ESR, 0), ESR_RECEIVE_ILLEGAL);
        a.write(ICR_LOW, 0x4005, 0);
        a.write(ESR, 0, 0);
        assert_eq!(a.read(ESR, 0), ESR_SEND_ILLEGAL);
        a.write(ESR, 0, 0);
        assert_eq!(a.read(ESR, 0), 0);
        // NMI, INIT and the others are not interrupts to request.
        for delivery in [
            Delivery::Nmi,
            Delivery::Init,
            Delivery::StartUp,
            Delivery::Smi,
        ] {
            a.receive(&Message {
                delivery,
                ..fixed(0x50)
            });
        }
        assert_eq!(a.pending(), None);
        a.receive(&Message {
            delivery: Delivery::LowestPriority,
            ..fixed(0x50)
        });
        assert_eq!(a.pending(), Some(0x50));
    }

    #[test]
    fn delivery_modes() {
        let modes = [
            Delivery::Fixed,
            Delivery::LowestPriority,
            Delivery::Smi,
            Delivery::Reserved,
            Delivery::Nmi,
            Delivery::Init,
            Delivery::StartUp,
            Delivery::ExtInt,
        ];
        for (bits, mode) in modes.into_iter().enumerate() {
            assert_eq!(Delivery::from_bits(bits as u32), mode);
        }
    }

    #[test]
    fn interprocessor_interrupts() {
        let mut a = on();
        a.write(ICR_HIGH, 0x0300_00ff, 0);
        assert_eq!(a.read(ICR_HIGH, 0), 0x0300_0000);
        let message = |vector, delivery, level, destination| {
            Effect::Send(Message {
                vector,
                delivery,
                level,
                level_assert: false,
                destination,
            })
        };
        assert_eq!(
            a.write(ICR_LOW, 0x8031, 0),
            message(0x31, Delivery::Fixed, true, Destination::Physical(3))
        );
        assert_eq!(a.read(ICR_LOW, 0), 0x8031);
        for (icr, destination) in [
            (0x0840, Destination::Logical(3)),
            (0x4_0040, Destination::Sender(0)),
            (0x8_0040, Destination::All),
            (0xc_0040, Destination::AllBut(0)),
        ] {
            assert_eq!(
                a.write(ICR_LOW, icr, 0),
                message(0x40, Delivery::Fixed, false, destination)
            );
        }
        // INIT and start-up: the vector field is the start-up page.
        assert_eq!(
            a.write(ICR_LOW, 0x0c_4500, 0),
            Effect::Send(Message {
                vector: 0,
                delivery: Delivery::Init,
                level: false,
                level_assert: true,
                destination: Destination::AllBut(0),
            })
        );
        assert_eq!(
            a.write(ICR_LOW, 0x0c_0608, 0),
            message(8, Delivery::StartUp, false, Destination::AllBut(0))
        );
    }

    #[test]
    fn destinations() {
        let mut a = Lapic::new(2, HZ);
        assert!(a.matches(Destination::Physical(2)));
        assert!(a.matches(Destination::Physical(0xff)));
        assert!(!a.matches(Destination::Physical(1)));
        assert!(a.matches(Destination::Sender(2)));
        assert!(!a.matches(Destination::Sender(1)));
        assert!(a.matches(Destination::All));
        assert!(a.matches(Destination::AllBut(1)));
        assert!(!a.matches(Destination::AllBut(2)));
        // Flat logical mode: a bit per processor.
        a.write(LDR, 0x0400_00ff, 0);
        assert_eq!(a.read(LDR, 0), 0x0400_0000);
        assert!(a.matches(Destination::Logical(0x05)));
        assert!(!a.matches(Destination::Logical(0x03)));
        // Cluster mode: cluster 1, processor bit 2.
        a.write(DFR, 0x0fff_ffff, 0);
        assert_eq!(a.read(DFR, 0), 0x0fff_ffff);
        a.write(LDR, 0x1400_0000, 0);
        assert!(a.matches(Destination::Logical(0x16)));
        assert!(!a.matches(Destination::Logical(0x26)));
        assert!(!a.matches(Destination::Logical(0x1b)));
        assert!(a.matches(Destination::Logical(0xff)));
    }

    #[test]
    fn base_msr_and_hardware_disable() {
        let mut a = on();
        a.receive(&fixed(0x40));
        assert!(!a.set_base_msr(DEFAULT_BASE | BASE_ENABLE | BASE_EXTD));
        assert!(!a.set_base_msr(DEFAULT_BASE | BASE_ENABLE | 1));
        assert!(a.set_base_msr(DEFAULT_BASE));
        assert!(!a.enabled());
        assert_eq!(a.base_msr(), DEFAULT_BASE | BASE_BSP, "BSP stays");
        assert_eq!(a.page(), None);
        assert_eq!(a.pending(), None);
        assert!(!a.lint0_extint());
        a.receive(&fixed(0x50));
        // Back on: the state of a reset, relocated.
        assert!(a.set_base_msr(0xfed0_0000 | BASE_ENABLE));
        assert_eq!(a.page(), Some(0xfed0_0000));
        assert_eq!(a.read(SVR, 0), 0xff);
        assert_eq!(a.read(LVT_LINT0, 0), LVT_MASKED);
        a.write(SVR, 0x1ff, 0);
        assert_eq!(a.pending(), None, "requests were lost");
        // Disabling again from disabled changes nothing more.
        assert!(a.set_base_msr(0));
        assert!(a.set_base_msr(0));
        assert_eq!(a.next_event(), None);
    }

    #[test]
    fn init_resets_local_apic_state_without_changing_identity() {
        let mut a = Lapic::new(2, HZ);
        a.write(SVR, 0x1ff, 0);
        a.write(TPR, 0x50, 0);
        a.receive(&fixed(0x60));
        a.write(LVT_TIMER, 0x40, 0);
        a.write(TIMER_INITIAL, 100, 0);
        let base = a.base_msr();
        assert!(a.next_event().is_some());

        a.reset_for_init();

        assert_eq!(a.id(), 2);
        assert_eq!(a.base_msr(), base);
        assert_eq!(a.read(TPR, 0), 0);
        assert_eq!(a.read(SVR, 0), 0xff);
        assert_eq!(a.read(LVT_TIMER, 0), LVT_MASKED);
        assert_eq!(a.pending(), None);
        assert_eq!(a.next_event(), None);
    }

    #[test]
    fn software_disable_masks_the_lvt() {
        let mut a = on();
        a.write(LVT_TIMER, 0x20, 0);
        a.write(LVT_THERMAL, 0x421, 0);
        a.write(LVT_PERF, 0x400, 0);
        a.write(LVT_LINT0, 0xffff_ffff, 0);
        a.write(LVT_LINT1, 0x400, 0);
        a.write(LVT_ERROR, 0xfe, 0);
        assert_eq!(a.read(LVT_TIMER, 0), 0x20);
        assert_eq!(a.read(LVT_THERMAL, 0), 0x421);
        assert_eq!(a.read(LVT_PERF, 0), 0x400);
        assert_eq!(a.read(LVT_LINT0, 0), LVT_LINT_BITS);
        assert_eq!(a.read(LVT_LINT1, 0), 0x400);
        assert_eq!(a.read(LVT_ERROR, 0), 0xfe);
        a.write(SVR, 0xff, 0);
        for reg in [
            LVT_TIMER,
            LVT_THERMAL,
            LVT_PERF,
            LVT_LINT0,
            LVT_LINT1,
            LVT_ERROR,
        ] {
            assert_ne!(a.read(reg, 0) & LVT_MASKED, 0, "{reg:#x}");
        }
        // And they stay masked while it is off.
        a.write(LVT_LINT0, 0x700, 0);
        assert_eq!(a.read(LVT_LINT0, 0), 0x700 | LVT_MASKED);
        assert!(!a.lint0_extint());
    }

    #[test]
    fn one_shot_timer() {
        let mut a = on();
        a.write(TIMER_DIVIDE, 0x3, 0);
        assert_eq!(a.read(TIMER_DIVIDE, 0), 3);
        a.write(LVT_TIMER, 0x30, 0);
        // 1000 counts at 100 MHz / 16 = 160 us = 160000 TSC ticks.
        a.write(TIMER_INITIAL, 1000, 1000);
        assert_eq!(a.read(TIMER_INITIAL, 0), 1000);
        assert_eq!(a.next_event(), Some(161_000));
        assert_eq!(a.read(TIMER_CURRENT, 1000), 1000);
        assert_eq!(a.read(TIMER_CURRENT, 81_000), 500);
        assert_eq!(a.read(TIMER_CURRENT, 160_999), 1);
        assert_eq!(a.pending(), None);
        a.update(161_000);
        assert_eq!(a.pending(), Some(0x30));
        assert_eq!(a.read(TIMER_CURRENT, 170_000), 0);
        assert_eq!(a.next_event(), None);
        // Stopped by a zero count.
        a.write(TIMER_INITIAL, 10, 200_000);
        a.write(TIMER_INITIAL, 0, 200_000);
        assert_eq!(a.next_event(), None);
        // Masked, it counts but does not interrupt.
        let mut b = on();
        b.write(TIMER_DIVIDE, 0xb, 0);
        b.write(LVT_TIMER, 0x1_0031, 0);
        b.write(TIMER_INITIAL, 100, 0);
        assert_eq!(b.next_event(), None);
        assert_eq!(b.read(TIMER_CURRENT, 500), 50);
        b.update(1000);
        assert_eq!(b.read(IRR + 0x30, 0), 0);
        assert_eq!(b.read(TIMER_CURRENT, 1000), 0);
    }

    #[test]
    fn periodic_timer_and_divider_changes() {
        let mut a = on();
        // Divide by 1: 100 counts = 1000 TSC ticks.
        a.write(TIMER_DIVIDE, 0xb, 0);
        a.write(LVT_TIMER, (1 << 17) | 0x40, 0);
        a.write(TIMER_INITIAL, 100, 0);
        assert_eq!(a.next_event(), Some(1000));
        a.update(1000);
        assert_eq!(a.acknowledge(), Some(0x40));
        assert_eq!(a.next_event(), Some(2000));
        assert_eq!(a.read(TIMER_CURRENT, 1500), 50);
        a.write(EOI, 0, 0);
        // Three periods missed: one interrupt, back on the grid.
        a.update(5500);
        assert_eq!(a.acknowledge(), Some(0x40));
        assert_eq!(a.acknowledge(), None);
        assert_eq!(a.next_event(), Some(6000));
        // Divide by 2 halfway: the 50 counts left take 1000 ticks.
        a.write(TIMER_DIVIDE, 0, 5500);
        assert_eq!(a.next_event(), Some(6500));
        // Divider written with the timer stopped.
        let mut b = on();
        b.write(TIMER_DIVIDE, 0x8, 0);
        assert_eq!(b.next_event(), None);
        // A frequency-less TSC still makes progress.
        let mut c = Lapic::new(0, 0);
        c.write(SVR, 0x1ff, 0);
        c.write(LVT_TIMER, (1 << 17) | 0x40, 0);
        c.write(TIMER_INITIAL, 5, 0);
        assert_eq!(c.next_event(), Some(1));
        c.update(10);
        assert_eq!(c.next_event(), Some(11));
    }

    #[test]
    fn tsc_deadline_timer() {
        let mut a = on();
        // Not in deadline mode: the MSR is inert.
        a.set_tsc_deadline(500, 0);
        assert_eq!(a.tsc_deadline(), 0);
        a.write(TIMER_INITIAL, 100, 0);
        a.write(LVT_TIMER, (2 << 17) | 0x50, 0);
        assert_eq!(a.next_event(), None, "the mode change disarmed it");
        // The count is not used in this mode.
        a.write(TIMER_INITIAL, 100, 0);
        assert_eq!(a.read(TIMER_CURRENT, 0), 0);
        a.set_tsc_deadline(5000, 100);
        assert_eq!(a.tsc_deadline(), 5000);
        assert_eq!(a.next_event(), Some(5000));
        a.update(4999);
        assert_eq!(a.pending(), None);
        a.update(5000);
        assert_eq!(a.pending(), Some(0x50));
        assert_eq!(a.tsc_deadline(), 0);
        assert_eq!(a.next_event(), None);
        // A deadline in the past fires at once.
        a.set_tsc_deadline(10, 6000);
        assert_eq!(a.acknowledge(), Some(0x50));
        // Zero disarms.
        a.set_tsc_deadline(9000, 6000);
        a.set_tsc_deadline(0, 6000);
        assert_eq!(a.next_event(), None);
        assert_eq!(a.read(TIMER_CURRENT, 7000), 0);
    }

    #[test]
    fn device_memory_accesses() {
        let mut a = on();
        assert_eq!(a.mmio_read(0x30, 4, 0), 0x0005_0014);
        assert_eq!(a.mmio_read(0x30, 1, 0), 0x14);
        assert_eq!(a.mmio_read(0x32, 1, 0), 0x05);
        assert_eq!(a.mmio_read(0x32, 2, 0), 0x0005);
        assert_eq!(a.mmio_read(0x34, 4, 0), 0);
        assert_eq!(a.mmio_write(0x80, 4, 0x20, 0), Effect::None);
        assert_eq!(a.read(TPR, 0), 0x20);
        // Narrow or misaligned stores are dropped.
        a.mmio_write(0x80, 1, 0x30, 0);
        a.mmio_write(0x84, 4, 0x30, 0);
        assert_eq!(a.mmio_read(0x80, 8, 0), 0x20);
        a.receive(&fixed(0x60));
        a.acknowledge();
        assert_eq!(a.mmio_read(0x130, 4, 0), 1);
        a.mmio_write(0xb0, 4, 0, 0);
        assert_eq!(a.mmio_read(0x130, 4, 0), 0);
    }

    #[test]
    fn vector_bits() {
        let mut v = Vectors::default();
        assert_eq!(v.highest(), None);
        v.set(0x10, true);
        v.set(0xff, true);
        assert_eq!(v.highest(), Some(0xff));
        assert!(v.get(0xff) && v.get(0x10) && !v.get(0x11));
        assert_eq!(v.word(7), 1 << 31);
        assert_eq!(v.word(0), 1 << 16);
        v.set(0xff, false);
        assert_eq!(v.highest(), Some(0x10));
    }
}
