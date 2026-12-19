// SPDX-License-Identifier: BSD-3-Clause
//! Policy-enforcing Ethernet switch for isolated qube interfaces.
//!
//! Ports start isolated and must be assigned a role, segment and pinned
//! guest MAC before use; see [`crate::policy`]. Known unicast is delivered
//! only to its destination port when the role policy permits it. Unknown
//! unicast, multicast, broadcast and ARP flood only to permitted ports in
//! the source segment. A forbidden known destination is dropped, never
//! flooded around the restriction.
//!
//! Fixed guest destinations are resolved before the per-segment external
//! learning table. A guest cannot spoof another guest's source address, and
//! reconfiguring any port clears all pending frames and learned routes.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::policy::{allows, valid_mac, Mac, PortConfig, Segment};

/// Maximum waiting frames at one port.
pub const INBOX: usize = 256;
/// Maximum learned external addresses per segment.
pub const TABLE: usize = 1024;

#[derive(Debug)]
struct Learned {
    segment: Segment,
    mac: Mac,
    port: usize,
    config: PortConfig,
}

/// Why a port configuration was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// The switch has no such port.
    NoSuchPort,
    /// A pinned MAC must be nonzero unicast.
    InvalidMac,
    /// A pinned guest MAC must identify exactly one port.
    DuplicateMac,
}

#[derive(Debug, Default)]
pub struct Switch {
    configs: Vec<PortConfig>,
    inboxes: Vec<VecDeque<Vec<u8>>>,
    learned: Vec<Learned>,
}

fn mac(frame: &[u8], offset: usize) -> Mac {
    let mut address = [0; 6];
    let length = address.len();
    for (destination, source) in address
        .iter_mut()
        .zip(frame.iter().skip(offset).take(length))
    {
        *destination = *source;
    }
    address
}

fn group(address: Mac) -> bool {
    address.iter().take(1).any(|byte| *byte & 1 != 0)
}

impl Switch {
    /// Create `ports` isolated switch ports.
    pub fn new(ports: usize) -> Self {
        Self {
            configs: alloc::vec![PortConfig::isolated(); ports],
            inboxes: (0..ports).map(|_| VecDeque::new()).collect(),
            learned: Vec::new(),
        }
    }

    /// Read a port's configuration, if the port exists.
    pub fn port(&self, port: usize) -> Option<PortConfig> {
        self.configs.get(port).copied()
    }

    /// Replace a port's role, segment and address atomically.
    ///
    /// A real change flushes every inbox and the learning table. Reapplying
    /// the identical configuration is a no-op. Rejected changes leave state
    /// untouched.
    pub fn set_port(&mut self, port: usize, config: PortConfig) -> Result<(), ConfigError> {
        if port >= self.configs.len() {
            return Err(ConfigError::NoSuchPort);
        }
        if config.mac().is_some_and(|address| !valid_mac(address)) {
            return Err(ConfigError::InvalidMac);
        }
        if config.mac().is_some_and(|address| {
            self.configs
                .iter()
                .enumerate()
                .any(|(other, current)| other != port && current.mac() == Some(address))
        }) {
            return Err(ConfigError::DuplicateMac);
        }
        if self.port(port) == Some(config) {
            return Ok(());
        }
        for (index, current) in self.configs.iter_mut().enumerate() {
            if index == port {
                *current = config;
                break;
            }
        }
        for inbox in &mut self.inboxes {
            inbox.clear();
        }
        self.learned.clear();
        Ok(())
    }

    fn fixed_destination(&self, destination: Mac) -> Option<(usize, PortConfig)> {
        self.configs
            .iter()
            .copied()
            .enumerate()
            .find_map(|(port, config)| {
                (config.mac() == Some(destination)).then_some((port, config))
            })
    }

    fn learned_destination(
        &self,
        segment: Segment,
        destination: Mac,
    ) -> Option<(usize, PortConfig)> {
        self.learned
            .iter()
            .find(|entry| entry.segment == segment && entry.mac == destination)
            .map(|entry| (entry.port, entry.config))
    }

