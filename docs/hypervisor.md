<!-- SPDX-License-Identifier: BSD-3-Clause -->
# jos-hv: the hypervisor kernel

JuanitOS runs its qubes under FreeBSD's bhyve. `jos-hv` is the start of the replacement: a type-1 hypervisor written in Rust that boots straight from the UEFI firmware, takes the machine, and runs guests on the CPU's virtualisation extensions. Think Xen or the Darwin kernel under xhyve, but in Rust and with nothing else on the machine.

![jos-hv in QEMU](images/hypervisor.png)

Today it boots, runs one small guest, prints what happened, and resets. That guest is a real-mode program that writes to the serial port, runs `CPUID`, reads a port and an MSR, then halts. Every one of those is trapped and handled by the kernel.

## What it does at boot

1. Takes the heap, the serial port and the screen from the firmware.
2. Identifies the CPU and probes the extensions. A machine that cannot run guests says so here and stops.
3. Reads `\EFI\JUANITOS\GUEST.BIN` from the boot volume if there is one; otherwise uses the built-in guest.
4. Leaves the firmware's boot services. From here on, the kernel owns the machine.
5. Sets up its own GDT, IDT and page tables, masks the interrupt controllers.
6. Builds the VM, runs it, and relays the guest's serial lines to the screen.
7. Prints the summary, then resets after a minute.

## Two backends

| CPU   | Extension        | Second-level paging | Status                              |
|-------|------------------|---------------------|-------------------------------------|
| AMD   | AMD-V (SVM)      | Nested paging (NPT) | **Works**, verified in QEMU with KVM |
| Intel | VT-x (VMX)       | EPT                 | Written, not yet run on real silicon |

Both are needed because a guest starts from the reset state, in real mode, with no paravirtualised boot path. That is the same choice bhyve makes.

On Intel, the kernel reads `IA32_FEATURE_CONTROL`. If the firmware left VMX enabled and locked, fine. If it left it unlocked, the kernel enables it. If it locked VMX off, nothing can be done and the kernel says so. A Core 2 Duo MacBook Air has VT-x but no EPT, so it will report that it cannot run guests.

## Trying it

Under QEMU, with KVM (TCG cannot run nested VMX or SVM):

```sh
tools/uefi-test.sh hv        # boots it, checks the guest's output, exits
tools/uefi-test.sh hv-shot   # same, but keeps running and captures the screen
```

The serial log lands in `target/work/uefi-test/hv.serial.log`.

On a real machine: the release ISO and the installer put `jos-hv.efi` on the ESP as `EFI/JUANITOS/JOS-HV.EFI`. At boot, press any key during the 3 second wait and pick **Hypervisor kernel (preview)** in the `jos-boot` menu. The output goes to the screen and to the first serial port.

To run your own guest, put a flat binary (up to about 480 KiB) at `EFI/JUANITOS/GUEST.BIN` on the same volume. It is loaded at `0x7c00` and started in real mode with `cs:ip = 0:0x7c00`. Writes to port `0x3f8` are shown as `guest>` lines.

## Code layout

| Where                      | What                                                             |
|----------------------------|------------------------------------------------------------------|
| `crates/jos-hv/src/lib.rs` | The half that is plain arithmetic: VMX controls, exit decoding, CPUID for the guest, memory layout, segment descriptors, exit statistics. Unit-tested on the host. |
| `src/main.rs`              | Boot sequence and the summary                                    |
| `src/arch/`                | GDT, TSS, IDT, interrupt controllers                             |
| `src/vm/vmx/`, `src/vm/svm/` | The two backends: VMCS/VMCB setup, entry and exit code          |
| `src/vm/guest.rs`          | The built-in real-mode guest                                     |

One thing to know when reading the entry code: on `x86_64-unknown-uefi`, `extern "C"` is the Microsoft ABI. All hand-written entry points are `extern "sysv64"` so the assembly and Rust agree on which registers hold what.

## Building and testing

```sh
rustup target add x86_64-unknown-uefi
(cd crates/jos-hv && cargo build --release)   # the .efi
(cd crates/jos-hv && cargo test --lib --target x86_64-unknown-linux-gnu)
cargo xtask ci                                # does all of the above
```

## What is next

- Run it on an Intel machine, starting with the MacBook Air.
- A guest with more than one page: load a kernel, give it memory, devices and a disk.
- Several guests, scheduled across CPUs.
- Then FreeBSD as the first guest, and the qubes behind it.
