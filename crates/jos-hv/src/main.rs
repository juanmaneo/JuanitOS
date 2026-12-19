// SPDX-License-Identifier: BSD-3-Clause
//! `jos-hv` — the JuanitOS hypervisor kernel.
//!
//! A UEFI application that does not return: it takes the screen, the
//! memory and the processors from the firmware, turns on the
//! virtualisation extensions (Intel VT-x or AMD-V, with EPT or nested
//! paging where the CPU has them, shadow page tables where not), and
//! runs VMs from the reset state on every processor (one per processor,
//! or as many as `\EFI\JUANITOS\VMS` says, scheduled preemptively),
//! servicing their exits itself. It is the seed of a type-1 hypervisor
//! in Rust that will one day run FreeBSD and the qubes the way bhyve
//! does today.
//!
//! The guest is, in order of preference, from the boot volume:
//!
//! - a FreeBSD/amd64 kernel, `\EFI\JUANITOS\GUEST\KERNEL`, with an
//!   optional `LOADER.CONF` (kernel environment) and `MFSROOT` (an md(4)
//!   root image) next to it, booted as bhyveload does ([`jos_hv::freebsd`]);
//! - a Linux kernel, `\EFI\JUANITOS\GUEST\VMLINUZ`, with an optional
//!   `INITRD` and `CMDLINE` (extra arguments) next to it, booted through
//!   the x86 boot protocol on a PC of [`jos_hv::platform`] devices;
//! - a flat binary for 0000:7C00, `\EFI\JUANITOS\GUEST.BIN`;
//! - the built-in real-to-long-mode guest of [`vm::guest`].
//!
//! Linux VMs get virtio-mmio devices; FreeBSD VMs get modern virtio-pci
//! block and network devices. Both use the disk at
//! `\EFI\JUANITOS\GUEST\DISK` and only the network interfaces explicitly
//! assigned in `\EFI\JUANITOS\VMS`; Linux also gets a virtio-console.
//!
//! Every VM runs its own copy of it, as far as memory goes. The kernel
//! relays the guests' consoles, reports how each ended on the screen and
//! the serial port, then resets the machine.
//!
//! Boot order:
//!
//! 1. heap, serial port, frame buffer (via the firmware, while it lasts);
//! 2. the CPU is identified and the extensions probed, so a machine
//!    that cannot run guests says so before anything irreversible;
//! 3. the guest and the VM configuration are read from the boot
//!    volume, the TSC is measured against the firmware's stall, the
//!    date read from its clock, the processors listed from its ACPI
//!    tables and a start-up page taken;
//! 4. boot services end; from here the firmware is gone;
//! 5. interrupts off and masked, our GDT/TSS, IDT, timer, page tables;
//! 6. the VMs are loaded, the other processors are woken, and every
//!    processor runs the VMs its run queue holds ([`vms`]); console
//!    lines are relayed as they come;
//! 7. the summary, then a reset (QEMU is asked to exit instead).

#![no_std]
#![no_main]

extern crate alloc;

mod arch;
mod console;
mod cpu;
pub mod devices;
mod fb;
mod heap;
mod mem;
mod sync;
mod vm;
mod vms;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::freebsd;
use jos_hv::guest_acpi;
use jos_hv::layout::{
    self, GUEST_ENTRY_IP, GUEST_IMAGE_MAX, GUEST_LOAD_ADDR, GUEST_MEM_BYTES, GUEST_STACK_SP,
};
use jos_hv::linux::{self, Kernel};

use jos_hv::rtc::DateTime;
use jos_hv::seg::StartState;
use jos_hv::virtio::{pci::Devices as PciDevices, Devices as VirtioDevices};

use uefi::boot::{self, MemoryType, OpenProtocolAttributes, OpenProtocolParams};
use uefi::mem::memory_map::MemoryMap;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::proto::unsafe_protocol;
use uefi::runtime::{self, ResetType};
use uefi::{CStr16, Status};

use crate::arch::smp::{self, Trampoline};
use crate::fb::{FbConsole, PixelLayout};
use crate::mem::PhysMemory;
use crate::vm::{GuestMemory, Outcome};
use crate::vms::{Job, Report};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GUEST_FILE: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST.BIN");
const LINUX_KERNEL: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\VMLINUZ");
const LINUX_INITRD: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\INITRD");
const LINUX_CMDLINE: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\CMDLINE");
const FREEBSD_KERNEL: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\KERNEL");
const FREEBSD_CONF: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\LOADER.CONF");
const FREEBSD_MFSROOT: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\MFSROOT");
/// A FreeBSD guest's memory.
const FREEBSD_MEM_BYTES: u64 = 512 << 20;