    fn learn(&mut self, segment: Segment, source: Mac, port: usize, config: PortConfig) {
        if let Some(entry) = self
            .learned
            .iter_mut()
            .find(|entry| entry.segment == segment && entry.mac == source)
        {
            entry.port = port;
            entry.config = config;
            return;
        }
        let full = self
            .learned
            .iter()
            .filter(|entry| entry.segment == segment)
            .count()
            >= TABLE;
        if !full {
            self.learned.push(Learned {
                segment,
                mac: source,
                port,
                config,
            });
        }
    }

    /// Send a frame from `from`; malformed, isolated or forbidden traffic is
    /// dropped. Guest source MACs must match the configured address.
    pub fn send(&mut self, from: usize, frame: &[u8]) {
        if frame.len() < 14 {
            return;
        }
        let destination = mac(frame, 0);
        let source = mac(frame, 6);
        let Some(source_config) = self.port(from) else {
            return;
        };
        let Some(segment) = source_config.segment() else {
            return;
        };
        if !valid_mac(source) || source_config.mac().is_some_and(|pinned| pinned != source) {
            return;
        }

        let known = if group(destination) {
            None
        } else {
            self.fixed_destination(destination)
                .or_else(|| self.learned_destination(segment, destination))
        };
        if let Some((to, destination_config)) = known {
            if to == from {
                return;
            }
            if !allows(source_config, destination_config) {
                return;
            }
            if source_config.mac().is_none() {
                self.learn(segment, source, from, source_config);
            }
            for (port, inbox) in self.inboxes.iter_mut().enumerate() {
                if port == to && inbox.len() < INBOX {
                    inbox.push_back(frame.to_vec());
                }
            }
            return;
        }

        let admitted = self
            .configs
            .iter()
            .enumerate()
            .any(|(port, config)| port != from && allows(source_config, *config));
        if !admitted {
            return;
        }
        if source_config.mac().is_none() {
            self.learn(segment, source, from, source_config);
        }
        for (port, (config, inbox)) in self.configs.iter().zip(self.inboxes.iter_mut()).enumerate()
        {
            if port != from && allows(source_config, *config) && inbox.len() < INBOX {
                inbox.push_back(frame.to_vec());
            }
        }
    }

    /// Take the next queued frame for `port`.
    pub fn receive(&mut self, port: usize) -> Option<Vec<u8>> {
        self.inboxes.get_mut(port)?.pop_front()
    }

    /// Number of frames waiting at `port`.
    pub fn waiting(&self, port: usize) -> usize {
        self.inboxes.get(port).map_or(0, VecDeque::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::PortRole;

    const APP_A: usize = 0;
    const APP_B: usize = 1;
    const FIREWALL_APP: usize = 2;
    const FIREWALL_NET: usize = 3;
    const NET_FIREWALL: usize = 4;
    const NET_UPSTREAM: usize = 5;
    const UPSTREAM: usize = 6;
    const EXTERNAL_A: usize = 7;
    const EXTERNAL_B: usize = 8;
    const LONE_APP: usize = 9;
    const OTHER_NET: usize = 10;
    const OTHER_EXTERNAL: usize = 11;

    fn mac(last: u8) -> Mac {
        [2, 0, 0, 0, 0, last]
    }

    fn guest(role: PortRole, segment: u8, last: u8) -> PortConfig {
        PortConfig::guest(role, Segment::new(segment), mac(last))
    }

    fn configure(switch: &mut Switch, port: usize, config: PortConfig) {
        assert_eq!(switch.set_port(port, config), Ok(()));
    }

    fn topology() -> Switch {
        let mut switch = Switch::new(12);
        configure(&mut switch, APP_A, guest(PortRole::App, 1, 1));
        configure(&mut switch, APP_B, guest(PortRole::App, 1, 2));
        configure(
            &mut switch,
            FIREWALL_APP,
            guest(PortRole::FirewallApp, 1, 3),
        );
        configure(
            &mut switch,
            FIREWALL_NET,
            guest(PortRole::FirewallNet, 2, 4),
        );
        configure(
            &mut switch,
            NET_FIREWALL,
            guest(PortRole::NetFirewall, 2, 5),
        );
        configure(
            &mut switch,
            NET_UPSTREAM,
            guest(PortRole::NetUpstream, 3, 6),
        );
        configure(&mut switch, UPSTREAM, guest(PortRole::Upstream, 3, 7));
        configure(
            &mut switch,
            EXTERNAL_A,
            PortConfig::external(Segment::new(3)),
        );
        configure(
            &mut switch,
            EXTERNAL_B,
            PortConfig::external(Segment::new(3)),
        );
        configure(&mut switch, LONE_APP, guest(PortRole::App, 4, 9));
        configure(&mut switch, OTHER_NET, guest(PortRole::NetUpstream, 4, 10));
        configure(
            &mut switch,
            OTHER_EXTERNAL,
            PortConfig::external(Segment::new(4)),
        );
        switch
    }

    fn frame(destination: Mac, source: Mac, ethertype: u16, payload: u8) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&destination);
        frame.extend_from_slice(&source);
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.push(payload);
        frame
    }

