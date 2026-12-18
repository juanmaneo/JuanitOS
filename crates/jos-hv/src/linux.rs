// SPDX-License-Identifier: BSD-3-Clause
//! Booting a Linux kernel: a bzImage, an optional initial RAM disk and a
//! command line, laid out in guest memory the way the x86 boot protocol
//! (Documentation/arch/x86/boot.rst) describes for a 32-bit entry, the
//! path bootloaders such as GRUB's `linux32` and bhyve's userboot take.
//!
//! The real-mode setup code of the image is skipped: its job (asking the
//! BIOS for a memory map and a video mode) is done here. The kernel gets
//! a "zero page" of boot parameters with its own setup header, the
//! memory map in E820 form, where its command line and RAM disk are, and
//! where the ACPI tables of every guest ([`crate::guest_acpi`]) start.
//!
//! Guest physical layout:
//!
//! | address            | what                                         |
//! |--------------------|----------------------------------------------|
//! | 0x6000             | a GDT with the flat segments 0x10 and 0x18   |
//! | 0x7000             | the zero page (`struct boot_params`)         |
//! | 0x8000             | the command line                             |
//! | 0xF0000            | the ACPI tables (loaded for every guest)     |
//! | 0x100000           | the protected-mode kernel, entered there     |
//! | top of RAM, down   | the RAM disk                                 |

use alloc::string::String;
use alloc::vec::Vec;

use crate::guest_acpi;
use crate::layout::PAGE;
use crate::seg::{self, StartState};

pub const GDT_ADDR: u64 = 0x6000;
pub const BOOT_PARAMS_ADDR: u64 = 0x7000;
pub const CMDLINE_ADDR: u64 = 0x8000;
pub const KERNEL_ADDR: u64 = 0x10_0000;

/// Offsets in the image and the zero page (they coincide for the setup
/// header, which starts at 0x1F1 in both).
const ACPI_RSDP_ADDR: usize = 0x070;
const SETUP_SECTS: usize = 0x1f1;
const BOOT_FLAG: usize = 0x1fe;
const HEADER_MAGIC: usize = 0x202;
const VERSION: usize = 0x206;
const TYPE_OF_LOADER: usize = 0x210;
const LOADFLAGS: usize = 0x211;
const CODE32_START: usize = 0x214;
const RAMDISK_IMAGE: usize = 0x218;
const RAMDISK_SIZE: usize = 0x21c;
const CMD_LINE_PTR: usize = 0x228;
const INITRD_ADDR_MAX: usize = 0x22c;
const CMDLINE_SIZE: usize = 0x238;
const PREF_ADDRESS: usize = 0x258;
const INIT_SIZE: usize = 0x260;
const E820_ENTRIES: usize = 0x1e8;
const E820_TABLE: usize = 0x2d0;
const E820_MAX: usize = 128;

/// "HdrS".
const MAGIC: u32 = 0x5372_6448;
/// Protocol 2.10 brought `pref_address` and `init_size`.
const MIN_VERSION: u16 = 0x020a;
/// Loadflags: the protected-mode code goes at 0x100000 (a bzImage).
const LOADED_HIGH: u8 = 0x01;
/// type_of_loader: "undefined", as any loader without an assigned id.
const LOADER_UNDEFINED: u8 = 0xff;

/// E820 memory types.
pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;

/// One range of the memory map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct E820Entry {
    pub addr: u64,
    pub size: u64,
    pub kind: u32,
}

/// The memory map of a PC with `ram` bytes: low memory up to the EBDA,
/// the BIOS area reserved, everything from 1 MiB on usable.
pub fn e820_map(ram: u64) -> [E820Entry; 4] {
    [
        E820Entry {
            addr: 0,
            size: 0x9_fc00,
            kind: E820_RAM,
        },
        E820Entry {
            addr: 0x9_fc00,
            size: 0x400,
            kind: E820_RESERVED,
        },
        E820Entry {
            addr: 0xf_0000,
            size: 0x1_0000,
            kind: E820_RESERVED,
        },
        E820Entry {
            addr: KERNEL_ADDR,
            size: ram.saturating_sub(KERNEL_ADDR),
            kind: E820_RAM,
        },
    ]
}

fn u8_at(b: &[u8], at: usize) -> Option<u8> {
    b.get(at).copied()
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..)
        .and_then(<[u8]>::first_chunk)
        .map(|w| u16::from_le_bytes(*w))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..)
        .and_then(<[u8]>::first_chunk)
        .map(|w| u32::from_le_bytes(*w))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..)
        .and_then(<[u8]>::first_chunk)
        .map(|w| u64::from_le_bytes(*w))
}

