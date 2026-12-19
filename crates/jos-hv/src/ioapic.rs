// SPDX-License-Identifier: BSD-3-Clause
//! The guest's I/O APIC: 24 interrupt input pins, each with a
//! redirection entry that turns the pin's activity into a [`Message`]
//! for the local APICs, at [`BASE`] like every PC's first I/O APIC.
//!
//! An 82093AA-style version 0x11 part: the index/data window
//! (IOREGSEL at 0x00, IOWIN at 0x10), the ID, version and arbitration
//! registers, and the redirection table. Edge-triggered pins send on a
//! rising edge; level-triggered pins send while asserted and set the
//! remote IRR bit until the local APIC broadcasts the vector's end of
//! interrupt ([`IoApic::eoi`]), then send again if still asserted.
//! Masked pins send nothing; an edge that arrives masked is lost, a level
//! is sent when unmasked. Pin inputs are taken as asserted or not:
//! polarity is the OS's description of the wire, which here is logical.
//! The EOI register of version 0x20 parts is accepted too.

use alloc::vec::Vec;

use crate::lapic::{Delivery, Destination, Message};

/// The architectural address of the first I/O APIC.
pub const BASE: u64 = 0xfec0_0000;
/// Its interrupt inputs (global system interrupts 0-23).
pub const PINS: u8 = 24;

const IOREGSEL: u64 = 0x00;
const IOWIN: u64 = 0x10;
const IOEOI: u64 = 0x40;

const REG_ID: u8 = 0x00;
const REG_VERSION: u8 = 0x01;
const REG_ARBITRATION: u8 = 0x02;
const REG_REDIRECTION: u8 = 0x10;

const VERSION_VALUE: u32 = 0x11 | ((PINS as u32 - 1) << 16);

const MASKED: u64 = 1 << 16;
const LEVEL: u64 = 1 << 15;
const REMOTE_IRR: u64 = 1 << 14;
const LOGICAL: u64 = 1 << 11;
/// What the OS may write: vector, delivery mode, destination mode,
/// polarity, trigger mode, mask, destination.
const WRITABLE: u64 = 0xff00_0000_0000_0000 | MASKED | LEVEL | (1 << 13) | LOGICAL | 0x7ff;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoApic {
    id: u8,
    select: u8,
    redirection: [u64; PINS as usize],
    /// The pins' input levels.
    lines: u32,
}

impl IoApic {
    /// An I/O APIC with APIC ID `id`, every pin masked.
    pub fn new(id: u8) -> Self {
        IoApic {
            id,
            select: 0,
            redirection: [MASKED; PINS as usize],
            lines: 0,
        }
    }

    fn entry(&self, pin: u8) -> u64 {
        self.redirection
            .get(usize::from(pin))
            .copied()
            .unwrap_or(MASKED)
    }

    fn set_entry(&mut self, pin: u8, value: u64) {
        if let Some(e) = self.redirection.get_mut(usize::from(pin)) {
            *e = value;
        }
    }

    fn line(&self, pin: u8) -> bool {
        pin < PINS && self.lines & (1 << pin) != 0
    }

    /// The message pin `pin`'s entry sends.
    fn message(&self, pin: u8) -> Message {
        let e = self.entry(pin);
        let dest = (e >> 56) as u8;
        Message {
            vector: e as u8,
            delivery: Delivery::from_bits((e >> 8) as u32),
            level: e & LEVEL != 0,
            level_assert: true,
            destination: if e & LOGICAL != 0 {
                Destination::Logical(dest)
            } else {
                Destination::Physical(dest)
            },
        }
    }

    /// A level-triggered pin that is asserted, unmasked and not waiting
    /// for an EOI sends (and then waits).
    fn send_level(&mut self, pin: u8) -> Option<Message> {
        let e = self.entry(pin);
        if e & (LEVEL | MASKED | REMOTE_IRR) != LEVEL || !self.line(pin) {
            return None;
        }
        self.set_entry(pin, e | REMOTE_IRR);
        Some(self.message(pin))
    }

