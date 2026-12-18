// SPDX-License-Identifier: BSD-3-Clause
//! virtio-blk (virtio 1.x, section 5.2): a disk of 512-byte sectors on
//! one request queue, backed by a [`CowDisk`].
//!
//! A request is a chain: a 16-byte header the device reads (type,
//! reserved, sector), the data (read for a write, written for a read),
//! and a status byte the device writes last. Reads, writes, flushes (a
//! no-op: the disk is memory) and the device ID are served; anything
//! else is answered "unsupported".

use alloc::string::String;

use super::disk::CowDisk;
use super::queue::{Chain, Queue};
use super::{Device, GuestRam, QUEUE_MAX};

pub const SECTOR: u64 = 512;
const HEADER: u64 = 16;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

/// Requests may have this many data buffers.
const F_SEG_MAX: u64 = 1 << 2;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;

/// What `GET_ID` answers (up to 20 bytes).
const ID: &[u8] = b"jos-hv memory disk";

#[derive(Debug)]
pub struct Blk {
    disk: CowDisk,
}

/// Byte `i` (0-7) of `v`, little-endian.
fn byte(v: u64, i: u64) -> u8 {
    (v >> (8 * i)) as u8
}

impl Blk {
    pub fn new(disk: CowDisk) -> Self {
        Blk { disk }
    }

    fn capacity(&self) -> u64 {
        self.disk.len() / SECTOR
    }

    /// The bytes `[start, start + len)` of the disk, if it has them.
    fn span(&self, sector: u64, len: u64) -> Option<u64> {
        let start = sector.checked_mul(SECTOR)?;
        let end = start.checked_add(len)?;
        (end <= self.capacity() * SECTOR).then_some(start)
    }

    /// A read of `len` bytes into the chain's writable buffers.
    fn read(&self, c: &Chain, ram: &mut dyn GuestRam, sector: u64, len: u64) -> (u8, u64) {
        let Some(start) = self.span(sector, len) else {
            return (S_IOERR, 0);
        };
        let mut done = 0;
        while done < len {
            let piece = self.disk.chunk(start + done);
            let n = (piece.len() as u64).min(len - done);
            if !piece
                .get(..n as usize)
                .is_some_and(|p| c.write(ram, done, p))
            {
                return (S_IOERR, done);
            }
            done += n;
        }
        (S_OK, len)
    }

    /// A write of the chain's readable data after the header.
    fn write(&mut self, c: &Chain, ram: &mut dyn GuestRam, sector: u64) -> u8 {
        let len = c.readable() - HEADER;
        let Some(start) = self.span(sector, len) else {
            return S_IOERR;
        };
        let mut done = 0;
        while done < len {
            let Some(piece) = self.disk.chunk_mut(start + done) else {
                return S_IOERR;
            };
            let n = (piece.len() as u64).min(len - done);
            if !piece
                .get_mut(..n as usize)
                .is_some_and(|p| c.read(ram, HEADER + done, p))
            {
                return S_IOERR;
            }
            done += n;
        }
        S_OK
    }

    /// Serve one request; the bytes written into the chain.
    fn request(&mut self, c: &Chain, ram: &mut dyn GuestRam) -> Result<u32, String> {
        let mut h = [0u8; HEADER as usize];
        if !c.read(ram, 0, &mut h) {
            return Err(String::from("request without a header"));
        }
        let [t0, t1, t2, t3, _, _, _, _, s0, s1, s2, s3, s4, s5, s6, s7] = h;
        let ty = u32::from_le_bytes([t0, t1, t2, t3]);
        let sector = u64::from_le_bytes([s0, s1, s2, s3, s4, s5, s6, s7]);
        let Some(status_at) = c.writable().checked_sub(1) else {
            return Err(String::from("request without a status byte"));
        };
        let (status, written) = match ty {
            T_IN => self.read(c, ram, sector, status_at),
            T_OUT => (self.write(c, ram, sector), 0),
            T_FLUSH => (S_OK, 0),
            T_GET_ID => {
                let n = (ID.len() as u64).min(status_at);
                let ok = ID.get(..n as usize).is_some_and(|id| c.write(ram, 0, id));
                (if ok { S_OK } else { S_IOERR }, n)
            }
            _ => (S_UNSUPP, 0),
        };
        if !c.write(ram, status_at, &[status]) {
            return Err(String::from("status byte outside guest RAM"));
        }
        Ok(u32::try_from(written + 1).unwrap_or(u32::MAX))
    }
}

