// SPDX-License-Identifier: BSD-3-Clause
//! The guest's PC: the I/O port bus and the legacy devices on it, all
//! driven by the host's time-stamp counter.
//!
//! | ports          | device                                            |
//! |----------------|---------------------------------------------------|
//! | 0x20-21, A0-A1 | [`crate::pic`]: the 8259 pair (in [`Interrupts`])  |
//! | 0x40-0x43      | [`crate::pit`]: the 8254 timer                    |
//! | 0x61           | port B: PIT channel 2 gate and output, refresh    |
//! | 0x64           | keyboard controller: only its reset command       |
//! | 0x70-0x71      | [`crate::rtc`]: the CMOS clock                    |
//! | 0x3F8-0x3FF    | [`crate::uart`]: COM1                             |
//! | 0xE9           | the Bochs/QEMU debug console (output only)        |
//! | 0x4D0-0x4D1    | ELCR: every ISA interrupt edge-triggered          |
//! | 0xCF8, 0xCFC   | [`crate::pci`]: mechanism #1 and PCI functions    |
//! | 0xCF9          | reset control                                     |
//! | 0x600-0x60B    | [`crate::pm`]: ACPI PM1 registers and PM timer    |
//!
//! In device memory, the local APIC (0xFEE00000) and the I/O APIC
//! (0xFEC00000) of [`Interrupts`], which also owns the 8259s: devices
//! raise their numbered interrupt line there, and it routes the line to
//! whichever controller the guest uses.
//!
//! Every other port is an empty ISA bus: reads are all ones, writes
//! vanish (port 0x80, the POST-code and delay port, among them). The
//! same goes for physical memory above RAM except APIC pages, assigned
//! PCI BARs and the [`crate::virtio`] devices from
//! [`crate::virtio::MMIO_BASE`] on (the latter use I/O APIC pins 16 and
//! up): elsewhere a probe (say, of a chipset register the kernel knows
//! from real hardware) reads all ones, which drivers take for "nothing
//! here".

use alloc::string::String;
use alloc::vec::Vec;

use crate::guest_io::GuestConsole;
use crate::interrupts::{Interrupts, Notification};
use crate::msr::Answer;
use crate::pit::{Pit, PIT_HZ};
use crate::pm::{Pm, PM_TIMER_HZ};
use crate::rtc::{DateTime, Rtc};
use crate::uart::Uart;
use crate::virtio::pci::Devices as PciDevices;
use crate::virtio::{Devices, GuestRam};

pub const COM1: u16 = 0x3f8;
pub const DEBUGCON: u16 = 0xe9;
const COM1_IRQ: u8 = 4;

const RESET_CONTROL: u16 = 0xcf9;
const KBC_COMMAND: u16 = 0x64;
const KBC_PULSE_RESET: u8 = 0xfe;

/// What an `out` did beyond the device state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    /// The guest console completed a line.
    Line(String),
    /// The guest reset the machine.
    Reset,
    /// The guest turned the machine off (ACPI S5).
    PowerOff,
}

/// The TSC as the platform's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    /// TSC value at which the platform's time is zero.
    pub start: u64,
    /// TSC ticks per second.
    pub hz: u64,
}

impl Clock {
    fn since(&self, tsc: u64) -> u128 {
        u128::from(tsc.saturating_sub(self.start))
    }

    /// Ticks of a `rate` Hz counter at `tsc`. A clock without a frequency
    /// stands still.
    fn ticks(&self, tsc: u64, rate: u64) -> u64 {
        (self.since(tsc) * u128::from(rate))
            .checked_div(u128::from(self.hz))
            .unwrap_or(0) as u64
    }

    /// PIT ticks at `tsc`.
    pub fn pit_ticks(&self, tsc: u64) -> u64 {
        self.ticks(tsc, PIT_HZ)
    }

    /// ACPI PM timer ticks at `tsc`.
    pub fn pm_ticks(&self, tsc: u64) -> u64 {
        self.ticks(tsc, PM_TIMER_HZ)
    }

    /// Whole seconds at `tsc`.
    pub fn seconds(&self, tsc: u64) -> u64 {
        self.since(tsc)
            .checked_div(u128::from(self.hz))
            .unwrap_or(0) as u64
    }