    /// Drive pin `pin` to `level`: the message to deliver, if that sends
    /// one.
    pub fn set_line(&mut self, pin: u8, level: bool) -> Option<Message> {
        if pin >= PINS {
            return None;
        }
        let rising = level && !self.line(pin);
        if level {
            self.lines |= 1 << pin;
        } else {
            self.lines &= !(1 << pin);
        }
        let e = self.entry(pin);
        if e & LEVEL != 0 {
            self.send_level(pin)
        } else if rising && e & MASKED == 0 {
            Some(self.message(pin))
        } else {
            None
        }
    }

    /// A local APIC ended level-triggered `vector`: the pins that were
    /// waiting for it may send again.
    pub fn eoi(&mut self, vector: u8) -> Vec<Message> {
        let mut out = Vec::new();
        for pin in 0..PINS {
            let e = self.entry(pin);
            if e & REMOTE_IRR != 0 && e as u8 == vector {
                self.set_entry(pin, e & !REMOTE_IRR);
                out.extend(self.send_level(pin));
            }
        }
        out
    }

    /// Is pin `pin` routed, unmasked, as ExtINT (the 8259 through the
    /// I/O APIC: a virtual wire)?
    pub fn extint(&self, pin: u8) -> bool {
        self.entry(pin) & (MASKED | (7 << 8)) == 7 << 8
    }

