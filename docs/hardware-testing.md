<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Testing JuanitOS on a real machine

A checklist for the first boot of the live ISO on new hardware. The aim is to get everything needed to fix a failure from a single try. The result is one text report, plus a few photos.

## 1. Firmware settings

In the BIOS or UEFI setup:

- **Secure Boot: off.** The ISO's boot files are not signed. You can turn it back on later with your own keys ([Secure Boot](secure-boot.md)).
- **Intel VT-x and VT-d: on** (AMD: SVM and IOMMU). Without VT-x no qube starts. Without VT-d, passthrough (for `sys-net`'s card and the `gpu` qube) fails.
- **Hybrid graphics laptop:** keep the internal screen on the integrated GPU. The desktop runs there. The discrete NVIDIA card is the one given to the `gpu` qube.

Write down the firmware version. It is shown on the setup's main page.

## 2. Write the stick

```sh
# on Linux, as root; /dev/sdX is the whole stick, not a partition
dd if=JuanitOS-0.1.0-amd64.iso of=/dev/sdX bs=4M conv=fsync status=progress
```

Use `dd` for a first test. Ventoy adds its own boot layer, so a failure could come from either. Check the image first with `sha256sum -c JuanitOS-0.1.0-amd64.iso.sha256`.

Keep a second USB stick formatted as FAT32 to bring the report back.

## 3. Boot and watch the icons

Pick the stick in the firmware's boot menu. That is often F12; on a Mac, hold Option and pick "JuanitOS" ([Mac](mac.md)). The boot card shows six icons that light up in turn. The last one lit tells you how far the boot got ([boot](boot-splash.md)).

| Last icon lit | What runs next | If it stops there |
|---------------|----------------|-------------------|
| 1 boot        | The pre-loader hands over to FreeBSD's loader, which reads the kernel. The screen goes black for 1 to 3 seconds. This is normal. | The loader failed. Reboot: the card then says *The last boot did not finish* and boots verbose. Photograph the last screen. |
| 2 kernel      | The kernel finds the hardware and mounts the root file system | A failed mount (for example *error 19*) switches to text after a few seconds and shows the messages. Photograph them. A frozen screen means a driver is hanging. Reboot and choose *Boot verbose*. |
| 3 storage     | The system services start, and the network comes up. DHCP can take a while without a cable. | Wait a minute, then press **Esc** to see the text console. |
| 4 network     | The splash ends and the installer starts | Press **Esc**, as above. |
| all           | The graphical installer (or the text installer on a machine without a screen) | Nothing: you are done. |

**Boot verbose:** press any key except Enter while the first card is shown, then choose *Boot verbose* from the menu. Every message is then printed. *Single user* gives a root shell before the services start.

## 4. Write the report from the live system

The doctor needs a shell, not the installer:

1. On the installer's Welcome page, choose **Quit** (or **Exit to console** after a failed install). Log in as `root`. The live medium has no password.
2. Write the report to `/tmp`, which lives in memory:

   ```sh
   jos doctor --report /tmp/report.txt
   ```

   The report is written even when the doctor ends with `some checks failed`. That is the case it is for.

3. Copy it to the FAT stick. Find the stick with `dmesg | tail` (for example `da1`) and its partition with `gpart show da1`:

   ```sh
   mount -t msdosfs /dev/da1s1 /mnt    # da1s1 for MBR, da1p1 for GPT
   cp /tmp/report.txt /mnt/
   umount /mnt
   ```

`Alt-F1` to `Alt-F8` switch text consoles if the installer is in the way.

The report contains the doctor checks, the boot messages that matter, the CPU and memory, the PCI devices, the loaded modules, the disks, the network interfaces and the configuration files. Serial numbers and UUIDs are removed. MAC addresses and the host name are kept, so check the file before you post it publicly.

## 5. After an install

Once the installed system boots, write a second report as root with `jos doctor --report /root/report.txt`. It shows how the installed system sees the graphics driver and the reserved devices. Note whether the login screen and a COSMIC session appear.

### Network on the installed system

The installed system has **no network of its own**, by design. Plugging in a USB Ethernet adapter makes the interface appear (for example `ue0`), but nothing runs DHCP on it. That is intentional: the host never gets an address. The qubes do. Two ways to get connected:

- **The normal way:** plug in the adapter, then press Rescan on the wizard's Network page. Or, as root, run `jos setup --uplink ue0`. Everything is built from the FreeBSD image on the install media, so the host downloads nothing.
- **An image that is not on the media** (such as `debian-13-dev`): fetch it and its checksum list on another machine, copy them to a USB stick, then run `jos template install debian-13-dev --image FILE --checksums FILE`.

For the stage-2 rebuild only ([bootstrap](bootstrap.md)), the host needs a temporary address. Run `dhclient ue0` as root, and stop that process when the build is done.

## 6. What to send back

- `report.txt`, and the report from the installed system if you have one
- Photos of the screen where the boot stopped, and which icon was the last one lit
- How the stick was written (`dd`, or Ventoy and its version) and the firmware boot mode
- The machine model and firmware version
- Anything you typed at a prompt, and what it answered
