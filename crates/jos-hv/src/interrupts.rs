// SPDX-License-Identifier: BSD-3-Clause
//! The guest's interrupt wiring: device interrupt lines, the 8259 pair,
//! the I/O APIC and the local APIC, connected the way a PC chipset
//! connects them.
//!
//! Devices only raise and lower numbered lines, with
//! [`Interrupts::set_irq`] (a level) or [`Interrupts::pulse_irq`] (an
//! edge):
//!
//! | line  | 8259 input | I/O APIC pin | usual device             |
//! |-------|------------|--------------|--------------------------|
//! | 0     | IRQ 0      | 2            | PIT (the MADT overrides) |
//! | 1-15  | IRQ n      | n            | ISA: COM1 4, RTC 8, ...  |
//! | 16-23 | -          | n            | PCI-style, level         |
//!
//! Whoever the OS listens to (it masks the other) hears the interrupt.
//! The 8259's output reaches the processor through the local APIC's
//! LINT0 in ExtINT mode (the power-on virtual wire), through I/O APIC
//! pin 0 in ExtINT mode, or straight when the local APIC is disabled in
//! its base MSR. Everything else arrives as a fixed interrupt in the
//! local APIC, which picks the vector to inject by priority.
//!
//! One local APIC for the VM's one virtual CPU, APIC ID 0. Messages are
//! routed by destination ([`crate::lapic::Lapic::matches`]), so more
//! virtual CPUs only need more APICs here.

use crate::ioapic::{self, IoApic};
use crate::lapic::{self, Lapic, Message};
use crate::msr::{self, Answer};
use crate::pic::Pic;

/// Lines that are ISA IRQs, wired to the 8259s too.
pub const ISA_IRQS: u8 = 16;
/// The I/O APIC's APIC ID (QEMU's choice: IDs of I/O and local APICs
/// live in different spaces on every xAPIC system).
pub const IOAPIC_ID: u8 = 0;
/// The I/O APIC pin the PIT's IRQ 0 is wired to.
pub const PIT_PIN: u8 = 2;

const PAGE_MASK: u64 = !0xfff;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupts {
    pic: Pic,
    ioapic: IoApic,
    lapic: Lapic,
}

/// The I/O APIC pin of line `line`.
pub fn pin(line: u8) -> u8 {
    if line == 0 {
        PIT_PIN
    } else {
        line
    }
}

impl Interrupts {
    /// The controllers at power-on, the local APIC's timer on a TSC of
    /// `tsc_hz`.
    pub fn new(tsc_hz: u64) -> Self {
        Interrupts {
            pic: Pic::new(),
            ioapic: IoApic::new(IOAPIC_ID),
            lapic: Lapic::new(0, tsc_hz),
        }
    }

    /// Drive line `line` to `level` (asserted or not). An edge-triggered
    /// input sees the rising edge; a level-triggered one, the level.
    pub fn set_irq(&mut self, line: u8, level: bool) {
        if line < ISA_IRQS {
            self.pic.set_irq(line, level);
        }
        if let Some(m) = self.ioapic.set_line(pin(line), level) {
            self.deliver(&m);
        }
    }

    /// A pulse on line `line`: an edge for an edge-triggered input.
    pub fn pulse_irq(&mut self, line: u8) {
        self.set_irq(line, true);
        self.set_irq(line, false);
    }

    fn deliver(&mut self, message: &Message) {
        if self.lapic.matches(message.destination) {
            self.lapic.receive(message);
        }
    }

    fn lapic_effect(&mut self, effect: lapic::Effect) {
        match effect {
            lapic::Effect::None => {}
            lapic::Effect::Eoi(vector) => {
                for m in self.ioapic.eoi(vector) {
                    self.deliver(&m);
                }
            }
            lapic::Effect::Send(m) => self.deliver(&m),
        }
    }

    /// Does the 8259 have the processor's ear, and something to say?
    fn extint(&self) -> bool {
        self.pic.pending()
            && (!self.lapic.enabled() || self.lapic.lint0_extint() || self.ioapic.extint(0))
    }

    /// Is an interrupt waiting for the processor?
    pub fn pending(&self) -> bool {
        self.extint() || self.lapic.pending().is_some()
    }

    /// The processor takes an interrupt: its vector.
    pub fn acknowledge(&mut self) -> Option<u8> {
        if self.extint() {
            self.pic.acknowledge()
        } else {
            self.lapic.acknowledge()
        }
    }

    /// `in` from one of the 8259 ports.
    pub fn pic_read(&self, port: u16) -> u8 {
        self.pic.read(port)
    }

    /// `out` to one of the 8259 ports.
    pub fn pic_write(&mut self, port: u16, value: u8) {
        self.pic.write(port, value);
    }

