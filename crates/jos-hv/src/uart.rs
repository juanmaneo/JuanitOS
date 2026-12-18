// SPDX-License-Identifier: BSD-3-Clause
//! The guest's serial port: a 16550A UART, as COM1 at 0x3F8 on IRQ 4.
//!
//! Transmission is instant: a byte written to the transmit register is
//! handed to the caller (the guest console) and the register is empty
//! again, so the line status always says "transmitter empty" and a
//! guest driving the port by interrupts gets its "transmitter empty"
//! interrupt straight back. There is no line to receive from yet, except
//! in loopback mode, where transmitted bytes come back, as the drivers'
//! self-tests expect. The FIFOs are reported (so Linux finds a 16550A)
//! but hold at most the one looped-back byte.
//!
//! As on a PC, the interrupt reaches the PIC only while the modem
//! control register's OUT2 is set, and never in loopback mode.

/// Register offsets from the base port.
const DATA: u16 = 0;
const IER: u16 = 1;
const IIR_FCR: u16 = 2;
const LCR: u16 = 3;
const MCR: u16 = 4;
const LSR: u16 = 5;
const MSR: u16 = 6;
const SCRATCH: u16 = 7;

const LCR_DLAB: u8 = 0x80;
const IER_RX: u8 = 0x01;
const IER_THR: u8 = 0x02;
const MCR_OUT2: u8 = 0x08;
const MCR_LOOP: u8 = 0x10;
/// Line status: transmit holding register and transmitter empty.
const LSR_EMPTY: u8 = 0x60;
const LSR_DATA: u8 = 0x01;
const IIR_NONE: u8 = 0x01;
const IIR_THR: u8 = 0x02;
const IIR_RX: u8 = 0x04;
const IIR_FIFO: u8 = 0xc0;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uart {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scratch: u8,
    divisor: u16,
    fifo: bool,
    /// The "transmitter empty" interrupt is pending.
    thr_pending: bool,
    received: Option<u8>,
}

impl Uart {
    pub fn new() -> Self {
        Self::default()
    }

    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    /// The highest-priority interrupt identification.
    fn interrupt_id(&self) -> u8 {
        if self.ier & IER_RX != 0 && self.received.is_some() {
            IIR_RX
        } else if self.ier & IER_THR != 0 && self.thr_pending {
            IIR_THR
        } else {
            IIR_NONE
        }
    }

    /// The level of the interrupt line to the PIC.
    pub fn irq(&self) -> bool {
        self.interrupt_id() != IIR_NONE && self.mcr & (MCR_OUT2 | MCR_LOOP) == MCR_OUT2
    }

    /// `in` from register `offset`.
    pub fn read(&mut self, offset: u16) -> u8 {
        match offset {
            DATA if self.dlab() => self.divisor.to_le_bytes()[0],
            DATA => self.received.take().unwrap_or(0),
            IER if self.dlab() => self.divisor.to_le_bytes()[1],
            IER => self.ier,
            IIR_FCR => {
                let id = self.interrupt_id();
                // Reading the identification acknowledges "empty".
                if id == IIR_THR {
                    self.thr_pending = false;
                }
                id | if self.fifo { IIR_FIFO } else { 0 }
            }
            LCR => self.lcr,
            MCR => self.mcr,
            LSR => LSR_EMPTY | if self.received.is_some() { LSR_DATA } else { 0 },
            MSR if self.mcr & MCR_LOOP != 0 => {
                // DTR -> DSR, RTS -> CTS, OUT1 -> RI, OUT2 -> DCD.
                let m = self.mcr;
                ((m & 0x01) << 5) | ((m & 0x02) << 3) | ((m & 0x04) << 4) | ((m & 0x08) << 4)
            }
            // Carrier, data set ready, clear to send: a cable is there.
            MSR => 0xb0,
            SCRATCH => self.scratch,
            _ => 0xff,
        }
    }

