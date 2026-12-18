// SPDX-License-Identifier: BSD-3-Clause
//! The firmware's memory map as the kernel's frame allocator takes it:
//! any regions (anywhere, any size, overlapping or not), then any
//! allocations. Frames come from what was offered, above the legacy
//! megabyte, aligned, and never twice; the host identity map covers it
//! all.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::layout::{self, FrameMap, Region, GIB, LOW_MEMORY_LIMIT, PAGE};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    regions: Vec<(u64, u64)>,
    allocs: Vec<(u64, u8)>,
    framebuffer_end: u64,
}

fn overlap(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

fuzz_target!(|input: Input| {
    let mut map = FrameMap::new();
    let mut offered: Vec<(u64, u64)> = Vec::new();
    for &(start, len) in &input.regions {
        let r = Region { start, len };
        map.add(r);
        offered.push((start, r.end()));
    }
    let disjoint = offered
        .iter()
        .enumerate()
        .all(|(i, a)| offered.iter().skip(i + 1).all(|b| !overlap(*a, *b)));
    let free = disjoint.then(|| map.free());

    let top = layout::identity_map_top(map.top(), input.framebuffer_end);
    assert_eq!(top % GIB, 0);
    assert!(top >= 4 * GIB && top >= map.top());

    let mut taken: Vec<(u64, u64)> = Vec::new();
    for &(pages, align_log) in &input.allocs {
        // Small requests mostly, so that they succeed.
        let pages = pages % 4096;
        let align = 1u64 << (align_log % 40);
        let Some(start) = map.alloc(pages, align) else {
            continue;
        };
        let end = start + pages * PAGE;
        assert_eq!(start % align.max(PAGE), 0);
        assert!(start >= LOW_MEMORY_LIMIT);
        assert!(end <= top, "{end:#x} beyond the identity map");
        assert!(
            offered.iter().any(|&(s, e)| s <= start && end <= e),
            "{start:#x}..{end:#x} was not offered"
        );
        if disjoint {
            assert!(!taken.iter().any(|t| overlap(*t, (start, end))));
        }
        taken.push((start, end));
    }
    let allocated: u64 = taken.iter().map(|(s, e)| e - s).sum();
    assert_eq!(map.allocated(), allocated);
    if let Some(free) = free {
        assert!(map.free() + allocated <= free);
    }
});
