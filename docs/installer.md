<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Install medium and installer

## One system, two ways to boot it

The ISO holds one system: FreeBSD, the JuanitOS tools and the desktop. You boot it live first. What you see on the live system is what gets installed. The installer checks the hardware before it touches a disk, and writes the report to `/usr/local/etc/juanitos/install-report.txt`.

The ISO boots two ways. UEFI runs the graphical installer, and legacy BIOS runs the text installer.

## Writing the medium

- **`dd` (recommended for a first test):**

  ```sh
  dd if=JuanitOS-0.1.0-amd64.iso of=/dev/sdX bs=4M conv=fsync status=progress
  ```

- **Ventoy:** copy the ISO onto a Ventoy stick with an exFAT, NTFS or ext4 data partition. The copy must be a plain, fully allocated file, not a sparse one. Ventoy 1.1.18 has been tested with both UEFI and BIOS. Ventoy older than 1.1.08 cannot boot FreeBSD 15 images, so the ISO ships its own module to cover that case.

- **Ventoy's direct boot:** some firmware, such as Apple's 64-bit EFI, only boots Ventoy in GRUB2 mode. For those, copy the `.iso.vcfg` file that `jos-release iso` writes next to the ISO. Ventoy then offers a *direct kernel boot* entry. It skips the graphical boot, so there is no splash until the system starts.

- **Intel Macs:** write the ISO with `dd`, then hold Option at the chime. The stick appears as "JuanitOS", with its icon. Apple firmware can hide text output, so the installer switches the console to graphics mode before it draws. The 2006–2007 models with 32-bit EFI are not supported. See [JuanitOS on an Intel Mac](mac.md).

## The steps

The graphical installer walks through these pages in order. Back and Next are at the bottom. Next is disabled until the page is valid.

| Page        | What you decide                                                    |
|-------------|--------------------------------------------------------------------|
| Welcome     | Start, or quit to a console                                        |
| Keyboard    | Your keyboard layout. It is also used for the login screen.        |
| Hardware    | The results of the host checks (VT-x, IOMMU, modules, devices)     |
| Disk        | Install next to other systems, erase the disk, or partition by hand |
| Partitions  | Only when you chose manual partitioning                            |
| Encryption  | Whether to encrypt the disk (on by default)                        |
| System      | Host name, and whether COSMIC starts at boot                       |
| Passthrough | Which GPUs and network cards are reserved for qubes                |
| Users       | Root password and your user account                                |
| Summary     | What will happen to the disk. Nothing is written until you tick the confirmation. |
| Install     | Progress                                                           |
| Finish      | Reboot, or exit to a console                                       |

| | |
|---|---|
| ![welcome](images/installer-1-welcome.png) | ![keyboard](images/installer-1b-keyboard.png) |
| ![hardware](images/installer-2-hardware.png) | ![disk](images/installer-3-disk.png) |
| ![partitions](images/installer-3b-partitions.png) | ![encryption](images/installer-4-encryption.png) |
| ![system](images/installer-5-system.png) | ![passthrough](images/installer-6-passthrough.png) |
| ![users](images/installer-7-users.png) | ![summary](images/installer-8-summary.png) |
| ![install](images/installer-9-install.png) | ![finish](images/installer-10-finish.png) |

On the Passthrough page, the NVIDIA card is ticked by default when another GPU drives the desktop. Network cards are not ticked by default, because the host needs one to download the templates until `sys-net` exists. Reserving every GPU is allowed, but then the desktop has no screen of its own.

The keyboard, mouse and fields work as you would expect: Tab and arrows move, Enter and Space press, Esc goes back. Mouse clicks work too.

## Choosing a disk

- **Install next to other systems:** the new system takes the largest free area and shares the EFI partition. Nothing is erased. The installer never resizes partitions, so shrink the other system first with its own tools. The free space must be at least 16 GiB plus the swap. The disk must be GPT with an EFI partition, and must not already carry the `swap0` or `zfs0` labels of an earlier JuanitOS install.
- **Erase the whole disk:** creates a new GPT layout with EFI, swap and a ZFS pool. **Everything on the disk is lost.**
- **Partition by hand:** you add, keep or delete partitions yourself. The layout needs a ZFS pool of at least 16 GiB and an EFI partition.

On a machine with another system, JuanitOS adds its boot entry last, so the other system still boots by default. To pick JuanitOS, use the firmware's boot menu, or add a GRUB entry on the Linux side:

```sh
# /etc/grub.d/40_custom, then run update-grub or grub-mkconfig
menuentry "JuanitOS" {
    insmod part_gpt
    insmod fat
    search --no-floppy --file --set=root /EFI/JUANITOS/BOOTX64.EFI
    chainloader /EFI/JUANITOS/BOOTX64.EFI
}
```

## Encryption

The passphrase must be 8 to 128 printable ASCII characters. The boot loader types on a US layout, so other characters cannot be entered there.

One passphrase protects two layers:

- **GELI** encrypts the whole ZFS partition and swap. The boot loader asks for the passphrase.
- **ZFS native encryption** encrypts the `home`, `tmp`, `var` and qubes datasets. Its key is derived from the same passphrase, so it is a different key from GELI's.

**Keep a copy of the passphrase.** Also run `geli backup` and keep the file. Without the GELI header (which holds the salt), the pool cannot be read even with the passphrase. The encrypted boot path has not been tested on hardware yet. Details: [security](security.md).

## Keyboard layout

The kernel starts with a US keymap, so the keys do not match their labels on other layouts. A password typed in the wrong layout is not the password you set. The Keyboard page comes early, and lets you type a test. The chosen layout is saved, loaded at boot, and used by the login screen and the desktop.

## Text and unattended installs

Without a screen (serial console, or `--ui text`) the same questions are asked as text prompts. Every answer can also be given as a flag:

```sh
jos-install --non-interactive --disk nda0 --hostname lab --swap-gb 8 \
    --keymap fr.macbook --passphrase-file /root/disk.pass \
    --root-password '...' --user alice --user-password '...' \
    --pci 1/0/0 --pci 1/0/1
```

The passphrase file must be a regular file with mode 0600 or stricter, holding one line. The passphrase is never given on the command line. Use `--no-encrypt` to skip encryption, and `--alongside` for an install next to another system.

## What the installer does

1. Runs the host checks. Stops unless `--ignore-doctor` is given.
2. Creates the partitions and the ZFS pool. Both are laid out the same way however you chose them.
3. Unpacks the system from the ISO's tarball onto the pool, and copies the template images into the cache for the first-boot wizard.
4. Writes the system's configuration files, including the reserved devices.
5. Installs the boot files on the EFI partition. It also writes the boot entry, and BIOS boot code on BIOS machines.
6. Sets the root password and creates your user, through `pw` in a chroot. The password is sent over stdin, never as an argument.

## Testing without hardware

- `jos-release qemu` boots the ISO in QEMU and creates a 40 GiB disk. `--headless` uses only the serial console.
- `jos-release vbox` runs the whole install and login in VirtualBox, unattended. It checks that the screen, the login screen and the COSMIC desktop come up.
- `jos-release oci` runs the system's userland in a container on FreeBSD, and checks that the tools run.