/// A Linux guest's memory.
const LINUX_MEM_BYTES: u64 = 256 << 20;
/// What a Linux guest is told about its machine: a serial console, no
/// PCI (the platform has none; its APICs and power management it finds
/// in the ACPI tables), and a TSC it can trust at the frequency the host
/// measured (appended).
const LINUX_BASE_CMDLINE: &str = "console=ttyS0 earlyprintk=serial,ttyS0,115200 \
    pci=off nokaslr tsc=reliable io_delay=none panic=-1";

/// QEMU's `isa-debug-exit` port: a write makes QEMU exit with
/// `(value << 1) | 1`. Real hardware ignores the port.
const QEMU_EXIT_PORT: u16 = 0xf4;
const QEMU_EXIT_OK: u8 = 0x10;
const QEMU_EXIT_FAIL: u8 = 0x11;

/// `EFI_CONSOLE_CONTROL_PROTOCOL`: Apple firmware (and EFI 1.x boards)
/// show the frame buffer only after a switch to graphics mode.
#[repr(C)]
#[unsafe_protocol("f42f7782-012e-4c12-9956-49f94304f721")]
struct ConsoleControl {
    get_mode: unsafe extern "efiapi" fn(*mut Self, *mut u32, *mut u8, *mut u8) -> Status,
    set_mode: unsafe extern "efiapi" fn(*mut Self, u32) -> Status,
    lock_std_in: unsafe extern "efiapi" fn(*mut Self, *const u16) -> Status,
}

const CONSOLE_GRAPHICS: u32 = 1;

