// SPDX-License-Identifier: BSD-3-Clause
//! Virtio devices for the guests, on the MMIO transport (virtio 1.x,
//! section 4.2, "version 2" registers): no PCI bus needed. The guest
//! finds them in its ACPI tables ([`Devices::windows`] goes into the
//! DSDT, see [`crate::guest_acpi`]), as on QEMU's microvm.
//!
//! - [`queue`]: split virtqueues, walked in guest memory;
//! - [`blk`]: a disk ([`disk::CowDisk`]: a shared image, copied on write);
//! - [`console`]: a console port, hvc0 to Linux;
//! - [`net`]: a network card on a [`net::Link`] (a port of
//!   [`crate::switch::Switch`] in the hypervisor).
//!
//! Register accesses ([`Devices::read`], [`Devices::write`]) only change
//! transport state: a queue notification is remembered, and the work is
//! done in [`Devices::service`], which the hypervisor calls with the
//! guest's memory before every entry. Each device has a level-triggered
//! interrupt line that is high while its interrupt status is not zero.

pub mod blk;
pub mod console;
pub mod disk;
pub mod net;
pub mod pci;
pub mod queue;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;

use crate::walk::GuestPhys;
use queue::Queue;

/// Guest memory, as the devices use it.
pub trait GuestRam: GuestPhys {
    /// Copy `data` to guest-physical `gpa`; `false` if any of it is not
    /// guest RAM.
    fn write(&mut self, gpa: u64, data: &[u8]) -> bool;
}

/// Where the first device's registers are; the next ones follow every
/// [`STRIDE`] bytes. Below the I/O APIC, above any RAM a guest has.
pub const MMIO_BASE: u64 = 0xfeb0_0000;
pub const STRIDE: u64 = 0x1000;
/// The interrupt lines the devices get, in order: the I/O APIC's pins
/// past the ISA ones, which are PCI-style level inputs (see
/// [`crate::interrupts`]).
pub const IRQS: [u8; 8] = [16, 17, 18, 19, 20, 21, 22, 23];

/// "virt", little-endian.
const MAGIC: u32 = 0x7472_6976;
const VERSION: u32 = 2;
/// "JOSV": the subsystem vendor ID the devices report.
const VENDOR: u32 = 0x5653_4f4a;
/// Entries a queue can have.
pub const QUEUE_MAX: u16 = 256;

/// Feature bits every device offers: the 1.x layout, indirect tables.
pub const F_VERSION_1: u64 = 1 << 32;
pub const F_INDIRECT_DESC: u64 = 1 << 28;

/// Device status bits (section 2.1).
pub const STATUS_ACKNOWLEDGE: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;
pub const STATUS_NEEDS_RESET: u32 = 0x40;

/// Interrupt status bits.
pub const INT_USED: u32 = 1;
pub const INT_CONFIG: u32 = 2;

// Register offsets.
const R_MAGIC: u64 = 0x000;
const R_VERSION: u64 = 0x004;
const R_DEVICE_ID: u64 = 0x008;
const R_VENDOR_ID: u64 = 0x00c;
const R_DEVICE_FEATURES: u64 = 0x010;
const R_DEVICE_FEATURES_SEL: u64 = 0x014;
const R_DRIVER_FEATURES: u64 = 0x020;
const R_DRIVER_FEATURES_SEL: u64 = 0x024;
const R_QUEUE_SEL: u64 = 0x030;
const R_QUEUE_NUM_MAX: u64 = 0x034;
const R_QUEUE_NUM: u64 = 0x038;
const R_QUEUE_READY: u64 = 0x044;
const R_QUEUE_NOTIFY: u64 = 0x050;
const R_INTERRUPT_STATUS: u64 = 0x060;
const R_INTERRUPT_ACK: u64 = 0x064;
const R_STATUS: u64 = 0x070;
const R_QUEUE_DESC_LOW: u64 = 0x080;
const R_QUEUE_DESC_HIGH: u64 = 0x084;
const R_QUEUE_DRIVER_LOW: u64 = 0x090;
const R_QUEUE_DRIVER_HIGH: u64 = 0x094;
const R_QUEUE_DEVICE_LOW: u64 = 0x0a0;
const R_QUEUE_DEVICE_HIGH: u64 = 0x0a4;
const R_SHM_LEN_LOW: u64 = 0x0b0;
const R_SHM_BASE_HIGH: u64 = 0x0bc;
const R_CONFIG_GENERATION: u64 = 0x0fc;
const R_CONFIG: u64 = 0x100;

