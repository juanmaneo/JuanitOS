<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Relibc, COSMIC and where they run

The README mentions two projects that shape the desktop and the guests: **Relibc**, Redox OS's Rust libc, and **COSMIC**, the desktop from System76. This page explains where each one runs today.

## Where things run

| Component            | Where                       | libc                                       |
|----------------------|-----------------------------|--------------------------------------------|
| FreeBSD kernel, base | host (dom0)                 | FreeBSD libc (unavoidable)                 |
| `jos` and its tools  | host                        | Rust `std`, which does not depend on the libc |
| COSMIC desktop       | host                        | FreeBSD libc                               |
| FreeBSD guests       | app, net and firewall qubes | FreeBSD libc                               |
| Linux guests         | app and `gpu` qubes         | glibc (NVIDIA's CUDA is only validated with it) |
| Redox guests         | the `redox` template        | **Relibc**, which the whole Redox userland uses |

## Why Relibc is not on the host (yet)

Relibc has no FreeBSD target. Using it on the host would mean porting its platform layer to FreeBSD (a large job), or rebuilding the base system around it. That conflicts with staying close to stock FreeBSD. So:

- The host stays on FreeBSD libc.
- Relibc-based userland lives in a Redox guest, where the whole userland is built on it.
- The `jos` tools are plain Rust, so they could move to Relibc later.

## Redox as a guest

A Redox qube is a real Relibc system. It boots in bhyve, logs in on the serial console, gets a DHCP lease, and answers `jos run`. It uses an NVMe disk and an e1000 network card, because Redox's virtio drivers need a transport that bhyve does not provide.

What does not work is the display. bhyve's framebuffer crashes bhyve when Redox's PCI code programs it, so Redox qubes are console-only. [Templates](templates.md#the-redox-template) has the details.

Future goals:

1. A Redox desktop template, once the framebuffer problem is fixed upstream. Orbital in a qube window would be the natural way to show it in COSMIC.
2. A Relibc port to FreeBSD, starting with what `jos` and COSMIC need.
3. Redox's own package manager inside the qube, for a Redox development template.

## COSMIC

FreeBSD has no COSMIC packages. The ports tree only has an old, unmaintained compositor, and nothing for the rest of the desktop. JuanitOS therefore builds COSMIC itself.

| Need               | Linux usual       | FreeBSD host                                   |
|--------------------|-------------------|------------------------------------------------|
| Compositor, panel  | `cosmic-*`        | built from source by `tools/dev/cosmic-build.sh`, shipped as a local `pkg` repository |
| Graphics driver    | kernel            | `drm-kmod`, picked from the GPU by the installer |
| Seat and VT        | `logind`          | `seatd`                                        |
| Desktop messages   | `dbus`            | `dbus`                                         |
| Login              | `cosmic-greeter`  | `jos-greet`, a JuanitOS login screen           |

### Building the packages

`tools/dev/cosmic-build.sh` runs inside a FreeBSD 15.1 VM:

```sh
tools/dev/freebsd-vm.sh scp freebsd tools/dev/cosmic-build.sh root@127.0.0.1:/root/
tools/dev/freebsd-vm.sh ssh freebsd ./cosmic-build.sh all
tools/dev/freebsd-vm.sh scp freebsd -r root@127.0.0.1:/root/cosmic/repo target/work/cosmic/
```

It builds 26 components. The first build takes about three hours on 10 vCPUs. Some components are built without their Linux-only parts (systemd, logind, journald). Small patches in `tools/dev/cosmic-patches/` fix the FreeBSD issues. The ISO carries the packages, so `pkg install` works offline.

## Login

`jos-greet` runs on `ttyv8` (Alt+F9) and uses the same drawing code as the boot splash.

![login](images/greeter-1-login.png)

- Pick a user and type a password. Left and right change the user, and Tab moves between fields.
- The keyboard layout from the installer is already loaded.
- Root and system accounts are refused. A wrong password costs two seconds.
- After a successful login, COSMIC starts on the same terminal. When you log out, the login screen comes back.
- F1 powers off and F2 reboots. Both need a second press.
- Alt+F1 shows the text console. Alt+F9 comes back.

Not done yet: login records (`who` and `last` do not see graphical logins), and a lock screen.

## The desktop on real hardware

COSMIC runs on the laptop with an Intel GPU, the only real machine tested so far. It also runs in VirtualBox with the `jos_vmsvga` driver, and in QEMU with the UEFI framebuffer fallback. The desktop runs in software there.

![COSMIC on jos_vmsvga in VirtualBox](images/cosmic-vmsvga.png)

![COSMIC on the UEFI frame buffer in QEMU](images/cosmic-efifb.png)

Open problems:

- **Power menu:** shut down and restart did nothing in older builds. The fixed packages are in current ISOs. An install from an older ISO needs the new packages (`pkg install -f cosmic-applets cosmic-osd`), or use the login screen's power buttons.
- **Tiling on the laptop:** the tiling toggle left windows floating there. It does not reproduce in QEMU. The session log at `/var/run/user/<uid>/jos-session.log` shows the likely cause, such as "Failed to create a listener" or "Workspaces subscription failed". Deleting `~/.config/cosmic/com.system76.CosmicComp` and logging in again tests whether old settings are the problem.
