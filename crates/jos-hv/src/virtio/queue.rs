// SPDX-License-Identifier: BSD-3-Clause
//! Split virtqueues (virtio 1.x, section 2.7), the device's side.
//!
//! The driver (the guest) owns three areas of its memory per queue: the
//! descriptor table (16-byte entries: address, length, flags, next), the
//! available ring (the heads of the chains it offers) and the used ring
//! (the heads the device gave back, with the bytes it wrote). The device
//! remembers how far it read the one and wrote the other.
//!
//! Everything read from the guest is checked: a descriptor index past
//! the table, a loop, a nested indirect table or a device-readable
//! buffer after a device-writable one is an error, which the transport
//! turns into "device needs reset" rather than trusting it.

use alloc::string::String;
use alloc::vec::Vec;

use super::GuestRam;

/// Another descriptor follows, at `next`.
pub const DESC_F_NEXT: u16 = 1;
/// The device writes this buffer (otherwise it reads it).
pub const DESC_F_WRITE: u16 = 2;
/// The buffer is a table of descriptors (`VIRTIO_F_INDIRECT_DESC`).
pub const DESC_F_INDIRECT: u16 = 4;
/// Available-ring flag: the driver does not want an interrupt.
pub const AVAIL_F_NO_INTERRUPT: u16 = 1;
/// Bytes in a descriptor.
const DESC_BYTES: u64 = 16;

fn read_u16(ram: &dyn GuestRam, gpa: u64) -> Result<u16, String> {
    let mut b = [0u8; 2];
    if ram.read(gpa, &mut b) {
        Ok(u16::from_le_bytes(b))
    } else {
        Err(alloc::format!(
            "virtqueue memory at {gpa:#x} is not guest RAM"
        ))
    }
}

fn write(ram: &mut dyn GuestRam, gpa: u64, data: &[u8]) -> Result<(), String> {
    if ram.write(gpa, data) {
        Ok(())
    } else {
        Err(alloc::format!(
            "virtqueue memory at {gpa:#x} is not guest RAM"
        ))
    }
}

/// One buffer of a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment {
    addr: u64,
    len: u32,
    write: bool,
}

/// A descriptor chain the driver made available: device-readable
/// buffers, then device-writable ones, each side seen as one stream of
/// bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    /// The head descriptor's index, which goes back in the used ring.
    pub head: u16,
    segments: Vec<Segment>,
}

impl Chain {
    /// Follow the chain at `head` through the table at `table` of
    /// `size` entries, into an indirect table if there is one.
    fn walk(ram: &dyn GuestRam, table: u64, size: u16, head: u16) -> Result<Self, String> {
        let mut chain = Chain {
            head,
            segments: Vec::new(),
        };
        let (mut table, mut size, mut index) = (table, size, head);
        let mut indirect = false;
        let mut left = size;
        loop {
            if index >= size {
                return Err(alloc::format!(
                    "descriptor {index} is outside a table of {size}"
                ));
            }
            if left == 0 {
                return Err(String::from("descriptor chain loops"));
            }
            left -= 1;
            let mut d = [0u8; 16];
            let at = table.wrapping_add(u64::from(index) * DESC_BYTES);
            if !ram.read(at, &mut d) {
                return Err(alloc::format!("descriptor at {at:#x} is not guest RAM"));
            }
            let [a0, a1, a2, a3, a4, a5, a6, a7, l0, l1, l2, l3, f0, f1, n0, n1] = d;
            let addr = u64::from_le_bytes([a0, a1, a2, a3, a4, a5, a6, a7]);
            let len = u32::from_le_bytes([l0, l1, l2, l3]);
            let flags = u16::from_le_bytes([f0, f1]);
            if flags & DESC_F_INDIRECT != 0 {
                if indirect || flags & DESC_F_NEXT != 0 {
                    return Err(String::from("indirect descriptor inside a chain"));
                }
                let entries = u64::from(len) / DESC_BYTES;
                size = match u16::try_from(entries) {
                    Ok(n) if n > 0 && u64::from(len).is_multiple_of(DESC_BYTES) => n,
                    _ => return Err(alloc::format!("indirect table of {len} bytes")),
                };
                (table, index, left, indirect) = (addr, 0, size, true);
                continue;
            }
            let write = flags & DESC_F_WRITE != 0;
            if !write && chain.segments.last().is_some_and(|s| s.write) {
                return Err(String::from("device-readable buffer after a writable one"));
            }
            chain.segments.push(Segment { addr, len, write });
            if flags & DESC_F_NEXT == 0 {
                return Ok(chain);
            }
            index = u16::from_le_bytes([n0, n1]);
        }
    }

