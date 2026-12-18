// SPDX-License-Identifier: BSD-3-Clause
//! The Ethernet switch between the VMs' network cards: one port per
//! card, each with an inbox of frames waiting for its VM to take them.
//! Like any learning switch it remembers which port each source address
//! was seen on, sends unicast frames for a known address there only,
//! and floods the rest (broadcasts, multicasts, unknown addresses) to
//! every other port. A full inbox drops what arrives.
//!
//! This is the qubes' network in its simplest form: everything on one
//! segment. The hypervisor keeps one switch behind a lock, shared by the
//! processors that run the VMs.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// Frames a port holds for its VM.
pub const INBOX: usize = 256;
/// Addresses remembered.
pub const TABLE: usize = 1024;

type Mac = [u8; 6];

#[derive(Debug, Default)]
pub struct Switch {
    inboxes: Vec<VecDeque<Vec<u8>>>,
    learned: Vec<(Mac, usize)>,
}

fn mac(bytes: Option<&[u8]>) -> Option<Mac> {
    bytes.and_then(|b| b.try_into().ok())
}

impl Switch {
    pub fn new(ports: usize) -> Self {
        Switch {
            inboxes: (0..ports).map(|_| VecDeque::new()).collect(),
            learned: Vec::new(),
        }
    }

    fn learn(&mut self, src: Mac, port: usize) {
        if src[0] & 1 != 0 {
            return;
        }
        let full = self.learned.len() >= TABLE;
        match self.learned.iter_mut().find(|(m, _)| *m == src) {
            Some(entry) => entry.1 = port,
            None if !full => self.learned.push((src, port)),
            None => {}
        }
    }

    /// A frame from port `from`. Frames too short to be Ethernet, or
    /// from a port the switch does not have, are dropped.
    pub fn send(&mut self, from: usize, frame: &[u8]) {
        let (Some(dst), Some(src)) = (mac(frame.get(0..6)), mac(frame.get(6..12))) else {
            return;
        };
        if from >= self.inboxes.len() || frame.len() < 14 {
            return;
        }
        self.learn(src, from);
        let known = self
            .learned
            .iter()
            .find(|(m, _)| *m == dst)
            .map(|&(_, port)| port);
        for (port, inbox) in self.inboxes.iter_mut().enumerate() {
            let wanted = match known {
                Some(to) => port == to,
                None => true,
            };
            if wanted && port != from && inbox.len() < INBOX {
                inbox.push_back(frame.to_vec());
            }
        }
    }

    /// The next frame for port `port`.
    pub fn receive(&mut self, port: usize) -> Option<Vec<u8>> {
        self.inboxes.get_mut(port)?.pop_front()
    }

    /// Frames waiting at port `port`.
    pub fn waiting(&self, port: usize) -> usize {
        self.inboxes.get(port).map_or(0, VecDeque::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(dst: u8, src: u8, payload: u8) -> Vec<u8> {
        let mut f = alloc::vec![2, 0, 0, 0, 0, dst, 2, 0, 0, 0, 0, src, 8, 0];
        f.push(payload);
        f
    }

    const BROADCAST: [u8; 15] = [
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2, 0, 0, 0, 0, 1, 8, 6, 0,
    ];

    #[test]
    fn learns_and_floods() {
        let mut s = Switch::new(3);
        // Unknown destination: everyone else gets it.
        s.send(0, &frame(2, 1, 1));
        assert_eq!((s.waiting(0), s.waiting(1), s.waiting(2)), (0, 1, 1));
        assert_eq!(s.receive(1), Some(frame(2, 1, 1)));
        assert_eq!(s.receive(1), None);
        assert_eq!(s.receive(2), Some(frame(2, 1, 1)));
        // Port 2 answers address 1, now known to be on port 0.
        s.send(2, &frame(1, 2, 2));
        assert_eq!((s.waiting(0), s.waiting(1)), (1, 0));
        // And address 2 is known on port 2 now.
        s.send(0, &frame(2, 1, 3));
        assert_eq!((s.waiting(1), s.waiting(2)), (0, 1));
        // Broadcasts flood. This one comes from address 1, which moves
        // to port 1.
        s.send(1, &BROADCAST);
        assert_eq!((s.waiting(0), s.waiting(1), s.waiting(2)), (2, 0, 2));
        assert_eq!(s.learned[0], ([2, 0, 0, 0, 0, 1], 1));
        // A multicast source is not learned.
        let mut multi = frame(9, 0, 0);
        multi[6] = 1;
        s.send(1, &multi);
        assert_eq!(s.learned.len(), 2);
        assert_eq!((s.waiting(0), s.waiting(1), s.waiting(2)), (3, 0, 3));
        s.send(0, &frame(1, 7, 0));
        assert_eq!((s.waiting(0), s.waiting(1), s.waiting(2)), (3, 1, 3));
        // A frame to an address on its own port goes nowhere.
        s.send(0, &frame(7, 8, 0));
        assert_eq!((s.waiting(0), s.waiting(1), s.waiting(2)), (3, 1, 3));
    }

    #[test]
    fn drops() {
        let mut s = Switch::new(2);
        s.send(0, &[0; 13]);
        s.send(0, &[0; 3]);
        s.send(5, &BROADCAST);
        assert_eq!(s.waiting(1), 0);
        for _ in 0..INBOX + 5 {
            s.send(0, &BROADCAST);
        }
        assert_eq!(s.waiting(1), INBOX);
        assert_eq!(s.waiting(7), 0);
        assert_eq!(s.receive(7), None);
        // The table is full: new addresses are not learned.
        for i in 0..TABLE + 3 {
            let mut f = frame(0, 0, 0);
            f[10] = (i >> 8) as u8;
            f[11] = i as u8;
            s.send(0, &f);
        }
        assert_eq!(s.learned.len(), TABLE);
    }
}