    fn ipv4(destination: Mac, source: Mac, payload: u8) -> Vec<u8> {
        frame(destination, source, 0x0800, payload)
    }

    fn arp(destination: Mac, source: Mac, payload: u8) -> Vec<u8> {
        frame(destination, source, 0x0806, payload)
    }

    fn total(switch: &Switch) -> usize {
        (0..switch.configs.len())
            .map(|port| switch.waiting(port))
            .sum()
    }

    fn only(switch: &Switch, port: usize, count: usize) {
        assert_eq!(switch.waiting(port), count, "port {port}");
        assert_eq!(total(switch), count, "all ports");
    }

    #[test]
    fn isolated_defaults_and_configuration_validation() {
        let mut switch = Switch::new(2);
        switch.send(0, &arp([0xff; 6], mac(1), 1));
        assert_eq!(total(&switch), 0);
        assert_eq!(switch.port(0), Some(PortConfig::isolated()));
        assert_eq!(switch.port(2), None);
        assert_eq!(
            switch.set_port(2, guest(PortRole::App, 1, 1)),
            Err(ConfigError::NoSuchPort)
        );
        assert_eq!(
            switch.set_port(0, PortConfig::guest(PortRole::App, Segment::new(1), [0; 6])),
            Err(ConfigError::InvalidMac)
        );
        assert_eq!(
            switch.set_port(
                0,
                PortConfig::guest(PortRole::App, Segment::new(1), [1, 0, 0, 0, 0, 1])
            ),
            Err(ConfigError::InvalidMac)
        );
        configure(&mut switch, 0, guest(PortRole::App, 1, 1));
        assert_eq!(
            switch.set_port(1, guest(PortRole::FirewallApp, 1, 1)),
            Err(ConfigError::DuplicateMac)
        );
        assert_eq!(switch.port(1), Some(PortConfig::isolated()));
    }

    #[test]
    fn allowed_unicast_and_return_traffic_follow_each_link() {
        let mut switch = topology();
        for (from, to, source, destination) in [
            (APP_A, FIREWALL_APP, 1, 3),
            (FIREWALL_APP, APP_A, 3, 1),
            (FIREWALL_NET, NET_FIREWALL, 4, 5),
            (NET_FIREWALL, FIREWALL_NET, 5, 4),
            (NET_UPSTREAM, UPSTREAM, 6, 7),
            (UPSTREAM, NET_UPSTREAM, 7, 6),
        ] {
            let packet = ipv4(mac(destination), mac(source), source);
            switch.send(from, &packet);
            only(&switch, to, 1);
            assert_eq!(switch.receive(to), Some(packet));
        }

        let external = mac(99);
        let request = ipv4(mac(6), external, 40);
        switch.send(EXTERNAL_A, &request);
        only(&switch, NET_UPSTREAM, 1);
        assert_eq!(switch.receive(NET_UPSTREAM), Some(request.clone()));
        let reply = ipv4(external, mac(6), 41);
        switch.send(NET_UPSTREAM, &reply);
        only(&switch, EXTERNAL_A, 1);
        assert_eq!(switch.receive(EXTERNAL_A), Some(reply.clone()));

        switch.send(EXTERNAL_B, &request);
        assert_eq!(switch.receive(NET_UPSTREAM), Some(request));
        switch.send(NET_UPSTREAM, &reply);
        only(&switch, EXTERNAL_B, 1);
        assert_eq!(switch.receive(EXTERNAL_B), Some(reply));
    }

