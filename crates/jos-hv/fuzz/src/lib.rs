// SPDX-License-Identifier: BSD-3-Clause
//! What the fuzz targets share: physical memory made of fuzzer bytes, as
//! the parsers of `jos-hv` read it, and guest RAM its devices write.

use jos_hv::{acpi, virtio, walk};

/// `bytes` at physical address `base`; nothing else is memory.
pub struct Flat<'a> {
    pub base: u64,
    pub bytes: &'a [u8],
}

impl Flat<'_> {
    /// The bytes at `addr`, if all `len` of them are inside.
    pub fn get(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let at = usize::try_from(addr.checked_sub(self.base)?).ok()?;
        self.bytes.get(at..at.checked_add(len)?)
    }

    fn copy(&self, addr: u64, buf: &mut [u8]) -> bool {
        match self.get(addr, buf.len()) {
            Some(src) => {
                buf.copy_from_slice(src);
                true
            }
            None => false,
        }
    }
}

impl acpi::Memory for Flat<'_> {
    fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        self.copy(addr, buf)
    }
}

impl walk::GuestPhys for Flat<'_> {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        self.copy(gpa, buf)
    }
}

/// Guest RAM of `size` bytes from address 0 whose contents are `pattern`
/// over and over: whatever a fuzzed page-table entry points to inside
/// RAM reads as fuzzed data, so walks go deep with short inputs.
pub struct Tiled<'a> {
    pub pattern: &'a [u8],
    pub size: u64,
}

impl Tiled<'_> {
    /// The byte at `gpa`, if that is RAM.
    pub fn byte(&self, gpa: u64) -> Option<u8> {
        if gpa >= self.size {
            return None;
        }
        let len = u64::try_from(self.pattern.len()).ok()?;
        let at = usize::try_from(gpa.checked_rem(len)?).ok()?;
        self.pattern.get(at).copied()
    }
}

/// Guest RAM of `bytes.len()` bytes from address 0, read and written by
/// the virtio devices.
pub struct Ram {
    pub bytes: Vec<u8>,
}

impl Ram {
    /// `size` bytes of `pattern` over and over (zeros without one).
    pub fn tiled(pattern: &[u8], size: usize) -> Self {
        let bytes = if pattern.is_empty() {
            vec![0; size]
        } else {
            pattern.iter().copied().cycle().take(size).collect()
        };
        Ram { bytes }
    }

    fn range(&self, gpa: u64, len: usize) -> Option<core::ops::Range<usize>> {
        let at = usize::try_from(gpa).ok()?;
        let end = at.checked_add(len)?;
        (end <= self.bytes.len()).then_some(at..end)
    }
}

impl walk::GuestPhys for Ram {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        match self.range(gpa, buf.len()).and_then(|r| self.bytes.get(r)) {
            Some(src) => {
                buf.copy_from_slice(src);
                true
            }
            None => false,
        }
    }
}

impl virtio::GuestRam for Ram {
    fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
        let Some(r) = self.range(gpa, data.len()) else {
            return false;
        };
        match self.bytes.get_mut(r) {
            Some(dst) => {
                dst.copy_from_slice(data);
                true
            }
            None => false,
        }
    }
}

impl walk::GuestPhys for Tiled<'_> {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        for (i, b) in buf.iter_mut().enumerate() {
            match u64::try_from(i)
                .ok()
                .and_then(|i| gpa.checked_add(i))
                .and_then(|a| self.byte(a))
            {
                Some(v) => *b = v,
                None => return false,
            }
        }
        true
    }
}
