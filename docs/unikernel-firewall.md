<!-- SPDX-License-Identifier: BSD-3-Clause -->
# sys-firewall: a Rust unikernel

QubesOS offers an optional `sys-firewall` built as a unikernel: a single-purpose VM with no shell, no package manager, and about 30 MB of footprint. This shrinks the attack surface of the most exposed part of the system. JuanitOS does the same thing in Rust.

A unikernel qube is a tiny VM with two network cards. The upstream card connects to `sys-net`. The downstream card connects to the app qubes. It filters and translates addresses (NAT) using rules set by the host.

## Why not reuse the Qubes firewall

- It is written for Xen. Its networking, configuration and database layers have no bhyve equivalent, so they would be rewritten anyway.
- Running it on bhyve would need a second launcher next to `bhyve(8)`.
- The project standard is Rust. Adding OCaml for one component would mean a second toolchain, and the firewall logic is small enough to port.

What we did reuse is the design: one tiny VM, two network cards, NAT and filtering driven by rules from the host.

## How it works

- **No operating system.** It boots as a UEFI application, from a small FAT image. It never leaves the firmware's boot services, and reads its rules from a small config disk.
- **Packets:** app qube → firewall (rules, then NAT) → `sys-net`. Replies come back through the connection table.
- **Addresses:** `jos create` gives each qube a fixed address in `10.137.0.0/16`. The firewall answers DHCP by MAC address, so the qubes need no setup.
- **Rules** are per qube, one line each:

  ```text
  <allow|deny> [tcp|udp|icmp|any] [<ip|cidr|any>] [<port|range>]
  ```

  Everything after the verdict is optional. The first matching rule wins. With no match, the qube's policy applies. The default policy is allow, as in Qubes.

- **Rules reach the firewall through a small disk** written before each boot. Changing rules means restarting the firewall, which takes under a second.

## Using it

```sh
jos create sys-firewall --kind firewall --os unikernel --netvm sys-net --autostart \
    --kernel /usr/local/share/juanitos/jos-firewall.img

jos firewall add work allow tcp any 443   # HTTPS only for work
jos firewall policy work deny             # block everything else for work
jos firewall show work
jos firewall render sys-firewall          # the config text the firewall reads
```

The firewall's log is on its serial console: `jos console sys-firewall`.

## Building it

```sh
rustup target add x86_64-unknown-uefi
(cd crates/jos-firewall && cargo build --release)
jos-release bins          # builds it, and wraps it into release/out/jos-firewall.img
```

The image is installed as `/usr/local/share/juanitos/jos-firewall.img`.

## Code layout

| Crate           | Builds for | What it holds                                             |
|-----------------|------------|-----------------------------------------------------------|
| `jos-fwnet`     | any host   | Packet parsing, ARP, DHCP, NAT, rules. Unit-tested.       |
| `jos-fwcfg`     | any host   | The rules file format, shared by the host and the firewall |
| `jos-firewall`  | UEFI only | The main loop, the network card, the config disk and the clock |

## Testing

- **Under QEMU and OVMF:** `tools/uefi-test.sh firewall` boots the firewall, runs a fake client, and checks DHCP, ARP, ping to the gateway, and NAT to the outside. This test found a real bug: ping replies were dropped because NAT keyed the connection on the wrong identifier. It is fixed, with a regression test.
- **Under nested bhyve:** the same image boots as `sys-firewall` behind `sys-net`, takes its lease, and passes traffic.
- **Rules:** with `work` set to `deny`, plus `allow udp any 53` and `allow tcp any 443`, ping and HTTP are dropped and HTTPS still works.

## Limits

- A rule change needs a restart of the firewall.
- No live control channel yet. A future version may use `virtio-console`.
- The firewall has no shell and no logs beyond its serial console.

## Beyond the firewall

The same mechanism suits other single-purpose VMs, such as a DNS-over-TLS resolver or a WireGuard tunnel. Each is just a different boot image. The host does not need to know what runs inside.

## Alternatives considered

- **Hermit (RustyHermit):** more capable, with threads and `std`, but its bhyve support is unproven. Worth revisiting if a unikernel needs threads.
- **Solo5 with a Rust guest:** a small interface, but its tender is written in C and would be a second launcher.
- **A FreeBSD VM with `pf`:** supported today with `--os freebsd --kind firewall`. It works, but carries a whole OS for one job.
