<!-- SPDX-License-Identifier: BSD-3-Clause -->
# JuanitOS

[![CI](https://github.com/juanmaneo/JuanitOS/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/juanmaneo/JuanitOS/actions/workflows/ci.yml)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](#license)

A FreeBSD distribution with bhyve, aiming to be like QubesOS for FreeBSD. Inspired by TrueNAS Core, Hellfire, HardenedBSD, CLIP OS and Redox OS, and it uses the COSMIC desktop.

- **Qubes**: every app runs in its own bhyve VM, cloned from a template on ZFS.
- **Network through a firewall**: `sys-net` owns the network card, `sys-firewall` is a small Rust unikernel.
- **Graphical boot, installer and login**, with the COSMIC desktop.
- **GPU for CUDA**: a Linux `gpu` qube gets the NVIDIA card.
- **Written in Rust**, down to a [hypervisor kernel](docs/hypervisor.md) that boots Linux and FreeBSD VMs and schedules them across CPUs (preview).

## Screenshots

| | |
|---|---|
| ![Boot](docs/images/boot-card.png) | ![Installer](docs/images/installer-1-welcome.png) |
| Boot: icons light up as the system starts | Graphical installer |
| ![Disk](docs/images/installer-3-disk.png) | ![First boot](docs/images/firstboot-3-qubes.png) |
| Choose the disk, or install next to other systems | First-boot wizard: choose the app qubes |
| ![Login](docs/images/greeter-1-login.png) | ![Desktop](docs/images/cosmic-vmsvga.png) |
| Login screen | COSMIC desktop |
| ![Hypervisor](docs/images/hypervisor-smp.png) | ![FreeBSD guest](docs/images/hypervisor-freebsd.png) |
| `jos-hv`: four Linux VMs | `jos-hv`: FreeBSD 15.1 reaching userland |
| ![Mac boot picker](docs/images/mac-picker.png) | ![Hypervisor guest](docs/images/hypervisor.png) |
| Intel Mac boot picker: JuanitOS with its icon (mock-up) | `jos-hv`: the built-in paging test guest |

## Install

1. Build the ISO on FreeBSD 15.1 as root (a VM is fine, see [bootstrap](docs/bootstrap.md) for building from Linux):

   ```sh
   rustup target add x86_64-unknown-uefi x86_64-unknown-none
   cargo build --release
   ./target/release/jos-release all
   ```

   The ISO lands in `release/out/`. To try it in a VM first: `./target/release/jos-release qemu`.

2. Write it to a USB stick (`/dev/sdX` is the whole stick):

   ```sh
   dd if=JuanitOS-0.1.0-amd64.iso of=/dev/sdX bs=4M conv=fsync status=progress
   ```

3. Boot the stick and follow the installer. It checks the hardware before it touches a disk.
4. On first boot, the wizard creates the network and app qubes.

More: [installer](docs/installer.md), [hardware testing](docs/hardware-testing.md).

## Quick start

On an installed system, after the first-boot wizard:

```sh
jos doctor                                          # can this machine run qubes?
jos create dev --kind app --os freebsd --template fbsd15-dev
jos start dev
jos run dev -- podman version                       # run a command inside the qube
jos console dev                                    # or open a shell in it
```

## Documentation

- [Architecture](docs/architecture.md): the qubes, storage, networking, first boot
- [Bootstrap](docs/bootstrap.md): how the system builds itself
- [Installer](docs/installer.md): the install medium and the installer
- [Templates](docs/templates.md): FreeBSD, Debian and Redox templates
- [Inter-qube](docs/inter-qube.md): sharing files, running commands, the policy
- [GPU passthrough](docs/gpu-passthrough.md): NVIDIA and CUDA in a Linux qube
- [Firewall](docs/unikernel-firewall.md): the Rust unikernel `sys-firewall`
- [Hypervisor](docs/hypervisor.md): `jos-hv`, the Rust hypervisor kernel (preview)
- [Intel Macs](docs/mac.md): boot from Apple's picker, without rEFInd
- [Boot](docs/boot-splash.md): the graphical boot and its fallbacks
- [Relibc and COSMIC](docs/relibc-cosmic.md): the desktop and the libc
- [Security](docs/security.md): what we borrow and what we changed
- [Secure Boot](docs/secure-boot.md): UEFI Secure Boot with your own keys
- [Hardware testing](docs/hardware-testing.md): first boot on a new machine

## Status

v0.1, for FreeBSD 15.1. It has been run in QEMU and VirtualBox, and on a laptop with an Intel GPU.

Not tested yet: Wi-Fi, passthrough on real hardware, `jos setup` and Secure Boot on real hardware, and a display for Redox qubes.

## Development

```sh
cargo xtask ci          # lint, tests, coverage gate, UEFI builds
cargo xtask test        # tests only
cargo xtask screenshots # regenerate docs/images
cargo xtask fuzz        # fuzz the hypervisor's parsers
```

Most commands accept `--dry-run`, so the CLI can be tried on Linux and macOS.

## License

BSD-3-Clause ([LICENSE](LICENSE)). Some files keep their own licenses, listed in [THIRD_PARTY.md](THIRD_PARTY.md). Built ISOs include GPL software (such as COSMIC and git), so publishing one means publishing their sources too; see [THIRD_PARTY.md](THIRD_PARTY.md#built-images-iso-dom0-tarball).

Contributions are under BSD-3-Clause. Add yourself to [AUTHORS](AUTHORS) with your first change.
