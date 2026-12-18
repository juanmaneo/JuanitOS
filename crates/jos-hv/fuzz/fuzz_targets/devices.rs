// SPDX-License-Identifier: BSD-3-Clause
//! The guest's PC (PIC, PIT, RTC, UART, port B, PCI, reset, debug
//! console, ACPI PM registers, local and I/O APIC) driven by a sequence
//! of port reads and writes, device-memory accesses (mostly to the two
//! APICs), MSR accesses, interrupt acknowledges and time passing
//! (sometimes a little backwards, as TSCs of two processors may
//! disagree), from a fuzzed firmware clock. Beyond not panicking, the
//! platform must answer with the access size, keep console lines short
//! and printable, acknowledge exactly when it says an interrupt is
//! pending, claim exactly the local APIC's MSRs, and never schedule its
//! next event in the past: the run loop would spin on it.
//!
//! The platform also has the virtio devices a Linux VM gets (a disk on a
//! copy-on-write image, a console, a network card whose link delivers
//! fuzzed frames), driven through their registers (raw, or a driver's
//! whole start-up of a queue with its rings at fuzzed places) and
//! serviced over 64 KiB of fuzzed guest RAM the ops can also poke: the
//! queues, descriptor chains and requests are all fuzzer bytes. The
//! card must only put whole Ethernet frames on its link, and console
//! lines obey the rules above.

#![no_main]

use std::collections::VecDeque;

use arbitrary::Arbitrary;
use jos_hv::msr::{self, Answer};
use jos_hv::platform::{Clock, Effect, Platform};
use jos_hv::rtc::DateTime;
use jos_hv::virtio::blk::Blk;
use jos_hv::virtio::console::Console;
use jos_hv::virtio::disk::CowDisk;
use jos_hv::virtio::net::{self, Link, Net};
use jos_hv::virtio::{self, Devices, GuestRam};
use jos_hv::walk::GuestPhys;
use jos_hv::{ioapic, lapic};
use jos_hv_fuzz::Ram;
use libfuzzer_sys::fuzz_target;

/// The guest's RAM.
const RAM_BYTES: usize = 0x1_0000;
/// The disk image every run shares: two chunks and two sectors.
static IMAGE: [u8; 9216] = [0xa5; 9216];
/// Room for two written chunks: the third write fills the arena.
const ARENA_BYTES: usize = 8192;

#[derive(Arbitrary, Debug)]
struct Input {
    /// TSC at power-on, and its frequency above 1 MHz.
    start: u32,
    hz: u32,
    now: Now,
    /// Guest RAM, this over and over.
    ram: Vec<u8>,
    /// Frames the network card's link delivers.
    frames: Vec<Vec<u8>>,
    ops: Vec<Op>,
}

/// The network card's link: fuzzed frames in, checked frames out.
#[derive(Debug)]
struct Script(VecDeque<Vec<u8>>);

impl Link for Script {
    fn send(&mut self, frame: &[u8]) {
        let len = frame.len() as u64;
        assert!(
            (net::MIN_FRAME..=net::MAX_FRAME).contains(&len),
            "a {len}-byte frame on the link"
        );
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.0.pop_front()
    }
}

/// A virtio-blk request header, at `at` in RAM.
#[derive(Arbitrary, Debug)]
struct Request {
    at: u16,
    kind: Kind,
    /// Mostly on the disk (18 sectors), sometimes just past its end.
    sector: u8,
}

#[derive(Arbitrary, Debug)]
enum Kind {
    In,
    /// With this many 64-byte units of data after the header.
    Out(u8),
    Flush,
    GetId,
    Other(u32),
}

impl Request {
    /// The header buffer, and the data of a write.
    fn bufs(&self) -> Vec<Buf> {
        let ty = match self.kind {
            Kind::In => 0,
            Kind::Out(_) => 1,
            Kind::Flush => 4,
            Kind::GetId => 8,
            Kind::Other(t) => t,
        };
        let mut data = Vec::with_capacity(16);
        data.extend_from_slice(&ty.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&u64::from(self.sector % 24).to_le_bytes());
        let mut bufs = vec![Buf {
            at: self.at,
            len: 16,
            write: false,
            data,
        }];
        if let Kind::Out(units) = self.kind {
            bufs.push(Buf {
                at: self.at.wrapping_add(16),
                len: u16::from(units) * 64,
                write: false,
                data: Vec::new(),
            });
        }
        bufs
    }
}

