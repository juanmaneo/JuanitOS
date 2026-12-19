<!-- SPDX-License-Identifier: BSD-3-Clause -->
# jos-hv: the hypervisor kernel

JuanitOS uses FreeBSD's bhyve today. `jos-hv` is the Rust replacement being built underneath it: a type-1 hypervisor that boots directly from UEFI, owns the machine, and runs the qubes as guests.

It already boots **Linux and FreeBSD**, with disk, console, networking, interrupt controllers and a preemptive scheduler.

![FreeBSD 15.1 reaching userland under jos-hv](images/hypervisor-freebsd.png)

## Guests

`jos-hv` looks on the boot volume in this order:

| File under `\EFI\JUANITOS\` | Guest |
|-----------------------------|-------|
| `GUEST\KERNEL` + optional `LOADER.CONF`, `MFSROOT` | FreeBSD amd64, 512 MiB, loaded directly like bhyveload does |
| `GUEST\VMLINUZ` + optional `INITRD`, `CMDLINE` | Linux, 256 MiB, through the x86 boot protocol |
| `GUEST.BIN` | A flat binary, up to about 480 KiB, started at `0:0x7c00` |
| none of these | The built-in real-mode-to-long-mode test guest |

Each VM gets its own memory and devices. By default there is one VM per CPU. An optional `\EFI\JUANITOS\VMS` file can run more:

```text
vms 8          # 1–64 VMs
slice 10       # milliseconds per time slice
weight 0 512   # relative CPU share of VM 0
```

![Four Linux VMs sharing jos-hv](images/hypervisor-smp.png)

## What a guest gets

- A serial console, 8259 PIC, local APIC and I/O APIC, PIT, RTC, and ACPI tables with a PM timer and power-off.
- Linux also gets virtio devices, discovered through ACPI:
  - **Disk:** `\EFI\JUANITOS\GUEST\DISK` becomes `/dev/vda`. Each VM has a RAM-backed copy-on-write view, so writes currently last only until reset.
  - **Console:** `hvc0`, for output.
  - **Network:** only NICs explicitly assigned by `net` lines in `\EFI\JUANITOS\VMS` are exposed. They attach to a policy-enforcing switch with isolated ports by default. The allowed Ethernet adjacencies are app ↔ firewall-app, firewall-net ↔ net-firewall, and net-upstream ↔ upstream, and every pair must also share a segment ID. Known unicast, unknown unicast, ARP, multicast and broadcast all use the same policy. Guest MACs are pinned; a role/segment change flushes queues and learned routes. There is no dom0 network interface.

  For example, this declares one app, one firewall with two NICs, one net qube with two NICs, and an upstream endpoint:

  ```text
  vms 3
  net 0 0 0 app 1 02:00:00:00:00:10
  net 1 1 0 firewall-app 1 02:00:00:00:00:11
  net 1 2 1 firewall-net 2 02:00:00:00:00:12
  net 2 3 0 net-firewall 2 02:00:00:00:00:13
  net 2 4 1 net-upstream 3 02:00:00:00:00:14
  net external 5 3
  ```

  The hypervisor controls only Ethernet adjacency. The firewall and net guests must perform IP forwarding, connection tracking and NAT themselves. `Hub::send_external` / `Hub::receive_external` are the checked boundary for an upstream backend; this build does not yet attach a physical or host-user-network backend to it, so the example topology is policy configuration, not internet connectivity.
- FreeBSD currently uses its preloaded `MFSROOT` image as the root disk. It has no virtio-mmio driver in GENERIC, and jos-hv has no PCI bus yet.

Each VM still has one virtual CPU. There is no PCI, HPET or persistent host disk yet.

## CPUs and paging

| CPU feature | Status on this AMD test machine |
|-------------|---------------------------------|
| AMD-V with nested paging (NPT) | Tested in QEMU/KVM |
| AMD-V with shadow paging | Tested with NPT hidden |
| Intel VT-x with EPT | Written; not run on Intel hardware |
| Intel VT-x without EPT, using shadow paging | Written; not run on Intel hardware |

Shadow paging lets CPUs without second-level translation run guests, including the Core 2 MacBook Air's VT-x. It is selected automatically when EPT/NPT is absent. A file `\EFI\JUANITOS\PAGING` containing `shadow` forces it for testing.

The Intel paths compile and pass all host checks, but **still need a run on a real Intel Mac**. See [JuanitOS on an Intel Mac](mac.md) for the boot picker and model notes.

## Try it

These tests need Linux, QEMU and KVM. The first FreeBSD run downloads the release kernel and rescue files.

```sh
tools/uefi-test.sh build
tools/uefi-test.sh hv                 # built-in guest
tools/uefi-test.sh hv-smp             # four built-in guests
tools/uefi-test.sh hv-linux           # Linux to userland, using its APICs
tools/uefi-test.sh hv-linux-smp       # four Linux VMs
tools/uefi-test.sh hv-linux-disk      # ext4 read, write and read-back
tools/uefi-test.sh hv-linux-net       # two app-role VMs boot, but cannot reach each other
tools/uefi-test.sh hv-freebsd         # FreeBSD to userland and ACPI power-off
tools/uefi-test.sh hv-freebsd-pci     # actual FreeBSD virtio-pci block/net attach + DMA I/O
tools/uefi-test.sh hv-sched           # eight VMs on two CPUs
tools/uefi-test.sh hv-linux-sched     # four Linux VMs on two CPUs
tools/uefi-test.sh hv-shadow          # paging tests without NPT
tools/uefi-test.sh hv-linux-shadow    # Linux without NPT
tools/uefi-test.sh mac                # the Intel Mac ESP layout
```

Logs and screen captures land in `target/work/uefi-test/`.

On a real machine, choose **Hypervisor kernel (preview)** in the `jos-boot` menu. Output goes to the screen and the first serial port; a MacBook Air has no serial port, so use its screen.

## Build and check

```sh
cargo xtask ci                   # everything, including the coverage gate
cargo xtask fuzz --smoke         # short fuzz run, as in CI
cargo xtask fuzz walk --time 600 # fuzz one parser for ten minutes
```

The hypervisor library must cover 100% of its lines, functions and regions in host tests. Eleven fuzz targets feed it guest- and firmware-controlled data with AddressSanitizer enabled.

## Code layout

Everything is in `crates/jos-hv/`.

| Where | What |
|-------|------|
| `src/lib.rs` and its modules | Testable logic: instruction decoding, page walks, ACPI, device models, Linux/FreeBSD loaders, virtio, shadow paging and scheduling |
| `src/main.rs`, `src/vms.rs`, `src/devices.rs` | Boot, VM placement, the scheduler's run queues and host-side device wiring |
| `src/arch/` | Host GDT, IDT, timers, interrupt controllers and processor start-up |
| `src/vm/svm/`, `src/vm/vmx/` | AMD-V and Intel VT-x entry/exit backends |
| `src/shadow/`, `src/vm/shadow.rs` | Shadow page tables for CPUs without EPT/NPT |
| `fuzz/` | The libFuzzer targets and their seed inputs |

On `x86_64-unknown-uefi`, `extern "C"` uses the Microsoft ABI. Hand-written entry points therefore use `extern "sysv64"` so Rust and assembly agree.

## What is next

- Run the Intel and Mac paths on real hardware.
- Persistent disks and a PCI bus with virtio-pci, including for FreeBSD.
- More than one virtual CPU per VM.
- Attach an upstream network backend to the hypervisor's external-port API, and boot firewall/net qubes that route and filter traffic.
- Add multi-NIC guest tests for forwarding across the full app → sys-firewall → sys-net chain (PCI/virtio-pci integration is still in progress).
