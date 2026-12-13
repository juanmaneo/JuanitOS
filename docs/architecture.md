<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Architecture

JuanitOS runs everything in virtual machines ("qubes"), following the QubesOS model. The host, called dom0, owns the hardware, the storage and the desktop. It never handles untrusted data itself.

```mermaid
graph TD
    H[Host dom0: COSMIC, jos, ZFS]
    N[sys-net: owns the network card]
    F[sys-firewall: Rust unikernel]
    W[work]
    P[personal]
    G[gpu: Linux + NVIDIA]
    T[(templates)]

    H --- N
    N --- F
    F --- W
    F --- P
    F --- G
    T -. clone .-> W
    T -. clone .-> P
    T -. clone .-> G
```

## The qubes

| Qube           | Type       | OS              | What it does                                                    |
|----------------|------------|-----------------|-----------------------------------------------------------------|
| host (dom0)    | —          | FreeBSD         | Runs bhyve, ZFS, the `jos` tools and the desktop. No network.   |
| `sys-net`      | `net`      | FreeBSD         | Owns the network card and gets the address. Treated as untrusted. |
| `sys-firewall` | `firewall` | Rust unikernel  | Sits between app qubes and `sys-net`. NAT and per-qube rules. See [firewall](unikernel-firewall.md). |
| app qubes      | `app`      | FreeBSD or Linux | Cloned from a template. Reach the network only through `sys-firewall`. |
| `gpu`          | `gpu`      | Linux           | Owns the NVIDIA card for CUDA.                                  |
| templates      | `template` | FreeBSD or Linux | Golden images. Never started directly. See [templates](templates.md). |

## Storage

Each FreeBSD or Linux qube's disk is a sparse ZFS volume. A new qube is a clone of a template snapshot, so it appears instantly and takes almost no space until it changes. Unikernel qubes boot from an image and have no volume.

```text
zroot/juanitos/templates/<name>      template volume, with snapshots such as @base
zroot/juanitos/qubes/<name>          clone of a template snapshot, or an empty volume
```

Updating a template and taking a new snapshot changes what future clones start from. Existing qubes keep their origin.

Each FreeBSD or Linux qube also has a *share*: a folder on the host, mounted inside the qube. It holds the qube's name, the files that `jos copy` delivers, and the requests `jos-copy` makes. See [inter-qube](inter-qube.md).

## Networking

Traffic goes one way through the chain:

```text
app qube  →  sys-firewall  →  sys-net  →  network
```

- `sys-net` gets the physical card through passthrough. Its DHCP client gets the address.
- Without an IOMMU, passthrough is not possible. `--uplink IFACE` bridges a host interface instead. The driver then runs in the host, which isolates less.
- The host never forwards packets and never gets an address on the network.

## First boot

The installer leaves a system with no qubes. The first-boot wizard, or `jos setup` from a terminal, creates them the way QubesOS's firstboot does:

1. The templates are built through the host's uplink: the network card on its default route, or the one given with `--uplink`. No `sys-net` exists yet at this point.
2. `sys-net` gets the network card, and `sys-firewall` gets created and started.
3. A `gpu` qube is created if an NVIDIA card was reserved at install time.
4. Devices the host no longer needs are reserved for the next boot.

Both `jos setup` and the wizard skip whatever already exists, so running them again after a failure is safe. `--dry-run` shows the plan without changing anything.

| | |
|---|---|
| ![welcome](images/firstboot-1-welcome.png) | ![network](images/firstboot-2-network.png) |
| ![qubes](images/firstboot-3-qubes.png) | ![summary](images/firstboot-4-summary.png) |
| ![progress](images/firstboot-5-progress.png) | ![done](images/firstboot-6-done.png) |

## VM lifecycle

- `jos start NAME` starts a qube in the background. `jos start --foreground` keeps it in the current terminal.
- `jos stop NAME` asks a FreeBSD or Linux guest to shut down, waits 60 seconds, then forces it off. Guests without an agent are forced off at once.
- `jos stop --all` stops app qubes first, then firewalls, then `sys-net`.
- `jos kill NAME` destroys the VM at once.
- `jos ls` shows `running`, `booting` or `stopped`.

Qubes with `autostart = true` start at boot. At shutdown the same tiered stop runs, with a 20-second timeout per tier.

## Trust boundaries

- **Host and guest** are separated by bhyve and the IOMMU. Passed-through devices must sit in their own IOMMU group.
- **Guest and guest** can only reach each other through the network chain.
- **Files** move between qubes only when dom0 moves them, with `jos copy` or a request the policy allows. No filesystem is shared between two qubes.
- **Host hardening** is in `freebsd/sysctl.conf.sample`. The reasoning is in [security](security.md).

## Tooling

- `juanitos-core` is the shared library. It builds on any OS, but only does real work on FreeBSD.
- `jos` is the command-line tool. Every command accepts `--dry-run`, which prints the host commands instead of running them.
