<!-- SPDX-License-Identifier: BSD-3-Clause -->
# jos-hv: the hypervisor kernel

JuanitOS runs its qubes under FreeBSD's bhyve. `jos-hv` is the start of the replacement: a type-1 hypervisor written in Rust that boots straight from the UEFI firmware, takes the machine, and runs guests on the CPU's virtualisation extensions. Think Xen, or bhyve without FreeBSD underneath, written in Rust.

![Four Linux VMs under jos-hv, one per CPU](images/hypervisor-smp.png)

Today it boots, starts one VM on every processor, relays what the guests print, and resets when they are done. In the picture above, four Linux 6.18 kernels boot to userspace side by side in about half a second each.

## What it can run

It looks for a guest on the boot volume, in this order:

| File (under `\EFI\JUANITOS\`)          | Guest                                                        |
|----------------------------------------|--------------------------------------------------------------|
| `GUEST\VMLINUZ` (+ `INITRD`, `CMDLINE`) | A Linux kernel with 256 MiB of memory and a serial console  |
| `GUEST.BIN`                            | A flat binary (up to about 480 KiB), started in real mode at `0:0x7c00` |
| nothing                                | The built-in guest, which walks from real mode to long mode  |

Each processor gets its own copy of the guest, as long as there is memory for it. With one VM, its lines are shown as `guest>`; with several, as `vm0>`, `vm1>` and so on.

The guests see a small PC: a serial port, the interrupt controllers, the PIT timer and the clock. Device memory accesses are trapped and emulated. There is no disk or network yet.

![The built-in guest](images/hypervisor.png)

## What it does at boot

1. Takes the heap, the serial port and the screen from the firmware.
2. Identifies the CPU and checks the extensions. A machine that cannot run guests says so here and stops.
3. Reads the guest, measures the CPU clock, and lists the processors from the ACPI tables.
4. Leaves the firmware's boot services. From here on, the kernel owns the machine.
5. Sets up its own GDT, IDT, timer and page tables.
6. Wakes the other processors. Each one builds its VM and runs it.
7. Prints one line per VM, then resets after a minute.

## Intel and AMD

| CPU   | Extension   | Second-level paging | Status                               |
|-------|-------------|---------------------|--------------------------------------|
| AMD   | AMD-V (SVM) | Nested paging (NPT) | **Works**, tested in QEMU with KVM   |
| Intel | VT-x (VMX)  | EPT                 | Written, not yet run on real silicon |

A Core 2 Duo MacBook Air has VT-x but no EPT, so `jos-hv` will tell you it cannot run guests there. Newer Intel Macs have EPT.

## Trying it

In QEMU, with KVM (the extensions cannot be emulated):

```sh
tools/uefi-test.sh hv             # the built-in guest
tools/uefi-test.sh hv-smp         # the same on four CPUs
tools/uefi-test.sh hv-linux       # boots your own /boot/vmlinuz-* to userspace
tools/uefi-test.sh hv-linux-smp   # four Linux VMs at once
tools/uefi-test.sh hv-shot        # keeps running so you can grab the screen
RUN_SMP=4 RUN_MEM=2048 tools/uefi-test.sh hv-linux-shot
```

Logs and screenshots land in `target/work/uefi-test/`.

On a real machine, the release ISO and the installer put `jos-hv.efi` on the ESP. At boot, press a key during the 3 second wait and pick **Hypervisor kernel (preview)**. The output goes to the screen and to the first serial port.

## Building

```sh
rustup target add x86_64-unknown-uefi
(cd crates/jos-hv && cargo build --release)
(cd crates/jos-hv && cargo test --lib --target x86_64-unknown-linux-gnu)
cargo xtask ci     # all of the above, and the rest of the project
```

## Code layout

Everything lives in `crates/jos-hv/src/`.

| Where                         | What                                                             |
|-------------------------------|------------------------------------------------------------------|
| `lib.rs` and its modules      | The parts that are plain logic, unit-tested on the host: ACPI tables, instruction decoding, guest page walks, device-memory emulation, the PC devices (`uart`, `pic`, `pit`, `rtc`), the Linux boot protocol, CPUID and MSRs for the guest |
| `main.rs`                     | Boot sequence and the summary                                    |
| `vms.rs`                      | One VM per processor: start, run, collect the reports            |
| `arch/`                       | GDT, IDT, timer, interrupt controllers, waking other processors (`smp.rs`) |
| `vm/svm/`, `vm/vmx/`          | The two backends: VMCB/VMCS setup, entry and exit handling       |
| `vm/guest.rs`                 | The built-in guest                                               |

The entry code is written for one ABI detail: on `x86_64-unknown-uefi`, `extern "C"` means the Microsoft calling convention. Every hand-written entry point is `extern "sysv64"` so the assembly and Rust agree on the registers.

## What is next

- Run it on Intel hardware, starting with a MacBook Air.
- Disks and network for guests (virtio).
- FreeBSD as a guest, then the qubes behind it.
- More VMs than processors, with a scheduler.