    /// The first TSC value at which [`Clock::pit_ticks`] reaches `ticks`.
    pub fn tsc_at(&self, ticks: u64) -> u64 {
        let delta = (u128::from(ticks) * u128::from(self.hz)).div_ceil(u128::from(PIT_HZ));
        self.start
            .saturating_add(u64::try_from(delta).unwrap_or(u64::MAX))
    }
}

#[derive(Debug)]
pub struct Platform {
    clock: Clock,
    irqs: Interrupts,
    pm: Pm,
    pit: Pit,
    rtc: Rtc,
    uart: Uart,
    console: GuestConsole,
    /// Port 0x61 bits 0-3: channel 2 gate, speaker data, parity and
    /// channel-check enables.
    port_b: u8,
    virtio: Devices,
    pci: PciDevices,
    /// The TSC at the last [`Platform::update`].
    now: u64,
}

impl Platform {
    /// A PC whose clock reads `now` at TSC value `clock.start`, with one
    /// virtual processor.
    pub fn new(clock: Clock, now: DateTime) -> Self {
        Self::new_smp(clock, now, 1)
    }

    /// A PC with `cpus` virtual processors sharing devices and the I/O
    /// APIC, with one independent local APIC and timer per processor.
    pub fn new_smp(clock: Clock, now: DateTime, cpus: usize) -> Self {
        Platform {
            clock,
            irqs: Interrupts::new_smp(cpus, clock.hz),
            pm: Pm::new(),
            pit: Pit::new(),
            rtc: Rtc::new(now),
            uart: Uart::new(),
            console: GuestConsole::new(),
            port_b: 0,
            virtio: Devices::new(),
            pci: PciDevices::new(),
            now: 0,
        }
    }

    /// Plug the guest's virtio devices in.
    pub fn attach(&mut self, devices: Devices) {
        self.virtio = devices;
    }

    /// Plug PCI functions in. Their configuration ports and assigned BARs
    /// share the same bus and interrupt router as the legacy platform.
    pub fn attach_pci(&mut self, devices: PciDevices) {
        self.pci = devices;
        self.sync();
    }

    /// `in` of `size` bytes from `port` at TSC value `tsc`.
    pub fn read(&mut self, port: u16, size: u8, tsc: u64) -> u32 {
        let value = if port == RESET_CONTROL && size == 1 {
            Some(0xff)
        } else {
            self.pci.config_read(port, size).or_else(|| {
                self.pci.io_read(port, size).or_else(|| {
                    let mut v = 0u32;
                    for i in 0..size.min(4) {
                        let byte = self.read_byte(port.wrapping_add(u16::from(i)), tsc);
                        v |= u32::from(byte) << (8 * i);
                    }
                    Some(v)
                })
            })
        };
        self.sync();
        value.unwrap_or(u32::MAX) & mask(size)
    }

    fn read_byte(&mut self, port: u16, tsc: u64) -> u8 {
        let ticks = self.clock.pit_ticks(tsc);
        match port {
            0x20 | 0x21 | 0xa0 | 0xa1 => self.irqs.pic_read(port),
            0x40..=0x43 => self.pit.read(port, ticks),
            _ if Pm::claims(port) => self.pm.read(port, self.clock.pm_ticks(tsc) as u32),
            0x61 => {
                // DRAM refresh toggles bit 4 every 15 microseconds.
                let refresh = (ticks / 18) & 1 == 1;
                self.port_b | (u8::from(refresh) << 4) | (u8::from(self.pit.out2(ticks)) << 5)
            }
            0x70 | 0x71 => self.rtc.read(port, self.clock.seconds(tsc)),
            COM1..=0x3ff => self.uart.read(port - COM1),
            0x4d0 | 0x4d1 => 0,
            _ => 0xff,
        }
    }

    /// `out` of `size` bytes of `value` to `port` at TSC value `tsc`.
    pub fn write(&mut self, port: u16, size: u8, value: u32, tsc: u64) -> Effect {
        let effect = if port == RESET_CONTROL && size == 1 {
            self.write_byte(port, value as u8, tsc)
        } else if self.pci.config_write(port, size, value) || self.pci.io_write(port, size, value) {
            Effect::None
        } else {
            let mut effect = Effect::None;
            for (i, byte) in value
                .to_le_bytes()
                .into_iter()
                .take(usize::from(size))
                .enumerate()
            {
                let e = self.write_byte(port.wrapping_add(i as u16), byte, tsc);
                if e != Effect::None {
                    effect = e;
                }
            }
            effect
        };
        self.sync();
        effect
    }

