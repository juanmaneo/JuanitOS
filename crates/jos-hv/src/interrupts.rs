// SPDX-License-Identifier: BSD-3-Clause
//! The guest's interrupt wiring: the 8259 pair, the I/O APIC and one
//! local APIC per virtual processor, connected like a PC chipset.
//!
//! Device IRQ lines are routed by the I/O APIC to matching local APICs.
//! Inter-processor interrupts are decoded by each sender's local APIC and
//! delivered to the addressed APICs or reported as CPU events for the
//! vCPU layer to perform INIT, SIPI and NMI transitions.

use alloc::vec::Vec;

use crate::ioapic::{self, IoApic};
use crate::lapic::{self, Delivery, Lapic, Message};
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

/// An action the vCPU layer must apply to the addressed processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuEvent {
    /// An external fixed interrupt became pending on this vCPU.
    Interrupt,
    Init,
    Startup(u8),
    Nmi,
}

/// A routed local-APIC event, identified by vCPU index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notification {
    pub cpu: usize,
    pub event: CpuEvent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupts {
    pic: Pic,
    ioapic: IoApic,
    lapics: Vec<Lapic>,
    notifications: Vec<Notification>,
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
    /// The controllers at power-on for a one-vCPU VM.
    pub fn new(tsc_hz: u64) -> Self {
        Self::new_smp(1, tsc_hz)
    }

    /// The controllers at power-on for `cpus` virtual processors, each
    /// with an independent local APIC and timer.
    pub fn new_smp(cpus: usize, tsc_hz: u64) -> Self {
        let count = cpus.clamp(1, 255);
        Interrupts {
            pic: Pic::new(),
            ioapic: IoApic::new(IOAPIC_ID),
            lapics: (0..count).map(|id| Lapic::new(id as u8, tsc_hz)).collect(),
            notifications: Vec::new(),
        }
    }

    /// The number of local APICs in this VM.
    pub fn cpu_count(&self) -> usize {
        self.lapics.len()
    }

    /// Local APIC ID of vCPU `cpu`.
    pub fn apic_id(&self, cpu: usize) -> Option<u8> {
        self.lapics.get(cpu).map(Lapic::id)
    }

    /// Events that the vCPU layer must process after releasing the
    /// platform lock (in particular, INIT and NMI state changes).
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        core::mem::take(&mut self.notifications)
    }

    /// Drive line `line` to `level` (asserted or not). An edge-triggered
    /// input sees the rising edge; a level-triggered one, the level.
    pub fn set_irq(&mut self, line: u8, level: bool) {
        if line < ISA_IRQS {
            self.pic.set_irq(line, level);
        }
        if let Some(message) = self.ioapic.set_line(pin(line), level) {
            self.deliver(&message);
        }
    }

    /// A pulse on line `line`: an edge for an edge-triggered input.
    pub fn pulse_irq(&mut self, line: u8) {
        self.set_irq(line, true);
        self.set_irq(line, false);
    }

    fn deliver(&mut self, message: &Message) {
        let targets: Vec<usize> = self
            .lapics
            .iter()
            .enumerate()
            .filter(|(_, lapic)| lapic.matches(message.destination))
            .map(|(cpu, _)| cpu)
            .collect();
        match message.delivery {
            Delivery::Fixed => {
                for (cpu, lapic) in self.lapics.iter_mut().enumerate() {
                    if lapic.matches(message.destination) {
                        lapic.receive(message);
                        self.notifications.push(Notification {
                            cpu,
                            event: CpuEvent::Interrupt,
                        });
                    }
                }
            }
            Delivery::LowestPriority => {
                let target = targets
                    .into_iter()
                    .filter_map(|cpu| self.lapics.get(cpu).map(|lapic| (cpu, lapic.priority())))
                    .min_by_key(|(cpu, priority)| (*priority, *cpu))
                    .map(|(cpu, _)| cpu);
                for (cpu, lapic) in self
                    .lapics
                    .iter_mut()
                    .enumerate()
                    .filter(|(cpu, _)| Some(*cpu) == target)
                {
                    lapic.receive(message);
                    self.notifications.push(Notification {
                        cpu,
                        event: CpuEvent::Interrupt,
                    });
                }
            }
            Delivery::Nmi => self.notify(targets, CpuEvent::Nmi),
            Delivery::Init if message.level_assert => {
                for (cpu, lapic) in self.lapics.iter_mut().enumerate() {
                    if lapic.matches(message.destination) {
                        lapic.reset_for_init();
                        self.notifications.push(Notification {
                            cpu,
                            event: CpuEvent::Init,
                        });
                    }
                }
            }
            Delivery::StartUp => self.notify(targets, CpuEvent::Startup(message.vector)),
            Delivery::Init | Delivery::Smi | Delivery::ExtInt | Delivery::Reserved => {}
        }
    }

    fn notify(&mut self, targets: Vec<usize>, event: CpuEvent) {
        self.notifications
            .extend(targets.into_iter().map(|cpu| Notification { cpu, event }));
    }

    fn lapic_effect(&mut self, effect: lapic::Effect) {
        match effect {
            lapic::Effect::None => {}
            lapic::Effect::Eoi(vector) => {
                for message in self.ioapic.eoi(vector) {
                    self.deliver(&message);
                }
            }
            lapic::Effect::Send(message) => self.deliver(&message),
        }
    }

    /// Does the 8259 have the bootstrap processor's ear, and something to say?
    fn extint(&self) -> bool {
        self.pic.pending()
            && self.lapics.first().is_some_and(|lapic| {
                !lapic.enabled() || lapic.lint0_extint() || self.ioapic.extint(0)
            })
    }

    /// Is an interrupt waiting for vCPU zero?
    pub fn pending(&self) -> bool {
        self.pending_for(0)
    }

    /// Is an interrupt waiting for vCPU `cpu`?
    pub fn pending_for(&self, cpu: usize) -> bool {
        (cpu == 0 && self.extint())
            || self
                .lapics
                .get(cpu)
                .is_some_and(|lapic| lapic.pending().is_some())
    }

    /// The vector vCPU zero takes now.
    pub fn acknowledge(&mut self) -> Option<u8> {
        self.acknowledge_for(0)
    }

    /// The vector vCPU `cpu` takes now.
    pub fn acknowledge_for(&mut self, cpu: usize) -> Option<u8> {
        if cpu == 0 && self.extint() {
            self.pic.acknowledge()
        } else {
            self.lapics.get_mut(cpu).and_then(Lapic::acknowledge)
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
        self.mmio_read_for(0, gpa, size, tsc)
    }

    /// A load from device memory by vCPU `cpu`.
    pub fn mmio_read_for(&mut self, cpu: usize, gpa: u64, size: u8, tsc: u64) -> Option<u64> {
        if self
            .lapics
            .get(cpu)
            .is_some_and(|lapic| lapic.page() == Some(gpa & PAGE_MASK))
        {
            self.lapics
                .get_mut(cpu)
                .map(|lapic| lapic.mmio_read(gpa & !PAGE_MASK, size, tsc))
        } else if gpa & PAGE_MASK == ioapic::BASE {
            Some(self.ioapic.mmio_read(gpa & !PAGE_MASK, size))
        } else {
            None
        }
    }

    /// A store to device memory: `false` if no APIC is there.
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, tsc: u64) -> bool {
        self.mmio_write_for(0, gpa, size, value, tsc)
    }

    /// A store to device memory by vCPU `cpu`.
    pub fn mmio_write_for(&mut self, cpu: usize, gpa: u64, size: u8, value: u64, tsc: u64) -> bool {
        let page = gpa & PAGE_MASK;
        if let Some(lapic) = self
            .lapics
            .get_mut(cpu)
            .filter(|lapic| lapic.page() == Some(page))
        {
            let effect = lapic.mmio_write(gpa & !PAGE_MASK, size, value, tsc);
            self.lapic_effect(effect);
            true
        } else if page == ioapic::BASE {
            for message in self.ioapic.mmio_write(gpa & !PAGE_MASK, value) {
                self.deliver(&message);
            }
            true
        } else {
            false
        }
    }

    /// The local APIC's MSRs for vCPU zero.
    pub fn msr(&mut self, which: u32, write: Option<u64>, tsc: u64) -> Answer {
        self.msr_for(0, which, write, tsc)
    }

    /// The local APIC's MSRs for vCPU `cpu`.
    pub fn msr_for(&mut self, cpu: usize, which: u32, write: Option<u64>, tsc: u64) -> Answer {
        let Some(lapic) = self.lapics.get_mut(cpu) else {
            return Answer::NotMine;
        };
        match (which, write) {
            (msr::APIC_BASE, None) => Answer::Read(lapic.base_msr()),
            (msr::APIC_BASE, Some(value)) if lapic.set_base_msr(value) => Answer::Written,
            (msr::TSC_DEADLINE, None) => Answer::Read(lapic.tsc_deadline()),
            (msr::TSC_DEADLINE, Some(value)) => {
                lapic.set_tsc_deadline(value, tsc);
                Answer::Written
            }
            (msr::APIC_BASE, Some(_)) => Answer::Fault,
            (m, _) if lapic::X2APIC_MSRS.contains(&m) => Answer::Fault,
            _ => Answer::NotMine,
        }
    }

    /// Bring all local APIC timers up to `tsc`.
    pub fn update(&mut self, tsc: u64) {
        for lapic in &mut self.lapics {
            lapic.update(tsc);
        }
    }

    /// The TSC value of the earliest local APIC timer interrupt.
    pub fn next_event(&self) -> Option<u64> {
        self.lapics.iter().filter_map(Lapic::next_event).min()
    }

    /// The TSC value of vCPU `cpu`'s next local APIC timer interrupt.
    pub fn next_event_for(&self, cpu: usize) -> Option<u64> {
        self.lapics.get(cpu).and_then(Lapic::next_event)
    }
}