#[derive(Arbitrary, Debug, Clone)]
struct Buf {
    at: u16,
    len: u16,
    write: bool,
    data: Vec<u8>,
}

/// Where a driver put a queue: entries, descriptor table, available
/// ring.
#[derive(Clone, Copy)]
struct Layout {
    size: u16,
    desc: u64,
    avail: u64,
}

/// The chain `bufs` at descriptor 0 of `q`, made available.
fn offer(ram: &mut Ram, q: Layout, bufs: &[Buf]) {
    let n = bufs.len().min(usize::from(q.size));
    for (i, b) in (0u16..).zip(bufs.iter().take(n)) {
        ram.write(u64::from(b.at), &b.data);
        let mut flags = if b.write { 2u16 } else { 0 };
        if usize::from(i) + 1 < n {
            flags |= 1;
        }
        let mut d = Vec::with_capacity(16);
        d.extend_from_slice(&u64::from(b.at).to_le_bytes());
        // Mostly sizes a request fits in.
        d.extend_from_slice(&u32::from(b.len & 0x1fff).to_le_bytes());
        d.extend_from_slice(&flags.to_le_bytes());
        d.extend_from_slice(&(i + 1).to_le_bytes());
        ram.write(q.desc + 16 * u64::from(i), &d);
    }
    let mut idx = [0u8; 2];
    if n == 0 || !GuestPhys::read(ram, q.avail + 2, &mut idx) {
        return;
    }
    let idx = u16::from_le_bytes(idx);
    ram.write(q.avail + 4 + 2 * u64::from(idx % q.size), &[0, 0]);
    ram.write(q.avail + 2, &idx.wrapping_add(1).to_le_bytes());
}

/// Virtio device `n`'s register `reg` (in 32-bit words).
fn virtio_reg(n: u8, reg: u64) -> u64 {
    virtio::MMIO_BASE + virtio::STRIDE * u64::from(n % 3) + reg
}

#[derive(Arbitrary, Debug)]
struct Now {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
}

#[derive(Arbitrary, Debug)]
enum Port {
    Pic(u8),
    Pit(u8),
    PortB,
    Keyboard,
    Rtc(bool),
    Com1(u8),
    DebugCon,
    Elcr(bool),
    Pci(u8),
    Pm(u8),
    Any(u16),
}

#[derive(Arbitrary, Debug)]
enum Address {
    Lapic(u16),
    IoApic(u8),
    Any(u64),
}

impl Address {
    fn gpa(&self) -> u64 {
        match *self {
            Address::Lapic(offset) => lapic::DEFAULT_BASE + u64::from(offset & 0xfff),
            Address::IoApic(offset) => ioapic::BASE + u64::from(offset & 0x3f),
            Address::Any(gpa) => gpa,
        }
    }
}

#[derive(Arbitrary, Debug)]
enum Msr {
    ApicBase,
    TscDeadline,
    X2Apic(u8),
    Any(u32),
}

impl Msr {
    fn number(&self) -> u32 {
        match *self {
            Msr::ApicBase => msr::APIC_BASE,
            Msr::TscDeadline => msr::TSC_DEADLINE,
            Msr::X2Apic(n) => 0x800 + u32::from(n),
            Msr::Any(n) => n,
        }
    }
}

impl Port {
    fn number(&self) -> u16 {
        match *self {
            Port::Pic(n) => (u16::from(n & 2) << 6) + 0x20 + u16::from(n & 1),
            Port::Pit(n) => 0x40 + u16::from(n % 4),
            Port::PortB => 0x61,
            Port::Keyboard => 0x64,
            Port::Rtc(data) => 0x70 + u16::from(data),
            Port::Com1(n) => 0x3f8 + u16::from(n % 8),
            Port::DebugCon => 0xe9,
            Port::Elcr(high) => 0x4d0 + u16::from(high),
            Port::Pci(n) => 0xcf8 + u16::from(n % 8),
            Port::Pm(n) => 0x600 + u16::from(n % 12),
            Port::Any(p) => p,
        }
    }
}