    fn write_byte(&mut self, port: u16, value: u8, tsc: u64) -> Effect {
        let ticks = self.clock.pit_ticks(tsc);
        match port {
            0x20 | 0x21 | 0xa0 | 0xa1 => self.irqs.pic_write(port, value),
            0x40..=0x43 => self.pit.write(port, value, ticks),
            _ if Pm::claims(port) => {
                if self.pm.write(port, value) {
                    return Effect::PowerOff;
                }
            }
            0x61 => {
                self.port_b = value & 0x0f;
                self.pit.set_gate2(value & 1 != 0, ticks);
            }
            KBC_COMMAND if value == KBC_PULSE_RESET => return Effect::Reset,
            // Bit 2 starts the reset the other bits describe.
            RESET_CONTROL if value & 0x04 != 0 => return Effect::Reset,
            0x70 | 0x71 => self.rtc.write(port, value, self.clock.seconds(tsc)),
            COM1..=0x3ff => {
                if let Some(byte) = self.uart.write(port - COM1, value) {
                    return self.console_byte(byte);
                }
            }
            DEBUGCON => return self.console_byte(value),
            _ => {}
        }
        Effect::None
    }

    fn console_byte(&mut self, byte: u8) -> Effect {
        match self.console.push(byte) {
            Some(line) => Effect::Line(line),
            None => Effect::None,
        }
    }

    /// Interrupt lines that are levels follow their device.
    fn sync(&mut self) {
        self.pci.update_interrupts(&mut self.irqs);
        self.irqs.set_irq(COM1_IRQ, self.uart.irq());
        for (irq, level) in self.virtio.irqs() {
            self.irqs.set_irq(irq, level);
        }
    }

    /// Bring time-driven devices up to `tsc`: timer interrupts that are
    /// due are raised.
    pub fn update(&mut self, tsc: u64) {
        self.now = tsc;
        if self.pit.take_irq0(self.clock.pit_ticks(tsc)) {
            self.irqs.pulse_irq(0);
        }
        self.irqs.update(tsc);
        self.sync();
    }

    /// The number of virtual processors and local APICs.
    pub fn cpu_count(&self) -> usize {
        self.irqs.cpu_count()
    }