fn put(b: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dst) = b.get_mut(at..at + bytes.len()) {
        dst.copy_from_slice(bytes);
    }
}

/// A bzImage, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kernel<'a> {
    /// The setup header, as the image has it (copied to the zero page).
    header: &'a [u8],
    /// The protected-mode kernel, loaded at [`KERNEL_ADDR`].
    pub payload: &'a [u8],
    pub version: u16,
    pub cmdline_size: u32,
    pub initrd_addr_max: u32,
    /// Where it decompresses itself to, and how much room that takes.
    pub pref_address: u64,
    pub init_size: u32,
}

impl<'a> Kernel<'a> {
    pub fn parse(image: &'a [u8]) -> Result<Self, &'static str> {
        let short = "too short for a bzImage";
        if u16_at(image, BOOT_FLAG) != Some(0xaa55) || u32_at(image, HEADER_MAGIC) != Some(MAGIC) {
            return Err("not a Linux kernel (no boot sector flag or HdrS header)");
        }
        // The boot sector and at least one setup sector: every field below
        // (the setup header ends by 0x301) is in there.
        let setup: &[u8; 1024] = image.first_chunk().ok_or(short)?;
        let version = u16_at(setup, VERSION).unwrap_or_default();
        if version < MIN_VERSION {
            return Err("boot protocol older than 2.10");
        }
        if u8_at(setup, LOADFLAGS).unwrap_or_default() & LOADED_HIGH == 0 {
            return Err("a zImage, not a bzImage");
        }
        let setup_sects = match u8_at(setup, SETUP_SECTS).unwrap_or_default() {
            0 => 4,
            n => usize::from(n),
        };
        let header_end = 0x202 + usize::from(u8_at(setup, 0x201).unwrap_or_default());
        let header = setup.get(SETUP_SECTS..header_end).unwrap_or_default();
        let payload = image.get((setup_sects + 1) * 512..).ok_or(short)?;
        if payload.is_empty() {
            return Err("no protected-mode kernel after the setup code");
        }
        Ok(Kernel {
            header,
            payload,
            version,
            cmdline_size: u32_at(setup, CMDLINE_SIZE).unwrap_or_default(),
            initrd_addr_max: u32_at(setup, INITRD_ADDR_MAX).unwrap_or_default(),
            pref_address: u64_at(setup, PREF_ADDRESS).unwrap_or_default(),
            init_size: u32_at(setup, INIT_SIZE).unwrap_or_default(),
        })
    }

    /// The end of the memory the kernel uses while it boots: where it is
    /// loaded, and where it decompresses itself to.
    pub fn footprint_end(&self) -> u64 {
        let loaded = KERNEL_ADDR + self.payload.len() as u64;
        // Both fields are the image's: a bogus one must not wrap around.
        let decompressed = self
            .pref_address
            .max(KERNEL_ADDR)
            .saturating_add(u64::from(self.init_size));
        loaded.max(decompressed)
    }
}

/// Everything that goes into guest memory, and the first CPU state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPlan {
    pub gdt: [u8; 32],
    pub boot_params: Vec<u8>,
    /// NUL-terminated.
    pub cmdline: Vec<u8>,
    pub initrd_addr: Option<u64>,
    pub start: StartState,
}