    /// A load from device memory: the value, if an APIC is there.
    pub fn mmio_read(&mut self, gpa: u64, size: u8, tsc: u64) -> Option<u64> {
        if self.lapic.page() == Some(gpa & PAGE_MASK) {
            Some(self.lapic.mmio_read(gpa & !PAGE_MASK, size, tsc))
        } else if gpa & PAGE_MASK == ioapic::BASE {
            Some(self.ioapic.mmio_read(gpa & !PAGE_MASK, size))
        } else {
            None
        }
    }

    /// A store to device memory: `false` if no APIC is there.
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, tsc: u64) -> bool {
        if self.lapic.page() == Some(gpa & PAGE_MASK) {
            let effect = self.lapic.mmio_write(gpa & !PAGE_MASK, size, value, tsc);
            self.lapic_effect(effect);
            true
        } else if gpa & PAGE_MASK == ioapic::BASE {
            for m in self.ioapic.mmio_write(gpa & !PAGE_MASK, value) {
                self.deliver(&m);
            }
            true
        } else {
            false
        }
    }

    /// The local APIC's MSRs: its base, the TSC deadline, and the x2APIC
    /// range (which faults: x2APIC is not offered).
    pub fn msr(&mut self, which: u32, write: Option<u64>, tsc: u64) -> Answer {
        match (which, write) {
            (msr::APIC_BASE, None) => Answer::Read(self.lapic.base_msr()),
            (msr::APIC_BASE, Some(value)) if self.lapic.set_base_msr(value) => Answer::Written,
            (msr::TSC_DEADLINE, None) => Answer::Read(self.lapic.tsc_deadline()),
            (msr::TSC_DEADLINE, Some(value)) => {
                self.lapic.set_tsc_deadline(value, tsc);
                Answer::Written
            }
            (msr::APIC_BASE, Some(_)) => Answer::Fault,
            (m, _) if lapic::X2APIC_MSRS.contains(&m) => Answer::Fault,
            _ => Answer::NotMine,
        }
    }

    /// Bring the local APIC's timer up to `tsc`.
    pub fn update(&mut self, tsc: u64) {
        self.lapic.update(tsc);
    }

    /// The TSC value of the local APIC timer's next interrupt.
    pub fn next_event(&self) -> Option<u64> {
        self.lapic.next_event()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPIC: u64 = lapic::DEFAULT_BASE;
    const IOAPIC: u64 = ioapic::BASE;

    /// Linux's 8259 set-up: vectors 0x30 and 0x38.
    fn pic_init(i: &mut Interrupts) {
        for (port, v) in [(0x20, 0x11), (0x21, 0x30), (0x21, 4), (0x21, 1), (0x21, 0)] {
            i.pic_write(port, v);
        }
        for (port, v) in [(0xa0, 0x11), (0xa1, 0x38), (0xa1, 2), (0xa1, 1), (0xa1, 0)] {
            i.pic_write(port, v);
        }
    }

    /// The local APIC on, the 8259 masked, I/O APIC pin `pin` sending
    /// `entry` (low dword) to APIC 0.
    fn apic_mode(i: &mut Interrupts, pin: u8, entry: u32) {
        i.pic_write(0x21, 0xff);
        i.pic_write(0xa1, 0xff);
        assert!(i.mmio_write(LAPIC + 0xf0, 4, 0x1ff, 0));
        assert!(i.mmio_write(LAPIC + 0x350, 4, 0x1_0700, 0));
        assert!(i.mmio_write(IOAPIC, 4, u64::from(0x10 + 2 * pin), 0));
        assert!(i.mmio_write(IOAPIC + 0x10, 4, u64::from(entry), 0));
    }

    #[test]
    fn virtual_wire_at_power_on() {
        let mut i = Interrupts::new(1_000_000_000);
        pic_init(&mut i);
        assert!(!i.pending());
        i.pulse_irq(0);
        assert!(i.pending());
        assert_eq!(i.acknowledge(), Some(0x30));
        assert_eq!(i.pic_read(0x20), 0);
        i.pic_write(0x20, 0x20);
        // The slave's lines, then the I/O APIC-only ones, which the 8259
        // never sees.
        i.set_irq(8, true);
        assert_eq!(i.acknowledge(), Some(0x38));
        i.set_irq(17, true);
        assert!(!i.pending());
        assert_eq!(i.acknowledge(), None);
    }

    #[test]
    fn pit_through_the_io_apic() {
        let mut i = Interrupts::new(1_000_000_000);
        pic_init(&mut i);
        apic_mode(&mut i, PIT_PIN, 0x30);
        i.pulse_irq(0);
        assert!(i.pending());
        assert_eq!(i.acknowledge(), Some(0x30));
        assert!(!i.pending(), "the 8259 is masked");
        i.mmio_write(LAPIC + 0xb0, 4, 0, 0);
        // COM1 on pin 4, edge-triggered.
        apic_mode(&mut i, 4, 0x34);
        i.set_irq(4, true);
        assert_eq!(i.acknowledge(), Some(0x34));
        i.set_irq(4, true);
        assert!(!i.pending());
    }

    #[test]
    fn level_triggered_line_and_eoi_broadcast() {
        let mut i = Interrupts::new(1_000_000_000);
        apic_mode(&mut i, 20, 0xa040);
        i.set_irq(20, true);
        assert_eq!(i.acknowledge(), Some(0x40));
        // Still asserted at EOI: it comes back.
        i.mmio_write(LAPIC + 0xb0, 4, 0, 0);
        assert_eq!(i.acknowledge(), Some(0x40));
        i.set_irq(20, false);
        i.mmio_write(LAPIC + 0xb0, 4, 0, 0);
        assert!(!i.pending());
        assert_eq!(i.mmio_read(IOAPIC + 0x10, 4, 0), Some(0xa040));
    }

    #[test]
    fn unmasking_an_asserted_level_pin() {
        let mut i = Interrupts::new(1_000_000_000);
        // Masked, level-triggered: the asserted line waits.
        apic_mode(&mut i, 21, 0x1_a041);
        i.set_irq(21, true);
        assert!(!i.pending());
        // Unmasked by the write: delivered.
        i.mmio_write(IOAPIC + 0x10, 4, 0xa041, 0);
        assert_eq!(i.acknowledge(), Some(0x41));
    }

    #[test]
    fn message_for_another_apic() {
        let mut i = Interrupts::new(1_000_000_000);
        apic_mode(&mut i, 22, 0x42);
        i.mmio_write(IOAPIC, 4, 0x10 + 2 * 22 + 1, 0);
        i.mmio_write(IOAPIC + 0x10, 4, 5 << 24, 0);
        i.pulse_irq(22);
        assert!(!i.pending(), "APIC 5 is not here");
    }

    #[test]
    fn extint_paths() {
        let mut i = Interrupts::new(1_000_000_000);
        pic_init(&mut i);
        // LINT0 masked: the 8259 is cut off...
        i.mmio_write(LAPIC + 0xf0, 4, 0x1ff, 0);
        i.mmio_write(LAPIC + 0x350, 4, 0x1_0700, 0);
        i.pulse_irq(1);
        assert!(!i.pending());
        // ...unless I/O APIC pin 0 is a virtual wire...
        i.mmio_write(IOAPIC, 4, 0x10, 0);
        i.mmio_write(IOAPIC + 0x10, 4, 0x700, 0);
        assert!(i.pending());
        i.mmio_write(IOAPIC + 0x10, 4, 0x1_0700, 0);
        assert!(!i.pending());
        // ...or the local APIC is off altogether.
        assert_eq!(i.msr(msr::APIC_BASE, Some(0xfee0_0000), 0), Answer::Written);
        assert!(i.pending());
        assert_eq!(i.acknowledge(), Some(0x31));
        // Off, its page is no device.
        assert_eq!(i.mmio_read(LAPIC + 0x30, 4, 0), None);
        assert!(!i.mmio_write(LAPIC + 0x80, 4, 0, 0));
    }

    #[test]
    fn self_ipi_and_timer() {
        let mut i = Interrupts::new(1_000_000_000);
        apic_mode(&mut i, 0, 0x1_0000);
        // A fixed IPI to itself, by shorthand.
        i.mmio_write(LAPIC + 0x300, 4, 0x4_0050, 0);
        assert_eq!(i.acknowledge(), Some(0x50));
        i.mmio_write(LAPIC + 0xb0, 4, 0, 0);
        // The TSC-deadline timer.
        i.mmio_write(LAPIC + 0x320, 4, (2 << 17) | 0xec, 0);
        assert_eq!(i.msr(msr::TSC_DEADLINE, Some(5000), 0), Answer::Written);
        assert_eq!(i.msr(msr::TSC_DEADLINE, None, 0), Answer::Read(5000));
        assert_eq!(i.next_event(), Some(5000));
        i.update(5000);
        assert_eq!(i.acknowledge(), Some(0xec));
        assert_eq!(i.next_event(), None);
        assert_eq!(i.mmio_read(LAPIC + 0x20, 4, 0), Some(0));
    }

    #[test]
    fn msrs() {
        let mut i = Interrupts::new(0);
        assert_eq!(i.msr(msr::APIC_BASE, None, 0), Answer::Read(0xfee0_0900));
        assert_eq!(i.msr(msr::APIC_BASE, Some(1 << 10), 0), Answer::Fault);
        assert_eq!(i.msr(0x802, None, 0), Answer::Fault);
        assert_eq!(i.msr(0x830, Some(0), 0), Answer::Fault);
        assert_eq!(i.msr(0x10, None, 0), Answer::NotMine);
        assert_eq!(i.mmio_read(0xfed0_0000, 4, 0), None);
        assert!(!i.mmio_write(0xfed0_0000, 4, 0, 0));
    }
}
