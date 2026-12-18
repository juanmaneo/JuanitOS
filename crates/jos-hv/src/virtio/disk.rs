// SPDX-License-Identifier: BSD-3-Clause
//! A guest's disk in memory: an image every VM shares, read-only, plus
//! the chunks this VM wrote, each copied into the VM's own arena on its
//! first write (the way Qubes gives every qube a snapshot of its
//! template's root). Writes last as long as the VM: nothing goes back
//! to the image, which the hypervisor has no storage driver to save.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::fmt;

/// Bytes copied on a first write.
pub const CHUNK: u64 = 4096;

/// Where a VM's copies go: frames of the hypervisor's own
/// (`&'static mut [u8]`), or a vector.
pub trait Arena: AsRef<[u8]> + AsMut<[u8]> + Send {}

impl<T: AsRef<[u8]> + AsMut<[u8]> + Send> Arena for T {}

pub struct CowDisk {
    base: &'static [u8],
    arena: Box<dyn Arena>,
    /// Chunk number on the disk to the index of its copy in the arena.
    copies: BTreeMap<u64, u64>,
}

impl fmt::Debug for CowDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CowDisk")
            .field("bytes", &self.base.len())
            .field("arena", &(*self.arena).as_ref().len())
            .field("copies", &self.copies.len())
            .finish()
    }
}

/// Where `offset` is: its chunk's number, and the chunk's first and
/// last-plus-one bytes on a disk of `len` bytes.
fn locate(offset: u64, len: u64) -> (u64, u64, u64) {
    let n = offset / CHUNK;
    let start = n * CHUNK;
    (n, start, (start + CHUNK).min(len))
}

fn range(from: u64, to: u64) -> core::ops::Range<usize> {
    from as usize..to as usize
}

impl CowDisk {
    /// The image `base`, with room for `arena.len() / CHUNK` chunks of
    /// writes.
    pub fn new(base: &'static [u8], arena: Box<dyn Arena>) -> Self {
        CowDisk {
            base,
            arena,
            copies: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> u64 {
        self.base.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.base.is_empty()
    }

    /// The disk's bytes from `offset` to the end of its chunk (or of the
    /// disk); empty past the end.
    pub fn chunk(&self, offset: u64) -> &[u8] {
        let (n, start, end) = locate(offset, self.len());
        let bytes = match self.copies.get(&n) {
            Some(&i) => (*self.arena)
                .as_ref()
                .get(range(i * CHUNK + offset - start, i * CHUNK + end - start)),
            None => self.base.get(range(offset, end)),
        };
        bytes.unwrap_or(&[])
    }

    /// The same bytes, to write: the chunk is copied first if it was
    /// not yet. `None` past the end of the disk or with the arena full.
    pub fn chunk_mut(&mut self, offset: u64) -> Option<&mut [u8]> {
        let (n, start, end) = locate(offset, self.len());
        if offset >= end {
            return None;
        }
        let i = match self.copies.get(&n) {
            Some(&i) => i,
            None => {
                let i = self.copies.len() as u64;
                let copy = (*self.arena)
                    .as_mut()
                    .get_mut(range(i * CHUNK, i * CHUNK + end - start));
                match (copy, self.base.get(range(start, end))) {
                    (Some(copy), Some(original)) => copy.copy_from_slice(original),
                    _ => return None,
                }
                self.copies.insert(n, i);
                i
            }
        };
        (*self.arena)
            .as_mut()
            .get_mut(range(i * CHUNK + offset - start, i * CHUNK + end - start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn leak(v: Vec<u8>) -> &'static mut [u8] {
        v.leak()
    }

    fn arena(bytes: usize) -> Box<dyn Arena> {
        Box::new(alloc::vec![0u8; bytes])
    }

    #[test]
    fn copy_on_write() {
        // Two and a half chunks of a pattern; room for two copies.
        let image: Vec<u8> = (0..10240u32).map(|i| (i % 251) as u8).collect();
        let base: &'static [u8] = leak(image.clone());
        let mut a = CowDisk::new(base, arena(8192));
        let mut b = CowDisk::new(base, arena(8192));
        assert_eq!(a.len(), 10240);
        assert!(!a.is_empty());
        assert_eq!(a.chunk(100), &image[100..4096]);
        assert_eq!(a.chunk(9000), &image[9000..]);
        assert!(a.chunk(10240).is_empty());
        let piece = a.chunk_mut(4100).unwrap();
        assert_eq!(piece.len(), 4092);
        piece[0] = 0xaa;
        assert_eq!(
            a.chunk(4096)[..5],
            [image[4096], image[4097], image[4098], image[4099], 0xaa]
        );
        // The other VM and the image are untouched.
        assert_eq!(b.chunk(4096), &image[4096..8192]);
        assert_eq!(base[4100], image[4100]);
        // A second write to the chunk reuses its copy.
        a.chunk_mut(4096).unwrap()[0] = 0xbb;
        assert_eq!(a.chunk(4096)[0], 0xbb);
        assert_eq!(a.chunk(4100)[0], 0xaa);
        // The partial last chunk, then the arena is full.
        assert_eq!(a.chunk_mut(10000).unwrap().len(), 240);
        assert_eq!(a.chunk(8192), &image[8192..]);
        assert!(a.chunk_mut(0).is_none());
        assert!(a.chunk_mut(10240).is_none());
        b.chunk_mut(0).unwrap()[0] = 1;
        assert_eq!(b.chunk(0)[0], 1);
        assert!(alloc::format!("{a:?}").contains("copies: 2"));
        // The hypervisor's arenas are frames of its own.
        let empty = CowDisk::new(&[], Box::new(leak(Vec::new())));
        assert!(empty.is_empty());
    }
}
