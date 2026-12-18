// SPDX-License-Identifier: BSD-3-Clause
//! virtio-net (virtio 1.x, section 5.1): an Ethernet card with a MAC
//! address and a link that is up, one receive and one transmit queue,
//! no offloads (the guest checksums and segments everything itself).
//!
//! Every buffer starts with the 12-byte `virtio_net_hdr` (the 1.x
//! layout always has `num_buffers`); with no offloads negotiated it is
//! all zeros but for `num_buffers = 1` on received frames. Frames go
//! out to, and come in from, a [`Link`]: in the hypervisor, a port of
//! the switch the VMs share.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;

use super::queue::Queue;
use super::{Device, GuestRam};

/// Where frames go and come from.
pub trait Link: Debug + Send {
    fn send(&mut self, frame: &[u8]);
    /// The next frame for this card, if one is waiting. Called whenever
    /// the device is serviced, so it should be cheap when none is.
    fn receive(&mut self) -> Option<Vec<u8>>;
}

/// `virtio_net_hdr` with `num_buffers`.
pub const HEADER: u64 = 12;
/// The shortest frame (an Ethernet header) and the longest (1500 bytes
/// of payload, a VLAN tag).
pub const MIN_FRAME: u64 = 14;
pub const MAX_FRAME: u64 = 1518;

const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
const LINK_UP: u8 = 1;

const RECEIVE: usize = 0;
const TRANSMIT: usize = 1;

#[derive(Debug)]
pub struct Net {
    mac: [u8; 6],
    link: Box<dyn Link>,
    /// A frame taken from the link that waits for a receive buffer.
    held: Option<Vec<u8>>,
}

impl Net {
    pub fn new(mac: [u8; 6], link: Box<dyn Link>) -> Self {
        Net {
            mac,
            link,
            held: None,
        }
    }

    fn transmit(&mut self, tx: &mut Queue, ram: &mut dyn GuestRam) -> Result<bool, String> {
        tx.serve(ram, |c, ram| {
            let len = c.readable().saturating_sub(HEADER);
            if (MIN_FRAME..=MAX_FRAME).contains(&len) {
                let mut frame = alloc::vec![0; len as usize];
                if !c.read(ram, HEADER, &mut frame) {
                    return Err(String::from("frame outside guest RAM"));
                }
                self.link.send(&frame);
            }
            Ok(0)
        })
    }

    fn receive(&mut self, rx: &mut Queue, ram: &mut dyn GuestRam) -> Result<bool, String> {
        let mut notify = false;
        loop {
            if self.held.is_none() {
                self.held = self.link.receive();
            }
            let Some(frame) = &self.held else {
                return Ok(notify);
            };
            let Some(c) = rx.pop(ram)? else {
                return Ok(notify);
            };
            let mut header = [0u8; HEADER as usize];
            header[10] = 1;
            // A buffer too small for the frame gets nothing: the frame
            // is dropped.
            let fits = c.writable() >= HEADER + frame.len() as u64;
            let len = if fits && c.write(ram, 0, &header) && c.write(ram, HEADER, frame) {
                HEADER as u32 + frame.len() as u32
            } else {
                0
            };
            self.held = None;
            notify |= rx.push(ram, c.head, len)?;
        }
    }
}

