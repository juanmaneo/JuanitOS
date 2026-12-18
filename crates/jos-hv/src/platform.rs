// SPDX-License-Identifier: BSD-3-Clause
//! The guest's PC: the I/O port bus and the legacy devices on it, all
//! driven by the host's time-stamp counter.
//!
//! | ports          | device                                            |
//! |----------------|---------------------------------------------------|
//! | 0x20-21, A0-A1 | [`crate::pic`]: the 8259 pair                     |
//! | 0x40-0x43      | [`crate::pit`]: the 8254 timer                    |
//! | 0x61           | port B: PIT channel 2 gate and output, refresh    |
//! | 0x64           | keyboard controller: only its reset command       |
//! | 0x70-0x71      | [`crate::rtc`]: the CMOS clock                    |
//! | 0x3F8-0x3FF    | [`crate::uart`]: COM1                             |
//! | 0xE9           | the Bochs/QEMU debug console (output only)        |
//! | 0x4D0-0x4D1    | ELCR: every ISA interrupt edge-triggered          |
//! | 0xCF8, 0xCFC   | PCI configuration: a bus with no device on it     |
//! | 0xCF9          | reset control                                     |
//!
//! Every other port is an empty ISA bus: reads are all ones, writes
//! vanish (port 0x80, the POST-code and delay port, among them). The
//! same goes for physical memory above RAM: no device is mapped there,
//! so a probe (say, of a chipset register the kernel knows from real
//! hardware) reads all ones, which drivers take for "nothing here".

use alloc::string::String;

use crate::guest_io::GuestConsole;
use crate::pic::Pic;
use crate::pit::{Pit, PIT_HZ};
use crate::rtc::{DateTime, Rtc};
use crate::uart::Uart;

