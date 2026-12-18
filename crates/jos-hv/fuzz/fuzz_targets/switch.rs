// SPDX-License-Identifier: BSD-3-Clause
//! The Ethernet switch between the VMs, fed frames from fuzzed ports and
//! drained by fuzzed ports. Beyond not panicking, it must never hand a
//! port a frame no other port sent, never send a frame back where it
//! came from, keep its inboxes bounded, count exactly what it holds, and
//! deliver a broadcast to every other port with room.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::switch::{Switch, INBOX};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    /// Ports, 1 to 8.
    ports: u8,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug)]
enum Op {
    /// A frame from port `from` (maybe one the switch does not have),
    /// to the station whose address ends in `to` (`None`: broadcast).
    Send {
        from: u8,
        to: Option<u8>,
        src: u8,
        payload: Vec<u8>,
    },
    /// Raw bytes, as short or odd as they come.
    Raw {
        from: u8,
        frame: Vec<u8>,
    },
    Receive {
        port: u8,
    },
}

fn frame(to: Option<u8>, src: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = match to {
        Some(n) => vec![2, 0, 0, 0, 0, n],
        None => vec![0xff; 6],
    };
    f.extend_from_slice(&[2, 0, 0, 0, 0, src, 0x08, 0x00]);
    f.extend_from_slice(payload);
    f
}

fuzz_target!(|input: Input| {
    let ports = usize::from(input.ports % 8) + 1;
    let mut switch = Switch::new(ports);
    // Every frame sent, with its port.
    let mut sent: Vec<(usize, Vec<u8>)> = Vec::new();
    for op in &input.ops {
        let (from, bytes) = match op {
            Op::Send {
                from,
                to,
                src,
                payload,
            } => (usize::from(*from % 10), frame(*to, *src, payload)),
            Op::Raw { from, frame } => (usize::from(*from % 10), frame.clone()),
            Op::Receive { port } => {
                let port = usize::from(*port % 10);
                let waiting = switch.waiting(port);
                match switch.receive(port) {
                    Some(f) => {
                        assert!(waiting > 0);
                        assert_eq!(switch.waiting(port), waiting - 1);
                        assert!(
                            sent.iter().any(|(p, s)| *p != port && *s == f),
                            "port {port} got a frame no other port sent"
                        );
                    }
                    None => assert_eq!(waiting, 0),
                }
                continue;
            }
        };
        let before: Vec<usize> = (0..ports).map(|p| switch.waiting(p)).collect();
        switch.send(from, &bytes);
        let after: Vec<usize> = (0..ports).map(|p| switch.waiting(p)).collect();
        let ethernet = from < ports && bytes.len() >= 14;
        for (port, (b, a)) in before.iter().zip(&after).enumerate() {
            assert!(*a <= INBOX);
            if !ethernet || port == from {
                assert_eq!(a, b, "port {port}");
            } else if bytes.first().is_some_and(|d| d & 1 != 0) {
                // Broadcast and multicast go everywhere there is room.
                assert_eq!(*a, (*b + 1).min(INBOX), "port {port}");
            } else {
                assert!(*a == *b || *a == *b + 1, "port {port}");
            }
        }
        if ethernet {
            sent.push((from, bytes));
        }
    }
});