impl Device for Net {
    fn name(&self) -> &'static str {
        "virtio-net"
    }

    fn id(&self) -> u32 {
        1
    }

    fn features(&self) -> u64 {
        F_MAC | F_STATUS
    }

    fn queues(&self) -> usize {
        2
    }

    /// mac, status.
    fn config(&self, offset: u64) -> u8 {
        match offset {
            0..6 => self.mac.get(offset as usize).copied().unwrap_or(0),
            6 => LINK_UP,
            _ => 0,
        }
    }

    fn polled(&self) -> bool {
        true
    }

    fn process(&mut self, queues: &mut [Queue], ram: &mut dyn GuestRam) -> Result<bool, String> {
        let mut notify = false;
        if let Some(tx) = queues.get_mut(TRANSMIT) {
            notify |= self.transmit(tx, ram)?;
        }
        if let Some(rx) = queues.get_mut(RECEIVE) {
            notify |= self.receive(rx, ram)?;
        }
        Ok(notify)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::testing::{Driver, Ram};
    use alloc::collections::VecDeque;
    use alloc::sync::Arc;
    extern crate std;
    use std::sync::{Mutex, MutexGuard};

    /// A link whose frames the test sees and supplies.
    #[derive(Debug, Default)]
    struct Wire {
        sent: Vec<Vec<u8>>,
        incoming: VecDeque<Vec<u8>>,
    }

    #[derive(Debug, Clone, Default)]
    struct Shared(Arc<Mutex<Wire>>);

    impl Shared {
        fn wire(&self) -> MutexGuard<'_, Wire> {
            self.0.lock().unwrap()
        }
    }

    impl Link for Shared {
        fn send(&mut self, frame: &[u8]) {
            self.wire().sent.push(frame.to_vec());
        }
        fn receive(&mut self) -> Option<Vec<u8>> {
            self.wire().incoming.pop_front()
        }
    }

    fn setup() -> (Net, Shared, [Queue; 2], Driver, Driver) {
        let wire = Shared::default();
        let net = Net::new([2, 0x6a, 0x6f, 0x73, 0, 1], Box::new(wire.clone()));
        let rx = Driver::new(4);
        let mut tx = Driver::at(0x4000, 4);
        tx.avail = 0x5000;
        tx.used = 0x6000;
        let q = [rx.queue(), tx.queue()];
        (net, wire, q, rx, tx)
    }

    #[test]
    fn identity() {
        let (net, ..) = setup();
        assert_eq!((net.name(), net.id(), net.queues()), ("virtio-net", 1, 2));
        assert_eq!(net.features(), (1 << 5) | (1 << 16));
        assert!(net.polled());
        let cfg: Vec<u8> = (0..10).map(|i| net.config(i)).collect();
        assert_eq!(cfg, [2, 0x6a, 0x6f, 0x73, 0, 1, 1, 0, 0, 0]);
    }

    #[test]
    fn transmit() {
        let mut ram = Ram::new(0x10000);
        let (mut net, wire, mut q, _, mut tx) = setup();
        let frame: Vec<u8> = (0..60).collect();
        ram.put(0x8000, &[0; 12]);
        ram.put(0x9000, &frame);
        tx.chain(&mut ram, 0, &[(0x8000, 12, false), (0x9000, 60, false)]);
        // Too short to be a frame: given back, not sent.
        tx.chain(&mut ram, 2, &[(0x8000, 12, false), (0x9000, 13, false)]);
        assert_eq!(net.process(&mut q, &mut ram), Ok(true));
        assert_eq!(wire.wire().sent, [frame]);
        assert_eq!(tx.used(&ram), [(0, 0), (2, 0)]);
        tx.chain(&mut ram, 0, &[(0x8000, 12, false), (0x10_0000, 60, false)]);
        assert_eq!(
            net.process(&mut q, &mut ram),
            Err(String::from("frame outside guest RAM"))
        );
    }

    #[test]
    fn receive() {
        let mut ram = Ram::new(0x10000);
        let (mut net, wire, mut q, mut rx, _) = setup();
        let frame: Vec<u8> = (100..164).collect();
        // A frame and no buffer: it waits.
        wire.wire().incoming.push_back(frame.clone());
        assert_eq!(net.process(&mut q, &mut ram), Ok(false));
        assert!(net.held.is_some());
        rx.chain(&mut ram, 0, &[(0x8000, 1526, true)]);
        assert_eq!(net.process(&mut q, &mut ram), Ok(true));
        assert_eq!(rx.used(&ram), [(0, 76)]);
        assert_eq!(ram.get(0x8000, 12), [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(ram.get(0x800c, 64), frame);
        // A buffer too small drops the frame; one outside RAM too.
        wire.wire().incoming.push_back(frame.clone());
        wire.wire().incoming.push_back(frame.clone());
        rx.chain(&mut ram, 1, &[(0x8000, 40, true)]);
        rx.chain(&mut ram, 2, &[(0x10_0000, 1526, true)]);
        assert_eq!(net.process(&mut q, &mut ram), Ok(true));
        assert_eq!(rx.used(&ram), [(0, 76), (1, 0), (2, 0)]);
        // No more frames: the next buffer stays.
        rx.chain(&mut ram, 3, &[(0x8000, 1526, true)]);
        assert_eq!(net.process(&mut q, &mut ram), Ok(false));
        assert_eq!(net.process(&mut [], &mut ram), Ok(false));
    }

    #[test]
    fn broken_receive_rings() {
        let mut ram = Ram::new(0x10000);
        let (mut net, wire, mut q, mut rx, _) = setup();
        wire.wire().incoming.push_back(alloc::vec![0; 60]);
        rx.desc(&mut ram, 0, 0x8000, 1526, 1, 9);
        rx.offer(&mut ram, 0);
        assert_eq!(
            net.process(&mut q, &mut ram),
            Err(String::from("descriptor 9 is outside a table of 4"))
        );
        let (mut net, wire, mut q, mut rx, _) = setup();
        wire.wire().incoming.push_back(alloc::vec![0; 60]);
        rx.chain(&mut ram, 0, &[(0x8000, 1526, true)]);
        q[0].device = 0xffff_0000;
        assert_eq!(
            net.process(&mut q, &mut ram),
            Err(String::from(
                "virtqueue memory at 0xffff0004 is not guest RAM"
            ))
        );
    }
}
