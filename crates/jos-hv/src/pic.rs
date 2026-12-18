// SPDX-License-Identifier: BSD-3-Clause
//! The guest's interrupt controller: the two cascaded 8259A PICs of every
//! PC (ports 0x20/0x21 and 0xA0/0xA1), the slave on the master's line 2.
//!
//! What is modelled is what operating systems use: the initialisation
//! sequence (ICW1-4, with the vector base and auto-EOI), the interrupt
//! mask, specific and non-specific end of interrupt, reading the request
//! and in-service registers, fixed priority, and edge-triggered inputs
//! (the ELCR reads all zeros). Rotation, special mask and poll mode are
//! accepted and ignored.

/// Where the next write to the data port goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Expect {
    #[default]
    Mask,
    Icw2,
    Icw3,
    Icw4,
}

/// One 8259A.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Chip {
    /// Interrupt request register: inputs that rose and wait.
    irr: u8,
    /// In-service register: delivered, not yet ended.
    isr: u8,
    imr: u8,
    /// The input levels, for edge detection.
    lines: u8,
    vector_base: u8,
    auto_eoi: bool,
    read_isr: bool,
    single: bool,
    needs_icw4: bool,
    expect: Expect,
}

/// The lowest set bit, the highest priority (IRQ 0 first).
fn first(bits: u8) -> Option<u8> {
    (bits != 0).then(|| bits.trailing_zeros() as u8)
}

impl Chip {
    fn set_line(&mut self, irq: u8, level: bool) {
        let bit = 1u8 << (irq & 7);
        if level && self.lines & bit == 0 {
            self.irr |= bit;
        }
        if level {
            self.lines |= bit;
        } else {
            self.lines &= !bit;
        }
    }

    /// The input that would be delivered, with `irr` as the requests:
    /// the highest-priority unmasked one, if it outranks everything in
    /// service.
    fn best(&self, irr: u8) -> Option<u8> {
        let irq = first(irr & !self.imr)?;
        match first(self.isr) {
            Some(busy) if busy <= irq => None,
            _ => Some(irq),
        }
    }

    fn accept(&mut self, irq: u8) -> u8 {
        let bit = 1u8 << (irq & 7);
        self.irr &= !bit;
        if !self.auto_eoi {
            self.isr |= bit;
        }
        self.vector_base | (irq & 7)
    }

    fn write_command(&mut self, value: u8) {
        if value & 0x10 != 0 {
            // ICW1: start over. The edge detectors keep their levels, so
            // a line already high must fall and rise again.
            self.irr = 0;
            self.isr = 0;
            self.imr = 0;
            self.auto_eoi = false;
            self.read_isr = false;
            self.single = value & 0x02 != 0;
            self.needs_icw4 = value & 0x01 != 0;
            self.expect = Expect::Icw2;
        } else if value & 0x08 != 0 {
            // OCW3: which register the command port reads.
            if value & 0x02 != 0 {
                self.read_isr = value & 0x01 != 0;
            }
        } else {
            // OCW2: end of interrupt, non-specific (001, 101) or specific
            // (011, 111); priority commands are ignored.
            match value >> 5 {
                1 | 5 => {
                    if let Some(irq) = first(self.isr) {
                        self.isr &= !(1 << irq);
                    }
                }
                3 | 7 => self.isr &= !(1 << (value & 7)),
                _ => {}
            }
        }
    }

    fn write_data(&mut self, value: u8) {
        self.expect = match self.expect {
            Expect::Mask => {
                self.imr = value;
                Expect::Mask
            }
            Expect::Icw2 => {
                self.vector_base = value & 0xf8;
                if !self.single {
                    Expect::Icw3
                } else if self.needs_icw4 {
                    Expect::Icw4
                } else {
                    Expect::Mask
                }
            }
            Expect::Icw3 if self.needs_icw4 => Expect::Icw4,
            Expect::Icw3 => Expect::Mask,
            Expect::Icw4 => {
                self.auto_eoi = value & 0x02 != 0;
                Expect::Mask
            }
        };
    }

    fn read_command(&self) -> u8 {
        if self.read_isr {
            self.isr
        } else {
            self.irr
        }
    }
}

/// The master/slave pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pic {
    master: Chip,
    slave: Chip,
}

/// The master's input the slave is wired to.
const CASCADE: u8 = 2;

impl Pic {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drive input `irq` (0-15) to `level`; a rising edge requests.
    pub fn set_irq(&mut self, irq: u8, level: bool) {
        if irq < 8 {
            self.master.set_line(irq, level);
        } else {
            self.slave.set_line(irq - 8, level);
        }
    }

    /// A pulse on `irq`: a rising and a falling edge.
    pub fn pulse(&mut self, irq: u8) {
        self.set_irq(irq, true);
        self.set_irq(irq, false);
    }

    /// The master's requests, with the slave's output on line 2 (taken
    /// as a level, so a second slave request is not lost while the first
    /// is in service).
    fn master_irr(&self) -> u8 {
        let slave = self.slave.best(self.slave.irr).is_some();
        (self.master.irr & !(1 << CASCADE)) | (u8::from(slave) << CASCADE)
    }

    /// Is the interrupt output to the CPU asserted?
    pub fn pending(&self) -> bool {
        self.master.best(self.master_irr()).is_some()
    }

    /// The CPU's acknowledge cycle: the vector of the interrupt it takes,
    /// now in service.
    pub fn acknowledge(&mut self) -> Option<u8> {
        let irq = self.master.best(self.master_irr())?;
        // The cascade line is only raised when the slave has a candidate.
        match self.slave.best(self.slave.irr) {
            Some(from_slave) if irq == CASCADE => {
                self.master.accept(CASCADE);
                Some(self.slave.accept(from_slave))
            }
            _ => Some(self.master.accept(irq)),
        }
    }

