// SPDX-License-Identifier: BSD-3-Clause
//! Kernel output: the serial port (COM1, 115200 8N1, what QEMU and a
//! server's BMC show) and the frame buffer the firmware left in graphics
//! mode (what a laptop's screen shows). Both get every line.
//!
//! The kernel runs one CPU with interrupts disabled, so the console is a
//! plain `RefCell`; a nested use (a panic while printing) is skipped
//! rather than deadlocked.

use core::cell::RefCell;
use core::fmt::{self, Write};

use crate::cpu::{inb, outb};
use crate::fb::FbConsole;

const COM1: u16 = 0x3f8;

struct Console {
    serial: bool,
    fb: Option<FbConsole>,
}

struct Global(RefCell<Console>);

// SAFETY: single CPU, interrupts disabled for the kernel's whole life;
// nothing touches the console concurrently.
unsafe impl Sync for Global {}

static CONSOLE: Global = Global(RefCell::new(Console {
    serial: false,
    fb: None,
}));

/// Program COM1. A machine without one (a MacBook) ignores the writes.
pub fn init_serial() {
    // SAFETY: the standard 16550 register layout at the standard port.
    unsafe {
        outb(COM1 + 1, 0x00); // no interrupts
        outb(COM1 + 3, 0x80); // DLAB
        outb(COM1, 0x01); // 115200 baud
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1
        outb(COM1 + 2, 0xc7); // FIFO on, cleared, 14-byte threshold
        outb(COM1 + 4, 0x03); // DTR, RTS
    }
    if let Ok(mut c) = CONSOLE.0.try_borrow_mut() {
        c.serial = true;
    }
}

/// Give the console the frame buffer.
pub fn set_framebuffer(fb: FbConsole) {
    if let Ok(mut c) = CONSOLE.0.try_borrow_mut() {
        c.fb = Some(fb);
    }
}

fn serial_write_byte(b: u8) {
    // Bounded wait for the transmitter: a port with nothing behind it
    // reads as 0xff (so "ready"), a stuck one must not hang the kernel.
    for _ in 0..100_000 {
        // SAFETY: line status register of COM1.
        if unsafe { inb(COM1 + 5) } & 0x20 != 0 {
            break;
        }
    }
    // SAFETY: transmit holding register of COM1.
    unsafe { outb(COM1, b) };
}

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.serial {
            for b in s.bytes() {
                if b == b'\n' {
                    serial_write_byte(b'\r');
                }
                serial_write_byte(b);
            }
        }
        if let Some(fb) = self.fb.as_mut() {
            fb.write_str(s);
        }
        Ok(())
    }
}

pub fn write_fmt(args: fmt::Arguments<'_>) {
    if let Ok(mut c) = CONSOLE.0.try_borrow_mut() {
        let _ = c.write_fmt(args);
    }
}

/// Draw the title band (frame buffer only).
pub fn banner(title: &str, subtitle: &str) {
    if let Ok(mut c) = CONSOLE.0.try_borrow_mut() {
        if let Some(fb) = c.fb.as_mut() {
            fb.banner(title, subtitle);
        }
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::console::write_fmt(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::console::write_fmt(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::console::write_fmt(format_args!("{}\n", format_args!($($arg)*))) };
}