    fn read_register(&self) -> u32 {
        match self.select {
            REG_ID => u32::from(self.id & 0xf) << 24,
            REG_VERSION => VERSION_VALUE,
            REG_ARBITRATION => u32::from(self.id & 0xf) << 24,
            r if r >= REG_REDIRECTION => {
                let e = self.entry((r - REG_REDIRECTION) / 2);
                if r & 1 == 0 {
                    e as u32
                } else {
                    (e >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_register(&mut self, value: u32) -> Option<Message> {
        match self.select {
            REG_ID => {
                self.id = ((value >> 24) & 0xf) as u8;
                None
            }
            r if r >= REG_REDIRECTION => {
                let pin = (r - REG_REDIRECTION) / 2;
                let old = self.entry(pin);
                let new = if r & 1 == 0 {
                    (old & !0xffff_ffff) | u64::from(value)
                } else {
                    (old & 0xffff_ffff) | (u64::from(value) << 32)
                };
                let mut e = (old & !WRITABLE) | (new & WRITABLE);
                if e & LEVEL == 0 {
                    e &= !REMOTE_IRR;
                }
                self.set_entry(pin, e);
                // Unmasking (or making level) an asserted pin sends.
                self.send_level(pin)
            }
            _ => None,
        }
    }

    /// A load of `size` bytes at `offset` in its registers.
    pub fn mmio_read(&self, offset: u64, size: u8) -> u64 {
        let value = match offset {
            IOREGSEL => u32::from(self.select),
            IOWIN => self.read_register(),
            _ => 0,
        };
        match size {
            1 => u64::from(value & 0xff),
            2 => u64::from(value & 0xffff),
            _ => u64::from(value),
        }
    }

    /// A store at `offset` in its registers: messages to deliver.
    pub fn mmio_write(&mut self, offset: u64, value: u64) -> Vec<Message> {
        match offset {
            IOREGSEL => {
                self.select = value as u8;
                Vec::new()
            }
            IOWIN => self.write_register(value as u32).into_iter().collect(),
            IOEOI => self.eoi(value as u8),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(io: &mut IoApic, reg: u8, value: u32) -> Vec<Message> {
        io.mmio_write(IOREGSEL, u64::from(reg));
        io.mmio_write(IOWIN, u64::from(value))
    }

    fn read(io: &mut IoApic, reg: u8) -> u32 {
        io.mmio_write(IOREGSEL, u64::from(reg));
        io.mmio_read(IOWIN, 4) as u32
    }

    fn msg(vector: u8, level: bool, destination: Destination) -> Message {
        Message {
            vector,
            delivery: Delivery::Fixed,
            level,
            level_assert: true,
            destination,
        }
    }

    #[test]
    fn identification() {
        let mut io = IoApic::new(1);
        assert_eq!(read(&mut io, REG_ID), 1 << 24);
        assert_eq!(read(&mut io, REG_VERSION), 0x0017_0011);
        assert_eq!(read(&mut io, REG_ARBITRATION), 1 << 24);
        write(&mut io, REG_ID, 0x0500_0000);
        assert_eq!(read(&mut io, REG_ID), 5 << 24);
        assert_eq!(read(&mut io, 0x03), 0);
        assert_eq!(write(&mut io, 0x03, 1), []);
        assert_eq!(io.mmio_read(IOREGSEL, 4), 3);
        assert_eq!(io.mmio_read(IOREGSEL, 1), 3);
        assert_eq!(io.mmio_read(0x20, 2), 0);
        assert_eq!(io.mmio_write(0x20, 0), []);
        // Every entry starts masked; beyond the last, nothing.
        assert_eq!(read(&mut io, 0x10), 1 << 16);
        assert_eq!(read(&mut io, 0x3f), 0);
        assert_eq!(read(&mut io, 0x40), 1 << 16);
        assert_eq!(io.set_line(PINS, true), None);
        let before = io.clone();
        io.set_entry(PINS, 0);
        assert_eq!(io, before);
    }

    #[test]
    fn edge_triggered_pins() {
        let mut io = IoApic::new(1);
        // Pin 2 (the PIT) to vector 0x30, logical destination 1.
        write(&mut io, 0x15, 0x0100_0000);
        write(&mut io, 0x14, 0x0830);
        assert_eq!(read(&mut io, 0x14), 0x0830);
        assert_eq!(read(&mut io, 0x15), 0x0100_0000);
        let m = msg(0x30, false, Destination::Logical(1));
        assert_eq!(io.set_line(2, true), Some(m));
        assert_eq!(io.set_line(2, true), None, "no new edge");
        assert_eq!(io.set_line(2, false), None);
        assert_eq!(io.set_line(2, true), Some(m));
        io.set_line(2, false);
        // Masked: the edge is lost, unmasking sends nothing.
        write(&mut io, 0x14, 0x1_0830);
        assert_eq!(io.set_line(2, true), None);
        assert_eq!(write(&mut io, 0x14, 0x0830), []);
        assert_eq!(io.eoi(0x30), []);
    }

    #[test]
    fn level_triggered_pins() {
        let mut io = IoApic::new(1);
        // Pin 9 masked, level, vector 0x41, physical destination 0.
        write(&mut io, 0x22, 0x1_a041);
        let m = msg(0x41, true, Destination::Physical(0));
        assert_eq!(io.set_line(9, true), None);
        // Unmasking the asserted pin sends; remote IRR shows.
        assert_eq!(write(&mut io, 0x22, 0xa041), [m]);
        assert_eq!(read(&mut io, 0x22), 0xe041);
        // The remote IRR bit is not the OS's to write.
        write(&mut io, 0x22, 0x0000_4041 | (1 << 15));
        assert_eq!(read(&mut io, 0x22), 0xc041);
        write(&mut io, 0x22, 0xa041);
        assert_eq!(io.set_line(9, true), None, "waiting for EOI");
        // EOI of another vector changes nothing; of this one, the pin,
        // still asserted, sends again.
        assert_eq!(io.eoi(0x42), []);
        assert_eq!(io.eoi(0x41), [m]);
        io.set_line(9, false);
        assert_eq!(io.mmio_write(IOEOI, 0x41), []);
        assert_eq!(read(&mut io, 0x22), 0xa041);
        assert_eq!(io.set_line(9, true), Some(m));
        // Made edge-triggered, the remote IRR goes.
        write(&mut io, 0x22, 0x2041);
        assert_eq!(read(&mut io, 0x22), 0x2041);
    }

    #[test]
    fn extint_pin() {
        let mut io = IoApic::new(1);
        assert!(!io.extint(0));
        write(&mut io, 0x10, 0x700);
        assert!(io.extint(0));
        write(&mut io, 0x10, 0x1_0700);
        assert!(!io.extint(0));
        let m = Message {
            vector: 0,
            delivery: Delivery::ExtInt,
            level: false,
            level_assert: true,
            destination: Destination::Physical(0),
        };
        write(&mut io, 0x10, 0x700);
        assert_eq!(io.set_line(0, true), Some(m));
    }
}
