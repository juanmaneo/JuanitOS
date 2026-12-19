// SPDX-License-Identifier: BSD-3-Clause
//! The policy-enforcing switch, fed frames from fuzzed ports and drained
//! by fuzzed ports. It must never hand a port a frame no other port sent,
//! send a frame back where it came from, exceed inbox limits, or deliver a
//! frame outside the configured app/firewall adjacency.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::policy::{PortConfig, PortRole, Segment};
use jos_hv::switch::{Switch, INBOX};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    /// Ports, 2 to 9 (only the first app/firewall pair is configured).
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
    let mut bytes = match to {
        Some(last) => vec![2, 0, 0, 0, 0, last],
        None => vec![0xff; 6],
    };
    bytes.extend_from_slice(&[2, 0, 0, 0, 0, src, 0x08, 0x00]);
    bytes.extend_from_slice(payload);
    bytes
}

fn expected_recipient(from: usize, frame: &[u8]) -> Option<usize> {
    if frame.len() < 14 {
        return None;
    }
    let valid_source = match from {
        0 => frame.get(6..12) == Some(&[2, 0, 0, 0, 0, 0][..]),
        1 => frame.get(6..12) == Some(&[2, 0, 0, 0, 0, 1][..]),
        _ => false,
    };
    if !valid_source {
        return None;
    }
    let own_mac: &[u8] = if from == 0 {
        &[2, 0, 0, 0, 0, 0]
    } else {
        &[2, 0, 0, 0, 0, 1]
    };
    if frame.get(0..6) == Some(own_mac) {
        None
    } else if from == 0 {
        Some(1)
    } else {
        Some(0)
    }
}

fuzz_target!(|input: Input| {
    let ports = usize::from(input.ports % 8) + 2;
    let mut switch = Switch::new(ports);
    assert_eq!(
        switch.set_port(
            0,
            PortConfig::guest(PortRole::App, Segment::new(1), [2, 0, 0, 0, 0, 0]),
        ),
        Ok(())
    );
    assert_eq!(
        switch.set_port(
            1,
            PortConfig::guest(PortRole::FirewallApp, Segment::new(1), [2, 0, 0, 0, 0, 1]),
        ),
        Ok(())
    );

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
                    Some(received) => {
                        assert!(waiting > 0);
                        assert_eq!(switch.waiting(port), waiting - 1);
                        assert!(
                            sent.iter()
                                .any(|(source, frame)| *source != port && *frame == received),
                            "port {port} received a frame no other port sent"
                        );
                    }
                    None => assert_eq!(waiting, 0),
                }
                continue;
            }
        };

        let before: Vec<usize> = (0..ports).map(|port| switch.waiting(port)).collect();
        switch.send(from, &bytes);
        let after: Vec<usize> = (0..ports).map(|port| switch.waiting(port)).collect();
        let recipient = expected_recipient(from, &bytes);
        for (port, (old, new)) in before.iter().zip(&after).enumerate() {
            assert!(*new <= INBOX);
            let delivered = recipient == Some(port) && *old < INBOX;
            assert_eq!(*new, *old + usize::from(delivered), "port {port}");
        }
        if bytes.len() >= 14 {
            sent.push((from, bytes));
        }
    }
});