    /// `out` to register `offset`. Returns the byte transmitted, if any.
    pub fn write(&mut self, offset: u16, value: u8) -> Option<u8> {
        match offset {
            DATA if self.dlab() => self.divisor = (self.divisor & 0xff00) | u16::from(value),
            DATA => {
                self.thr_pending = true;
                if self.mcr & MCR_LOOP != 0 {
                    self.received = Some(value);
                } else {
                    return Some(value);
                }
            }
            IER if self.dlab() => {
                self.divisor = (self.divisor & 0x00ff) | (u16::from(value) << 8);
            }
            IER => {
                // Enabling the interrupt while the register is empty
                // raises it at once, as a 16550 does.
                if value & IER_THR != 0 && self.ier & IER_THR == 0 {
                    self.thr_pending = true;
                }
                self.ier = value & 0x0f;
            }
            IIR_FCR => {
                self.fifo = value & 0x01 != 0;
                if value & 0x02 != 0 {
                    self.received = None;
                }
            }
            LCR => self.lcr = value,
            MCR => self.mcr = value & 0x1f,
            SCRATCH => self.scratch = value,
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polled_output() {
        let mut u = Uart::new();
        // Linux's early_serial_init: 8N1, 115200 baud.
        u.write(LCR, 0x83);
        u.write(DATA, 0x01);
        u.write(IER, 0x00);
        assert_eq!(u.read(DATA), 0x01);
        assert_eq!(u.read(IER), 0x00);
        u.write(LCR, 0x03);
        assert_eq!(u.read(LCR), 0x03);
        assert_eq!(u.read(LSR) & LSR_EMPTY, LSR_EMPTY);
        assert_eq!(u.write(DATA, b'A'), Some(b'A'));
        assert_eq!(u.read(LSR), LSR_EMPTY);
        assert_eq!(u.read(DATA), 0);
        assert!(!u.irq());
        u.write(LSR, 0);
        assert_eq!(u.read(8), 0xff);
    }

    #[test]
    fn linux_autoconfig_finds_a_16550a() {
        let mut u = Uart::new();
        u.write(SCRATCH, 0x55);
        assert_eq!(u.read(SCRATCH), 0x55);
        u.write(IER, 0x0f);
        assert_eq!(u.read(IER), 0x0f);
        u.write(IER, 0xff);
        assert_eq!(u.read(IER), 0x0f, "no XScale UUE bit");
        u.write(IER, 0);
        // Loopback: RTS and OUT2 come back as CTS and DCD.
        u.write(MCR, MCR_LOOP | 0x0a);
        assert_eq!(u.read(MSR) & 0xf0, 0x90);
        u.write(MCR, MCR_LOOP | 0x05);
        assert_eq!(u.read(MSR) & 0xf0, 0x60);
        u.write(MCR, 0xff);
        assert_eq!(u.read(MCR), 0x1f, "no NS clock select");
        u.write(MCR, 0);
        assert_eq!(u.read(MSR), 0xb0);
        // FIFO on: IIR bits 7:6.
        u.write(IIR_FCR, 0x01);
        assert_eq!(u.read(IIR_FCR), 0xc1);
        // LCR 0xbf: no EFR, offset 2 is still the IIR.
        u.write(LCR, 0xbf);
        assert_ne!(u.read(IIR_FCR), 0);
        u.write(IIR_FCR, 0x00);
        u.write(LCR, 0);
        assert_eq!(u.read(IIR_FCR), 0x01);
    }

    #[test]
    fn loopback_bytes_come_back() {
        let mut u = Uart::new();
        u.write(MCR, MCR_LOOP);
        assert_eq!(u.write(DATA, 0x5a), None);
        assert_eq!(u.read(LSR), LSR_EMPTY | LSR_DATA);
        u.write(IER, IER_RX);
        assert_eq!(u.read(IIR_FCR), IIR_RX);
        assert!(!u.irq(), "loopback cuts the line");
        u.write(MCR, MCR_LOOP | MCR_OUT2);
        assert!(!u.irq());
        assert_eq!(u.read(DATA), 0x5a);
        assert_eq!(u.read(LSR), LSR_EMPTY);
        u.write(DATA, 1);
        u.write(IIR_FCR, 0x03);
        assert_eq!(u.read(LSR), LSR_EMPTY);
    }

    #[test]
    fn transmit_interrupts() {
        let mut u = Uart::new();
        u.write(MCR, MCR_OUT2 | 0x03);
        assert!(!u.irq());
        // Linux's THRE test: enabling the interrupt raises it; reading
        // the IIR clears it; enabling it again raises it again.
        u.write(IER, IER_THR);
        assert!(u.irq());
        assert_eq!(u.read(IIR_FCR), IIR_THR);
        assert!(!u.irq());
        assert_eq!(u.read(IIR_FCR), IIR_NONE);
        u.write(IER, 0);
        u.write(IER, IER_THR);
        assert!(u.irq());
        // Each byte sent empties the register again.
        assert_eq!(u.read(IIR_FCR), IIR_THR);
        assert_eq!(u.write(DATA, b'x'), Some(b'x'));
        assert!(u.irq());
        // Without OUT2 the line stays low.
        u.write(MCR, 0x03);
        assert!(!u.irq());
    }
}