    /// CPU events routed by an IPI. The caller should drain and dispatch
    /// them after releasing the shared platform lock.
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        self.irqs.take_notifications()
    }

    /// Does an interrupt controller want vCPU zero's attention?
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_pending_for(0)
    }

    /// Does an interrupt controller want vCPU `cpu`'s attention?
    pub fn interrupt_pending_for(&self, cpu: usize) -> bool {
        self.irqs.pending_for(cpu)
    }

    /// The vector vCPU zero takes now.
    pub fn acknowledge(&mut self) -> Option<u8> {
        self.acknowledge_for(0)
    }

    /// The vector vCPU `cpu` takes now.
    pub fn acknowledge_for(&mut self, cpu: usize) -> Option<u8> {
        let vector = self.irqs.acknowledge_for(cpu);
        self.sync();
        vector
    }

    /// A load of `size` bytes from device memory at `gpa`, at TSC value
    /// `tsc`.
    pub fn mmio_read(&mut self, gpa: u64, size: u8, tsc: u64) -> u64 {
        self.mmio_read_for(0, gpa, size, tsc)
    }

    /// A load from device memory by vCPU `cpu`.
    pub fn mmio_read_for(&mut self, cpu: usize, gpa: u64, size: u8, tsc: u64) -> u64 {
        let value = match self.pci.mmio_read(gpa, size) {
            Some(value) => value,
            None => match self.virtio.read(gpa, size) {
                Some(value) => value,
                None => self
                    .irqs
                    .mmio_read_for(cpu, gpa, size, tsc)
                    .unwrap_or(u64::MAX),
            },
        };
        self.sync();
        match size {
            1 => value & 0xff,
            2 => value & 0xffff,
            4 => value & 0xffff_ffff,
            _ => value,
        }
    }

    /// A store of `size` bytes of `value` to device memory at `gpa`, at
    /// TSC value `tsc`.
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, tsc: u64) {
        self.mmio_write_for(0, gpa, size, value, tsc);
    }

    /// A store to device memory by vCPU `cpu`.
    pub fn mmio_write_for(&mut self, cpu: usize, gpa: u64, size: u8, value: u64, tsc: u64) {
        if !self.pci.mmio_write(gpa, size, value) && !self.virtio.write(gpa, size, value) {
            self.irqs.mmio_write_for(cpu, gpa, size, value, tsc);
        }
        self.sync();
    }

    /// `rdmsr` (`write` is `None`) or `wrmsr` of a device's MSR (the
    /// local APIC's) at TSC value `tsc`.
    pub fn msr(&mut self, msr: u32, write: Option<u64>, tsc: u64) -> Answer {
        self.msr_for(0, msr, write, tsc)
    }

    /// An APIC MSR access by vCPU `cpu`.
    pub fn msr_for(&mut self, cpu: usize, msr: u32, write: Option<u64>, tsc: u64) -> Answer {
        self.irqs.msr_for(cpu, msr, write, tsc)
    }

    /// Let the devices that work in guest memory do so (the virtio
    /// devices, on their queues), then raise the interrupts they ask
    /// for. Call before every entry, and while the guest waits.
    pub fn service(&mut self, ram: &mut dyn GuestRam) {
        self.virtio.service(ram);
        self.pci.service(ram, &mut self.irqs);
        self.sync();
    }

    /// A line from the guest's virtio console, or a device's complaint
    /// (`Err`), for the log.
    pub fn take_output(&mut self) -> Option<Result<String, String>> {
        match self.virtio.take_line().or_else(|| self.pci.take_line()) {
            Some(line) => Some(Ok(line)),
            None => self
                .virtio
                .take_note()
                .or_else(|| self.pci.take_note())
                .map(Err),
        }
    }

    /// The TSC value at which a device next has something to say. A
    /// network card is polled for frames every millisecond.
    pub fn next_event(&self) -> Option<u64> {
        let pit = self.pit.next_irq0().map(|ticks| self.clock.tsc_at(ticks));
        let poll = (self.virtio.polled() || self.pci.polled())
            .then(|| self.now.saturating_add(self.clock.hz / 1000));
        [pit, self.irqs.next_event(), poll]
            .into_iter()
            .flatten()
            .min()
    }

    /// The next timer event relevant to vCPU `cpu`, including the shared
    /// PIT and virtio polling deadlines.
    pub fn next_event_for(&self, cpu: usize) -> Option<u64> {
        let pit = self.pit.next_irq0().map(|ticks| self.clock.tsc_at(ticks));
        let poll = (self.virtio.polled() || self.pci.polled())
            .then(|| self.now.saturating_add(self.clock.hz / 1000));
        [pit, self.irqs.next_event_for(cpu), poll]
            .into_iter()
            .flatten()
            .min()
    }

    /// The guest's unfinished console line, at its end.
    pub fn flush_console(&mut self) -> Option<String> {
        self.console.flush()
    }
}