impl crate::pci::InterruptRouter for Interrupts {
    fn set_line(&mut self, line: u8, level: bool) {
        self.set_irq(line, level);
    }

    fn send(&mut self, message: Message) {
        self.deliver(&message);
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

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

    fn invalid_cpu_indices_do_not_alias_the_boot_apic() {
        let mut irqs = Interrupts::new_smp(0, 1_000_000_000);
        assert_eq!(irqs.cpu_count(), 1);
        assert_eq!(irqs.apic_id(1), None);
        assert!(!irqs.pending_for(1));
        assert_eq!(irqs.acknowledge_for(1), None);
        assert_eq!(irqs.msr_for(1, msr::APIC_BASE, None, 0), Answer::NotMine);
        assert_eq!(irqs.mmio_read_for(1, LAPIC + 0x20, 4, 0), None);
        assert_eq!(irqs.next_event_for(1), None);
        assert!(!irqs.mmio_write_for(1, LAPIC + 0x20, 4, 0, 0));
        assert!(irqs.mmio_write_for(1, IOAPIC, 4, 1, 0));
    }

    #[test]
    fn per_cpu_lapics_route_fixed_init_sipi_and_nmi_ipis() {
        let mut irqs = Interrupts::new_smp(4, 1_000_000_000);
        for cpu in 0..4 {
            assert_eq!(irqs.apic_id(cpu), Some(cpu as u8));
            assert!(irqs.mmio_write_for(cpu, LAPIC + 0xf0, 4, 0x1ff, 0));
        }

        irqs.mmio_write_for(0, LAPIC + 0x310, 4, 2 << 24, 0);
        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (1 << 14) | 0x50, 0);
        assert!(!irqs.pending_for(0));
        assert!(irqs.pending_for(2));
        assert_eq!(
            irqs.take_notifications(),
            vec![Notification {
                cpu: 2,
                event: CpuEvent::Interrupt,
            }]
        );
        assert_eq!(irqs.acknowledge_for(2), Some(0x50));

        irqs.mmio_write_for(2, LAPIC + 0x80, 4, 0x50, 0);
        irqs.mmio_write_for(2, LAPIC + 0x320, 4, 0x40, 0);
        irqs.mmio_write_for(2, LAPIC + 0x380, 4, 100, 0);
        irqs.mmio_write_for(0, LAPIC + 0x310, 4, 2 << 24, 0);
        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (1 << 14) | 0x60, 0);
        assert!(irqs.pending_for(2));
        assert!(irqs.next_event_for(2).is_some());
        irqs.take_notifications();

        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (5 << 8) | (1 << 14) | (1 << 15), 0);
        assert_eq!(
            irqs.take_notifications(),
            vec![Notification {
                cpu: 2,
                event: CpuEvent::Init
            }]
        );
        assert!(!irqs.pending_for(2));
        assert_eq!(irqs.mmio_read_for(2, LAPIC + 0x80, 4, 0), Some(0));
        assert_eq!(
            irqs.mmio_read_for(2, LAPIC + 0x320, 4, 0),
            Some(1 << 16)
        );
        assert_eq!(irqs.next_event_for(2), None);
        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (6 << 8) | 0x80, 0);
        assert_eq!(
            irqs.take_notifications(),
            vec![Notification {
                cpu: 2,
                event: CpuEvent::Startup(0x80)
            }]
        );
        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (4 << 8) | 0x40, 0);
        assert_eq!(
            irqs.take_notifications(),
            vec![Notification {
                cpu: 2,
                event: CpuEvent::Nmi
            }]
        );

        irqs.mmio_write_for(1, LAPIC + 0x310, 4, 0, 0);
        irqs.mmio_write_for(1, LAPIC + 0x300, 4, (5 << 8) | (1 << 15), 0);
        assert!(
            irqs.take_notifications().is_empty(),
            "INIT deassert must not reset a CPU"
        );
    }

    #[test]
    fn lowest_priority_ipi_chooses_one_processor() {
        let mut irqs = Interrupts::new_smp(3, 1_000_000_000);
        for cpu in 0..3 {
            irqs.mmio_write_for(cpu, LAPIC + 0xf0, 4, 0x1ff, 0);
        }
        irqs.mmio_write_for(0, LAPIC + 0x310, 4, 0xff00_0000, 0);
        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (1 << 8) | 0x60, 0);
        let pending = (0..3).filter(|cpu| irqs.pending_for(*cpu)).count();
        assert_eq!(pending, 1);
        assert_eq!(
            irqs.take_notifications(),
            vec![Notification {
                cpu: 0,
                event: CpuEvent::Interrupt,
            }]
        );
        for cpu in 0..3 {
            irqs.acknowledge_for(cpu);
        }

        irqs.mmio_write_for(0, LAPIC + 0x310, 4, 5 << 24, 0);
        irqs.mmio_write_for(0, LAPIC + 0x300, 4, (1 << 8) | 0x61, 0);
        assert!((0..3).all(|cpu| !irqs.pending_for(cpu)));
    }

    #[test]
    fn pci_interrupt_router_delivers_intx_and_msi() {
        let mut i = Interrupts::new(1_000_000_000);
        apic_mode(&mut i, 17, 0xa040);
        crate::pci::InterruptRouter::set_line(&mut i, 17, true);
        assert_eq!(i.acknowledge(), Some(0x40));
        crate::pci::InterruptRouter::set_line(&mut i, 17, false);
        i.mmio_write(LAPIC + 0xb0, 4, 0, 0);
        crate::pci::InterruptRouter::send(
            &mut i,
            Message {
                vector: 0x41,
                delivery: lapic::Delivery::Fixed,
                level: false,
                level_assert: false,
                destination: lapic::Destination::Physical(0),
            },
        );
        assert_eq!(i.acknowledge(), Some(0x41));
        i.mmio_write(LAPIC + 0xb0, 4, 0, 0);
        crate::pci::InterruptRouter::send(
            &mut i,
            Message {
                vector: 0x42,
                delivery: lapic::Delivery::Fixed,
                level: false,
                level_assert: false,
                destination: lapic::Destination::Physical(5),
            },
        );
        assert_eq!(i.acknowledge(), None);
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