/// Lay out `kernel`, a RAM disk of `initrd_len` bytes (if any) and
/// `cmdline` in a guest with `ram` bytes of memory.
pub fn plan(
    kernel: &Kernel,
    initrd_len: Option<u64>,
    cmdline: &str,
    ram: u64,
) -> Result<BootPlan, String> {
    let kernel_end = kernel.footprint_end();
    if kernel_end > ram {
        return Err(alloc::format!(
            "the kernel needs {} MiB of memory while it boots; the guest has {}",
            kernel_end.div_ceil(1 << 20),
            ram >> 20
        ));
    }
    // The kernel's limit, and the room below the kernel.
    let cmdline_max = u64::from(kernel.cmdline_size).min(KERNEL_ADDR - CMDLINE_ADDR);
    if cmdline.len() as u64 >= cmdline_max {
        return Err(alloc::format!(
            "command line of {} bytes; this kernel takes {} at most",
            cmdline.len(),
            cmdline_max.saturating_sub(1)
        ));
    }
    let initrd_addr = match initrd_len {
        None => None,
        Some(len) => {
            let top = ram.min(u64::from(kernel.initrd_addr_max) + 1);
            let addr = top.checked_sub(len).map(|a| a & !(PAGE - 1));
            match addr {
                Some(a) if a >= kernel_end => Some(a),
                _ => {
                    return Err(alloc::format!(
                        "no room for a RAM disk of {} MiB above the kernel",
                        len.div_ceil(1 << 20)
                    ))
                }
            }
        }
    };

    let mut zp = alloc::vec![0u8; PAGE as usize];
    put(&mut zp, SETUP_SECTS, kernel.header);
    put(&mut zp, TYPE_OF_LOADER, &[LOADER_UNDEFINED]);
    put(&mut zp, CODE32_START, &(KERNEL_ADDR as u32).to_le_bytes());
    put(&mut zp, CMD_LINE_PTR, &(CMDLINE_ADDR as u32).to_le_bytes());
    put(
        &mut zp,
        ACPI_RSDP_ADDR,
        &guest_acpi::RSDP_ADDR.to_le_bytes(),
    );
    if let (Some(addr), Some(len)) = (initrd_addr, initrd_len) {
        put(&mut zp, RAMDISK_IMAGE, &(addr as u32).to_le_bytes());
        put(&mut zp, RAMDISK_SIZE, &(len as u32).to_le_bytes());
    }
    let map = e820_map(ram);
    put(&mut zp, E820_ENTRIES, &[map.len().min(E820_MAX) as u8]);
    for (i, e) in map.iter().enumerate() {
        let at = E820_TABLE + 20 * i;
        put(&mut zp, at, &e.addr.to_le_bytes());
        put(&mut zp, at + 8, &e.size.to_le_bytes());
        put(&mut zp, at + 16, &e.kind.to_le_bytes());
    }

    let mut line = Vec::from(cmdline.as_bytes());
    line.push(0);
    Ok(BootPlan {
        gdt: seg::flat_gdt_bytes(),
        boot_params: zp,
        cmdline: line,
        initrd_addr,
        // The boot protocol asks for no stack; the one below the zero
        // page is there for the kernel's first `call`.
        start: StartState::protected_flat(
            KERNEL_ADDR as u32,
            BOOT_PARAMS_ADDR as u32,
            BOOT_PARAMS_ADDR as u32,
            GDT_ADDR,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal bzImage: header of protocol 2.15, 2 setup sectors.
    fn image(payload: usize) -> Vec<u8> {
        let mut b = alloc::vec![0u8; 3 * 512 + payload];
        put(&mut b, SETUP_SECTS, &[2]);
        put(&mut b, BOOT_FLAG, &0xaa55u16.to_le_bytes());
        put(&mut b, 0x201, &[0x6a]); // header ends at 0x26c
        put(&mut b, HEADER_MAGIC, &MAGIC.to_le_bytes());
        put(&mut b, VERSION, &0x020fu16.to_le_bytes());
        put(&mut b, LOADFLAGS, &[LOADED_HIGH]);
        put(&mut b, CODE32_START, &0x10_0000u32.to_le_bytes());
        put(&mut b, INITRD_ADDR_MAX, &0x7fff_ffffu32.to_le_bytes());
        put(&mut b, CMDLINE_SIZE, &2047u32.to_le_bytes());
        put(&mut b, PREF_ADDRESS, &0x100_0000u64.to_le_bytes());
        put(&mut b, INIT_SIZE, &0x400_0000u32.to_le_bytes());
        b
    }

    #[test]
    fn parses_the_header() {
        let img = image(1000);
        let k = Kernel::parse(&img).unwrap();
        assert_eq!(k.payload.len(), 1000);
        assert_eq!(k.version, 0x020f);
        assert_eq!(k.header.len(), 0x26c - 0x1f1);
        // 16 MiB + 64 MiB of decompression room.
        assert_eq!(k.footprint_end(), 0x500_0000);
    }

    #[test]
    fn rejects_what_is_not_a_bzimage() {
        assert!(Kernel::parse(&[0; 100]).is_err());
        let mut img = image(10);
        put(&mut img, VERSION, &0x0209u16.to_le_bytes());
        assert_eq!(Kernel::parse(&img), Err("boot protocol older than 2.10"));
        let mut img = image(10);
        put(&mut img, LOADFLAGS, &[0]);
        assert_eq!(Kernel::parse(&img), Err("a zImage, not a bzImage"));
        let img = image(0);
        assert!(Kernel::parse(&img).is_err());
        // setup_sects 0 means 4: the payload starts at 2560.
        let mut img = image(2000);
        put(&mut img, SETUP_SECTS, &[0]);
        assert_eq!(
            Kernel::parse(&img).map(|k| k.payload.len()),
            Ok(1536 + 2000 - 2560)
        );
        let img = image(10);
        assert_eq!(Kernel::parse(&img[..0x207]), Err("too short for a bzImage"));
        // Four setup sectors, but the image ends in the third.
        let mut img = image(10);
        put(&mut img, SETUP_SECTS, &[4]);
        assert_eq!(Kernel::parse(&img), Err("too short for a bzImage"));
        // Writes past the end are dropped.
        let mut two = [0u8; 2];
        put(&mut two, 1, &[1, 2]);
        assert_eq!(two, [0, 0]);
    }

    #[test]
    fn plans_the_zero_page() {
        let img = image(4096);
        let k = Kernel::parse(&img).unwrap();
        let ram = 256 << 20;
        let p = plan(&k, Some(5000), "console=ttyS0", ram).unwrap();
        let zp = &p.boot_params;
        assert_eq!(zp.len(), 4096);
        assert_eq!(u32_at(zp, HEADER_MAGIC), Some(MAGIC));
        assert_eq!(u8_at(zp, TYPE_OF_LOADER), Some(0xff));
        assert_eq!(u32_at(zp, CMD_LINE_PTR), Some(0x8000));
        assert_eq!(u32_at(zp, CODE32_START), Some(0x10_0000));
        // The RAM disk at the top of memory, page-aligned.
        assert_eq!(p.initrd_addr, Some(ram - 0x2000));
        assert_eq!(u32_at(zp, RAMDISK_IMAGE), Some((ram - 0x2000) as u32));
        assert_eq!(u32_at(zp, RAMDISK_SIZE), Some(5000));
        assert_eq!(u8_at(zp, E820_ENTRIES), Some(4));
        assert_eq!(u64_at(zp, ACPI_RSDP_ADDR), Some(0xf_0000));
        assert_eq!(u64_at(zp, E820_TABLE + 60), Some(0x10_0000));
        assert_eq!(u64_at(zp, E820_TABLE + 68), Some(ram - 0x10_0000));
        assert_eq!(u32_at(zp, E820_TABLE + 76), Some(E820_RAM));
        assert_eq!(p.cmdline.last(), Some(&0));
        assert_eq!(p.cmdline.len(), 14);
        assert_eq!(p.start.rip, KERNEL_ADDR);
        assert_eq!(p.start.rsi, BOOT_PARAMS_ADDR);
        assert_eq!(p.start.gdtr.base, GDT_ADDR);
        // No RAM disk.
        let p = plan(&k, None, "", ram).map(|p| p.initrd_addr);
        assert_eq!(p, Ok(None));
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let img = image(4096);
        let k = Kernel::parse(&img).unwrap();
        assert!(plan(&k, None, "", 64 << 20).is_err(), "decompression room");
        let long = "x".repeat(2047);
        assert!(plan(&k, None, &long, 256 << 20).is_err(), "command line");
        assert!(
            plan(&k, Some(200 << 20), "", 256 << 20).is_err(),
            "RAM disk"
        );
        assert!(plan(&k, Some(u64::MAX), "", 256 << 20).is_err(), "RAM disk");
        assert_eq!(e820_map(0).get(3).map(|e| e.size), Some(0));
    }

    /// Found by fuzzing (`linux`): a `pref_address` near the top of the
    /// address space overflowed the kernel's footprint.
    #[test]
    fn absurd_pref_address() {
        let mut img = image(10);
        put(&mut img, PREF_ADDRESS, &u64::MAX.to_le_bytes());
        let k = Kernel::parse(&img).unwrap();
        assert_eq!(k.footprint_end(), u64::MAX);
        assert!(plan(&k, None, "", u64::MAX - 1).is_err());
    }

    /// Found by the `linux` fuzz target's layout check: an image that
    /// takes any command line got one that ran into the kernel.
    #[test]
    fn command_line_below_the_kernel() {
        let mut img = image(10);
        put(&mut img, CMDLINE_SIZE, &u32::MAX.to_le_bytes());
        let k = Kernel::parse(&img).unwrap();
        let room = (KERNEL_ADDR - CMDLINE_ADDR) as usize;
        let ram = 256 << 20;
        assert!(plan(&k, None, &"x".repeat(room), ram).is_err());
        let p = plan(&k, None, &"x".repeat(room - 1), ram).unwrap();
        assert_eq!(CMDLINE_ADDR + p.cmdline.len() as u64, KERNEL_ADDR);
    }
}