/// What a virtio device does, behind the transport.
pub trait Device: Debug + Send {
    /// Short name, for messages ("virtio-blk").
    fn name(&self) -> &'static str;
    /// The virtio device ID (1 network, 2 block, 3 console).
    fn id(&self) -> u32;
    /// Device-specific feature bits.
    fn features(&self) -> u64;
    /// How many queues it has.
    fn queues(&self) -> usize;
    /// Byte `offset` of its configuration space.
    fn config(&self, offset: u64) -> u8;
    /// Does it have work that no notification announces (frames that
    /// arrive)? Then it is serviced every time, not only when notified.
    fn polled(&self) -> bool {
        false
    }
    /// Do the work waiting in its queues. `true` if the driver should
    /// get a used-buffer interrupt.
    fn process(&mut self, queues: &mut [Queue], ram: &mut dyn GuestRam) -> Result<bool, String>;
    /// A line of output it completed (console devices).
    fn take_line(&mut self) -> Option<String> {
        None
    }
}

/// The MMIO transport around one device.
#[derive(Debug)]
pub struct Transport {
    device: Box<dyn Device>,
    queues: Vec<Queue>,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    /// A queue was notified since the last service.
    kicked: bool,
}

/// `v` with its high or low 32 bits replaced by `half`.
fn set_half(v: u64, high: bool, half: u32) -> u64 {
    if high {
        (v & 0xffff_ffff) | (u64::from(half) << 32)
    } else {
        (v & !0xffff_ffff) | u64::from(half)
    }
}

fn half(v: u64, sel: u32) -> u32 {
    match sel {
        0 => v as u32,
        1 => (v >> 32) as u32,
        _ => 0,
    }
}

impl Transport {
    pub fn new(device: Box<dyn Device>) -> Self {
        let queues = alloc::vec![Queue::default(); device.queues()];
        Transport {
            device,
            queues,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            kicked: false,
        }
    }

    fn offered(&self) -> u64 {
        self.device.features() | F_VERSION_1 | F_INDIRECT_DESC
    }

    fn reset(&mut self) {
        for q in &mut self.queues {
            *q = Queue::default();
        }
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.kicked = false;
    }

