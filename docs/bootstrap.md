<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Bootstrapping JuanitOS

The idea comes from *Linux From Scratch*: build with the tools you have, use the result to build the real system, then rebuild the system with itself to prove it works. JuanitOS does not compile a C userland. FreeBSD already ships binary releases, so the "toolchain" is Rust, and the "system" is FreeBSD's release files plus packages plus the JuanitOS tools.

```mermaid
flowchart TD
    A[Stage 0: any host with Rust] --> B
    B[Stage 1: FreeBSD VM builds the ISO] --> C
    C[Install from the ISO on real hardware] --> D
    D[Stage 2: JuanitOS builds the ISO again] --> E
    E{Stage 3: same result?}
    E -- yes --> F[Self-hosting]
    E -- no --> D
```

## Stage 0: develop anywhere

The tools (`juanitos-core`, `jos`, `jos-install`, `jos-release`) are plain Rust. They build and test on Windows, Linux and macOS:

```sh
cargo test
jos-release --dry-run all    # prints the FreeBSD commands a real build would run
```

`rust-toolchain.toml` pins the compiler and adds the UEFI and bare-metal targets.

You can test the boot files without FreeBSD. `tools/uefi-test.sh` boots them under QEMU and OVMF on any Linux machine:

```sh
tools/uefi-test.sh boot          # boot card and error path
tools/fetch-freebsd.sh loader    # the real FreeBSD loader, checksum verified
tools/uefi-test.sh boot-loader   # loader runs and reports that no kernel is present
tools/uefi-test.sh firewall      # firewall: DHCP, ARP, ping and NAT
```

The Docker image in the repository builds every Rust artifact, but not the ISO. The ISO needs FreeBSD tools (`makefs`, `pkg`, `tar`).

## Stage 1: build the ISO on FreeBSD

Run as root on FreeBSD 15.1, the same major version as `release/juanitos.toml`. From Linux, a FreeBSD builder VM does the job:

```sh
tools/fetch-freebsd.sh vm                  # official FreeBSD image, checksum verified
jos-release builder --image target/work/freebsd/FreeBSD-15.1-RELEASE-amd64-zfs.qcow2 --auto
```

`--auto` runs unattended. It converts the image, boots it, builds everything in the VM and copies the results back to `<work>/builder/`. The whole console log is in `<work>/builder/console.log`.

Inside a FreeBSD machine you can run the build by hand:

```sh
pkg install -y rust git
kldload virtio_p9fs
mount -t p9fs -o trans=virtio juanitos /mnt
cd /mnt && jos-release all
```

`jos-release all` runs these steps, and each one is also a subcommand:

| Step     | What it does                                                      |
|----------|-------------------------------------------------------------------|
| `fetch`  | Downloads the FreeBSD base and kernel, checked against the release manifest |
| `bins`   | Builds the JuanitOS programs                                      |
| `rootfs` | Unpacks the system and installs the package set                   |
| `pack`   | Makes `juanitos-dom0.txz` and its checksum list                   |
| `iso`    | Adds the boot files, the templates' FreeBSD image, and writes the ISO |

Output goes to `release/out/`.

Things the first real build taught us:

- Run `pkg update` before installing into a fresh root.
- The bhyve firmware package is `edk2-bhyve`.
- Extracted base files are immutable, so clear their flags (`chflags -R noschg`) before removing an old root.
- The two UEFI programs cannot be built by FreeBSD's Rust, so they are built on Linux and handed over.

## Install and check on real hardware

Boot the ISO and install. The installer runs the same host checks as `jos doctor` first and stops if the machine cannot run qubes. Details: [installer](installer.md). Hardware checklist: [hardware testing](hardware-testing.md).

## Stage 2: build JuanitOS on JuanitOS

On the installed system:

```sh
cd /usr/local/src/juanitos    # the source tree and its vendored crates are on the install
jos-release all
```

The dom0 normally has no network, so this one step needs a temporary one. Bring it up with `dhclient` on the card, then stop it afterwards. The qubes' own network does not depend on it. The result is marked `built_on = "juanitos"` and `stage = 2`.

Stage 2 takes about 5 minutes on 8 vCPUs.

## Stage 3: prove it

Install the stage-2 ISO, build again, and compare the two system tarballs:

```sh
jos-release compare stage2/juanitos-dom0.txz stage3/juanitos-dom0.txz
```

The comparison checks every file's path, type, permissions, owner, link target and contents. Expected differences, such as the package database, logs and build stamp, are listed with their reason. Anything else fails the check.

The whole round runs unattended under QEMU:

```sh
jos-release selfhost --iso release/out/builder/JuanitOS-0.1.0-amd64.iso
```

It takes 30 to 60 minutes and needs KVM, so it is not part of `cargo xtask ci`.

## Why not build FreeBSD from source?

It would be a more faithful LFS, but it gains nothing yet, because the system is not patched. When it is (more hardening than `sysctl` allows, or a Relibc port), the build can compile the base system instead of downloading it. The steps are already split for that.