fn mask(size: u8) -> u32 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        _ => u32::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::pci::Devices as PciDevices;
    use crate::virtio::queue::Queue;
    use alloc::boxed::Box;

    #[derive(Debug)]
    struct PciProbe;

    impl crate::virtio::Device for PciProbe {
        fn name(&self) -> &'static str {
            "pci-probe"
        }

        fn id(&self) -> u32 {
            2
        }

        fn features(&self) -> u64 {
            0x1234_5678
        }

        fn queues(&self) -> usize {
            0
        }

        fn config(&self, offset: u64) -> u8 {
            if offset == 0 {
                0x5a
            } else {
                0
            }
        }

        fn process(
            &mut self,
            _queues: &mut [Queue],
            _ram: &mut dyn GuestRam,
        ) -> Result<bool, String> {
            Ok(false)
        }
    }

    /// A 1 GHz TSC that starts at 1000.
    const CLOCK: Clock = Clock {
        start: 1000,
        hz: 1_000_000_000,
    };

    fn pc() -> Platform {
        Platform::new(
            CLOCK,
            DateTime {
                year: 2026,
                month: 12,
                day: 18,
                hour: 12,
                minute: 0,
                second: 0,
            },
        )
    }

    #[test]
    fn clock_arithmetic() {
        assert_eq!(CLOCK.pit_ticks(0), 0);
        assert_eq!(CLOCK.pit_ticks(1000 + 1_000_000_000), PIT_HZ);
        assert_eq!(CLOCK.seconds(1000 + 2_500_000_000), 2);
        let t = CLOCK.tsc_at(3977);
        assert_eq!(CLOCK.pit_ticks(t), 3977);
        assert_eq!(CLOCK.pit_ticks(t - 1), 3976);
        assert_eq!(CLOCK.pm_ticks(1000 + 1_000_000_000), PM_TIMER_HZ);
        let zero = Clock { start: 5, hz: 0 };
        assert_eq!(zero.pit_ticks(10), 0);
        assert_eq!(zero.pm_ticks(10), 0);
        assert_eq!(zero.seconds(10), 0);
        assert_eq!(zero.tsc_at(10), 5);
    }

    #[test]
    fn console_lines_from_com1_and_debugcon() {
        let mut p = pc();
        assert_eq!(p.read(COM1 + 5, 1, 0), 0x60);
        assert_eq!(p.write(COM1, 1, u32::from(b'o'), 0), Effect::None);
        assert_eq!(p.write(DEBUGCON, 1, u32::from(b'k'), 0), Effect::None);
        assert_eq!(
            p.write(COM1, 1, u32::from(b'\n'), 0),
            Effect::Line("ok".into())
        );
        assert_eq!(p.write(DEBUGCON, 1, u32::from(b'!'), 0), Effect::None);
        assert_eq!(p.flush_console(), Some("!".into()));
    }

    #[test]
    fn timer_interrupt_end_to_end() {
        let mut p = pc();
        // PIC at 0x30, everything unmasked; PIT channel 0 mode 2, 1000.
        for (port, v) in [(0x20, 0x11), (0x21, 0x30), (0x21, 4), (0x21, 1), (0x21, 0)] {
            p.write(port, 1, v, 0);
        }
        p.write(0x43, 1, 0x34, 1000);
        p.write(0x40, 1, 0xe8, 1000);
        p.write(0x40, 1, 0x03, 1000);
        let due = p.next_event();
        assert_eq!(due, Some(CLOCK.tsc_at(1000)));
        let due = due.unwrap_or(0);
        p.update(due - 1);
        assert!(!p.interrupt_pending());
        p.update(due);
        assert!(p.interrupt_pending());
        assert_eq!(p.acknowledge(), Some(0x30));
        assert!(!p.interrupt_pending());
        p.write(0x20, 1, 0x20, due);
        assert_eq!(p.next_event(), Some(CLOCK.tsc_at(2000)));
    }

    #[test]
    fn serial_interrupt_needs_out2() {
        let mut p = pc();
        for (port, v) in [(0x20, 0x11), (0x21, 0x30), (0x21, 4), (0x21, 1), (0x21, 0)] {
            p.write(port, 1, v, 0);
        }
        p.write(COM1 + 1, 1, 0x02, 0);
        assert!(!p.interrupt_pending());
        p.write(COM1 + 4, 1, 0x0b, 0);
        assert!(p.interrupt_pending());
        assert_eq!(p.acknowledge(), Some(0x34));
        assert_eq!(p.read(COM1 + 2, 1, 0), 0x02);
        p.write(0x20, 1, 0x20, 0);
        assert!(!p.interrupt_pending());
        // Another byte: the line falls (the IIR read) and rises again.
        p.write(COM1, 1, u32::from(b'x'), 0);
        assert!(p.interrupt_pending());
    }

    #[test]
    fn port_b_and_channel_2() {
        let mut p = pc();
        p.write(0x61, 1, 0x01, 0);
        p.write(0x43, 1, 0xb0, 0);
        p.write(0x42, 1, 100, 0);
        p.write(0x42, 1, 0, 0);
        assert_eq!(p.read(0x61, 1, 0) & 0x2f, 0x01);
        let out = p.read(0x61, 1, CLOCK.tsc_at(100));
        assert_eq!(out & 0x20, 0x20);
        // The refresh bit toggles.
        let a = p.read(0x61, 1, CLOCK.tsc_at(0)) & 0x10;
        let b = p.read(0x61, 1, CLOCK.tsc_at(18)) & 0x10;
        assert_ne!(a, b);
        assert_eq!(p.next_event(), None);
    }

    #[test]
    fn rtc_through_the_bus() {
        let mut p = pc();
        p.write(0x70, 1, 0x04, 0);
        assert_eq!(p.read(0x71, 1, 0), 0x12);
        p.write(0x70, 1, 0x00, 0);
        assert_eq!(p.read(0x71, 1, 1000 + 5_000_000_000), 0x05);
        p.write(0x71, 1, 0x30, 0);
        assert_eq!(p.read(0x71, 1, 0), 0x30);
    }

    #[test]
    fn empty_bus_pci_and_reset() {
        let mut p = pc();
        assert_eq!(p.read(0xcf9, 1, 0), 0xff);
        assert_eq!(p.read(0x60, 1, 0), 0xff);
        assert_eq!(p.read(0x64, 2, 0), 0xffff);
        assert_eq!(p.read(0x4d0, 1, 0), 0);
        assert_eq!(p.write(0x80, 1, 0x55, 0), Effect::None);
        assert_eq!(p.write(0xcf8, 4, 0x8000_f8ff, 0), Effect::None);
        assert_eq!(p.read(0xcf8, 4, 0), 0x8000_f8fc);
        assert_eq!(p.read(0xcfc, 4, 0), u32::MAX);
        assert_eq!(p.read(0xcfe, 2, 0), 0xffff);
        assert_eq!(p.write(0xcfc, 4, 0, 0), Effect::None);
        assert_eq!(p.read(0xcf8, 1, 0), 0xfc);
        assert_eq!(p.write(0xcf9, 1, 0x02, 0), Effect::None);
        assert_eq!(p.write(0xcf9, 1, 0x06, 0), Effect::Reset);
        assert_eq!(p.write(0x64, 1, 0xd1, 0), Effect::None);
        assert_eq!(p.write(0x64, 1, 0xfe, 0), Effect::Reset);
        // A 16-bit write spanning a reset port still resets.
        assert_eq!(p.write(0x63, 2, 0xfe00, 0), Effect::Reset);
        assert_eq!(p.acknowledge(), None);
    }

    #[test]
    fn pci_configuration_and_bar_access_through_platform() {
        let mut p = pc();
        assert_eq!(crate::virtio::Device::name(&PciProbe), "pci-probe");
        let mut ram = crate::virtio::testing::Ram::new(0x1000);
        let mut probe = PciProbe;
        assert_eq!(
            crate::virtio::Device::process(&mut probe, &mut [], &mut ram),
            Ok(false)
        );
        let mut devices = PciDevices::new();
        devices.add(Box::new(PciProbe)).unwrap();
        p.attach_pci(devices);

        p.write(0xcf8, 4, 0x8000_0800, 0);
        assert_eq!(p.read(0xcfc, 4, 0), 0x1042_1af4);
        assert_eq!(p.read(0xcfd, 2, 0), 0x421a);
        p.write(0xcfb, 1, 0x80, 0);
        assert_eq!(p.read(0xcfb, 1, 0), 0x80);

        p.write(0xcf8, 4, 0x8000_0810, 0);
        p.write(0xcfc, 4, 0xe000_0000, 0);
        p.write(0xcf8, 4, 0x8000_0804, 0);
        p.write(0xcfc, 1, 2, 0);
        assert_eq!(p.mmio_read(0xe000_0004, 4, 0), 0x1234_5678);
        assert_eq!(p.mmio_read(0xe000_0300, 1, 0), 0x5a);
        assert_eq!(p.mmio_read(0xe000_0301, 1, 0), 0);
        assert_eq!(p.next_event(), None);

        p.write(0xcfb, 1, 0, 0);
        assert_eq!(p.read(0xcfc, 4, 0), u32::MAX);
    }

    #[test]
    fn empty_device_memory() {
        let mut p = pc();
        assert_eq!(p.mmio_read(0xfed8_03c0, 1, 0), 0xff);
        assert_eq!(p.mmio_read(0xfed8_03c0, 2, 0), 0xffff);
        assert_eq!(p.mmio_read(0xfed8_03c0, 4, 0), 0xffff_ffff);
        assert_eq!(p.mmio_read(0xfed8_03c0, 8, 0), u64::MAX);
        p.mmio_write(0xfed0_0000, 4, 1, 0);
        assert_eq!(p.mmio_read(0xfed0_0000, 4, 0), 0xffff_ffff);
    }

    #[test]
    fn apics_in_device_memory() {
        let mut p = pc();
        // The local APIC's version register, then the I/O APIC's.
        assert_eq!(p.mmio_read(0xfee0_0030, 4, 0), 0x0005_0014);
        assert_eq!(p.mmio_read(0xfee0_0030, 1, 0), 0x14);
        p.mmio_write(0xfec0_0000, 4, 1, 0);
        assert_eq!(p.mmio_read(0xfec0_0010, 4, 0), 0x0017_0011);
        assert_eq!(p.msr(0x1b, None, 0), Answer::Read(0xfee0_0900));
        assert_eq!(p.msr(0x10, None, 0), Answer::NotMine);
    }

    #[test]
    fn vcpus_have_independent_local_apics_and_timer_deadlines() {
        let mut p = Platform::new_smp(CLOCK, DateTime::default(), 2);
        assert_eq!(p.cpu_count(), 2);
        assert_eq!(p.mmio_read_for(0, 0xfee0_0020, 4, 0), 0);
        assert_eq!(p.mmio_read_for(1, 0xfee0_0020, 4, 0), 1 << 24);
        assert_eq!(p.msr_for(1, 0x1b, None, 0), Answer::Read(0xfee0_0800));
        assert_eq!(p.msr_for(2, 0x1b, None, 0), Answer::NotMine);
        assert_eq!(p.next_event_for(1), None);

        p.mmio_write_for(1, 0xfee0_00f0, 4, 0x1ff, 0);
        p.mmio_write_for(1, 0xfee0_0320, 4, (2 << 17) | 0xec, 0);
        assert_eq!(p.msr_for(1, 0x6e0, Some(5000), 0), Answer::Written);
        assert_eq!(p.next_event_for(1), Some(5000));
        assert_eq!(p.next_event_for(0), None);

        p.mmio_write_for(0, 0xfee0_0310, 4, 1 << 24, 0);
        p.mmio_write_for(0, 0xfee0_0300, 4, (6 << 8) | 0x80, 0);
        assert_eq!(
            p.take_notifications(),
            [Notification {
                cpu: 1,
                event: crate::interrupts::CpuEvent::Startup(0x80),
            }]
        );
    }

    #[test]
    fn local_apic_timer_and_serial_through_the_io_apic() {
        let mut p = pc();
        // The 8259 masked; the local APIC on; COM1 on vector 0x34.
        p.write(0x21, 1, 0xff, 0);
        assert_eq!(p.read(0x21, 1, 0), 0xff);
        p.mmio_write(0xfee0_00f0, 4, 0x1ff, 0);
        p.mmio_write(0xfec0_0000, 4, 0x18, 0);
        p.mmio_write(0xfec0_0010, 4, 0x34, 0);
        p.write(COM1 + 1, 1, 0x02, 0);
        p.write(COM1 + 4, 1, 0x08, 0);
        assert!(p.interrupt_pending());
        assert_eq!(p.acknowledge(), Some(0x34));
        p.mmio_write(0xfee0_00b0, 4, 0, 0);
        // A one-shot timer, divide by 1 at 100 MHz: 10 ns a count.
        p.mmio_write(0xfee0_03e0, 4, 0xb, 0);
        p.mmio_write(0xfee0_0320, 4, 0xef, 0);
        p.mmio_write(0xfee0_0380, 4, 100, 1000);
        assert_eq!(p.next_event(), Some(2000));
        // Both timers: the nearer wins.
        p.write(0x43, 1, 0x34, 1000);
        p.write(0x40, 1, 1, 1000);
        p.write(0x40, 1, 0, 1000);
        assert_eq!(p.next_event(), Some(CLOCK.tsc_at(1)));
        p.write(0x40, 1, 0xff, 1000);
        p.write(0x40, 1, 0xff, 1000);
        assert_eq!(p.next_event(), Some(2000));
        p.update(2000);
        assert_eq!(p.acknowledge(), Some(0xef));
    }

    #[test]
    fn acpi_power_management() {
        let mut p = pc();
        assert_eq!(p.read(0x604, 2, 0), 1, "SCI_EN");
        let pm = p.read(0x608, 4, 1000 + 1_000_000_000);
        assert_eq!(pm, PM_TIMER_HZ as u32);
        assert_eq!(p.write(0x604, 2, 5 << 10, 0), Effect::None);
        assert_eq!(
            p.write(0x604, 2, (5 << 10) | (1 << 13), 0),
            Effect::PowerOff
        );
    }

    #[test]
    fn pic_and_pit_read_back() {
        let mut p = pc();
        p.write(0x21, 1, 0xfb, 0);
        p.write(0xa1, 1, 0xfe, 0);
        assert_eq!(p.read(0x21, 1, 0), 0xfb);
        assert_eq!(p.read(0xa1, 1, 0), 0xfe);
        // Channel 0, low/high, mode 2, 1000: 990 ten ticks later.
        let start = CLOCK.tsc_at(0);
        p.write(0x43, 1, 0x34, start);
        p.write(0x40, 1, 0xe8, start);
        p.write(0x40, 1, 0x03, start);
        assert_eq!(p.read(0x40, 1, CLOCK.tsc_at(10)), 0xde);
        assert_eq!(p.read(0x40, 1, CLOCK.tsc_at(10)), 0x03);
    }

    #[test]
    fn virtio_console_end_to_end() {
        use crate::virtio::console::Console;
        use crate::virtio::testing::{Driver, Ram};
        use alloc::boxed::Box;

        let mut p = pc();
        // The local APIC on, I/O APIC pin 16 level-triggered, vector 0x41.
        p.mmio_write(0xfee0_00f0, 4, 0x1ff, 0);
        p.mmio_write(0xfec0_0000, 4, 0x30, 0);
        p.mmio_write(0xfec0_0010, 4, 0xa041, 0);
        let mut devices = Devices::new();
        devices.add(Box::new(Console::new())).unwrap();
        p.attach(devices);
        let base = crate::virtio::MMIO_BASE;
        assert_eq!(p.mmio_read(base, 4, 0), 0x7472_6976);
        assert_eq!(p.mmio_read(base + 8, 4, 0), 3);
        // The driver's start-up, with the transmit queue at 0x4000.
        let mut tx = Driver::at(0x4000, 4);
        tx.avail = 0x5000;
        tx.used = 0x6000;
        for (reg, v) in [
            (0x70, 1),
            (0x70, 3),
            (0x24, 1),
            (0x20, 1),
            (0x70, 0xb),
            (0x30, 1),
            (0x38, 4),
            (0x80, 0x4000),
            (0x90, 0x5000),
            (0xa0, 0x6000),
            (0x44, 1),
            (0x70, 0xf),
        ] {
            p.mmio_write(base + reg, 4, v, 0);
        }
        assert_eq!(p.mmio_read(base + 0x70, 4, 0), 0xf);
        let mut ram = Ram::new(0x10000);
        ram.put(0x8000, b"hi\r\n");
        tx.chain(&mut ram, 0, &[(0x8000, 4, false)]);
        p.mmio_write(base + 0x50, 4, 1, 0);
        p.service(&mut ram);
        // Line 16 rose.
        assert!(p.interrupt_pending());
        assert_eq!(p.acknowledge(), Some(0x41));
        assert_eq!(p.take_output(), Some(Ok(String::from("hi"))));
        assert_eq!(p.take_output(), None);
        // Acknowledged in the device, then the EOI: it stays quiet.
        p.mmio_write(base + 0x64, 4, 1, 0);
        p.service(&mut ram);
        p.mmio_write(0xfee0_00b0, 4, 0, 0);
        assert!(!p.interrupt_pending());
        // A buffer outside guest RAM breaks the device, and says so.
        tx.chain(&mut ram, 1, &[(0x10_0000, 4, false)]);
        p.mmio_write(base + 0x50, 4, 1, 0);
        p.service(&mut ram);
        assert_eq!(
            p.take_output(),
            Some(Err(String::from(
                "virtio-console: output outside guest RAM; the device needs a reset"
            )))
        );
        assert!(p.interrupt_pending());
        // Not polled: no events of its own.
        assert_eq!(p.next_event(), None);
    }

    #[test]
    fn network_cards_are_polled() {
        use crate::virtio::net::{Link, Net};
        use alloc::boxed::Box;
        use alloc::vec::Vec;

        #[derive(Debug)]
        struct Silent;
        impl Link for Silent {
            fn send(&mut self, _frame: &[u8]) {}
            fn receive(&mut self) -> Option<Vec<u8>> {
                None
            }
        }
        let mut silent = Silent;
        silent.send(&[]);
        assert_eq!(silent.receive(), None);
        let mut p = pc();
        let mut devices = Devices::new();
        devices
            .add(Box::new(Net::new([2, 0, 0, 0, 0, 1], Box::new(silent))))
            .unwrap();
        p.attach(devices);
        p.update(5000);
        assert_eq!(p.next_event(), Some(5000 + 1_000_000));
        assert_eq!(p.next_event_for(0), Some(5000 + 1_000_000));
        // The timer, when sooner, comes first.
        p.write(0x43, 1, 0x34, 5000);
        p.write(0x40, 1, 10, 5000);
        p.write(0x40, 1, 0, 5000);
        let due = p.next_event_for(0).unwrap();
        assert!(due < 5000 + 1_000_000);
    }
}