    #[test]
    fn forbidden_known_unicast_drops_without_flooding() {
        let mut switch = topology();
        for (from, source, destination) in [
            (APP_A, 1, 2),
            (APP_A, 1, 5),
            (APP_A, 1, 7),
            (FIREWALL_APP, 3, 4),
            (NET_FIREWALL, 5, 6),
            (EXTERNAL_A, 99, 7),
            (LONE_APP, 9, 10),
        ] {
            switch.send(from, &ipv4(mac(destination), mac(source), 50));
            assert_eq!(total(&switch), 0, "{from}: {source} -> {destination}");
        }

        let request = ipv4(mac(6), mac(99), 51);
        switch.send(EXTERNAL_A, &request);
        assert_eq!(switch.receive(NET_UPSTREAM), Some(request));
        switch.send(EXTERNAL_B, &ipv4(mac(99), mac(98), 52));
        assert_eq!(total(&switch), 0);
    }

    #[test]
    fn unknown_unicast_floods_only_to_permitted_ports() {
        let mut switch = topology();
        let unknown = ipv4(mac(99), mac(1), 60);
        switch.send(APP_A, &unknown);
        only(&switch, FIREWALL_APP, 1);
        assert_eq!(switch.receive(FIREWALL_APP), Some(unknown));

        let returning = ipv4(mac(98), mac(3), 61);
        switch.send(FIREWALL_APP, &returning);
        assert_eq!(switch.waiting(APP_A), 1);
        assert_eq!(switch.waiting(APP_B), 1);
        assert_eq!(total(&switch), 2);
        assert_eq!(switch.receive(APP_A), Some(returning.clone()));
        assert_eq!(switch.receive(APP_B), Some(returning));

        switch.send(LONE_APP, &ipv4(mac(97), mac(9), 62));
        assert_eq!(total(&switch), 0);
        assert!(switch.learned.is_empty());
    }

    #[test]
    fn broadcast_multicast_and_arp_obey_policy() {
        let mut switch = topology();
        for (from, source, recipients) in [
            (APP_A, 1, &[FIREWALL_APP][..]),
            (FIREWALL_APP, 3, &[APP_A, APP_B][..]),
            (FIREWALL_NET, 4, &[NET_FIREWALL][..]),
            (NET_FIREWALL, 5, &[FIREWALL_NET][..]),
            (NET_UPSTREAM, 6, &[UPSTREAM, EXTERNAL_A, EXTERNAL_B][..]),
            (UPSTREAM, 7, &[NET_UPSTREAM][..]),
            (EXTERNAL_A, 99, &[NET_UPSTREAM][..]),
        ] {
            let packet = arp([0xff; 6], mac(source), source);
            switch.send(from, &packet);
            for port in 0..switch.configs.len() {
                assert_eq!(
                    switch.waiting(port),
                    usize::from(recipients.contains(&port)),
                    "from {from}, port {port}"
                );
            }
            for port in recipients {
                assert_eq!(switch.receive(*port), Some(packet.clone()));
            }
            assert_eq!(total(&switch), 0);
        }

        let multicast = ipv4([1, 0, 0, 0, 0, 9], mac(1), 70);
        switch.send(APP_A, &multicast);
        only(&switch, FIREWALL_APP, 1);
        assert_eq!(switch.receive(FIREWALL_APP), Some(multicast));
        switch.send(APP_A, &arp([0xff; 6], [1, 0, 0, 0, 0, 1], 71));
        switch.send(APP_A, &arp([0xff; 6], mac(3), 72));
        switch.send(EXTERNAL_A, &arp(mac(6), [0; 6], 73));
        assert_eq!(total(&switch), 0);
    }

