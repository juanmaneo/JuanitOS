// SPDX-License-Identifier: BSD-3-Clause
//! The guest's console: bytes it writes to its serial port (COM1, as a
//! real machine would have) or to the Bochs/QEMU debug port 0xE9 are
//! gathered into lines, which the kernel prints with a prefix so the
//! guest's output is told from its own.

use alloc::string::String;

/// COM1 data register.
pub const COM1: u16 = 0x3f8;
/// The Bochs/QEMU debug console port.
pub const DEBUGCON: u16 = 0xe9;

/// Ports whose writes are guest console output.
pub fn is_console_port(port: u16) -> bool {
    port == COM1 || port == DEBUGCON
}

/// Reads of COM1's line status register say "transmitter empty" so a
/// polling guest never waits; every other port reads as all ones, as an
/// absent device does on an ISA bus.
pub fn read_port(port: u16) -> u32 {
    const COM1_LSR: u16 = COM1 + 5;
    if port == COM1_LSR {
        0x60
    } else {
        0xffff_ffff
    }
}

/// Line assembly for the guest console.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GuestConsole {
    line: String,
    lines: usize,
}

/// The longest line kept before it is flushed on its own.
const MAX_LINE: usize = 200;

impl GuestConsole {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one byte. Returns a complete line when the byte ends one
    /// (newline, or the line grew past [`MAX_LINE`]). Carriage returns
    /// and other control characters are dropped; non-ASCII bytes show
    /// as `?`.
    pub fn push(&mut self, byte: u8) -> Option<String> {
        match byte {
            b'\n' => Some(self.take()),
            b'\t' => {
                self.line.push(' ');
                None
            }
            0x20..=0x7e => {
                self.line.push(char::from(byte));
                self.overflow()
            }
            0x80.. => {
                self.line.push('?');
                self.overflow()
            }
            _ => None,
        }
    }

    fn overflow(&mut self) -> Option<String> {
        (self.line.len() >= MAX_LINE).then(|| self.take())
    }

    /// The pending partial line, if any (for the end of the guest).
    pub fn flush(&mut self) -> Option<String> {
        (!self.line.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> String {
        self.lines += 1;
        core::mem::take(&mut self.line)
    }

    /// Lines produced so far.
    pub fn lines(&self) -> usize {
        self.lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        assert!(is_console_port(COM1));
        assert!(is_console_port(DEBUGCON));
        assert!(!is_console_port(0x3f9));
        assert_eq!(read_port(COM1 + 5), 0x60);
        assert_eq!(read_port(0x60), 0xffff_ffff);
    }

    #[test]
    fn lines() {
        let mut c = GuestConsole::new();
        assert_eq!(c.push(b'h'), None);
        assert_eq!(c.push(b'i'), None);
        assert_eq!(c.push(b'\r'), None);
        assert_eq!(c.push(b'\n'), Some("hi".into()));
        assert_eq!(c.push(b'\t'), None);
        assert_eq!(c.push(0xff), None);
        assert_eq!(c.push(7), None);
        assert_eq!(c.flush(), Some(" ?".into()));
        assert_eq!(c.flush(), None);
        assert_eq!(c.lines(), 2);
    }

    #[test]
    fn long_lines_are_cut() {
        let mut c = GuestConsole::new();
        let mut out = None;
        for _ in 0..MAX_LINE {
            out = c.push(b'x');
        }
        assert_eq!(out.map(|s| s.len()), Some(MAX_LINE));
        assert_eq!(c.flush(), None);
        let mut c = GuestConsole::new();
        for _ in 0..MAX_LINE - 1 {
            assert_eq!(c.push(0x80), None);
        }
        assert_eq!(c.push(0x80).map(|s| s.len()), Some(MAX_LINE));
    }
}
