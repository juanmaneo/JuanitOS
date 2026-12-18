<!-- SPDX-License-Identifier: BSD-3-Clause -->
# jos-hv fuzz targets

libFuzzer targets (cargo-fuzz) for the parts of `jos-hv` that read data
a guest or the firmware controls:

| Target    | What it feeds                                              |
|-----------|------------------------------------------------------------|
| `decode`  | MMIO instruction decoder and emulation (ALU ops and flags  |
|           | too), against iced-x86 and reference arithmetic            |
| `walk`    | guest page walk and virtual reads over fuzzed guest RAM    |
| `acpi`    | RSDP / RSDT / XSDT / MADT discovery over fuzzed memory     |
| `linux`   | bzImage header parsing and the boot plan                   |
| `devices` | port and MMIO accesses plus time on the emulated platform, |
|           | and its virtio devices' queues over fuzzed guest RAM       |
| `memmap`  | the frame map and allocator from a UEFI memory map         |
| `cpu`     | CPUID, MSRs and their intercept bitmaps, CR0/EFER/PAT/XCR0 |
| `switch`  | the Ethernet switch between the VMs' network cards         |
| `freebsd` | FreeBSD ELF kernel, loader.conf, preload metadata, the     |
|           | boot plan and the kernel environment                       |
| `shadow`  | shadow page tables against the TLB a guest's CPU would cache |
| `sched`   | the `VMS` configuration file, and the run queues driven as |
|           | the processors drive them (no VM on two processors at once) |

Each target checks invariants as well as "no panic" (instruction
lengths, addresses inside guest memory, no duplicate processors, ...).

```sh
cargo xtask fuzz                    # every target, 60 s each
cargo xtask fuzz walk --time 600    # one target, 10 minutes
cargo xtask fuzz --smoke            # what `cargo xtask ci` runs
```

cargo-fuzz needs nightly rustc, so the runs use the nightly pinned in
`xtask/src/fuzz.rs`, which `cargo xtask fuzz` installs if it is missing.
Everything else (fmt, clippy, audit) uses the repository's toolchain.
Builds skip the sanitizers (`-s none`): jos-hv has no `unsafe`, and the
release profile here keeps overflow checks and debug assertions on.
That is also why libFuzzer starts with `WARNING: Failed to find function
"__sanitizer_..."`: there is no sanitizer runtime to hook into.

A crash is saved in `artifacts/<target>/`. Replay it with
`cargo +nightly-2026-11-30 fuzz run -s none <target> <file>`, fix the
bug in jos-hv and add a unit test that reproduces it there. The corpus
grows in `corpus/<target>/` and is not committed.
