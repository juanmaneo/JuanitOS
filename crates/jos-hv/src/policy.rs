// SPDX-License-Identifier: BSD-3-Clause
//! Network isolation policy for qube interfaces.
//!
//! Every interface belongs to an explicit [`Segment`]. Apps talk only to
//! the app-facing interface of a firewall, firewalls talk to the
//! firewall-facing interface of a net qube, and net qubes talk only to an
//! upstream interface. Each admitted pair is also admitted in reverse for
//! return traffic. IP forwarding, connection state and NAT belong to the
//! firewall and net guests; this module is the hypervisor's Ethernet
//! adjacency policy, not a second IP stack.
//!
//! Guest MAC addresses are pinned to their ports. An [`PortConfig::external`]
//! port represents an upstream network and may learn many source addresses.
//! There is deliberately no dom0 role: dom0 has no network interface here.

/// An Ethernet address.
pub type Mac = [u8; 6];
/// The most switch ports accepted by the boot configuration.
pub const MAX_PORTS: usize = 64;

/// One isolated Ethernet broadcast domain.
///
/// Equal IDs are required in addition to an allowed role pair. Different
/// app/firewall links therefore cannot leak broadcasts or unknown unicast
/// into one another even though they use the same roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Segment(u8);

impl Segment {
    /// The segment with ID `id`.
    pub const fn new(id: u8) -> Self {
        Self(id)
    }

    /// The numeric ID, for diagnostics and configuration rendering.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// The trust role of one interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortRole {
    /// An app qube's only network interface.
    App,
    /// A firewall qube's interface facing its apps.
    FirewallApp,
    /// A firewall qube's interface facing its net qube.
    FirewallNet,
    /// A net qube's interface facing its firewall.
    NetFirewall,
    /// A net qube's interface facing the upstream network.
    NetUpstream,
    /// An upstream endpoint. External ports use this role too.
    Upstream,
}

impl PortRole {
    /// Parse a role as written in `\EFI\JUANITOS\VMS`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "app" => Some(Self::App),
            "firewall-app" => Some(Self::FirewallApp),
            "firewall-net" => Some(Self::FirewallNet),
            "net-firewall" => Some(Self::NetFirewall),
            "net-upstream" => Some(Self::NetUpstream),
            "upstream" => Some(Self::Upstream),
            _ => None,
        }
    }
}

/// The complete configuration of a switch port.
///
/// The constructors prevent inconsistent role/segment/MAC combinations.
/// New switch ports are [`PortConfig::isolated`] until explicitly configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortConfig {
    role: Option<PortRole>,
    segment: Option<Segment>,
    mac: Option<Mac>,
}

impl PortConfig {
    /// No network. Frames sent from or queued for this port are dropped.
    pub const fn isolated() -> Self {
        Self {
            role: None,
            segment: None,
            mac: None,
        }
    }

    /// A guest interface with its MAC pinned to this port.
    pub const fn guest(role: PortRole, segment: Segment, mac: Mac) -> Self {
        Self {
            role: Some(role),
            segment: Some(segment),
            mac: Some(mac),
        }
    }

    /// An upstream network interface whose attached hosts are learned.
    pub const fn external(segment: Segment) -> Self {
        Self {
            role: Some(PortRole::Upstream),
            segment: Some(segment),
            mac: None,
        }
    }

    /// The port's role, or `None` when isolated.
    pub const fn role(self) -> Option<PortRole> {
        self.role
    }

    /// The port's segment, or `None` when isolated.
    pub const fn segment(self) -> Option<Segment> {
        self.segment
    }

    /// The pinned guest MAC, or `None` for isolated and external ports.
    pub const fn mac(self) -> Option<Mac> {
        self.mac
    }
}

/// Whether `source` may send an Ethernet frame to `destination`.
///
/// This applies equally to known unicast, unknown unicast, multicast,
/// broadcast and ARP. A known destination on a forbidden port is dropped,
/// never flooded elsewhere. Reverse entries permit return traffic; flow
/// state remains the forwarding guest's responsibility.
pub fn allows(source: PortConfig, destination: PortConfig) -> bool {
    let (
        Some(source_role),
        Some(destination_role),
        Some(source_segment),
        Some(destination_segment),
    ) = (
        source.role,
        destination.role,
        source.segment,
        destination.segment,
    )
    else {
        return false;
    };
    if source_segment != destination_segment {
        return false;
    }
    matches!(
        (source_role, destination_role),
        (PortRole::App, PortRole::FirewallApp)
            | (PortRole::FirewallApp, PortRole::App)
            | (PortRole::FirewallNet, PortRole::NetFirewall)
            | (PortRole::NetFirewall, PortRole::FirewallNet)
            | (PortRole::NetUpstream, PortRole::Upstream)
            | (PortRole::Upstream, PortRole::NetUpstream)
    )
}