#[derive(Arbitrary, Debug)]
enum Op {
    In {
        port: Port,
        size: u8,
    },
    Out {
        port: Port,
        size: u8,
        value: u32,
    },
    /// TSC ticks.
    Wait(u32),
    /// About a second per unit at 1 GHz.
    WaitLong(u16),
    Back(u16),
    Update,
    Acknowledge,
    MmioRead {
        at: Address,
        size: u8,
    },
    MmioWrite {
        at: Address,
        size: u8,
        value: u64,
    },
    /// `rdmsr` if `write` is `None`, else `wrmsr`.
    Msr {
        which: Msr,
        write: Option<u64>,
    },
    Flush,
    /// Virtio device `device` (disk, console, network card), register
    /// `reg` (a 32-bit word; the configuration space from 0x40).
    VirtioRead {
        device: u8,
        reg: u8,
        size: u8,
    },
    VirtioWrite {
        device: u8,
        reg: u8,
        value: u32,
    },
    /// A driver's start-up: reset, ACKNOWLEDGE, DRIVER, features,
    /// FEATURES_OK.
    VirtioStart {
        device: u8,
        features: u64,
    },
    /// Then queue `queue`'s ring addresses (inside guest RAM), ready, and
    /// DRIVER_OK.
    VirtioQueue {
        device: u8,
        queue: u8,
        size: u16,
        desc: u16,
        avail: u16,
        used: u16,
    },
    /// QueueNotify.
    Kick {
        device: u8,
        queue: u8,
    },
    /// The driver writes guest RAM.
    Poke {
        at: u16,
        bytes: Vec<u8>,
    },
    /// The driver offers a chain of `bufs` (their contents written to
    /// RAM) in the queue it last set up there, from descriptor 0 on,
    /// after a disk request's header if there is one.
    Offer {
        device: u8,
        queue: u8,
        request: Option<Request>,
        bufs: Vec<Buf>,
    },
    /// The devices do their work.
    Service,
}

/// `in`/`out` sizes as the exit qualifications decode them.
fn size(s: u8) -> u8 {
    1 << (s % 3)
}

fn mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn line(s: &str) {
    assert!(s.len() <= 200, "a console line of {} bytes", s.len());
    assert!(s.bytes().all(|b| (0x20..0x7f).contains(&b)), "{s:?}");
}