    fn total(&self, write: bool) -> u64 {
        self.segments
            .iter()
            .filter(|s| s.write == write)
            .map(|s| u64::from(s.len))
            .sum()
    }

    /// Bytes the device may read.
    pub fn readable(&self) -> u64 {
        self.total(false)
    }

    /// Bytes the device may write.
    pub fn writable(&self) -> u64 {
        self.total(true)
    }

    /// Call `f(gpa, at, n)` for the pieces of bytes `[offset, offset +
    /// len)` of the readable or writable stream: `n` bytes at `gpa`,
    /// `at` bytes into the range. `false` if the stream is too short or
    /// `f` fails.
    fn pieces(
        &self,
        write: bool,
        mut offset: u64,
        mut len: usize,
        f: &mut dyn FnMut(u64, usize, usize) -> bool,
    ) -> bool {
        let mut at = 0;
        for s in self.segments.iter().filter(|s| s.write == write) {
            if len == 0 {
                break;
            }
            let seg = u64::from(s.len);
            if offset >= seg {
                offset -= seg;
                continue;
            }
            let n = usize::try_from(seg - offset).unwrap_or(usize::MAX).min(len);
            let Some(gpa) = s.addr.checked_add(offset) else {
                return false;
            };
            if !f(gpa, at, n) {
                return false;
            }
            at += n;
            len -= n;
            offset = 0;
        }
        len == 0
    }

    /// Fill `buf` from the readable stream at `offset`.
    pub fn read(&self, ram: &dyn GuestRam, offset: u64, buf: &mut [u8]) -> bool {
        let len = buf.len();
        self.pieces(false, offset, len, &mut |gpa, at, n| {
            buf.get_mut(at..at + n).is_some_and(|b| ram.read(gpa, b))
        })
    }

    /// Put `data` into the writable stream at `offset`.
    pub fn write(&self, ram: &mut dyn GuestRam, offset: u64, data: &[u8]) -> bool {
        self.pieces(true, offset, data.len(), &mut |gpa, at, n| {
            data.get(at..at + n).is_some_and(|b| ram.write(gpa, b))
        })
    }
}

/// One queue's registers and the device's place in its rings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Queue {
    /// Entries in each ring (`QueueNum`).
    pub size: u16,
    pub ready: bool,
    /// Guest-physical addresses of the descriptor table, the available
    /// ring and the used ring.
    pub desc: u64,
    pub driver: u64,
    pub device: u64,
    next_avail: u16,
    next_used: u16,
}

impl Queue {
    /// The driver enabled the queue: its rings start empty.
    pub fn enable(&mut self, ready: bool) {
        if ready && !self.ready {
            self.next_avail = 0;
            self.next_used = 0;
        }
        self.ready = ready;
    }

    fn slot(&self, index: u16) -> Result<u64, String> {
        index
            .checked_rem(self.size)
            .map(u64::from)
            .ok_or_else(|| String::from("queue used with no entries"))
    }

    /// Has the driver made a chain available that was not taken yet?
    pub fn has_available(&self, ram: &dyn GuestRam) -> Result<bool, String> {
        if !self.ready {
            return Ok(false);
        }
        let idx = read_u16(ram, self.driver.wrapping_add(2))?;
        let waiting = idx.wrapping_sub(self.next_avail);
        if waiting > self.size {
            return Err(alloc::format!(
                "{waiting} chains available in a queue of {}",
                self.size
            ));
        }
        Ok(waiting > 0)
    }

    /// The next available chain, if any.
    pub fn pop(&mut self, ram: &dyn GuestRam) -> Result<Option<Chain>, String> {
        if !self.has_available(ram)? {
            return Ok(None);
        }
        // Something is available, so the queue has entries.
        let slot = u64::from(self.next_avail % self.size.max(1));
        let head = read_u16(ram, self.driver.wrapping_add(4 + 2 * slot))?;
        let chain = Chain::walk(ram, self.desc, self.size, head)?;
        self.next_avail = self.next_avail.wrapping_add(1);
        Ok(Some(chain))
    }