fn set_graphics_console() {
    let Ok(handle) = boot::get_handle_for_protocol::<ConsoleControl>() else {
        return;
    };
    // SAFETY: GetProtocol does not take ownership; the console driver
    // keeps working and the interface is only used while `cc` lives.
    let cc = unsafe {
        boot::open_protocol::<ConsoleControl>(
            OpenProtocolParams {
                handle,
                agent: boot::image_handle(),
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    };
    if let Ok(mut cc) = cc {
        let this: *mut ConsoleControl = &mut *cc;
        // SAFETY: `this` is the live interface the firmware installed.
        let _ = unsafe { ((*this).set_mode)(this, CONSOLE_GRAPHICS) };
    }
}

/// Take the frame buffer: the current mode, left as the firmware (or
/// `jos-boot`) set it. Its address is what the console draws to for
/// the rest of the kernel's life.
fn take_framebuffer() -> Result<(), String> {
    let handle = boot::get_handle_for_protocol::<GraphicsOutput>()
        .map_err(|e| alloc::format!("no GOP: {e:?}"))?;
    let mut gop = boot::open_protocol_exclusive::<GraphicsOutput>(handle)
        .map_err(|e| alloc::format!("opening GOP: {e:?}"))?;
    let info = gop.current_mode_info();
    let (width, height) = info.resolution();
    let layout = match info.pixel_format() {
        PixelFormat::Rgb => PixelLayout::RGB,
        PixelFormat::Bgr => PixelLayout::BGR,
        PixelFormat::Bitmask => {
            let m = info.pixel_bitmask().ok_or("bitmask mode without masks")?;
            PixelLayout::from_masks(m.red, m.green, m.blue)
        }
        PixelFormat::BltOnly => return Err(String::from("frame buffer is Blt-only")),
    };
    let mut fbuf = gop.frame_buffer();
    let base = fbuf.as_mut_ptr().cast::<u32>();
    let needed = info.stride() * height * 4;
    if fbuf.size() < needed {
        return Err(alloc::format!(
            "frame buffer of {} bytes is smaller than its mode",
            fbuf.size()
        ));
    }
    let (Ok(w), Ok(h), Ok(stride)) = (
        u32::try_from(width),
        u32::try_from(height),
        u32::try_from(info.stride()),
    ) else {
        return Err(String::from("frame buffer dimensions overflow"));
    };
    // SAFETY: the firmware reported `base` as a linear frame buffer of
    // at least `stride * height` pixels; nothing else draws from now on.
    let fb = unsafe { FbConsole::new(base, w, h, stride, layout) };
    console::set_framebuffer(fb);
    Ok(())
}

/// What the guest is.
enum Guest {
    /// A flat image for 0000:7C00, started in real mode.
    BootSector {
        image: Vec<u8>,
        source: &'static str,
    },
    /// A bzImage, its RAM disk and extra command-line arguments.
    Linux {
        kernel: Vec<u8>,
        initrd: Option<Vec<u8>>,
        extra: String,
    },
    /// A FreeBSD kernel, its `loader.conf` and md(4) root image.
    FreeBsd {
        kernel: Vec<u8>,
        conf: String,
        mfsroot: Option<Vec<u8>>,
    },
}

/// The guest from the volume this image was loaded from, or the
/// built-in one.
fn find_guest() -> Guest {
    let fs = boot::get_image_file_system(boot::image_handle())
        .ok()
        .map(uefi::fs::FileSystem::new);
    let Some(mut fs) = fs else {
        return Guest::BootSector {
            image: vm::guest::builtin().to_vec(),
            source: "built in",
        };
    };
    if let Ok(kernel) = fs.read(FREEBSD_KERNEL) {
        let conf = fs.read(FREEBSD_CONF).unwrap_or_default();
        return Guest::FreeBsd {
            kernel,
            conf: String::from_utf8_lossy(&conf).into_owned(),
            mfsroot: fs.read(FREEBSD_MFSROOT).ok(),
        };
    }
    if let Ok(kernel) = fs.read(LINUX_KERNEL) {
        let initrd = fs.read(LINUX_INITRD).ok();
        let extra = fs
            .read(LINUX_CMDLINE)
            .ok()
            .map(|b| {
                String::from_utf8_lossy(&b)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        return Guest::Linux {
            kernel,
            initrd,
            extra,
        };
    }
    match fs.read(GUEST_FILE) {
        Ok(data) if !data.is_empty() && data.len() as u64 <= GUEST_IMAGE_MAX => Guest::BootSector {
            image: data,
            source: "from the boot volume",
        },
        Ok(data) => {
            println!(
                "{GUEST_FILE}: {} bytes, not usable (1..={GUEST_IMAGE_MAX})",
                data.len()
            );
            Guest::BootSector {
                image: vm::guest::builtin().to_vec(),
                source: "built in",
            }
        }
        Err(_) => Guest::BootSector {
            image: vm::guest::builtin().to_vec(),
            source: "built in",
        },
    }
}

/// A guest in fresh guest memory, its first CPU state, and what it is
/// (for the log).
struct Loaded {
    memory: GuestMemory,
    start: StartState,
    about: Vec<String>,
}

/// Put the guest into fresh guest memory.
fn load_guest(pm: &mut PhysMemory, guest: &Guest, tsc_hz: u64) -> Result<Loaded, String> {
    match guest {
        Guest::BootSector { image, source } => {
            let memory = GuestMemory::new(pm, GUEST_MEM_BYTES)?;
            memory.load(GUEST_LOAD_ADDR, image)?;
            Ok(Loaded {
                memory,
                start: StartState::real_mode(GUEST_ENTRY_IP, GUEST_STACK_SP),
                about: alloc::vec![alloc::format!(
                    "Guest: {} byte boot image, {source}, at {GUEST_LOAD_ADDR:#x}",
                    image.len()
                )],
            })
        }
        Guest::Linux {
            kernel,
            initrd,
            extra,
        } => {
            let k = Kernel::parse(kernel).map_err(|e| alloc::format!("{LINUX_KERNEL}: {e}"))?;
            let mut cmdline =
                alloc::format!("{LINUX_BASE_CMDLINE} tsc_early_khz={}", tsc_hz / 1000);
            if !extra.is_empty() {
                cmdline.push(' ');
                cmdline.push_str(extra);
            }
            let initrd_len = initrd.as_ref().map(|i| i.len() as u64);
            let plan = linux::plan(&k, initrd_len, &cmdline, LINUX_MEM_BYTES)?;
            let memory = GuestMemory::new(pm, LINUX_MEM_BYTES)?;
            memory.load(linux::GDT_ADDR, &plan.gdt)?;
            memory.load(linux::BOOT_PARAMS_ADDR, &plan.boot_params)?;
            memory.load(linux::CMDLINE_ADDR, &plan.cmdline)?;
            memory.load(linux::KERNEL_ADDR, k.payload)?;
            if let (Some(addr), Some(data)) = (plan.initrd_addr, initrd) {
                memory.load(addr, data)?;
            }
            Ok(Loaded {
                memory,
                start: plan.start,
                about: alloc::vec![
                    alloc::format!(
                        "Guest: Linux, boot protocol {}.{:02}, {} KiB kernel, {}",
                        k.version >> 8,
                        k.version & 0xff,
                        kernel.len() >> 10,
                        match initrd_len {
                            Some(len) => alloc::format!("{} KiB RAM disk", len >> 10),
                            None => String::from("no RAM disk"),
                        }
                    ),
                    alloc::format!("  command line: {cmdline}"),
                ],
            })
        }
        Guest::FreeBsd {
            kernel,
            conf,
            mfsroot,
        } => {
            let k = freebsd::Kernel::parse(kernel)
                .map_err(|e| alloc::format!("{FREEBSD_KERNEL}: {e}"))?;
            let mut env = freebsd::Env::defaults();
            env.parse_conf(conf);
            let modules: Vec<_> = mfsroot
                .iter()
                .map(|m| freebsd::Module::md_image(m))
                .collect();
            if let Some(m) = modules.first() {
                env.default_root(m.data);
            }
            let plan = freebsd::plan(&k, &modules, &env, FREEBSD_MEM_BYTES)?;
            let memory = GuestMemory::new(pm, FREEBSD_MEM_BYTES)?;
            for chunk in &plan.chunks {
                memory.load(chunk.gpa, &chunk.bytes)?;
            }
            Ok(Loaded {
                memory,
                start: plan.start,
                about: plan.about(&k, &modules, &env),
            })
        }
    }
}

/// TSC ticks per second, measured against the firmware's stall.
fn measure_tsc() -> u64 {
    const MS: u64 = 50;
    let start = cpu::rdtsc();
    boot::stall(core::time::Duration::from_millis(MS));
    cpu::rdtsc().wrapping_sub(start) * (1000 / MS)
}

/// The firmware's date and time (a fixed date if its clock fails).
fn firmware_time() -> DateTime {
    match runtime::get_time() {
        Ok(t) => DateTime {
            year: t.year(),
            month: t.month(),
            day: t.day(),
            hour: t.hour(),
            minute: t.minute(),
            second: t.second(),
        },
        Err(_) => DateTime {
            year: 2026,
            month: 1,
            day: 1,
            ..DateTime::default()
        },
    }
}

fn mib(bytes: u64) -> u64 {
    bytes >> 20
}

#[uefi::entry]
fn main() -> Status {
    if heap::init().is_err() {
        // No heap, no console: the firmware's text output is all we have.
        uefi::system::with_stdout(|out| {
            let _ = core::fmt::Write::write_str(out, "jos-hv: cannot allocate the kernel heap\r\n");
        });
        return Status::OUT_OF_RESOURCES;
    }
    console::init_serial();
    set_graphics_console();
    let fb_result = take_framebuffer();
    console::banner("JuanitOS", &alloc::format!("hypervisor kernel {VERSION}"));
    println!("jos-hv {VERSION}: the JuanitOS hypervisor kernel");
    if let Err(e) = &fb_result {
        println!("no frame buffer console: {e}");
    }

    let ok = run();
    println!();
    println!("Resetting in about a minute (or power off now).");
    // SAFETY: QEMU exits here; hardware ignores the port.
    unsafe {
        cpu::outb(
            QEMU_EXIT_PORT,
            if ok { QEMU_EXIT_OK } else { QEMU_EXIT_FAIL },
        )
    };
    cpu::spin_cycles(120_000_000_000);
    runtime::reset(ResetType::COLD, Status::SUCCESS, None)
}

/// Everything after the banner. `true` if every guest ran to a halt.
fn run() -> bool {
    // 2. The CPU.
    let vendor = cpu::vendor();
    println!(
        "CPU: {} ({}), {} physical address bits",
        cpu::brand_string(),
        vendor.name(),
        cpu::physical_address_bits()
    );
    vm::shadow::read_setting();
    let found = match vm::probe(vendor) {
        Ok(found) => found,
        Err(e) => {
            println!("This CPU cannot run guests: {e}");
            return false;
        }
    };
    for line in &found {
        println!("  {line}");
    }

    // 3. The guest, time, date and processors, while the firmware can
    // still tell.
    let guest = find_guest();
    let linux = matches!(guest, Guest::Linux { .. });
    let freebsd = matches!(guest, Guest::FreeBsd { .. });
    let disk = if linux || freebsd {
        devices::load_disk().unwrap_or_else(|e| {
            println!("Disk: {e}");
            None
        })
    } else {
        None
    };
    if let Some(image) = disk {
        println!("Disk: {} KiB image for the VMs", image.len() >> 10);
    }
    let config = vms::read_config();
    let tsc_hz = measure_tsc();
    let now = firmware_time();
    println!(
        "TSC: {} MHz; firmware clock: {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tsc_hz / 1_000_000,
        now.year,
        now.month,
        now.day,
        now.hour,
        now.minute,
        now.second
    );
    let processors = smp::processors().and_then(|ids| Ok((ids, Trampoline::reserve()?)));

    // 4. Leave the firmware.
    println!("Exiting boot services...");
    // SAFETY: nothing of the firmware's is used afterwards except the
    // frame buffer (whose address the firmware reported for this) and
    // the runtime reset.
    let memory_map = unsafe { boot::exit_boot_services(Some(MemoryType::LOADER_DATA)) };
    let mut pm = mem::PhysMemory::from_uefi(&memory_map);
    let mut conventional = 0u64;
    for d in memory_map.entries() {
        if d.ty == MemoryType::CONVENTIONAL {
            conventional += d.page_count * layout::PAGE;
        }
    }
    println!(
        "Memory: {} entries, {} MiB free, top of memory {:#x}",
        memory_map.len(),
        mib(conventional),
        pm.top()
    );

    // 5. The CPU is ours.
    cpu::disable_interrupts();
    println!("Interrupts: {}", arch::pic::silence());
    let gdt = arch::gdt::init();
    arch::idt::init();
    println!("Timer: {}", arch::timer::init(tsc_hz));
    let fb_end = 0x1_0000_0000u64;
    let top = layout::identity_map_top(pm.top(), fb_end);
    let cr3 = match mem::build_identity_map(&mut pm, top) {
        Ok(cr3) => cr3,
        Err(e) => {
            println!("Page tables: {e}");
            return false;
        }
    };
    // SAFETY: the new tables identity-map everything the firmware's did
    // (code, stack, heap, frame buffer) with 2 MiB pages.
    unsafe { cpu::write_cr3(cr3) };
    println!(
        "Paging: identity map of {} GiB in 2 MiB pages, cr3={cr3:#x}",
        top >> 30
    );

    // 6. The VMs: one per processor unless the configuration says how
    // many, as far as memory goes.
    let bsp = arch::pic::apic_id();
    let (others, trampoline) = match processors {
        Ok((ids, trampoline)) => {
            let list: Vec<String> = ids.iter().map(|id| alloc::format!("{id}")).collect();
            println!(
                "Processors: {} (local APIC IDs {}; this is {bsp}), start-up page {:#x}",
                ids.len(),
                list.join(" "),
                trampoline.page()
            );
            let others: Vec<u32> = ids.into_iter().filter(|id| *id != bsp).collect();
            (others, Some(trampoline))
        }
        Err(e) => {
            println!("Processors: only this one ({e})");
            (Vec::new(), None)
        }
    };
    let mut jobs: Vec<Job> = Vec::new();
    let cpus = config.vcpus.unwrap_or(1);
    let count = config.vms.unwrap_or_else(|| {
        if config.vcpus.is_some() {
            1
        } else {
            1 + others.len()
        }
    });
    let frame_bytes = match u64::try_from(cpus)
        .ok()
        .and_then(|cpus| vms::VM_FRAMES.checked_mul(cpus))
    {
        Some(bytes) => bytes,
        None => {
            println!("vCPU frame allocation size overflows");
            return false;
        }
    };
    let network = config.network();
    if network
        .iter()
        .any(|port| port.vm.is_some_and(|vm| vm >= count))
    {
        println!("Network: a configured port names a VM outside 0..{count}");
        return false;
    }
    if !linux && !freebsd && network.iter().any(|port| port.vm.is_some()) {
        println!("Network: guest interfaces require a Linux or FreeBSD virtio guest");
        return false;
    }
    let hub = if network.is_empty() {
        None
    } else {
        match devices::Hub::new(network) {
            Ok(hub) => Some(hub),
            Err(error) => {
                println!("Network: {error}");
                return false;
            }
        }
    };
    for i in 0..count {
        let frames = match pm.carve(frame_bytes) {
            Ok(frames) => frames,
            Err(e) => {
                println!("VM {i}: {e}");
                break;
            }
        };
        let device_bus = if linux {
            Some(devices::DeviceBus::Mmio)
        } else if freebsd {
            Some(devices::DeviceBus::Pci)
        } else {
            None
        };
        let device_set = if let Some(bus) = device_bus {
            devices::for_vm(&mut pm, i, disk, network, hub, bus)
        } else {
            Ok((VirtioDevices::new(), PciDevices::new()))
        };
        let (devices, pci_devices) = match device_set {
            Ok(devices) => devices,
            Err(e) => {
                println!("VM {i}: {e}");
                break;
            }
        };
        let loaded = match load_guest(&mut pm, &guest, tsc_hz).and_then(|loaded| {
            let windows = devices.windows();
            let acpi = if freebsd {
                let routes: Vec<_> = pci_devices.interrupt_routes().collect();
                guest_acpi::tables_with_pci(cpus as u8, loaded.memory.size, &windows, &routes)?
            } else {
                guest_acpi::tables(cpus as u8, &windows)
            };
            loaded.memory.load(guest_acpi::RSDP_ADDR, &acpi)?;
            Ok(loaded)
        }) {
            Ok(loaded) => loaded,
            Err(e) => {
                println!("VM {i}: {e}");
                break;
            }
        };
        if i == 0 {
            for line in &loaded.about {
                println!("{line}");
            }
        }
        jobs.push(Job {
            label: String::new(),
            memory: loaded.memory,
            start: loaded.start,
            frames,
            vendor,
            cr3,
            tsc_hz,
            now,
            devices,
            pci_devices,
            cpus,
        });
    }
    drop(guest);
    let count = jobs.len();
    if count == 0 {
        return false;
    }
    for (i, job) in jobs.iter_mut().enumerate() {
        job.label = if count == 1 {
            String::from("guest")
        } else {
            alloc::format!("vm{i}")
        };
        println!(
            "{}: {} MiB of guest memory at host {:#x}",
            job.label,
            mib(job.memory.size),
            job.memory.host_base
        );
    }
    let reports = vms::run_all(jobs, &config, gdt, &mut pm, trampoline.as_ref(), &others);

    // 7. The summary.
    println!();
    let mut ok = true;
    let detail = reports.len() == 1;
    for report in &reports {
        ok &= summarize(report, tsc_hz, detail);
    }
    let (used, free) = heap::usage();
    println!(
        "Host: {} KiB heap used ({} KiB free), {} MiB of frames allocated, {} stray interrupt(s)",
        used >> 10,
        free >> 10,
        mib(pm.allocated()),
        arch::idt::stray_interrupts()
    );
    ok
}

/// Print how a VM ended; `true` if its guest halted or powered off. Its
/// last state and exits follow if `detail` or if it failed (on
/// several VMs, that is all the screen has room for).
fn summarize(report: &Report, tsc_hz: u64, detail: bool) -> bool {
    let Report {
        label,
        outcome,
        stats,
        cpu,
        cycles,
        sched,
    } = report;
    let exits = stats.total();
    let ok = match outcome {
        Outcome::Halted => {
            println!(
                "{label}: halted after {exits} exits ({} ms; {}).",
                cycles * 1000 / tsc_hz.max(1),
                sched.summary(tsc_hz)
            );
            true
        }
        Outcome::PoweredOff => {
            println!(
                "{label}: powered off after {exits} exits ({} ms; {}).",
                cycles * 1000 / tsc_hz.max(1),
                sched.summary(tsc_hz)
            );
            true
        }
        Outcome::Reset => {
            println!("{label}: reset its machine after {exits} exits.");
            false
        }
        Outcome::TripleFault => {
            println!("{label}: triple-faulted after {exits} exits.");
            false
        }
        Outcome::Stopped(why) => {
            println!("{label}: stopped after {exits} exits: {why}");
            false
        }
    };
    if ok && !detail {
        return true;
    }
    for line in cpu {
        println!("  {line}");
    }
    if exits > 0 {
        println!("{label}: exits:");
        for line in stats.lines() {
            println!("  {line}");
        }
    }
    ok
}
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!();
    println!("PANIC: {info}");
    // SAFETY: as in `main`.
    unsafe { cpu::outb(QEMU_EXIT_PORT, QEMU_EXIT_FAIL) };
    cpu::halt_forever()
}
