// SPDX-License-Identifier: BSD-3-Clause
//! ACPI fixed hardware: the PM1a event and control blocks and the PM
//! timer, on I/O ports where the guest's FADT says they are (QEMU's
//! PIIX4 layout).
//!
//! | ports       | register                                             |
//! |-------------|------------------------------------------------------|
//! | 0x600-0x601 | PM1 status: write ones to clear (nothing sets them)  |
//! | 0x602-0x603 | PM1 enable                                           |
//! | 0x604-0x605 | PM1 control: SCI_EN always set (no SMI handshake),   |
//! |             | sleep type and enable (S5 powers the machine off)    |
//! | 0x608-0x60B | PM timer: 3.579545 MHz, 32 bits                      |
//!
//! The PM timer is the cheap clock an OS calibrates against or keeps
//! time with; it counts from the platform's clock, the TSC.

/// The PM1a event block (status, then enable), 4 bytes.
pub const PM1_EVENT: u16 = 0x600;
/// The PM1a control block, 2 bytes.
pub const PM1_CONTROL: u16 = 0x604;
/// The PM timer, 4 bytes.
pub const PM_TIMER: u16 = 0x608;
/// The PM timer's rate.
pub const PM_TIMER_HZ: u64 = 3_579_545;
/// The interrupt the SCI would use.
pub const SCI_IRQ: u8 = 9;
/// The sleep type of S5 (soft off), in the DSDT's `_S5` package.
pub const SLP_TYP_S5: u16 = 5;

const SCI_EN: u16 = 1;
const SLP_TYP: u16 = 7 << 10;
const SLP_EN: u16 = 1 << 13;
/// Control bits that keep what is written: BM_RLD and the sleep type.
const CONTROL_KEPT: u16 = (1 << 1) | SLP_TYP;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pm {
    status: u16,
    enable: u16,
    control: u16,
}

fn byte(value: u16, high: bool) -> u8 {
    if high {
        (value >> 8) as u8
    } else {
        value as u8
    }
}

fn set_byte(value: u16, high: bool, byte: u8) -> u16 {
    if high {
        (value & 0x00ff) | (u16::from(byte) << 8)
    } else {
        (value & 0xff00) | u16::from(byte)
    }
}

impl Pm {
    pub fn new() -> Self {
        Self::default()
    }

    /// Does `port` belong here?
    pub fn claims(port: u16) -> bool {
        matches!(port, PM1_EVENT..=0x605 | PM_TIMER..=0x60b)
    }

    /// `in` of one byte; `timer` is the PM timer's count now.
    pub fn read(&self, port: u16, timer: u32) -> u8 {
        let high = port & 1 != 0;
        match port {
            0x600 | 0x601 => byte(self.status, high),
            0x602 | 0x603 => byte(self.enable, high),
            0x604 | 0x605 => byte(self.control | SCI_EN, high),
            PM_TIMER..=0x60b => (timer >> (8 * (port & 3))) as u8,
            _ => 0xff,
        }
    }

    /// `out` of one byte: `true` if it puts the machine in S5.
    pub fn write(&mut self, port: u16, value: u8) -> bool {
        let high = port & 1 != 0;
        match port {
            0x600 | 0x601 => self.status &= !set_byte(0, high, value),
            0x602 | 0x603 => self.enable = set_byte(self.enable, high, value),
            0x604 | 0x605 => {
                let written = set_byte(self.control, high, value);
                self.control = written & CONTROL_KEPT;
                if written & SLP_EN != 0 && (written & SLP_TYP) >> 10 == SLP_TYP_S5 {
                    return true;
                }
            }
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers() {
        let mut pm = Pm::new();
        assert!(Pm::claims(0x600) && Pm::claims(0x605) && Pm::claims(0x60b));
        assert!(!Pm::claims(0x606) && !Pm::claims(0x60c));
        // ACPI mode from the start.
        assert_eq!(pm.read(0x604, 0), 1);
        assert_eq!(pm.read(0x605, 0), 0);
        pm.write(0x602, 0x21);
        pm.write(0x603, 0x01);
        assert_eq!((pm.read(0x602, 0), pm.read(0x603, 0)), (0x21, 0x01));
        // Status bits clear on ones.
        pm.status = 0x8101;
        pm.write(0x600, 0x01);
        assert_eq!(pm.read(0x600, 0), 0);
        assert_eq!(pm.read(0x601, 0), 0x81);
        pm.write(0x601, 0x80);
        assert_eq!(pm.read(0x601, 0), 0x01);
        let t = 0x1234_5678;
        assert_eq!(
            [0x608, 0x609, 0x60a, 0x60b].map(|p| pm.read(p, t)),
            [0x78, 0x56, 0x34, 0x12]
        );
        assert_eq!(pm.read(0x606, 0), 0xff);
        assert!(!pm.write(0x606, 0xff));
    }

    #[test]
    fn soft_off() {
        let mut pm = Pm::new();
        // S1 with SLP_EN: not ours to model, nothing happens.
        assert!(!pm.write(0x605, 0x24));
        // The sleep type first, then SLP_EN: S5.
        assert!(!pm.write(0x605, 0x14));
        assert_eq!(pm.read(0x605, 0), 0x14);
        assert!(!pm.write(0x604, 0x02));
        assert_eq!(pm.read(0x604, 0), 0x03);
        assert!(pm.write(0x605, 0x34));
        // SLP_EN reads as zero.
        assert_eq!(pm.read(0x605, 0), 0x14);
    }
}
