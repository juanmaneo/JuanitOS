// SPDX-License-Identifier: BSD-3-Clause
//! The guest page walk over guest RAM the fuzzer fills (and sizes), with
//! fuzzed control registers: every paging mode, any table contents. A
//! translation keeps the page offset and stays within the physical
//! address width; a virtual read returns exactly the bytes of guest RAM
//! the translation of each address names.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::msr::{CR0_PG, CR4_PAE, EFER_LMA};
use jos_hv::walk::{self, Paging, CR4_PSE};
use jos_hv_fuzz::Tiled;
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    cr0: u64,
    cr3: u64,
    cr4: u64,
    efer: u64,
    linear: u64,
    /// Guest RAM, in pages.
    pages: u32,
    /// How many bytes to read at `linear`.
    len: u8,
    ram: Vec<u8>,
}

fuzz_target!(|input: Input| {
    let mem = Tiled {
        pattern: &input.ram,
        size: u64::from(input.pages) << 12,
    };
    let paging = Paging {
        cr0: input.cr0,
        cr3: input.cr3,
        cr4: input.cr4,
        efer: input.efer,
    };
    let linear = input.linear;
    if let Some(pa) = walk::translate(&mem, &paging, linear) {
        assert_eq!(pa & 0xfff, linear & 0xfff, "the page offset is kept");
        let width = if paging.cr0 & CR0_PG == 0 {
            32
        } else if paging.efer & EFER_LMA == 0 && paging.cr4 & CR4_PAE == 0 {
            // 32-bit paging; PSE-36 reaches 40 bits.
            if paging.cr4 & CR4_PSE != 0 {
                40
            } else {
                32
            }
        } else {
            52
        };
        assert!(pa >> width == 0, "{pa:#x} beyond {width} bits");
    }

    let mut buf = vec![0u8; usize::from(input.len)];
    let n = walk::read_virtual(&mem, &paging, linear, &mut buf);
    assert!(n <= buf.len());
    for (i, b) in buf.iter().take(n).enumerate() {
        let at = linear.wrapping_add(i as u64);
        let pa = walk::translate(&mem, &paging, at);
        assert_eq!(pa.and_then(|pa| mem.byte(pa)), Some(*b), "byte {i}");
    }
    // It stops at the first byte that cannot be read, not before.
    if n < buf.len() {
        let at = linear.wrapping_add(n as u64);
        let pa = walk::translate(&mem, &paging, at);
        assert_eq!(pa.and_then(|pa| mem.byte(pa)), None, "byte {n}");
    }
});