/// Whether a pinned guest address is a nonzero unicast MAC.
pub fn valid_mac(mac: Mac) -> bool {
    mac != [0; 6] && mac.first().copied().is_some_and(|byte| byte & 1 == 0)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parse six colon-separated hexadecimal octets into a valid guest MAC.
pub fn parse_mac(text: &str) -> Option<Mac> {
    let mut mac = [0; 6];
    let mut parts = text.split(':');
    for slot in &mut mac {
        let part = parts.next()?;
        let [high, low] = part.as_bytes() else {
            return None;
        };
        *slot = (nibble(*high)? << 4) | nibble(*low)?;
    }
    if parts.next().is_some() || !valid_mac(mac) {
        return None;
    }
    Some(mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLES: [PortRole; 6] = [
        PortRole::App,
        PortRole::FirewallApp,
        PortRole::FirewallNet,
        PortRole::NetFirewall,
        PortRole::NetUpstream,
        PortRole::Upstream,
    ];

    fn guest(role: PortRole, segment: u8) -> PortConfig {
        PortConfig::guest(role, Segment::new(segment), [2, 0, 0, 0, 0, segment])
    }

    #[test]
    fn configurations_expose_their_explicit_state() {
        let segment = Segment::new(7);
        assert_eq!(segment.get(), 7);
        let isolated = PortConfig::isolated();
        assert_eq!(
            (isolated.role(), isolated.segment(), isolated.mac()),
            (None, None, None)
        );

        let mac = [2, 0x6a, 0x6f, 0x73, 0, 1];
        let app = PortConfig::guest(PortRole::App, segment, mac);
        assert_eq!(app.role(), Some(PortRole::App));
        assert_eq!(app.segment(), Some(segment));
        assert_eq!(app.mac(), Some(mac));

        let external = PortConfig::external(segment);
        assert_eq!(external.role(), Some(PortRole::Upstream));
        assert_eq!(external.segment(), Some(segment));
        assert_eq!(external.mac(), None);
    }

    #[test]
    fn role_names_are_strict() {
        let names = [
            "app",
            "firewall-app",
            "firewall-net",
            "net-firewall",
            "net-upstream",
            "upstream",
        ];
        for (role, name) in ROLES.into_iter().zip(names) {
            assert_eq!(PortRole::parse(name), Some(role));
        }
        assert_eq!(PortRole::parse("App"), None);
        assert_eq!(PortRole::parse("dom0"), None);
        assert_eq!(PortRole::parse(""), None);
    }

    #[test]
    fn only_adjacent_roles_in_the_same_segment_are_allowed() {
        let segment = 9;
        for source in ROLES {
            for destination in ROLES {
                let expected = matches!(
                    (source, destination),
                    (PortRole::App, PortRole::FirewallApp)
                        | (PortRole::FirewallApp, PortRole::App)
                        | (PortRole::FirewallNet, PortRole::NetFirewall)
                        | (PortRole::NetFirewall, PortRole::FirewallNet)
                        | (PortRole::NetUpstream, PortRole::Upstream)
                        | (PortRole::Upstream, PortRole::NetUpstream)
                );
                assert_eq!(
                    allows(guest(source, segment), guest(destination, segment)),
                    expected,
                    "{source:?} -> {destination:?}"
                );
                assert!(!allows(
                    guest(source, segment),
                    guest(destination, segment + 1)
                ));
            }
        }
        assert!(!allows(
            PortConfig::isolated(),
            guest(PortRole::App, segment)
        ));
        assert!(!allows(
            guest(PortRole::App, segment),
            PortConfig::isolated()
        ));
        assert!(allows(
            guest(PortRole::NetUpstream, segment),
            PortConfig::external(Segment::new(segment))
        ));
        assert!(allows(
            PortConfig::external(Segment::new(segment)),
            guest(PortRole::NetUpstream, segment)
        ));
    }

    #[test]
    fn mac_parser_accepts_only_complete_unicast_addresses() {
        assert_eq!(
            parse_mac("02:6A:6f:73:00:a5"),
            Some([2, 0x6a, 0x6f, 0x73, 0, 0xa5])
        );
        assert!(valid_mac([2, 0, 0, 0, 0, 1]));
        assert!(!valid_mac([0; 6]));
        assert!(!valid_mac([1, 0, 0, 0, 0, 1]));
        for bad in [
            "",
            "02:00:00:00:00",
            "02:00:00:00:00:01:02",
            "2:00:00:00:00:01",
            "002:00:00:00:00:01",
            "gg:00:00:00:00:01",
            "02:00:00:00:00:0x",
            "00:00:00:00:00:00",
            "01:00:00:00:00:01",
            "ff:ff:ff:ff:ff:ff",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }
}
