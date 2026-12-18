// SPDX-License-Identifier: BSD-3-Clause
//! A bzImage from the ESP and the boot plan made for it: header fields,
//! image and RAM disk sizes, guest memory and command line all fuzzed
//! (the header's magic numbers set or not). A plan puts everything
//! inside guest memory, nothing on top of the kernel, and the zero page
//! says what the plan does.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::linux::{self, Kernel, BOOT_PARAMS_ADDR, CMDLINE_ADDR, KERNEL_ADDR};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    magic: bool,
    setup_sects: u8,
    header_len: u8,
    version: u16,
    loadflags: u8,
    cmdline_size: u32,
    initrd_addr_max: u32,
    pref_address: u64,
    init_size: u32,
    payload: u16,
    /// Cut the image to this many bytes.
    truncate: Option<u16>,
    ram: u64,
    initrd: Option<u64>,
    cmdline: String,
    /// Pad the command line with this many bytes (up to 2 MiB).
    pad: Option<u32>,
    bytes: Vec<u8>,
}

fn put(b: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dst) = b.get_mut(at..at + bytes.len()) {
        dst.copy_from_slice(bytes);
    }
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fuzz_target!(|input: Input| {
    // Whatever the bytes, on their own.
    let _ = Kernel::parse(&input.bytes);

    let setup = match input.setup_sects {
        0 => 4,
        n => usize::from(n),
    };
    let mut image = input.bytes.clone();
    image.resize((setup + 1) * 512 + usize::from(input.payload), 0);
    put(&mut image, 0x1f1, &[input.setup_sects]);
    put(&mut image, 0x201, &[input.header_len]);
    put(&mut image, 0x206, &input.version.to_le_bytes());
    put(&mut image, 0x211, &[input.loadflags]);
    put(&mut image, 0x22c, &input.initrd_addr_max.to_le_bytes());
    put(&mut image, 0x238, &input.cmdline_size.to_le_bytes());
    put(&mut image, 0x258, &input.pref_address.to_le_bytes());
    put(&mut image, 0x260, &input.init_size.to_le_bytes());
    if input.magic {
        put(&mut image, 0x1fe, &0xaa55u16.to_le_bytes());
        put(&mut image, 0x202, b"HdrS");
    }
    if let Some(n) = input.truncate {
        image.truncate(usize::from(n));
    }
    let Ok(kernel) = Kernel::parse(&image) else {
        return;
    };
    assert!(!kernel.payload.is_empty());
    assert!(kernel.version >= 0x020a);
    let end = kernel.footprint_end();
    assert!(end >= KERNEL_ADDR + kernel.payload.len() as u64);

    let mut cmdline = input.cmdline.clone();
    if let Some(n) = input.pad {
        cmdline.push_str(&"x".repeat((n % (2 << 20)) as usize));
    }
    let Ok(plan) = linux::plan(&kernel, input.initrd, &cmdline, input.ram) else {
        return;
    };
    let ram = input.ram;
    assert!(end <= ram, "the kernel fits");
    const { assert!(BOOT_PARAMS_ADDR < KERNEL_ADDR && CMDLINE_ADDR < KERNEL_ADDR) };
    // The command line, NUL-terminated, within the kernel's limit.
    assert_eq!(plan.cmdline.len(), cmdline.len() + 1);
    assert_eq!(plan.cmdline.last(), Some(&0));
    assert!((plan.cmdline.len() as u64) <= u64::from(kernel.cmdline_size));
    assert!(CMDLINE_ADDR + plan.cmdline.len() as u64 <= KERNEL_ADDR);

    let zp = &plan.boot_params;
    assert_eq!(zp.len(), 4096);
    assert_eq!(u32_at(zp, 0x228), Some(CMDLINE_ADDR as u32));
    assert_eq!(u32_at(zp, 0x214), Some(KERNEL_ADDR as u32));
    match (plan.initrd_addr, input.initrd) {
        (Some(addr), Some(len)) => {
            assert_eq!(addr % 4096, 0);
            assert!(addr >= end, "the RAM disk is above the kernel");
            let top = addr.checked_add(len);
            assert!(top.is_some_and(|t| t <= ram), "the RAM disk is in RAM");
            assert!(top.is_some_and(|t| t <= u64::from(kernel.initrd_addr_max) + 1));
            assert_eq!(u32_at(zp, 0x218), Some(addr as u32));
            assert_eq!(u32_at(zp, 0x21c), Some(len as u32));
        }
        (addr, len) => {
            assert_eq!((addr, len), (None, None), "a RAM disk without a place");
            assert_eq!(u32_at(zp, 0x218), Some(0));
        }
    }
    // The memory map, as e820_map has it, in the zero page.
    let map = linux::e820_map(ram);
    assert_eq!(zp.get(0x1e8).copied(), Some(map.len() as u8));
    for (i, e) in map.iter().enumerate() {
        let at = 0x2d0 + 20 * i;
        assert_eq!(u64_at(zp, at), Some(e.addr));
        assert_eq!(u64_at(zp, at + 8), Some(e.size));
        assert!(e
            .addr
            .checked_add(e.size)
            .is_some_and(|end| end <= ram.max(0x10_0000)));
    }
});
