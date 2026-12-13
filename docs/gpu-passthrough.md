<!-- SPDX-License-Identifier: BSD-3-Clause -->
# GPU passthrough: NVIDIA and CUDA in a Linux qube

NVIDIA's FreeBSD driver has no CUDA support. CUDA work therefore runs in a Linux `gpu` qube, which gets the physical card through passthrough. The host keeps a second GPU, integrated or secondary, for the desktop.

## What you need

- A CPU and chipset with VT-d (Intel) or AMD-Vi, enabled in the firmware.
- FreeBSD 13.2 or newer (14.x recommended).
- `hw.vmm.iommu.enable=1`. On AMD, also `hw.vmm.amdvi.enable=1`. Without the AMD setting, `jos start` fails with `vm_assign_pptdev: Device not configured`. `jos doctor` checks both, and the installer writes both.
- The card and its companion functions (HDMI audio, and the USB-C controller on newer cards) must sit in an IOMMU group that the host does not share with devices it needs.
- The `edk2-bhyve` package. NVIDIA guests must boot UEFI.
- A second display, or remote access. A passed-through card has no display inside the VM.

If `jos doctor` warns `iommu hardware`, the firmware has no DMAR (Intel) or IVRS (AMD) table. IOMMU is probably switched off in the firmware setup.

## Host setup

1. Find the card and its functions:

   ```sh
   jos pci list --gpus
   ```

2. Reserve every function of the card for passthrough:

   ```sh
   jos pci pptdevs 1/0/0 1/0/1
   ```

   Add the printed `pptdevs` line and `hw.vmm.iommu.enable=1` to `/boot/loader.conf`, then reboot. `pciconf -l` should now show `ppt0` and `ppt1`.

   The installer does this for you. Its **Passthrough** page reserves the NVIDIA card by default when another GPU can drive the desktop.

3. Make sure the host's `nvidia` driver does not load for that card. Reserving the card with `pptdevs` is enough, since the reserved devices are claimed before other drivers probe.

## Create the qube

```sh
jos create gpu --kind gpu --os linux --template debian-13-dev \
    --cpus 8 --memory-mb 16384 --pci 1/0/0 --pci 1/0/1
jos start gpu
```

Inside the qube, the card is a normal PCI device. The usual NVIDIA driver and CUDA packages work as they do on any Debian machine:

```sh
lspci | grep -i nvidia
nvidia-smi
```

## Known problems

- **Driver refuses to load (error 43):** some consumer cards detect that they are virtualised. Use a recent driver, since 470 and later allow it on GeForce cards.
- **Large memory mappings:** cards with Resizable BAR need FreeBSD 14 or newer. Otherwise turn Resizable BAR off in the firmware.
- **Card stuck after a guest reboot:** power-cycle the host. `jos kill` also tries a reset.
- **Memory:** the whole guest RAM is locked at start, so the host needs headroom (see `vm.max_wired` in the loader sample).
- **No display:** attach a monitor to the card, or use the serial console and SSH.

## Trying it without the hardware

`jos-release qemu --iommu` starts a dom0 under QEMU with an emulated IOMMU and a second network card. You can then test the whole passthrough path, including `sys-net`, from inside. Set `pptdevs="0/9/0"` in the dom0's `loader.conf` and create `sys-net` with `--pci 0/9/0`.

This has been done on an AMD laptop: `sys-net` saw the emulated card, got a lease, and an app qube behind `sys-firewall` reached the internet. Emulation cannot show IOMMU groups, device resets or option ROMs. Those only show up on real hardware.

## Roadmap

- Check IOMMU groups automatically in `jos doctor`.
- `jos gpu attach` and `jos gpu detach`, to move the card between the CUDA qube and a FreeBSD qube.
- Show the `gpu` qube's screen in COSMIC, using virtio-gpu or shared memory.
