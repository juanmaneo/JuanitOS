<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Security

JuanitOS borrows ideas from three projects. Each solves a different part of the problem. The table shows what we took, what is in place, and what is still planned.

| Project                   | Idea taken                                                          | Status in JuanitOS |
|---------------------------|---------------------------------------------------------------------|--------------------|
| QubesOS                   | Compartments: every workload is a VM, cloned from templates, behind a network chain | The whole model: templates, `sys-net`, `sys-firewall`, a dom0 with no network |
| QubesOS (mirage-firewall) | A firewall as a unikernel, with no general-purpose OS               | `sys-firewall` in Rust ([firewall](unikernel-firewall.md)) |
| HardenedBSD               | Exploit mitigations for the host kernel and userland                | `freebsd/sysctl.conf.sample` |
| CLIP OS                   | An immutable system image, reproducible builds, and controlled data flows between levels | Partly: read-only live medium, one artifact for the system, a repeatable build, and policy-controlled file transfers |

## What we take from each

**QubesOS.** Each workload runs in a VM, and VMs are disposable clones of a template. Network traffic goes through `sys-net` and `sys-firewall`. Files move only through the host, under a policy ([inter-qube](inter-qube.md)).

**CLIP OS.** Three ideas matter here. The system is built as one image, and updates replace the image. The build is reproducible, and `jos-release` is the only build path. Privileged code is kept small and written in a memory-safe language. JuanitOS builds the system as one tarball, and runs it read-only on the live medium. Stage 3 of the [bootstrap](bootstrap.md) checks that rebuilding gives the same result.

**HardenedBSD.** Mitigations are applied through `sysctl`, such as ASLR, W^X, hiding other users' processes, no core dumps, and no packet forwarding on the host. Running the host on HardenedBSD itself is supported, but not tested.

## Where JuanitOS differs

- **The host is FreeBSD, not a minimal Linux.** Reusing FreeBSD's release, with bhyve, ZFS and `pkg`, is what makes the project possible for one person. The cost is a larger trusted base than CLIP OS or Qubes' dom0.
- **Secure Boot uses the owner's keys, and stops at the loader.** No key is signed by Microsoft. `jos secureboot` makes your own key set and signs the boot files ([Secure Boot](secure-boot.md)). The kernel is not checked, and ZFS-level integrity (boot environments, checksum policies) is future work.
- **The GPU is a trade-off.** A Linux qube with an NVIDIA card has a large driver surface, which CLIP OS would avoid. It lives in its own qube, with no network by default.

## Host hardening checklist

- Apply the lines you want from `freebsd/sysctl.conf.sample`. The installer copies it to `/usr/local/share/juanitos/`.
- `hw.vmm.iommu.enable=1`, and every passthrough device reserved at boot. `jos doctor` checks both.
- SSH and sendmail are off on the host. The host's only network interfaces are the bridges to `sys-net`.
- `jos_enable="YES"` is the only service that starts VMs. App qubes reach the network only through `sys-firewall`.

## Disk encryption

The installer encrypts the disk by default. `--no-encrypt` turns it off, and `--passphrase-file` reads the passphrase without a prompt.

Two layers use one passphrase:

- **GELI** (AES-256-XTS) encrypts the whole ZFS partition and swap. The boot loader asks for the passphrase before the kernel starts.
- **ZFS native encryption** (AES-256-GCM) encrypts the `home`, `tmp`, `var` and qubes datasets. Its key is separate from GELI's. It is derived from the passphrase like this:

  ```text
  zfs_key = PBKDF2-HMAC-SHA512(passphrase,
                               salt = "JuanitOS zfs key v1" + 0x00 + geli_salt,
                               iterations = geli_iterations,
                               length = 32 bytes)
  ```

  The derived key is stored in `/etc/zfs/juanitos.key`, mode 0400, under the encrypted pool, and loaded at boot.

The two layers use different ciphers because neither tool supports the other's mode: GELI supports only XTS (no authentication), and ZFS native encryption supports only GCM (authenticated). Both use AES-256, and the keys are separate, so one layer's output does not reveal the other's key. A test vector for the derivation is in `crates/jos-install/src/crypt.rs`.

Not encrypted by ZFS: the root and `usr` datasets. The boot loader cannot mount an encrypted root, so GELI covers them instead. The EFI partition is not encrypted, and holds no secrets.

**Recovery:** keep the passphrase, and run `geli backup`. The GELI header holds the salt and iteration count. Losing it makes the pool unreadable even with the passphrase.

**Status:** the encrypted boot path has not been tested on real hardware yet.