fuzz_target!(|input: Input| {
    let clock = Clock {
        start: u64::from(input.start),
        hz: 1_000_000 + u64::from(input.hz),
    };
    let n = &input.now;
    let now = DateTime {
        year: n.year,
        month: n.month,
        day: n.day,
        hour: n.hour,
        minute: n.minute,
        second: n.second,
    };
    let mut pc = Platform::new(clock, now);
    let mut devices = Devices::new();
    let disk = CowDisk::new(&IMAGE, Box::new(vec![0u8; ARENA_BYTES]));
    let link = Script(input.frames.iter().cloned().collect());
    for device in [
        Box::new(Blk::new(disk)) as Box<dyn virtio::Device>,
        Box::new(Console::new()),
        Box::new(Net::new([2, 0, 0, 0, 0, 1], Box::new(link))),
    ] {
        assert!(devices.add(device).is_ok());
    }
    pc.attach(devices);
    let mut ram = Ram::tiled(&input.ram, RAM_BYTES);
    let mut layouts: [[Option<Layout>; 2]; 3] = [[None; 2]; 3];
    let mut tsc = clock.start;
    for op in &input.ops {
        match op {
            Op::In { port, size: s } => {
                let s = size(*s);
                let v = pc.read(port.number(), s, tsc);
                assert!(u64::from(v) <= mask(s), "{v:#x} from a {s}-byte read");
            }
            Op::Out {
                port,
                size: s,
                value,
            } => {
                if let Effect::Line(l) = pc.write(port.number(), size(*s), *value, tsc) {
                    line(&l);
                }
            }
            Op::Wait(t) => tsc += u64::from(*t),
            Op::WaitLong(t) => tsc += u64::from(*t) << 30,
            Op::Back(t) => tsc = tsc.saturating_sub(u64::from(*t)),
            Op::Update => {
                pc.update(tsc);
                if let Some(next) = pc.next_event() {
                    assert!(next > tsc, "next event at {next}, now {tsc}");
                }
            }
            Op::Acknowledge => {
                let pending = pc.interrupt_pending();
                assert_eq!(pc.acknowledge().is_some(), pending);
            }
            Op::MmioRead { at, size } => {
                assert!(pc.mmio_read(at.gpa(), *size, tsc) <= mask(*size));
            }
            Op::MmioWrite { at, size, value } => pc.mmio_write(at.gpa(), *size, *value, tsc),
            Op::Msr { which, write } => {
                let n = which.number();
                let answer = pc.msr(n, *write, tsc);
                let apic = n == msr::APIC_BASE
                    || n == msr::TSC_DEADLINE
                    || lapic::X2APIC_MSRS.contains(&n);
                assert_eq!(answer != Answer::NotMine, apic, "MSR {n:#x}: {answer:?}");
                if lapic::X2APIC_MSRS.contains(&n) {
                    assert_eq!(answer, Answer::Fault, "no x2APIC");
                }
            }
            Op::Flush => {
                if let Some(l) = pc.flush_console() {
                    line(&l);
                }
            }
            Op::VirtioRead { device, reg, size } => {
                let at = virtio_reg(*device, u64::from(*reg) * 4);
                let s = 1 << (size % 4);
                assert!(pc.mmio_read(at, s, tsc) <= mask(s));
            }
            Op::VirtioWrite { device, reg, value } => {
                let at = virtio_reg(*device, u64::from(*reg) * 4);
                pc.mmio_write(at, 4, u64::from(*value), tsc);
            }
            Op::VirtioStart { device, features } => {
                // Bits a device may offer (raw writes try the others).
                let features =
                    (features & (0x1_ffff | virtio::F_INDIRECT_DESC)) | virtio::F_VERSION_1;
                for (reg, value) in [
                    (0x70, 0),
                    (0x70, 1),
                    (0x70, 3),
                    (0x24, 0),
                    (0x20, features as u32),
                    (0x24, 1),
                    (0x20, (features >> 32) as u32),
                    (0x70, 0xb),
                ] {
                    pc.mmio_write(virtio_reg(*device, reg), 4, u64::from(value), tsc);
                }
            }
            Op::VirtioQueue {
                device,
                queue,
                size,
                desc,
                avail,
                used,
            } => {
                if let Some(l) = layouts
                    .get_mut(usize::from(*device % 3))
                    .and_then(|d| d.get_mut(usize::from(*queue % 2)))
                {
                    *l = Some(Layout {
                        size: (*size).clamp(1, virtio::QUEUE_MAX),
                        desc: u64::from(*desc),
                        avail: u64::from(*avail),
                    });
                }
                for (reg, value) in [
                    (0x30, u32::from(*queue % 2)),
                    (0x38, u32::from(*size)),
                    (0x80, u32::from(*desc)),
                    (0x84, 0),
                    (0x90, u32::from(*avail)),
                    (0x94, 0),
                    (0xa0, u32::from(*used)),
                    (0xa4, 0),
                    (0x44, 1),
                    (0x70, 0xf),
                ] {
                    pc.mmio_write(virtio_reg(*device, reg), 4, u64::from(value), tsc);
                }
            }
            Op::Kick { device, queue } => {
                let at = virtio_reg(*device, 0x50);
                pc.mmio_write(at, 4, u64::from(*queue % 2), tsc);
            }
            Op::Poke { at, bytes } => {
                for (i, b) in bytes.iter().enumerate() {
                    if let Some(byte) = ram.bytes.get_mut(usize::from(*at) + i) {
                        *byte = *b;
                    }
                }
            }
            Op::Offer {
                device,
                queue,
                request,
                bufs,
            } => {
                let layout = layouts
                    .get(usize::from(*device % 3))
                    .and_then(|d| d.get(usize::from(*queue % 2)))
                    .copied()
                    .flatten();
                if let Some(q) = layout {
                    let chain: Vec<Buf> = request.iter().flat_map(Request::bufs).collect();
                    offer(&mut ram, q, &[chain.as_slice(), bufs].concat());
                }
            }
            Op::Service => {
                pc.service(&mut ram);
                while let Some(out) = pc.take_output() {
                    match out {
                        Ok(l) => line(&l),
                        Err(e) => assert!(e.contains("; the device needs a reset"), "{e}"),
                    }
                }
            }
        }
    }
});
