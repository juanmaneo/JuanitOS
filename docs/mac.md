<!-- SPDX-License-Identifier: BSD-3-Clause -->
# JuanitOS on an Intel Mac

An Intel Mac boots JuanitOS from its own boot picker. You do not need rEFInd or any other boot manager. The stick and the installed disk show up as **JuanitOS**, with an icon, next to macOS:

![The Startup Manager entry: the JuanitOS icon and label](images/mac-picker.png)

*This is a mock-up made from the generated icon and label files (`cargo xtask screenshots`). It is not a photo of a Mac.*

## Booting

1. Write the ISO to a USB stick with `dd`, as in [Installer](installer.md#writing-the-medium).
2. Plug the stick in, power on, and hold **Option (⌥)** until the Startup Manager appears.
3. Pick **JuanitOS** and press Enter. The JuanitOS boot card appears, followed by the usual boot.

A Mac with JuanitOS installed shows it the same way, from the disk's EFI partition.

On the boot card, the keys work as on a PC: any key opens the menu, Enter boots. jos-boot also honours the Mac's own startup keys, and it flushes the key you used in the picker so that it does not open the menu:

| Hold at the chime    | Effect                                      |
|----------------------|---------------------------------------------|
| Option (⌥)           | Startup Manager (the firmware's own)        |
| Command-V            | Boot JuanitOS verbose, without the countdown |
| Command-S            | Boot JuanitOS single user                   |

`boot-args` in NVRAM work too: `-v` or `-s` make verbose or single user the default entry. From macOS, run `sudo nvram boot-args=-v`. From FreeBSD, run `printf -- -v | efivar -w -n 7c436110-ab2a-4bbb-a880-fe41995c9f82-boot-args`. macOS reads the same variable, so remove it again with `sudo nvram -d boot-args`.

## Making JuanitOS the default

The Mac does not use the `Boot####` entries that `efibootmgr` and the installer write. It remembers a single volume in its own NVRAM variable, `efi-boot-device`. There are two ways to set it:

- **In the Startup Manager:** hold **Control** while you pick JuanitOS. The arrow under the icon turns into a circular arrow, and the choice sticks. Most models support this, but some older firmware ignores it.
- **From macOS**, if it is still installed. Mount the EFI partition, then bless the file:

  ```sh
  sudo diskutil mount disk0s1        # the EFI partition JuanitOS uses
  sudo bless --mount /Volumes/EFI --setBoot \
       --file /Volumes/EFI/System/Library/CoreServices/boot.efi
  ```

  On OS X 10.11 and later, System Integrity Protection blocks this. Run it from the Recovery system's Terminal instead (hold Command-R at the chime).

The *Startup Disk* pane in System Preferences only lists macOS and Boot Camp volumes, so JuanitOS does not appear there. To give the Mac back to macOS, pick macOS in that pane.

## What is on the EFI partition

The release image and the installer write the same files:

| File | Purpose |
|------|---------|
| `System/Library/CoreServices/boot.efi` | jos-boot. Apple's firmware looks here first. |
| `System/Library/CoreServices/.disk_label`, `.disk_label_2x` | The name "JuanitOS" as an image, in Apple's 8-bit grey format (12 px high; 24 px for Retina) |
| `System/Library/CoreServices/.disk_label.contentDetails` | The same name as text, for VoiceOver |
| `System/Library/CoreServices/SystemVersion.plist` | Product name and version. Some firmware and tools look for it. |
| `.VolumeIcon.icns` | The icon. It has the classic `it32`+`t8mk` images that 2008–2012 firmware reads, plus PNG `ic07`/`ic08`/`ic13` for later models. |
| `EFI/BOOT/BOOTX64.EFI` | jos-boot again, the fallback every PC uses |
| `EFI/FREEBSD/LOADER.EFI` | FreeBSD's loader. jos-boot starts it from the same partition. |

`jos-release mac-files --out DIR` writes the Mac files on their own, so you can inspect them. Without the label files, the picker calls a FAT volume "EFI Boot".

**Sharing the EFI partition with another system:** if another system already owns `EFI/BOOT/BOOTX64.EFI` or `System/Library/CoreServices/boot.efi`, the installer leaves them alone. JuanitOS is then reached through that system's boot menu (see [Installer](installer.md#choosing-a-disk)). The Mac entry is added only when it is free.

## Why the stick is plain GPT

When the ISO is written to a stick, it carries a GPT with an EFI partition and a protective MBR. This is the layout Apple's firmware expects on a USB disk. Two details matter:

- **No hybrid MBR.** If the MBR lists real partitions, a Mac offers the stick as a BIOS ("Windows") boot through Boot Camp's compatibility mode, instead of as an EFI volume.
- **The backup GPT is really there.** FreeBSD's `mkisoimages.sh` leaves it out. Firmware built on Intel's partition driver, which includes Apple's, then "repairs" the GPT by writing over the end of the ISO. `jos-release` pads the image by 32 KiB and writes the backup header there.

To try the layout without a Mac, run `tools/uefi-test.sh mac`. It boots OVMF with jos-boot only at `System/Library/CoreServices/boot.efi` and no `BOOTX64.EFI`.

## Which Macs

- **All Intel Macs with 64-bit EFI:** roughly everything from late 2007 on, including every MacBook Air (MacBookAir1,1 onward).
- **Not supported:** the 2006–2007 models with 32-bit EFI (MacBook1,1 and 2,1, MacBook Pro 1,x and 2,x, iMac4,x and 5,x, Mac mini 1,1 and 2,1, Mac Pro 1,1 and 2,1). Their firmware cannot start a 64-bit EFI program. Their BIOS compatibility mode only starts CDs and internal disks, not USB sticks.
- **Graphics:** jos-boot uses the largest screen mode the firmware offers. On a Mac that is usually just the panel's native size: 1280×800 on the Core 2 Airs, 1366×768 or 1440×900 on the 2010+ Airs. A few early Macs have no GOP graphics at all (UGA only). On those, jos-boot skips the card and boots in text mode, still honouring Command-V/S.

### Core 2 vs. newer MacBook Airs

The JuanitOS desktop runs on any of them. The qubes are a different story:

- **Core 2 MacBook Airs (2008–2010)** have VT-x but no EPT (nested paging). Without EPT, the bhyve qubes cannot start. The [hypervisor kernel](hypervisor.md) now has shadow paging for them, but its Intel path still needs testing on real hardware.
- **2011 and later Airs (Sandy Bridge and up)** have EPT. They can use bhyve today; `jos-hv`'s Intel path also still needs testing on real hardware.

Install the last firmware update macOS offered for your model. Some early firmware leaves VT-x switched off.

## What only a real Mac can check

The file formats are tested byte by byte (`crates/jos-release/src/mac.rs`), and the OVMF run boots the blessed path. The following can only be checked on a real Mac. Please report what you see ([hardware testing](hardware-testing.md)):

- whether the label and icon show up on your model (the firmware caches labels; unplug and replug the stick if the old name shows);
- whether Command-V/S and `boot-args` are picked up;
- whether Control-click makes the choice stick.

## Sources

- OpenCorePkg: `OcAppleBootPolicyLib.c` (the boot paths Apple firmware tries), `OcBootManagementLib/BootEntryInfo.c` and `Utilities/disklabel` (the `.disk_label` format and palette), `Include/Apple/IndustryStandard/AppleIcon.h` (icns types), and `Include/Apple/Protocol/AppleKeyMapAggregator.h` (held keys). See https://github.com/acidanthera/OpenCorePkg.
- rEFIt, "Volume labels": https://refit.sourceforge.net/info/vollabel.html.
- PureDarwin, which builds Darwin USB images for the same firmware: https://github.com/PureDarwin/PureDarwin.
- Apple, "Change your Mac startup disk" (Control in the Startup Manager) and `bless(8)`.