    #[test]
    fn external_learning_is_per_segment_and_cannot_override_fixed_macs() {
        let mut switch = Switch::new(5);
        configure(&mut switch, 0, PortConfig::external(Segment::new(1)));
        configure(&mut switch, 1, guest(PortRole::NetUpstream, 1, 1));
        configure(&mut switch, 2, PortConfig::external(Segment::new(1)));
        configure(&mut switch, 3, PortConfig::external(Segment::new(2)));
        configure(&mut switch, 4, guest(PortRole::NetUpstream, 2, 2));

        let first = [2, 0, 0, 0, 0, 9];
        for i in 0..TABLE + 3 {
            let source = [2, 0, (i >> 16) as u8, (i >> 8) as u8, i as u8, 9];
            switch.send(0, &ipv4(mac(1), source, 80));
        }
        assert_eq!(switch.learned.len(), TABLE);
        assert_eq!(switch.waiting(1), INBOX);

        switch.send(2, &ipv4(mac(1), first, 81));
        assert_eq!(
            switch
                .learned
                .iter()
                .find(|entry| entry.segment == Segment::new(1) && entry.mac == first)
                .map(|entry| entry.port),
            Some(2)
        );
        assert_eq!(switch.learned.len(), TABLE);

        switch.send(3, &ipv4(mac(2), first, 82));
        assert_eq!(switch.learned.len(), TABLE + 1);
        while switch.receive(4).is_some() {}
        while switch.receive(1).is_some() {}
        let reply = ipv4(first, mac(2), 83);
        switch.send(4, &reply);
        only(&switch, 3, 1);
        assert_eq!(switch.receive(3), Some(reply));

        let spoof = ipv4(mac(1), mac(1), 84);
        switch.send(2, &spoof);
        while switch.receive(1).is_some() {}
        let to_fixed = ipv4(mac(1), mac(98), 85);
        switch.send(0, &to_fixed);
        assert_eq!(switch.waiting(1), 1);
        assert_eq!(switch.receive(1), Some(to_fixed));
        assert_eq!(switch.waiting(2), 0);
    }

    #[test]
    fn role_changes_flush_queues_and_learned_routes() {
        let mut switch = topology();
        let firewall = guest(PortRole::FirewallApp, 1, 3);
        let queued = ipv4(mac(3), mac(1), 90);
        switch.send(APP_A, &queued);
        assert_eq!(switch.waiting(FIREWALL_APP), 1);

        configure(&mut switch, FIREWALL_APP, firewall);
        assert_eq!(switch.waiting(FIREWALL_APP), 1);
        assert_eq!(
            switch.set_port(FIREWALL_APP, guest(PortRole::FirewallApp, 1, 1)),
            Err(ConfigError::DuplicateMac)
        );
        assert_eq!(switch.waiting(FIREWALL_APP), 1);

        let external_request = ipv4(mac(6), mac(99), 91);
        switch.send(EXTERNAL_A, &external_request);
        assert!(!switch.learned.is_empty());
        configure(&mut switch, FIREWALL_APP, PortConfig::isolated());
        assert_eq!(total(&switch), 0);
        assert!(switch.learned.is_empty());
        switch.send(APP_A, &queued);
        assert_eq!(total(&switch), 0);

        configure(&mut switch, FIREWALL_APP, firewall);
        switch.send(APP_A, &queued);
        only(&switch, FIREWALL_APP, 1);
        assert_eq!(switch.receive(FIREWALL_APP), Some(queued));
    }

    #[test]
    fn malformed_bad_port_and_full_inbox_frames_are_dropped() {
        let mut switch = topology();
        switch.send(APP_A, &[]);
        switch.send(APP_A, &[0; 3]);
        switch.send(APP_A, &[0; 13]);
        switch.send(99, &arp([0xff; 6], mac(1), 1));
        assert_eq!(total(&switch), 0);
        assert_eq!(switch.waiting(99), 0);
        assert_eq!(switch.receive(99), None);

        let packet = ipv4(mac(3), mac(1), 100);
        for _ in 0..INBOX + 5 {
            switch.send(APP_A, &packet);
        }
        only(&switch, FIREWALL_APP, INBOX);
        for _ in 0..INBOX {
            assert_eq!(switch.receive(FIREWALL_APP), Some(packet.clone()));
        }
        assert_eq!(switch.receive(FIREWALL_APP), None);
        switch.send(APP_A, &ipv4(mac(1), mac(1), 101));
        assert_eq!(total(&switch), 0);
    }
}