impl Device for Blk {
    fn name(&self) -> &'static str {
        "virtio-blk"
    }

    fn id(&self) -> u32 {
        2
    }

    fn features(&self) -> u64 {
        F_SEG_MAX | F_BLK_SIZE | F_FLUSH
    }

    fn queues(&self) -> usize {
        1
    }

    /// capacity (sectors), size_max, seg_max, geometry, blk_size.
    fn config(&self, offset: u64) -> u8 {
        match offset {
            0..8 => byte(self.capacity(), offset),
            12..16 => byte(u64::from(QUEUE_MAX - 2), offset - 12),
            20..24 => byte(SECTOR, offset - 20),
            _ => 0,
        }
    }

    fn process(&mut self, queues: &mut [Queue], ram: &mut dyn GuestRam) -> Result<bool, String> {
        match queues.first_mut() {
            Some(q) => q.serve(ram, |c, ram| self.request(c, ram)),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::testing::{Driver, Ram};
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    /// A 16-sector disk whose sector `n` is full of byte `n`, with room
    /// for `chunks` written chunks.
    fn blk(chunks: usize) -> Blk {
        let image: Vec<u8> = (0..16u8).flat_map(|n| [n; 512]).collect();
        Blk::new(CowDisk::new(
            image.leak(),
            Box::new(alloc::vec![0u8; chunks * 4096]),
        ))
    }

    fn header(ty: u32, sector: u64) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(&ty.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&sector.to_le_bytes());
        h
    }

    /// Run one request: the header at 0x8000, `data` buffers, a status
    /// byte at 0xa000. Returns (used length, status).
    fn run(
        b: &mut Blk,
        ram: &mut Ram,
        ty: u32,
        sector: u64,
        data: &[(u64, u32, bool)],
    ) -> (u32, u8) {
        let mut d = Driver::new(8);
        let mut q = [d.queue()];
        ram.put(0x8000, &header(ty, sector));
        let mut bufs = alloc::vec![(0x8000, 16, false)];
        bufs.extend_from_slice(data);
        bufs.push((0xa000, 1, true));
        d.chain(ram, 0, &bufs);
        assert_eq!(b.process(&mut q, ram), Ok(true));
        let used = d.used(ram);
        (used[0].1, ram.get(0xa000, 1)[0])
    }

    #[test]
    fn config_space() {
        let b = blk(0);
        let cfg: Vec<u8> = (0..28).map(|i| b.config(i)).collect();
        assert_eq!(&cfg[0..8], &16u64.to_le_bytes());
        assert_eq!(&cfg[8..12], &[0; 4]);
        assert_eq!(&cfg[12..16], &254u32.to_le_bytes());
        assert_eq!(&cfg[20..24], &512u32.to_le_bytes());
        assert_eq!(&cfg[24..], &[0; 4]);
        assert_eq!((b.name(), b.id(), b.queues()), ("virtio-blk", 2, 1));
        assert_eq!(b.features(), (1 << 2) | (1 << 6) | (1 << 9));
    }

    #[test]
    fn read_write_read() {
        let mut ram = Ram::new(0x20000);
        let mut b = blk(4);
        // Sectors 3-4, across two buffers that split sector 3.
        let (len, status) = run(
            &mut b,
            &mut ram,
            T_IN,
            3,
            &[(0x9000, 100, true), (0xb000, 924, true)],
        );
        assert_eq!((len, status), (1025, S_OK));
        assert_eq!(ram.get(0x9000, 100), [3; 100]);
        assert_eq!(ram.get(0xb000, 412), [3; 412]);
        assert_eq!(ram.get(0xb000 + 412, 512), [4; 512]);
        // Sectors 7-8 (across a chunk boundary) become 0x77.
        ram.put(0xc000, &[0x77; 1024]);
        let (len, status) = run(&mut b, &mut ram, T_OUT, 7, &[(0xc000, 1024, false)]);
        assert_eq!((len, status), (1, S_OK));
        let (_, status) = run(&mut b, &mut ram, T_IN, 6, &[(0x9000, 2048, true)]);
        assert_eq!(status, S_OK);
        assert_eq!(ram.get(0x9000, 512), [6; 512]);
        assert_eq!(ram.get(0x9200, 1024), [0x77; 1024]);
        assert_eq!(ram.get(0x9600, 512), [9; 512]);
    }

    #[test]
    fn errors_and_other_requests() {
        let mut ram = Ram::new(0x20000);
        let mut b = blk(1);
        // Past the end, in sectors and in bytes.
        assert_eq!(
            run(&mut b, &mut ram, T_IN, 16, &[(0x9000, 512, true)]),
            (1, S_IOERR)
        );
        assert_eq!(
            run(&mut b, &mut ram, T_IN, u64::MAX, &[(0x9000, 512, true)]),
            (1, S_IOERR)
        );
        for sector in [1 << 54, u64::MAX / 512] {
            assert_eq!(
                run(&mut b, &mut ram, T_IN, sector, &[(0x9000, 512, true)]),
                (1, S_IOERR)
            );
        }
        assert_eq!(
            run(&mut b, &mut ram, T_OUT, 16, &[(0x9000, 512, false)]),
            (1, S_IOERR)
        );
        // A data buffer outside guest RAM.
        assert_eq!(
            run(&mut b, &mut ram, T_IN, 0, &[(0x10_0000, 512, true)]),
            (1, S_IOERR)
        );
        assert_eq!(
            run(&mut b, &mut ram, T_OUT, 0, &[(0x10_0000, 512, false)]),
            (1, S_IOERR)
        );
        // The arena holds one chunk: a write to a second one fails.
        assert_eq!(
            run(&mut b, &mut ram, T_OUT, 8, &[(0x9000, 512, false)]),
            (1, S_IOERR)
        );
        assert_eq!(run(&mut b, &mut ram, T_FLUSH, 0, &[]), (1, S_OK));
        assert_eq!(run(&mut b, &mut ram, 99, 0, &[]), (1, S_UNSUPP));
        assert_eq!(
            run(&mut b, &mut ram, T_GET_ID, 0, &[(0x9000, 20, true)]),
            (19, S_OK)
        );
        assert_eq!(ram.get(0x9000, 18), ID);
        assert_eq!(
            run(&mut b, &mut ram, T_GET_ID, 0, &[(0x9000, 4, true)]),
            (5, S_OK)
        );
        assert_eq!(
            run(&mut b, &mut ram, T_GET_ID, 0, &[(0x10_0000, 20, true)]),
            (19, S_IOERR)
        );
    }

    #[test]
    fn malformed_requests() {
        let mut ram = Ram::new(0x20000);
        let mut b = blk(0);
        let mut d = Driver::new(8);
        let mut q = [d.queue()];
        // A short header.
        d.chain(&mut ram, 0, &[(0x8000, 8, false), (0xa000, 1, true)]);
        assert_eq!(
            b.process(&mut q, &mut ram),
            Err(String::from("request without a header"))
        );
        // No status byte.
        d.chain(&mut ram, 0, &[(0x8000, 16, false)]);
        assert_eq!(
            b.process(&mut q, &mut ram),
            Err(String::from("request without a status byte"))
        );
        // The status byte outside guest RAM.
        d.chain(&mut ram, 0, &[(0x8000, 16, false), (0x10_0000, 1, true)]);
        assert_eq!(
            b.process(&mut q, &mut ram),
            Err(String::from("status byte outside guest RAM"))
        );
        // No queue at all: nothing to do.
        assert_eq!(b.process(&mut [], &mut ram), Ok(false));
    }
}