pub const COM1: u16 = 0x3f8;
pub const DEBUGCON: u16 = 0xe9;
const COM1_IRQ: u8 = 4;
const PCI_ADDRESS: u16 = 0xcf8;
const PCI_DATA: u16 = 0xcfc;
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

    /// PIT ticks at `tsc`. A clock without a frequency stands still.
    pub fn pit_ticks(&self, tsc: u64) -> u64 {
        (self.since(tsc) * u128::from(PIT_HZ))
            .checked_div(u128::from(self.hz))
            .unwrap_or(0) as u64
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

#[derive(Debug, Clone)]
pub struct Platform {
    clock: Clock,
    pic: Pic,
    pit: Pit,
    rtc: Rtc,
    uart: Uart,
    console: GuestConsole,
    /// Port 0x61 bits 0-3: channel 2 gate, speaker data, parity and
    /// channel-check enables.
    port_b: u8,
    pci_address: u32,
}

impl Platform {
    /// A PC whose clock reads `now` at TSC value `clock.start`.
    pub fn new(clock: Clock, now: DateTime) -> Self {
        Platform {
            clock,
            pic: Pic::new(),
            pit: Pit::new(),
            rtc: Rtc::new(now),
            uart: Uart::new(),
            console: GuestConsole::new(),
            port_b: 0,
            pci_address: 0,
        }
    }

    /// `in` of `size` bytes from `port` at TSC value `tsc`.
    pub fn read(&mut self, port: u16, size: u8, tsc: u64) -> u32 {
        let value = match port {
            PCI_ADDRESS if size == 4 => self.pci_address,
            // No device answers: the bus floats high.
            PCI_DATA..=0xcff => u32::MAX,
            _ => {
                let mut v = 0u32;
                for i in 0..size.min(4) {
                    let byte = self.read_byte(port.wrapping_add(u16::from(i)), tsc);
                    v |= u32::from(byte) << (8 * i);
                }
                v
            }
        };
        self.sync();
        value & mask(size)
    }

    fn read_byte(&mut self, port: u16, tsc: u64) -> u8 {
        let ticks = self.clock.pit_ticks(tsc);
        match port {
            0x20 | 0x21 | 0xa0 | 0xa1 => self.pic.read(port),
            0x40..=0x43 => self.pit.read(port, ticks),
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
        let effect = match port {
            PCI_ADDRESS if size == 4 => {
                self.pci_address = value & 0x8fff_fffc;
                Effect::None
            }
            PCI_DATA..=0xcff => Effect::None,
            _ => {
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
            }
        };
        self.sync();
        effect
    }

    fn write_byte(&mut self, port: u16, value: u8, tsc: u64) -> Effect {
        let ticks = self.clock.pit_ticks(tsc);
        match port {
            0x20 | 0x21 | 0xa0 | 0xa1 => self.pic.write(port, value),
            0x40..=0x43 => self.pit.write(port, value, ticks),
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
        self.pic.set_irq(COM1_IRQ, self.uart.irq());
    }

    /// Bring time-driven devices up to `tsc`: timer interrupts that are
    /// due are raised.
    pub fn update(&mut self, tsc: u64) {
        if self.pit.take_irq0(self.clock.pit_ticks(tsc)) {
            self.pic.pulse(0);
        }
        self.sync();
    }

    /// Does the PIC want the CPU's attention?
    pub fn interrupt_pending(&self) -> bool {
        self.pic.pending()
    }

    /// The vector of the interrupt the CPU takes now.
    pub fn acknowledge(&mut self) -> Option<u8> {
        let vector = self.pic.acknowledge();
        self.sync();
        vector
    }

    /// A load of `size` bytes from device memory at `gpa`.
    pub fn mmio_read(&mut self, _gpa: u64, size: u8) -> u64 {
        match size {
            1 => 0xff,
            2 => 0xffff,
            4 => 0xffff_ffff,
            _ => u64::MAX,
        }
    }

    /// A store of `size` bytes of `value` to device memory at `gpa`.
    pub fn mmio_write(&mut self, _gpa: u64, _size: u8, _value: u64) {}

    /// The TSC value at which a device next has something to say.
    pub fn next_event(&self) -> Option<u64> {
        self.pit.next_irq0().map(|ticks| self.clock.tsc_at(ticks))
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
        let zero = Clock { start: 5, hz: 0 };
        assert_eq!(zero.pit_ticks(10), 0);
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
        assert_eq!(p.read(0x60, 1, 0), 0xff);
        assert_eq!(p.read(0x64, 2, 0), 0xffff);
        assert_eq!(p.read(0x4d0, 1, 0), 0);
        assert_eq!(p.write(0x80, 1, 0x55, 0), Effect::None);
        assert_eq!(p.write(0xcf8, 4, 0x8000_f8ff, 0), Effect::None);
        assert_eq!(p.read(0xcf8, 4, 0), 0x8000_f8fc);
        assert_eq!(p.read(0xcfc, 4, 0), u32::MAX);
        assert_eq!(p.read(0xcfe, 2, 0), 0xffff);
        assert_eq!(p.write(0xcfc, 4, 0, 0), Effect::None);
        assert_eq!(p.read(0xcf8, 1, 0), 0xff);
        assert_eq!(p.write(0xcf9, 1, 0x02, 0), Effect::None);
        assert_eq!(p.write(0xcf9, 1, 0x06, 0), Effect::Reset);
        assert_eq!(p.write(0x64, 1, 0xd1, 0), Effect::None);
        assert_eq!(p.write(0x64, 1, 0xfe, 0), Effect::Reset);
        // A 16-bit write spanning a reset port still resets.
        assert_eq!(p.write(0x63, 2, 0xfe00, 0), Effect::Reset);
        assert_eq!(p.acknowledge(), None);
    }

    #[test]
    fn empty_device_memory() {
        let mut p = pc();
        assert_eq!(p.mmio_read(0xfed8_03c0, 1), 0xff);
        assert_eq!(p.mmio_read(0xfed8_03c0, 2), 0xffff);
        assert_eq!(p.mmio_read(0xfed8_03c0, 4), 0xffff_ffff);
        assert_eq!(p.mmio_read(0xfed8_03c0, 8), u64::MAX);
        p.mmio_write(0xfed0_0000, 4, 1);
        assert_eq!(p.mmio_read(0xfed0_0000, 4), 0xffff_ffff);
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
}