    /// Give chain `head` back with `len` bytes written into it. `true`
    /// if the driver wants to be interrupted for it.
    pub fn push(&mut self, ram: &mut dyn GuestRam, head: u16, len: u32) -> Result<bool, String> {
        let slot = self.slot(self.next_used)?;
        let mut entry = [0u8; 8];
        let (id, written) = entry.split_at_mut(4);
        id.copy_from_slice(&u32::from(head).to_le_bytes());
        written.copy_from_slice(&len.to_le_bytes());
        write(ram, self.device.wrapping_add(4 + 8 * slot), &entry)?;
        self.next_used = self.next_used.wrapping_add(1);
        write(
            ram,
            self.device.wrapping_add(2),
            &self.next_used.to_le_bytes(),
        )?;
        Ok(read_u16(ram, self.driver)? & AVAIL_F_NO_INTERRUPT == 0)
    }

    /// Serve every available chain with `f`, which returns the bytes it
    /// wrote into it. `true` if the driver wants an interrupt.
    pub fn serve(
        &mut self,
        ram: &mut dyn GuestRam,
        mut f: impl FnMut(&Chain, &mut dyn GuestRam) -> Result<u32, String>,
    ) -> Result<bool, String> {
        self.serve_all(ram, &mut f)
    }

    fn serve_all(
        &mut self,
        ram: &mut dyn GuestRam,
        f: &mut dyn FnMut(&Chain, &mut dyn GuestRam) -> Result<u32, String>,
    ) -> Result<bool, String> {
        let mut notify = false;
        while let Some(c) = self.pop(ram)? {
            let len = f(&c, ram)?;
            notify |= self.push(ram, c.head, len)?;
        }
        Ok(notify)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::testing::{Driver, Ram};

    #[test]
    fn a_chain_in_order() {
        let mut ram = Ram::new(0x10000);
        let mut d = Driver::new(8);
        let mut q = d.queue();
        assert_eq!(q.pop(&ram), Ok(None));
        ram.put(0x8000, b"hello ");
        ram.put(0x8100, b"world");
        d.desc(&mut ram, 3, 0x8000, 6, DESC_F_NEXT, 5);
        d.desc(&mut ram, 5, 0x8100, 5, DESC_F_NEXT, 1);
        d.desc(&mut ram, 1, 0x9000, 4, DESC_F_WRITE | DESC_F_NEXT, 2);
        d.desc(&mut ram, 2, 0x9100, 4, DESC_F_WRITE, 0);
        d.offer(&mut ram, 3);
        assert_eq!(q.has_available(&ram), Ok(true));
        let c = q.pop(&ram).unwrap().unwrap();
        assert_eq!(c.head, 3);
        assert_eq!((c.readable(), c.writable()), (11, 8));
        let mut buf = [0u8; 11];
        assert!(c.read(&ram, 0, &mut buf));
        assert_eq!(&buf, b"hello world");
        let mut buf = [0u8; 4];
        assert!(c.read(&ram, 4, &mut buf));
        assert_eq!(&buf, b"o wo");
        assert!(!c.read(&ram, 8, &mut buf));
        assert!(c.write(&mut ram, 2, b"abcdef"));
        assert_eq!(ram.get(0x9002, 2), b"ab");
        assert_eq!(ram.get(0x9100, 4), b"cdef");
        assert!(!c.write(&mut ram, 5, b"abcd"));
        assert_eq!(q.pop(&ram), Ok(None));
        assert_eq!(q.push(&mut ram, c.head, 8), Ok(true));
        assert_eq!(d.used(&ram), [(3, 8)]);
        // The driver asks for quiet.
        ram.put(d.avail, &AVAIL_F_NO_INTERRUPT.to_le_bytes());
        assert_eq!(q.push(&mut ram, 7, 0), Ok(false));
        assert_eq!(d.used(&ram), [(3, 8), (7, 0)]);
    }

    #[test]
    fn rings_wrap() {
        let mut ram = Ram::new(0x10000);
        let mut d = Driver::new(2);
        let mut q = d.queue();
        d.desc(&mut ram, 0, 0x8000, 1, 0, 0);
        d.desc(&mut ram, 1, 0x8000, 1, 0, 0);
        for round in 0..5u16 {
            d.offer(&mut ram, round % 2);
            let c = q.pop(&ram).unwrap().unwrap();
            assert_eq!(c.head, round % 2);
            assert_eq!(q.push(&mut ram, c.head, 0), Ok(true));
        }
        assert_eq!(d.used(&ram).len(), 2);
        assert_eq!(ram.get(d.used + 2, 2), 5u16.to_le_bytes());
    }

    #[test]
    fn indirect_tables() {
        let mut ram = Ram::new(0x10000);
        let mut d = Driver::new(4);
        let mut q = d.queue();
        // Two descriptors at 0x7000: a readable header, a writable byte.
        let mut table = Driver::at(0x7000, 2);
        table.desc(&mut ram, 0, 0x8000, 2, DESC_F_NEXT, 1);
        table.desc(&mut ram, 1, 0x8100, 1, DESC_F_WRITE, 0);
        d.desc(&mut ram, 2, 0x7000, 32, DESC_F_INDIRECT, 0);
        d.offer(&mut ram, 2);
        let c = q.pop(&ram).unwrap().unwrap();
        assert_eq!((c.head, c.readable(), c.writable()), (2, 2, 1));
    }

    fn broken(setup: impl FnOnce(&mut Ram, &mut Driver)) -> String {
        let mut ram = Ram::new(0x10000);
        let mut d = Driver::new(4);
        let mut q = d.queue();
        setup(&mut ram, &mut d);
        q.pop(&ram).unwrap_err()
    }

    #[test]
    fn malformed_chains() {
        let e = broken(|ram, d| {
            d.desc(ram, 0, 0x8000, 1, DESC_F_NEXT, 9);
            d.offer(ram, 0);
        });
        assert_eq!(e, "descriptor 9 is outside a table of 4");
        let e = broken(|ram, d| {
            d.desc(ram, 0, 0x8000, 1, DESC_F_NEXT, 1);
            d.desc(ram, 1, 0x8000, 1, DESC_F_NEXT, 0);
            d.offer(ram, 0);
        });
        assert_eq!(e, "descriptor chain loops");
        let e = broken(|ram, d| {
            d.desc(ram, 0, 0x8000, 1, DESC_F_WRITE | DESC_F_NEXT, 1);
            d.desc(ram, 1, 0x8000, 1, 0, 0);
            d.offer(ram, 0);
        });
        assert_eq!(e, "device-readable buffer after a writable one");
        let e = broken(|ram, d| {
            d.desc(ram, 0, 0x7000, 16, DESC_F_INDIRECT | DESC_F_NEXT, 1);
            d.offer(ram, 0);
        });
        assert_eq!(e, "indirect descriptor inside a chain");
        let e = broken(|ram, d| {
            Driver::at(0x7000, 1).desc(ram, 0, 0x7000, 16, DESC_F_INDIRECT, 0);
            d.desc(ram, 0, 0x7000, 16, DESC_F_INDIRECT, 0);
            d.offer(ram, 0);
        });
        assert_eq!(e, "indirect descriptor inside a chain");
        for len in [0, 24, 16 << 16] {
            let e = broken(|ram, d| {
                d.desc(ram, 0, 0x7000, len, DESC_F_INDIRECT, 0);
                d.offer(ram, 0);
            });
            assert_eq!(e, alloc::format!("indirect table of {len} bytes"));
        }
        let e = broken(|ram, d| {
            d.desc(ram, 0, 0xffff_0000, 32, DESC_F_INDIRECT, 0);
            d.offer(ram, 0);
        });
        assert_eq!(e, "descriptor at 0xffff0000 is not guest RAM");
        let e = broken(|ram, d| {
            // The driver claims more chains than the ring holds.
            ram.put(d.avail + 2, &9u16.to_le_bytes());
        });
        assert_eq!(e, "9 chains available in a queue of 4");
    }

    #[test]
    fn rings_outside_ram_and_unusable_queues() {
        let mut ram = Ram::new(0x10000);
        let mut q = Queue {
            size: 4,
            driver: 0xffff_0000,
            ..Queue::default()
        };
        // Not enabled: nothing to see.
        assert_eq!(q.pop(&ram), Ok(None));
        q.enable(true);
        assert_eq!(
            q.pop(&ram),
            Err(String::from(
                "virtqueue memory at 0xffff0002 is not guest RAM"
            ))
        );
        q.device = 0xffff_0000;
        assert_eq!(
            q.push(&mut ram, 0, 0),
            Err(String::from(
                "virtqueue memory at 0xffff0004 is not guest RAM"
            ))
        );
        q.size = 0;
        assert_eq!(
            q.push(&mut ram, 0, 0),
            Err(String::from("queue used with no entries"))
        );
        let mut q = Driver::new(0).queue();
        ram.put(0x2002, &1u16.to_le_bytes());
        q.size = 4;
        q.enable(true);
        q.size = 0;
        assert_eq!(
            q.pop(&ram),
            Err(String::from("1 chains available in a queue of 0"))
        );
    }

    #[test]
    fn serving() {
        let mut ram = Ram::new(0x10000);
        let mut d = Driver::new(4);
        let mut q = d.queue();
        d.chain(&mut ram, 0, &[(0x8000, 1, true)]);
        d.chain(&mut ram, 1, &[(0x8000, 1, true)]);
        let mut seen = alloc::vec::Vec::new();
        let served = q.serve(&mut ram, |c, _| {
            seen.push(c.head);
            Ok(1)
        });
        assert_eq!(served, Ok(true));
        assert_eq!(seen, [0, 1]);
        assert_eq!(d.used(&ram), [(0, 1), (1, 1)]);
        assert_eq!(q.serve(&mut ram, |_, _| Ok(0)), Ok(false));
        // The handler's error, a broken chain, a used ring outside RAM.
        d.chain(&mut ram, 0, &[(0x8000, 1, true)]);
        let e = q.serve(&mut ram, |_, _| Err(String::from("no")));
        assert_eq!(e, Err(String::from("no")));
        d.desc(&mut ram, 0, 0x8000, 1, DESC_F_NEXT, 7);
        d.offer(&mut ram, 0);
        let e = q.serve(&mut ram, |_, _| Ok(0));
        assert_eq!(e, Err(String::from("descriptor 7 is outside a table of 4")));
        d.chain(&mut ram, 0, &[(0x8000, 1, true)]);
        q.device = 0xffff_0000;
        let e = q.serve(&mut ram, |_, _| Ok(0));
        assert_eq!(
            e,
            Err(String::from(
                "virtqueue memory at 0xffff0014 is not guest RAM"
            ))
        );
    }

    #[test]
    fn half_readable_rings() {
        let mut ram = Ram::new(0x10000);
        // The available ring's index is RAM, its first entry is not.
        let mut q = Queue {
            size: 4,
            driver: 0xfffc,
            ..Queue::default()
        };
        q.enable(true);
        ram.put(0xfffe, &1u16.to_le_bytes());
        assert_eq!(
            q.pop(&ram),
            Err(String::from("virtqueue memory at 0x10000 is not guest RAM"))
        );
        // The used ring's entry is RAM (it wraps), its index is not.
        q.device = u64::MAX - 2;
        assert_eq!(
            q.push(&mut ram, 0, 0),
            Err(String::from(
                "virtqueue memory at 0xffffffffffffffff is not guest RAM"
            ))
        );
        // Both are, but not the driver's flags.
        q.device = 0x3000;
        q.driver = 0xffff_0000;
        assert_eq!(
            q.push(&mut ram, 0, 0),
            Err(String::from(
                "virtqueue memory at 0xffff0000 is not guest RAM"
            ))
        );
    }

    #[test]
    fn re_enabling_restarts_the_rings() {
        let mut ram = Ram::new(0x10000);
        let mut d = Driver::new(4);
        let mut q = d.queue();
        d.desc(&mut ram, 0, 0x8000, 1, 0, 0);
        d.offer(&mut ram, 0);
        assert!(q.pop(&ram).unwrap().is_some());
        q.enable(true);
        assert_eq!(q.has_available(&ram), Ok(false));
        q.enable(false);
        assert_eq!(q.has_available(&ram), Ok(false));
        q.enable(true);
        // The driver's index is 1, ours is 0 again.
        assert_eq!(q.has_available(&ram), Ok(true));
    }

    #[test]
    fn pieces_beyond_the_address_space() {
        let ram = Ram::new(0x100);
        let c = Chain {
            head: 0,
            segments: alloc::vec![Segment {
                addr: u64::MAX,
                len: 4,
                write: false,
            }],
        };
        let mut b = [0u8; 1];
        assert!(!c.read(&ram, 1, &mut b));
        assert!(!c.read(&ram, 0, &mut b));
        assert!(c.read(&ram, 0, &mut []));
    }
}
