<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Guest templates

Like QubesOS's TemplateVMs, a template is where software is installed once. App qubes are clones of it. Here, a template is a ZFS volume with an `@base` snapshot. Each app qube is a `zfs clone` of that snapshot, which is instant and shares its blocks until it diverges.

Templates are built on the host from the distributions' official cloud images. Only Debian's, FreeBSD's and Redox's official files are downloaded, and each one is checked against its published checksum.

## The templates

| Recipe          | Base                                  | What it is for                                    | Login user                      |
|-----------------|---------------------------------------|---------------------------------------------------|---------------------------------|
| `debian-13-dev` | Debian 13 "trixie" (generic image)    | Development with Docker Engine, Compose and Buildx | `user`, sudo without password, in `docker` |
| `fbsd15-dev`    | FreeBSD 15.1 (ZFS image)              | Development with Podman and Buildah, in jails, with Linux images via emulation | `user` in `wheel`, `doas` without password |
| `fbsd15-net`    | FreeBSD 15.1 (ZFS image)              | `sys-net`: DHCP on the card, dnsmasq and NAT for `sys-firewall` | `user` in `wheel`, `doas` without password |
| `redox`         | Redox OS `server` nightly             | The Relibc guest (console only, see below)        | Redox's `user`                  |

The development templates also come with git, curl, jq, tmux, vim, htop and a compiler toolchain. They boot into a shell on the serial console, so `jos console` works. There is no password, because the console is reachable only from the host.

```sh
jos template recipes                        # what can be built
jos template install debian-13-dev          # about 5 minutes
jos template install fbsd15-dev             # about 8 minutes

jos create web  --kind app --os linux   --template debian-13-dev
jos start web && jos console web
user@web:~$ docker run --rm hello-world
```

Useful options: `--name` installs a recipe under another name, so you can keep variants. `--disk-gb` sets the size (40 GiB by default, sparse). `--no-boot` stops before provisioning.

On a machine with no network, the install media carries FreeBSD's image, which covers `fbsd15-net` and `fbsd15-dev`. For other images, use `--image FILE --checksums FILE` with a file copied from another machine. `--uplink IFACE` provisions through a host network card before `sys-net` exists.

## How a template is built

```mermaid
flowchart TD
    A[Fetch the image and checksum list] --> B[Check the checksum, then reuse the cached file later]
    B --> C[Create the template's volume and write the image to it]
    C --> D[Boot once with a seed disk that holds the recipe]
    D --> E[Provisioning installs the software, then powers off]
    E --> F[Take the @base snapshot]
```

- The recipes are plain `#cloud-config` files in `templates/`, which you can read and edit. The catalogue of images and checksums is in `crates/juanitos-core/src/template.rs`.
- A corrupt or tampered download fails the check and is deleted.
- Provisioning follows guest reboots, and returns when the guest powers off. Follow it with `jos console <template>`.
- Templates are network clients, so provisioning and updates can download packages.
- Clones do not provision again. The Debian recipe disables cloud-init, and FreeBSD's nuageinit runs only on first boot.

## The guest agent

Every template ships an agent. At boot it mounts the qube's share and sets the host name from it, so each clone has its own name. The agent also runs the daemon that answers `jos run`. Details: [inter-qube](inter-qube.md).

Redox has no agent, so Redox clones keep the template's host name.

## The network template

`sys-net` is the qube that owns the physical network card. The `fbsd15-net` recipe builds it from the FreeBSD image: DHCP on the upstream card, and dnsmasq plus NAT on the downstream side at `10.138.0.0/24`.

A boot script decides which card is which. With two or more cards, the highest-numbered one is downstream, and the others are upstream.

```sh
jos template install fbsd15-net
jos create sys-net --kind net --os freebsd --template fbsd15-net --pci 5/0/0 --autostart
jos create sys-firewall --kind firewall --os unikernel --netvm sys-net --autostart \
    --kernel /usr/local/share/juanitos/jos-firewall.img
```

`jos setup` runs these steps for you on first boot.

## The Redox template

Redox OS is the system Relibc was written for, so a Redox qube is the natural Relibc guest ([Relibc and COSMIC](relibc-cosmic.md)). The recipe installs the `server` nightly, checked against its SHA-256. Redox qubes get an NVMe disk and an e1000 network card, because Redox's virtio drivers need a transport that bhyve does not provide.

```sh
jos create rx --kind app --os redox --template redox --uplink vtnet0
jos start rx
jos run rx uname -a
jos run rx ping -c 1 10.0.2.2
```

**What works:** the boot, the login, the network (DHCP and ping) and `jos run`.

**What does not work:** a display. bhyve's framebuffer crashes bhyve when Redox's PCI code programs it, because Redox reads its size without first switching off memory decoding. The reproducer and the bug report are in `tools/dev/redox-fbuf/`. Until that is fixed upstream, Redox qubes are console-only.

## Updating a template

```sh
jos template run debian-13-dev              # boot it for maintenance; update in `jos console`, then power off
jos template snapshot debian-13-dev 2026-10  # new clones start from this snapshot
```

Existing qubes keep their own clone. To pick up the new snapshot, recreate them, or keep data on a separate disk.

## Verified

- `debian-13-dev` and `fbsd15-dev` were provisioned from their real images. Docker and Podman ran containers on the next boot.
- `fbsd15-net`, `fbsd15-dev` and `redox` were installed and booted under nested bhyve.
- Clones answer `jos run` a second after boot, with no one logged in.