    fn selected(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    /// A load of `size` bytes from register `offset`.
    pub fn read(&mut self, offset: u64, size: u8) -> u32 {
        if offset >= R_CONFIG {
            let mut v = 0;
            for i in 0..u64::from(size.min(4)) {
                v |= u32::from(self.device.config(offset - R_CONFIG + i)) << (8 * i);
            }
            return v;
        }
        if size != 4 {
            return 0;
        }
        match offset {
            R_MAGIC => MAGIC,
            R_VERSION => VERSION,
            R_DEVICE_ID => self.device.id(),
            R_VENDOR_ID => VENDOR,
            R_DEVICE_FEATURES => half(self.offered(), self.device_features_sel),
            R_QUEUE_NUM_MAX => self.selected().map_or(0, |_| u32::from(QUEUE_MAX)),
            R_QUEUE_READY => self.selected().map_or(0, |q| u32::from(q.ready)),
            R_INTERRUPT_STATUS => self.interrupt_status,
            R_STATUS => self.status,
            // No shared-memory regions: their length reads all ones.
            R_SHM_LEN_LOW..=R_SHM_BASE_HIGH => u32::MAX,
            // One generation: the configurations never change.
            R_CONFIG_GENERATION => 0,
            _ => 0,
        }
    }

    /// A store of `size` bytes of `value` to register `offset`.
    pub fn write(&mut self, offset: u64, size: u8, value: u32) {
        // The configuration spaces are read-only; registers are 32-bit.
        if offset >= R_CONFIG || size != 4 {
            return;
        }
        match offset {
            R_DEVICE_FEATURES_SEL => self.device_features_sel = value,
            R_DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            R_DRIVER_FEATURES if self.driver_features_sel < 2 => {
                self.driver_features =
                    set_half(self.driver_features, self.driver_features_sel == 1, value);
            }
            R_QUEUE_SEL => self.queue_sel = value,
            R_QUEUE_NOTIFY => self.kicked = true,
            R_INTERRUPT_ACK => self.interrupt_status &= !value,
            R_STATUS if value == 0 => self.reset(),
            R_STATUS => self.set_status(value),
            _ => self.write_queue(offset, value),
        }
    }

    fn set_status(&mut self, mut value: u32) {
        let features = self.driver_features;
        let acceptable = features & !self.offered() == 0 && features & F_VERSION_1 != 0;
        if value & STATUS_FEATURES_OK != 0 && !acceptable {
            value &= !STATUS_FEATURES_OK;
        }
        self.status = value;
    }

    fn write_queue(&mut self, offset: u64, value: u32) {
        let Some(q) = self.selected() else {
            return;
        };
        match offset {
            R_QUEUE_NUM => q.size = value.min(u32::from(QUEUE_MAX)) as u16,
            R_QUEUE_READY => q.enable(value & 1 != 0),
            R_QUEUE_DESC_LOW | R_QUEUE_DESC_HIGH => {
                q.desc = set_half(q.desc, offset == R_QUEUE_DESC_HIGH, value);
            }
            R_QUEUE_DRIVER_LOW | R_QUEUE_DRIVER_HIGH => {
                q.driver = set_half(q.driver, offset == R_QUEUE_DRIVER_HIGH, value);
            }
            R_QUEUE_DEVICE_LOW | R_QUEUE_DEVICE_HIGH => {
                q.device = set_half(q.device, offset == R_QUEUE_DEVICE_HIGH, value);
            }
            _ => {}
        }
    }

    /// Do the device's work, if the driver is running it and there is
    /// any. An error is the driver's (a malformed ring): the device
    /// stops until it is reset, and the error is returned for the log.
    pub fn service(&mut self, ram: &mut dyn GuestRam) -> Result<(), String> {
        let running = self.status & (STATUS_DRIVER_OK | STATUS_NEEDS_RESET) == STATUS_DRIVER_OK;
        let kicked = core::mem::take(&mut self.kicked);
        if !running || !(kicked || self.device.polled()) {
            return Ok(());
        }
        match self.device.process(&mut self.queues, ram) {
            Ok(notify) => {
                if notify {
                    self.interrupt_status |= INT_USED;
                }
                Ok(())
            }
            Err(e) => {
                self.status |= STATUS_NEEDS_RESET;
                self.interrupt_status |= INT_CONFIG;
                Err(alloc::format!(
                    "{}: {e}; the device needs a reset",
                    self.device.name()
                ))
            }
        }
    }

    /// The interrupt line: high while an interrupt is unacknowledged.
    pub fn irq(&self) -> bool {
        self.interrupt_status != 0
    }
}

/// One device on the bus.
#[derive(Debug)]
struct Slot {
    base: u64,
    irq: u8,
    transport: Transport,
}

/// The guest's virtio devices, at [`MMIO_BASE`] onwards.
#[derive(Debug, Default)]
pub struct Devices {
    slots: Vec<Slot>,
    /// Device lines and errors, oldest first.
    notes: VecDeque<String>,
}

impl Devices {
    pub fn new() -> Self {
        Self::default()
    }

    /// Put `device` in the next slot, on the next interrupt line.
    pub fn add(&mut self, device: Box<dyn Device>) -> Result<(), String> {
        let n = self.slots.len();
        let irq = *IRQS
            .get(n)
            .ok_or_else(|| alloc::format!("no interrupt line left for {}", device.name()))?;
        self.slots.push(Slot {
            base: MMIO_BASE + STRIDE * n as u64,
            irq,
            transport: Transport::new(device),
        });
        Ok(())
    }

    fn at(&mut self, gpa: u64) -> Option<(&mut Transport, u64)> {
        let s = self
            .slots
            .iter_mut()
            .find(|s| (s.base..s.base + STRIDE).contains(&gpa))?;
        Some((&mut s.transport, gpa - s.base))
    }

    /// A load from device memory at `gpa`, if a device is there.
    pub fn read(&mut self, gpa: u64, size: u8) -> Option<u64> {
        let (t, offset) = self.at(gpa)?;
        Some(u64::from(t.read(offset, size)))
    }

    /// A store to device memory at `gpa`; `false` if no device is there.
    pub fn write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        match self.at(gpa) {
            Some((t, offset)) => {
                t.write(offset, size, value as u32);
                true
            }
            None => false,
        }
    }

