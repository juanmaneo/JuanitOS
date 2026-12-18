// SPDX-License-Identifier: BSD-3-Clause
//! virtio-console (virtio 1.x, section 5.3): one port, no multiport
//! control queue; Linux makes it `hvc0`. A whole buffer of output costs
//! the guest one notification, where the UART costs an exit per byte.
//!
//! Output is gathered into lines like the serial console's
//! ([`GuestConsole`]). Nothing is typed into the guest yet: the
//! receive queue keeps the buffers the driver offers.

use alloc::collections::VecDeque;
use alloc::string::String;

use super::queue::Queue;
use super::{Device, GuestRam};
use crate::guest_io::GuestConsole;

const TRANSMIT: usize = 1;

#[derive(Debug, Default)]
pub struct Console {
    line: GuestConsole,
    lines: VecDeque<String>,
}

impl Console {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Device for Console {
    fn name(&self) -> &'static str {
        "virtio-console"
    }

    fn id(&self) -> u32 {
        3
    }

    fn features(&self) -> u64 {
        0
    }

    /// Receive and transmit.
    fn queues(&self) -> usize {
        2
    }

    /// No size, no ports: all zeros.
    fn config(&self, _offset: u64) -> u8 {
        0
    }

    fn process(&mut self, queues: &mut [Queue], ram: &mut dyn GuestRam) -> Result<bool, String> {
        let Some(tx) = queues.get_mut(TRANSMIT) else {
            return Ok(false);
        };
        tx.serve(ram, |c, ram| {
            let mut buf = [0u8; 128];
            let mut at = 0;
            while at < c.readable() {
                let n = (c.readable() - at).min(buf.len() as u64);
                let (piece, _) = buf.split_at_mut(n as usize);
                if !c.read(ram, at, piece) {
                    return Err(String::from("output outside guest RAM"));
                }
                for &b in piece.iter() {
                    if let Some(line) = self.line.push(b) {
                        self.lines.push_back(line);
                    }
                }
                at += n;
            }
            Ok(0)
        })
    }

    fn take_line(&mut self) -> Option<String> {
        self.lines.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::testing::{Driver, Ram};

    #[test]
    fn output_lines() {
        let mut ram = Ram::new(0x10000);
        let mut c = Console::new();
        assert_eq!(
            (c.name(), c.id(), c.queues(), c.features()),
            ("virtio-console", 3, 2, 0)
        );
        assert_eq!(c.config(0), 0);
        let rx = Driver::new(4);
        let mut tx = Driver::at(0x4000, 4);
        tx.avail = 0x5000;
        tx.used = 0x6000;
        let mut q = [rx.queue(), tx.queue()];
        assert_eq!(c.process(&mut q, &mut ram), Ok(false));
        // 300 bytes: more than one piece, two lines and a half.
        let mut text = alloc::vec![b'a'; 150];
        text.extend_from_slice(b"\r\n");
        text.extend(core::iter::repeat_n(b'b', 140));
        text.extend_from_slice(b"\nccccccc");
        assert_eq!(text.len(), 300);
        tx.chain(&mut ram, 0, &[(0x8000, 200, false), (0x9000, 100, false)]);
        ram.put(0x8000, &text[..200]);
        ram.put(0x9000, &text[200..]);
        assert_eq!(c.process(&mut q, &mut ram), Ok(true));
        assert_eq!(tx.used(&ram), [(0, 0)]);
        assert_eq!(c.take_line().map(|l| l.len()), Some(150));
        assert_eq!(c.take_line().map(|l| l.len()), Some(140));
        assert_eq!(c.take_line(), None);
        tx.chain(&mut ram, 1, &[(0x10_0000, 4, false)]);
        assert_eq!(
            c.process(&mut q, &mut ram),
            Err(String::from("output outside guest RAM"))
        );
        assert_eq!(c.process(&mut [], &mut ram), Ok(false));
    }
}