    /// `in` from one of the four ports.
    pub fn read(&self, port: u16) -> u8 {
        match port {
            0x20 => self.master.read_command(),
            0x21 => self.master.imr,
            0xa0 => self.slave.read_command(),
            0xa1 => self.slave.imr,
            _ => 0xff,
        }
    }

    /// `out` to one of the four ports.
    pub fn write(&mut self, port: u16, value: u8) {
        match port {
            0x20 => self.master.write_command(value),
            0x21 => self.master.write_data(value),
            0xa0 => self.slave.write_command(value),
            0xa1 => self.slave.write_data(value),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux's `init_8259A`: vectors 0x30 and 0x38, cascade on 2.
    fn linux() -> Pic {
        let mut p = Pic::new();
        for (port, value) in [
            (0x21, 0xff),
            (0xa1, 0xff),
            (0x20, 0x11),
            (0x21, 0x30),
            (0x21, 0x04),
            (0x21, 0x01),
            (0xa0, 0x11),
            (0xa1, 0x38),
            (0xa1, 0x02),
            (0xa1, 0x01),
            (0x21, 0x00),
            (0xa1, 0x00),
        ] {
            p.write(port, value);
        }
        p
    }

    #[test]
    fn mask_reads_back() {
        let mut p = Pic::new();
        p.write(0x21, 0x5a);
        p.write(0xa1, 0xa5);
        assert_eq!(p.read(0x21), 0x5a);
        assert_eq!(p.read(0xa1), 0xa5);
        assert_eq!(p.read(0x22), 0xff);
        p.write(0x22, 0);
    }

    #[test]
    fn edge_delivery_and_eoi() {
        let mut p = linux();
        assert!(!p.pending());
        p.set_irq(4, true);
        assert!(p.pending());
        // A level that stays high is one request.
        p.set_irq(4, true);
        assert_eq!(p.acknowledge(), Some(0x34));
        assert!(!p.pending());
        // In service: IRR 0, ISR bit 4 through OCW3.
        p.write(0x20, 0x0b);
        assert_eq!(p.read(0x20), 0x10);
        p.write(0x20, 0x0a);
        assert_eq!(p.read(0x20), 0);
        // A lower-priority request waits for the EOI; a higher one not.
        p.pulse(5);
        assert!(!p.pending());
        p.pulse(0);
        assert_eq!(p.acknowledge(), Some(0x30));
        p.write(0x20, 0x60); // specific EOI of IRQ 0
        p.write(0x20, 0x20); // non-specific: IRQ 4
        assert_eq!(p.acknowledge(), Some(0x35));
        p.write(0x20, 0x20);
        p.write(0x20, 0x20); // nothing in service: harmless
        p.write(0x20, 0xc0); // set priority: ignored
        assert_eq!(p.acknowledge(), None);
        // Fall and rise again: a second request.
        p.set_irq(4, false);
        p.set_irq(4, true);
        assert!(p.pending());
    }

    #[test]
    fn masked_requests_wait() {
        let mut p = linux();
        p.write(0x21, 0x01);
        p.pulse(0);
        assert!(!p.pending());
        p.write(0x20, 0x0a);
        assert_eq!(p.read(0x20), 0x01);
        p.write(0x21, 0x00);
        assert_eq!(p.acknowledge(), Some(0x30));
    }

    #[test]
    fn slave_through_cascade() {
        let mut p = linux();
        p.pulse(8);
        p.pulse(12);
        assert_eq!(p.acknowledge(), Some(0x38));
        // IRQ 12 is lower priority than 8 in service on the slave.
        assert!(!p.pending());
        p.write(0xa0, 0x60);
        p.write(0x20, 0x62);
        assert_eq!(p.acknowledge(), Some(0x3c));
        p.write(0xa0, 0x20);
        p.write(0x20, 0x20);
        assert!(!p.pending());
        assert_eq!(p.read(0xa0), 0);
        // A slave request is masked by the master's IR2 too.
        p.write(0x21, 0x04);
        p.pulse(9);
        assert!(!p.pending());
        p.set_irq(9, false);
    }

    #[test]
    fn auto_eoi_and_single_mode() {
        let mut p = Pic::new();
        // Single, no ICW4: ICW2 is the last word.
        p.write(0x20, 0x12);
        p.write(0x21, 0x48);
        p.write(0x21, 0xfe);
        assert_eq!(p.read(0x21), 0xfe);
        // Cascade without ICW4: ICW3 is the last.
        p.write(0x20, 0x10);
        p.write(0x21, 0x20);
        p.write(0x21, 0x04);
        p.write(0x21, 0x00);
        assert_eq!(p.read(0x21), 0);
        // Single with ICW4 and auto-EOI: nothing stays in service.
        p.write(0x20, 0x13);
        p.write(0x21, 0x50);
        p.write(0x21, 0x03);
        p.write(0x21, 0x00);
        p.pulse(1);
        assert_eq!(p.acknowledge(), Some(0x51));
        p.write(0x20, 0x0b);
        assert_eq!(p.read(0x20), 0);
        // OCW3 without the read bit keeps the selection.
        p.write(0x20, 0x08);
        assert_eq!(p.read(0x20), 0);
    }

    #[test]
    fn slave_gone_before_acknowledge() {
        let mut p = linux();
        p.pulse(10);
        assert!(p.pending());
        // Masked on the slave before the CPU acknowledges: nothing.
        p.write(0xa1, 0x04);
        assert_eq!(p.acknowledge(), None);
    }
}
