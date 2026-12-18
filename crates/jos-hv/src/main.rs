// SPDX-License-Identifier: BSD-3-Clause
//! `jos-hv` — the JuanitOS hypervisor kernel.
//!
//! A UEFI application that does not return: it takes the screen, the
//! memory and the CPU from the firmware, turns on the virtualisation
//! extensions (Intel VT-x with EPT, or AMD-V with nested paging), and
//! runs a guest from the reset state, servicing its exits itself. It is
//! the seed of a type-1 hypervisor in Rust that will one day run FreeBSD
//! and the qubes the way bhyve does today; for now the guest is a small
//! real-mode program (or `\EFI\JUANITOS\GUEST.BIN` from the boot volume)
//! and the kernel reports what happened on the screen and the serial
//! port, then resets the machine.
//!
//! Boot order:
//!
//! 1. heap, serial port, frame buffer (via the firmware, while it lasts);
//! 2. the CPU is identified and the extensions probed, so a machine
//!    that cannot run guests says so before anything irreversible;
//! 3. the guest image is read from the boot volume if there is one;
//! 4. boot services end; from here the firmware is gone;
//! 5. interrupts off and masked, our GDT/TSS, IDT and page tables;
//! 6. the VM is built and run; its console lines are relayed;
//! 7. the summary, then a reset (QEMU is asked to exit instead).

#![no_std]
#![no_main]

extern crate alloc;

mod arch;
mod console;
mod cpu;
mod fb;
mod heap;
mod mem;
mod vm;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::layout::{self, GUEST_IMAGE_MAX, GUEST_LOAD_ADDR, GUEST_MEM_BYTES};
use jos_hv::stats::ExitStats;
use jos_hv::Vendor;
use uefi::boot::{self, MemoryType, OpenProtocolAttributes, OpenProtocolParams};
use uefi::mem::memory_map::MemoryMap;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::proto::unsafe_protocol;
use uefi::runtime::{self, ResetType};
use uefi::{CStr16, Status};

use crate::fb::{FbConsole, PixelLayout};
use crate::vm::{Outcome, Vcpu};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GUEST_FILE: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST.BIN");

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

/// `\EFI\JUANITOS\GUEST.BIN` from the volume this image was loaded
/// from, if it exists.
fn load_guest_file() -> Option<Vec<u8>> {
    let sfs = boot::get_image_file_system(boot::image_handle()).ok()?;
    let mut fs = uefi::fs::FileSystem::new(sfs);
    let data = fs.read(GUEST_FILE).ok()?;
    if data.is_empty() || data.len() as u64 > GUEST_IMAGE_MAX {
        println!(
            "{GUEST_FILE}: {} bytes, not usable (1..={GUEST_IMAGE_MAX})",
            data.len()
        );
        return None;
    }
    Some(data)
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

/// Everything after the banner. `true` if the guest ran to a halt.
fn run() -> bool {
    // 2. The CPU.
    let vendor = cpu::vendor();
    println!(
        "CPU: {} ({}), {} physical address bits",
        cpu::brand_string(),
        vendor.name(),
        cpu::physical_address_bits()
    );
    let probe = match vendor {
        Vendor::Intel => vm::vmx::probe(),
        Vendor::Amd => vm::svm::probe(),
        Vendor::Other => Err(String::from("neither Intel nor AMD")),
    };
    let found = match probe {
        Ok(found) => found,
        Err(e) => {
            println!("This CPU cannot run guests: {e}");
            return false;
        }
    };
    for line in &found {
        println!("  {line}");
    }

    // 3. The guest image, while the firmware can still read files.
    let (image, image_source): (Vec<u8>, &str) = match load_guest_file() {
        Some(data) => (data, "from the boot volume"),
        None => (vm::guest::builtin().to_vec(), "built in"),
    };
    println!(
        "Guest image: {} bytes, {image_source}, loaded at {GUEST_LOAD_ADDR:#x}",
        image.len()
    );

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

    // 6. The VM.
    let gm = match vm::GuestMemory::new(&mut pm, GUEST_MEM_BYTES) {
        Ok(gm) => gm,
        Err(e) => {
            println!("Guest memory: {e}");
            return false;
        }
    };
    if let Err(e) = gm.load(GUEST_LOAD_ADDR, &image) {
        println!("Guest image: {e}");
        return false;
    }
    println!(
        "Guest memory: {} MiB at host {:#x}",
        mib(gm.size),
        gm.host_base
    );
    let host = vm::vmx::HostState { gdt, cr3 };
    let built: Result<alloc::boxed::Box<dyn Vcpu>, String> = match vendor {
        Vendor::Intel => {
            vm::vmx::VmxVcpu::new(&mut pm, &gm, &host).map(|v| alloc::boxed::Box::new(v) as _)
        }
        _ => vm::svm::SvmVcpu::new(&mut pm, &gm).map(|v| alloc::boxed::Box::new(v) as _),
    };
    let mut vcpu = match built {
        Ok(v) => v,
        Err(e) => {
            println!("Cannot create the virtual CPU: {e}");
            return false;
        }
    };
    println!("Virtual CPU on {}: entering the guest", vcpu.name());
    let mut stats = ExitStats::new();
    let start = cpu::rdtsc();
    let outcome = vm::run_guest(vcpu.as_mut(), &mut stats);
    let cycles = cpu::rdtsc().wrapping_sub(start);

    // 7. The summary.
    println!();
    let ok = match &outcome {
        Outcome::Halted => {
            println!(
                "Guest halted after {} exits ({} M cycles).",
                stats.total(),
                cycles / 1_000_000
            );
            true
        }
        Outcome::TripleFault => {
            println!("Guest triple-faulted after {} exits.", stats.total());
            false
        }
        Outcome::Stopped(why) => {
            println!("Guest stopped after {} exits: {why}", stats.total());
            false
        }
    };
    for line in vcpu.describe() {
        println!("  {line}");
    }
    println!("Exits:");
    for line in stats.lines() {
        println!("  {line}");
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

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!();
    println!("PANIC: {info}");
    // SAFETY: as in `main`.
    unsafe { cpu::outb(QEMU_EXIT_PORT, QEMU_EXIT_FAIL) };
    cpu::halt_forever()
}
