// SPDX-License-Identifier: BSD-3-Clause
//! Kernel output: the serial port (COM1, 115200 8N1, what QEMU and a
//! server's BMC show) and the frame buffer the firmware left in graphics
//! mode (what a laptop's screen shows). Both get every line.
//!
//! Every processor prints, so the console is behind a spinlock and a
//! line is never cut by another. A nested use on the processor that
//! holds it (a fault or a panic while printing) is skipped rather than
//! deadlocked.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::pic;
use crate::cpu::{inb, outb};
use crate::fb::FbConsole;
use crate::sync::SpinLock;

const COM1: u16 = 0x3f8;

struct Console {
    serial: bool,
    fb: Option<FbConsole>,
}

// SAFETY: the frame buffer is plain memory any processor may draw to;
// the lock makes sure only one does at a time.
unsafe impl Send for Console {}

static CONSOLE: SpinLock<Console> = SpinLock::new(Console {
    serial: false,
    fb: None,
});

/// The local APIC ID of the processor holding the console, plus one;
/// 0 when free.
static OWNER: AtomicU64 = AtomicU64::new(0);

/// Run `f` on the console, unless this processor is already in it.
fn with_console(f: impl FnOnce(&mut Console)) {
    let me = u64::from(pic::apic_id()) + 1;
    if OWNER.load(Ordering::Relaxed) == me {
        return;
    }
    let mut c = CONSOLE.lock();
    OWNER.store(me, Ordering::Relaxed);
    f(&mut c);
    OWNER.store(0, Ordering::Relaxed);
}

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
    with_console(|c| c.serial = true);
}

/// Give the console the frame buffer.
pub fn set_framebuffer(fb: FbConsole) {
    with_console(|c| c.fb = Some(fb));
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
    with_console(|c| {
        let _ = c.write_fmt(args);
    });
}

/// Draw the title band (frame buffer only).
pub fn banner(title: &str, subtitle: &str) {
    with_console(|c| {
        if let Some(fb) = c.fb.as_mut() {
            fb.banner(title, subtitle);
        }
    });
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