    /// Let every device do its work in guest memory `ram`.
    pub fn service(&mut self, ram: &mut dyn GuestRam) {
        for s in &mut self.slots {
            if let Err(e) = s.transport.service(ram) {
                self.notes.push_back(e);
            }
        }
    }

    /// The interrupt lines and their levels.
    pub fn irqs(&self) -> impl Iterator<Item = (u8, bool)> + '_ {
        self.slots.iter().map(|s| (s.irq, s.transport.irq()))
    }

    /// A line a console device completed.
    pub fn take_line(&mut self) -> Option<String> {
        self.slots
            .iter_mut()
            .find_map(|s| s.transport.device.take_line())
    }

    /// A device error, for the hypervisor's log.
    pub fn take_note(&mut self) -> Option<String> {
        self.notes.pop_front()
    }

    /// Does any device need servicing without notifications?
    pub fn polled(&self) -> bool {
        self.slots.iter().any(|s| s.transport.device.polled())
    }

    /// Where the devices are, for the guest's ACPI tables: the base of
    /// each one's register window ([`STRIDE`] bytes) and its interrupt
    /// line.
    pub fn windows(&self) -> Vec<(u64, u8)> {
        self.slots.iter().map(|s| (s.base, s.irq)).collect()
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A guest's memory and a driver's side of a queue, for the tests.
    use super::queue::{Queue, DESC_F_NEXT};
    use super::GuestRam;
    use crate::walk::GuestPhys;
    use alloc::vec::Vec;

    pub struct Ram(pub Vec<u8>);

    impl Ram {
        pub fn new(size: usize) -> Self {
            Ram(alloc::vec![0; size])
        }

        pub fn put(&mut self, gpa: u64, data: &[u8]) {
            assert!(self.write(gpa, data));
        }

        pub fn get(&self, gpa: u64, len: usize) -> Vec<u8> {
            let mut v = alloc::vec![0; len];
            assert!(self.read(gpa, &mut v));
            v
        }
    }

    impl GuestPhys for Ram {
        fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
            let start = gpa as usize;
            match start
                .checked_add(buf.len())
                .and_then(|end| self.0.get(start..end))
            {
                Some(src) => {
                    buf.copy_from_slice(src);
                    true
                }
                None => false,
            }
        }
    }

    impl GuestRam for Ram {
        fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
            let start = gpa as usize;
            match start
                .checked_add(data.len())
                .and_then(|end| self.0.get_mut(start..end))
            {
                Some(dst) => {
                    dst.copy_from_slice(data);
                    true
                }
                None => false,
            }
        }
    }

    /// The driver of one queue: descriptor table, available and used
    /// rings at fixed places.
    pub struct Driver {
        pub desc: u64,
        pub avail: u64,
        pub used: u64,
        pub size: u16,
        avail_idx: u16,
    }

    impl Driver {
        /// Table at 0x1000, available ring at 0x2000, used at 0x3000.
        pub fn new(size: u16) -> Self {
            Driver {
                desc: 0x1000,
                avail: 0x2000,
                used: 0x3000,
                size,
                avail_idx: 0,
            }
        }

        /// A descriptor table alone (for indirect tables).
        pub fn at(desc: u64, size: u16) -> Self {
            Driver {
                desc,
                ..Driver::new(size)
            }
        }

        /// The queue as the device sees it once the driver set it up.
        pub fn queue(&self) -> Queue {
            let mut q = Queue::default();
            q.size = self.size;
            q.desc = self.desc;
            q.driver = self.avail;
            q.device = self.used;
            q.enable(true);
            q
        }

        pub fn desc(&mut self, ram: &mut Ram, i: u16, addr: u64, len: u32, flags: u16, next: u16) {
            let mut d = Vec::new();
            d.extend_from_slice(&addr.to_le_bytes());
            d.extend_from_slice(&len.to_le_bytes());
            d.extend_from_slice(&flags.to_le_bytes());
            d.extend_from_slice(&next.to_le_bytes());
            ram.put(self.desc + 16 * u64::from(i), &d);
        }

        /// Build a chain of `bufs` (address, length, writable) from
        /// descriptor `first` on, and offer it.
        pub fn chain(&mut self, ram: &mut Ram, first: u16, bufs: &[(u64, u32, bool)]) {
            for (i, (addr, len, write)) in bufs.iter().enumerate() {
                let index = first + i as u16;
                let last = i + 1 == bufs.len();
                let flags = if *write {
                    super::queue::DESC_F_WRITE
                } else {
                    0
                } | if last { 0 } else { DESC_F_NEXT };
                self.desc(ram, index, *addr, *len, flags, index + 1);
            }
            self.offer(ram, first);
        }

        pub fn offer(&mut self, ram: &mut Ram, head: u16) {
            let slot = u64::from(self.avail_idx % self.size.max(1));
            ram.put(self.avail + 4 + 2 * slot, &head.to_le_bytes());
            self.avail_idx = self.avail_idx.wrapping_add(1);
            ram.put(self.avail + 2, &self.avail_idx.to_le_bytes());
        }

        /// The used ring's entries so far (up to the ring's size).
        pub fn used(&self, ram: &Ram) -> Vec<(u32, u32)> {
            let idx =
                u16::from_le_bytes([ram.get(self.used + 2, 1)[0], ram.get(self.used + 3, 1)[0]]);
            (0..idx.min(self.size))
                .map(|i| {
                    let e = ram.get(self.used + 4 + 8 * u64::from(i), 8);
                    (
                        u32::from_le_bytes([e[0], e[1], e[2], e[3]]),
                        u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
                    )
                })
                .collect()
        }

        /// Program queue `n` of `t` through its registers.
        pub fn setup(&self, t: &mut super::Transport, n: u32) {
            t.write(super::R_QUEUE_SEL, 4, n);
            t.write(super::R_QUEUE_NUM, 4, u32::from(self.size));
            t.write(super::R_QUEUE_DESC_LOW, 4, self.desc as u32);
            t.write(super::R_QUEUE_DESC_HIGH, 4, 0);
            t.write(super::R_QUEUE_DRIVER_LOW, 4, self.avail as u32);
            t.write(super::R_QUEUE_DRIVER_HIGH, 4, 0);
            t.write(super::R_QUEUE_DEVICE_LOW, 4, self.used as u32);
            t.write(super::R_QUEUE_DEVICE_HIGH, 4, 0);
            t.write(super::R_QUEUE_READY, 4, 1);
        }
    }

    /// Take `t` through the driver's start-up with `features`.
    pub fn start(t: &mut super::Transport, features: u64) {
        t.write(super::R_STATUS, 4, super::STATUS_ACKNOWLEDGE);
        t.write(
            super::R_STATUS,
            4,
            super::STATUS_ACKNOWLEDGE | super::STATUS_DRIVER,
        );
        t.write(super::R_DRIVER_FEATURES_SEL, 4, 0);
        t.write(super::R_DRIVER_FEATURES, 4, features as u32);
        t.write(super::R_DRIVER_FEATURES_SEL, 4, 1);
        t.write(super::R_DRIVER_FEATURES, 4, (features >> 32) as u32);
        t.write(super::R_STATUS, 4, 0xb);
    }

    /// Driver OK.
    pub fn go(t: &mut super::Transport) {
        t.write(super::R_STATUS, 4, 0xf);
    }

    /// Notify queue `n`.
    pub fn kick(t: &mut super::Transport, n: u32) {
        t.write(super::R_QUEUE_NOTIFY, 4, n);
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{go, kick, start, Driver, Ram};
    use super::*;

    /// Two queues; process copies queue 0's readable bytes to the
    /// writable ones, or fails if told to.
    #[derive(Debug, Default)]
    struct Echo {
        fail: bool,
        polled: bool,
    }

    impl Device for Echo {
        fn name(&self) -> &'static str {
            "virtio-echo"
        }
        fn id(&self) -> u32 {
            42
        }
        fn features(&self) -> u64 {
            1 << 5
        }
        fn queues(&self) -> usize {
            2
        }
        fn config(&self, offset: u64) -> u8 {
            offset as u8 + 0x10
        }
        fn polled(&self) -> bool {
            self.polled
        }
        fn process(
            &mut self,
            queues: &mut [Queue],
            ram: &mut dyn GuestRam,
        ) -> Result<bool, String> {
            if self.fail {
                return Err(String::from("broken"));
            }
            queues[0].serve(ram, |c, ram| {
                let mut b = alloc::vec![0; c.readable() as usize];
                assert!(c.read(ram, 0, &mut b));
                assert!(c.write(ram, 0, &b));
                Ok(b.len() as u32)
            })
        }
    }

    #[test]
    fn identity_and_features() {
        let mut t = Transport::new(Box::new(Echo::default()));
        assert_eq!(t.read(R_MAGIC, 4), 0x7472_6976);
        assert_eq!(t.read(R_VERSION, 4), 2);
        assert_eq!(t.read(R_DEVICE_ID, 4), 42);
        assert_eq!(t.read(R_VENDOR_ID, 4), VENDOR);
        assert_eq!(t.read(R_MAGIC, 2), 0);
        assert_eq!(t.read(R_DEVICE_FEATURES, 4), (1 << 28) | (1 << 5));
        t.write(R_DEVICE_FEATURES_SEL, 4, 1);
        assert_eq!(t.read(R_DEVICE_FEATURES, 4), 1);
        t.write(R_DEVICE_FEATURES_SEL, 4, 2);
        assert_eq!(t.read(R_DEVICE_FEATURES, 4), 0);
        assert_eq!(t.read(R_SHM_LEN_LOW, 4), u32::MAX);
        assert_eq!(t.read(R_CONFIG_GENERATION, 4), 0);
        assert_eq!(t.read(R_CONFIG + 2, 2), 0x1312);
        assert_eq!(t.read(R_CONFIG, 8), 0x1312_1110);
        // Config is read-only, registers 32-bit.
        t.write(R_CONFIG, 1, 0);
        t.write(R_STATUS, 1, 1);
        assert_eq!(t.read(R_STATUS, 4), 0);
    }

    #[test]
    fn feature_negotiation() {
        let mut t = Transport::new(Box::new(Echo::default()));
        // Without VERSION_1 the features are refused.
        start(&mut t, 1 << 5);
        assert_eq!(t.read(R_STATUS, 4), 3);
        // Nor are features never offered taken.
        start(&mut t, F_VERSION_1 | (1 << 6));
        assert_eq!(t.read(R_STATUS, 4), 3);
        // A selector past the second word writes nothing.
        t.write(R_DRIVER_FEATURES_SEL, 4, 2);
        t.write(R_DRIVER_FEATURES, 4, u32::MAX);
        start(&mut t, F_VERSION_1 | F_INDIRECT_DESC | (1 << 5));
        assert_eq!(t.read(R_STATUS, 4), 0xb);
        t.write(R_STATUS, 4, 0);
        assert_eq!(t.read(R_STATUS, 4), 0);
    }

    #[test]
    fn queues_and_interrupts() {
        let mut ram = Ram::new(0x10000);
        let mut t = Transport::new(Box::new(Echo::default()));
        start(&mut t, F_VERSION_1);
        let mut d = Driver::new(8);
        t.write(R_QUEUE_SEL, 4, 0);
        assert_eq!(t.read(R_QUEUE_NUM_MAX, 4), 256);
        assert_eq!(t.read(R_QUEUE_READY, 4), 0);
        d.setup(&mut t, 0);
        assert_eq!(t.read(R_QUEUE_READY, 4), 1);
        // An absent queue: nothing to set, nothing to read.
        t.write(R_QUEUE_SEL, 4, 2);
        assert_eq!(t.read(R_QUEUE_NUM_MAX, 4), 0);
        assert_eq!(t.read(R_QUEUE_READY, 4), 0);
        t.write(R_QUEUE_NUM, 4, 8);
        // An unknown register.
        t.write(0x0c0, 4, 8);
        assert_eq!(t.read(0x0c0, 4), 0);
        ram.put(0x8000, b"ping");
        d.chain(&mut ram, 0, &[(0x8000, 4, false), (0x9000, 4, true)]);
        // Not running yet: a notification waits.
        kick(&mut t, 0);
        assert_eq!(t.service(&mut ram), Ok(()));
        assert!(d.used(&ram).is_empty());
        go(&mut t);
        assert_eq!(t.service(&mut ram), Ok(()));
        assert!(d.used(&ram).is_empty());
        kick(&mut t, 0);
        assert_eq!(t.service(&mut ram), Ok(()));
        assert_eq!(d.used(&ram), [(0, 4)]);
        assert_eq!(ram.get(0x9000, 4), b"ping");
        assert!(t.irq());
        assert_eq!(t.read(R_INTERRUPT_STATUS, 4), INT_USED);
        t.write(R_INTERRUPT_ACK, 4, INT_USED);
        assert!(!t.irq());
        // Nothing new: no interrupt.
        kick(&mut t, 0);
        assert_eq!(t.service(&mut ram), Ok(()));
        assert!(!t.irq());
        // Re-programming the queue's addresses (high halves too).
        t.write(R_QUEUE_SEL, 4, 0);
        t.write(R_QUEUE_DESC_HIGH, 4, 1);
        t.write(R_QUEUE_DRIVER_HIGH, 4, 1);
        t.write(R_QUEUE_DEVICE_HIGH, 4, 1);
        assert_eq!(t.queues[0].desc, (1 << 32) | 0x1000);
        assert_eq!(t.queues[0].driver, (1 << 32) | 0x2000);
        assert_eq!(t.queues[0].device, (1 << 32) | 0x3000);
        t.write(R_QUEUE_NUM, 4, 1000);
        assert_eq!(t.queues[0].size, 256);
    }

    #[test]
    fn a_broken_driver_needs_a_reset() {
        let mut ram = Ram::new(0x10000);
        let mut t = Transport::new(Box::new(Echo {
            fail: true,
            polled: true,
        }));
        start(&mut t, F_VERSION_1);
        go(&mut t);
        assert_eq!(
            t.service(&mut ram),
            Err(String::from(
                "virtio-echo: broken; the device needs a reset"
            ))
        );
        assert_eq!(t.read(R_STATUS, 4), 0x4f);
        assert_eq!(t.read(R_INTERRUPT_STATUS, 4), INT_CONFIG);
        // Stopped until the reset.
        assert_eq!(t.service(&mut ram), Ok(()));
        t.write(R_STATUS, 4, 0);
        assert!(!t.irq());
    }

    #[test]
    fn the_bus() {
        let mut ram = Ram::new(0x10000);
        let mut bus = Devices::new();
        assert_eq!(bus.windows(), []);
        assert!(!bus.polled());
        bus.add(Box::new(Echo::default())).unwrap();
        bus.add(Box::new(Echo {
            polled: true,
            fail: true,
        }))
        .unwrap();
        bus.add(Box::new(Echo::default())).unwrap();
        bus.add(Box::new(Echo::default())).unwrap();
        assert!(bus.polled());
        assert_eq!(
            bus.windows(),
            [
                (0xfeb0_0000, 16),
                (0xfeb0_1000, 17),
                (0xfeb0_2000, 18),
                (0xfeb0_3000, 19)
            ]
        );
        assert_eq!(bus.read(0xfeb0_1000, 4), Some(u64::from(MAGIC)));
        assert_eq!(bus.read(0xfeb0_3008, 4), Some(42));
        assert_eq!(bus.read(0xfeb0_4000, 4), None);
        assert_eq!(bus.read(0xfeaf_ffff, 1), None);
        assert!(!bus.write(0xfeb0_4000, 4, 0));
        // The second device starts, fails, and says so.
        let base = 0xfeb0_1000;
        for status in [1, 3, 0xf] {
            assert!(bus.write(base + R_STATUS, 4, status));
        }
        bus.service(&mut ram);
        assert_eq!(
            bus.take_note(),
            Some(String::from(
                "virtio-echo: broken; the device needs a reset"
            ))
        );
        assert_eq!(bus.take_note(), None);
        let lines: Vec<(u8, bool)> = bus.irqs().collect();
        assert_eq!(lines, [(16, false), (17, true), (18, false), (19, false)]);
        // No console among them.
        assert_eq!(bus.take_line(), None);
        // Eight lines, eight devices.
        for _ in 4..8 {
            bus.add(Box::new(Echo::default())).unwrap();
        }
        assert_eq!(
            bus.add(Box::new(Echo::default())),
            Err(String::from("no interrupt line left for virtio-echo"))
        );
        assert_eq!(bus.windows().last(), Some(&(0xfeb0_7000, 23)));
    }

    #[test]
    fn halves() {
        assert_eq!(set_half(0x1111_2222_3333_4444, true, 5), 0x5_3333_4444);
        assert_eq!(
            set_half(0x1111_2222_3333_4444, false, 5),
            0x1111_2222_0000_0005
        );
        assert_eq!(half(0x1_0000_0002, 0), 2);
        assert_eq!(half(0x1_0000_0002, 1), 1);
        assert_eq!(half(0x1_0000_0002, 7), 0);
    }
}
