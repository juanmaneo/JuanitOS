// SPDX-License-Identifier: BSD-3-Clause
//! PCI configuration mechanism #1 and the standard type-0 header.
//!
//! [`Bus`] decodes ports 0xCF8 and 0xCFC-0xCFF, including sub-dword
//! accesses, and routes enabled memory and I/O BARs to its functions.
//! [`Header`] implements the standard registers and BAR sizing; functions
//! add their own capabilities and BAR contents through [`Function`].
//! MSI messages are decoded into APIC messages, but [`InterruptRouter`]
//! leaves delivery to every matching virtual CPU to the platform.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;

use crate::lapic::{Delivery, Destination, Message};

/// The configuration address port.
pub const ADDRESS_PORT: u16 = 0xcf8;
/// The first configuration data port.
pub const DATA_PORT: u16 = 0xcfc;
/// Command register: I/O space decoding.
pub const COMMAND_IO: u16 = 1 << 0;
/// Command register: memory space decoding.
pub const COMMAND_MEMORY: u16 = 1 << 1;
/// Command register: bus-master DMA.
pub const COMMAND_MASTER: u16 = 1 << 2;
/// Command register: disable INTx assertion.
pub const COMMAND_INTERRUPT_DISABLE: u16 = 1 << 10;
/// Status register: the capabilities list is present.
pub const STATUS_CAPABILITIES: u16 = 1 << 4;
/// Status register: an INTx interrupt is pending.
pub const STATUS_INTERRUPT: u16 = 1 << 3;

const ADDRESS_WRITABLE: u32 = 0x80ff_fffc;
const HEADER_BARS: usize = 6;
const CAPABILITY_FIRST: u8 = 0x40;
const CAPABILITY_MAX: u8 = 48;

/// A bus/device/function address on a PCI segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Address {
    /// Bus number.
    pub bus: u8,
    /// Device number, from 0 to 31.
    pub device: u8,
    /// Function number, from 0 to 7.
    pub function: u8,
}

impl Address {
    /// An address, if the device and function fit their PCI fields.
    pub const fn new(bus: u8, device: u8, function: u8) -> Option<Self> {
        if device < 32 && function < 8 {
            Some(Address {
                bus,
                device,
                function,
            })
        } else {
            None
        }
    }

    /// The addressed function in a mechanism-#1 address register value.
    /// `None` means that configuration accesses are disabled.
    pub const fn from_config(value: u32) -> Option<Self> {
        if value & 0x8000_0000 == 0 {
            None
        } else {
            Some(Address {
                bus: (value >> 16) as u8,
                device: ((value >> 11) & 0x1f) as u8,
                function: ((value >> 8) & 7) as u8,
            })
        }
    }

    /// The mechanism-#1 address register value for `register`.
    pub const fn config(self, register: u8) -> u32 {
        0x8000_0000
            | ((self.bus as u32) << 16)
            | ((self.device as u32) << 11)
            | ((self.function as u32) << 8)
            | (register as u32 & 0xfc)
    }
}

/// The fixed identity in a type-0 configuration header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// PCI vendor ID.
    pub vendor: u16,
    /// PCI device ID.
    pub device: u16,
    /// Base class code.
    pub class: u8,
    /// Subclass code.
    pub subclass: u8,
    /// Programming interface.
    pub prog_if: u8,
    /// Device revision.
    pub revision: u8,
    /// Subsystem vendor ID.
    pub subsystem_vendor: u16,
    /// Subsystem device ID.
    pub subsystem_device: u16,
    /// INTx pin (1-4), or zero for none.
    pub interrupt_pin: u8,
}

/// The kind and width of a BAR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// No function is behind this register.
    Unused,
    /// A 32-bit I/O-port BAR.
    Io,
    /// A 32-bit memory BAR.
    Memory32,
    /// The low register of a 64-bit memory BAR.
    Memory64,
    /// The high register of a 64-bit memory BAR.
    Memory64Upper,
}

/// One standard BAR register and its sizing information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    kind: BarKind,
    size: u64,
    value: u32,
    flags: u8,
}

impl Bar {
    /// An unused BAR register.
    pub const fn unused() -> Self {
        Bar {
            kind: BarKind::Unused,
            size: 0,
            value: 0,
            flags: 0,
        }
    }

    /// An I/O BAR of `size` bytes, if its size is a valid power of two.
    pub fn io(size: u32) -> Option<Self> {
        Self::new(BarKind::Io, u64::from(size), 16, 1)
    }

    /// A non-prefetchable 4 KiB 32-bit memory BAR.
    pub const fn memory32_4k() -> Self {
        Bar {
            kind: BarKind::Memory32,
            size: 0x1000,
            value: 0,
            flags: 0,
        }
    }

    /// A 32-bit memory BAR of `size` bytes.
    pub fn memory32(size: u32, prefetchable: bool) -> Option<Self> {
        Self::new(
            BarKind::Memory32,
            u64::from(size),
            16,
            if prefetchable { 8 } else { 0 },
        )
    }

    /// The low and high registers of a 64-bit memory BAR of `size` bytes.
    pub fn memory64(size: u64, prefetchable: bool) -> Option<(Self, Self)> {
        let low = Self::new(
            BarKind::Memory64,
            size,
            16,
            4 | if prefetchable { 8 } else { 0 },
        )?;
        let high = Bar {
            kind: BarKind::Memory64Upper,
            ..low
        };
        Some((low, high))
    }

    fn new(kind: BarKind, size: u64, minimum: u64, flags: u8) -> Option<Self> {
        (size >= minimum && size.is_power_of_two()).then_some(Bar {
            kind,
            size,
            value: 0,
            flags,
        })
    }

    /// The register's kind.
    pub const fn kind(&self) -> BarKind {
        self.kind
    }

    /// The number of bytes decoded by this BAR.
    pub const fn size(&self) -> u64 {
        self.size
    }

    fn mask(&self) -> u32 {
        let mask = !self.size.wrapping_sub(1);
        match self.kind {
            BarKind::Unused => 0,
            BarKind::Io => mask as u32 & 0xffff_fffc,
            BarKind::Memory32 | BarKind::Memory64 => mask as u32 & 0xffff_fff0,
            BarKind::Memory64Upper => (mask >> 32) as u32,
        }
    }

    fn read(&self) -> u32 {
        match self.kind {
            BarKind::Memory64Upper => self.value,
            _ => self.value | u32::from(self.flags),
        }
    }

    fn write_byte(&mut self, byte: u8, value: u8) {
        let shift = u32::from(byte) * 8;
        let mask = self.mask() & (0xff << shift);
        self.value = (self.value & !mask) | (u32::from(value) << shift) & mask;
    }
}

/// An enabled BAR's guest-physical mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    /// The BAR register number.
    pub bar: u8,
    /// Its current base address.
    pub address: u64,
    /// Its size in bytes.
    pub size: u64,
    /// Whether it decodes I/O ports or memory.
    pub kind: BarKind,
}

/// The standard registers of a PCI type-0 configuration header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    identity: Identity,
    command: u16,
    status: u16,
    bars: [Bar; HEADER_BARS],
    cache_line: u8,
    latency: u8,
    header_type: u8,
    capability_pointer: u8,
    interrupt_line: u8,
}

impl Header {
    /// A header with decoding disabled and all BARs unassigned.
    pub fn new(identity: Identity) -> Self {
        Header {
            identity,
            command: 0,
            status: 0,
            bars: [Bar::unused(); HEADER_BARS],
            cache_line: 0,
            latency: 0,
            header_type: 0,
            capability_pointer: 0,
            interrupt_line: 0xff,
        }
    }

    /// A header with `bar` installed in BAR0 and the other BARs unassigned.
    pub fn new_with_bar0(identity: Identity, bar: Bar) -> Self {
        Header {
            identity,
            command: 0,
            status: 0,
            bars: [
                bar,
                Bar::unused(),
                Bar::unused(),
                Bar::unused(),
                Bar::unused(),
                Bar::unused(),
            ],
            cache_line: 0,
            latency: 0,
            header_type: 0,
            capability_pointer: 0,
            interrupt_line: 0xff,
        }
    }

    /// The fixed identity.
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The current command register.
    pub const fn command(&self) -> u16 {
        self.command
    }

    /// Set the standard status register's interrupt-pending bit.
    pub fn set_interrupt_pending(&mut self, pending: bool) {
        if pending {
            self.status |= STATUS_INTERRUPT;
        } else {
            self.status &= !STATUS_INTERRUPT;
        }
    }

    /// Set the capabilities-list pointer.
    pub fn set_capability_pointer(&mut self, pointer: u8) {
        self.capability_pointer = pointer;
        if valid_capability(pointer) {
            self.status |= STATUS_CAPABILITIES;
        } else {
            self.status &= !STATUS_CAPABILITIES;
        }
    }

    /// Mark a multi-function device's header type.
    pub fn set_multi_function(&mut self, multi: bool) {
        self.header_type = if multi { 0x80 } else { 0 };
    }

    /// Install a BAR register. A 64-bit BAR needs its low and high registers
    /// installed at consecutive indices.
    pub fn set_bar(&mut self, index: u8, bar: Bar) -> Result<(), String> {
        let slot = self
            .bars
            .get_mut(usize::from(index))
            .ok_or_else(|| String::from("PCI BAR index is outside the header"))?;
        *slot = bar;
        Ok(())
    }

    /// A BAR's mapping when its command-register decode bit is enabled.
    pub fn mapping(&self, index: u8, command: u16) -> Option<Mapping> {
        let bar = self.bars.get(usize::from(index))?;
        let kind = match bar.kind {
            BarKind::Unused | BarKind::Memory64Upper => return None,
            BarKind::Io if command & COMMAND_IO == 0 => return None,
            BarKind::Memory32 | BarKind::Memory64 if command & COMMAND_MEMORY == 0 => return None,
            kind => kind,
        };
        let address = if bar.kind == BarKind::Memory64 {
            let high = self.bars.get(usize::from(index) + 1)?;
            (u64::from(high.value) << 32) | u64::from(bar.value)
        } else {
            u64::from(bar.value)
        };
        Some(Mapping {
            bar: index,
            address,
            size: bar.size,
            kind,
        })
    }

    /// Read a standard register byte. `None` is a function-specific
    /// capability or reserved area beyond the standard header.
    pub fn read_standard(&self, offset: u8) -> Option<u8> {
        let word = |value: u16| value.to_le_bytes().get(usize::from(offset & 1)).copied();
        match offset {
            0x00 | 0x01 => word(self.identity.vendor),
            0x02 | 0x03 => word(self.identity.device),
            0x04 | 0x05 => word(self.command),
            0x06 | 0x07 => word(self.status),
            0x08 => Some(self.identity.revision),
            0x09 => Some(self.identity.prog_if),
            0x0a => Some(self.identity.subclass),
            0x0b => Some(self.identity.class),
            0x0c => Some(self.cache_line),
            0x0d => Some(self.latency),
            0x0e => Some(self.header_type),
            0x0f => Some(0),
            0x10..=0x27 => {
                let index = (offset - 0x10) / 4;
                self.bars.get(usize::from(index)).map(|bar| {
                    bar.read()
                        .to_le_bytes()
                        .get(usize::from(offset & 3))
                        .copied()
                        .unwrap_or(0)
                })
            }
            0x28..=0x2b => Some(0),
            0x2c | 0x2d => word(self.identity.subsystem_vendor),
            0x2e | 0x2f => word(self.identity.subsystem_device),
            0x30..=0x33 => Some(0),
            0x34 => Some(self.capability_pointer),
            0x35..=0x3b => Some(0),
            0x3c => Some(self.interrupt_line),
            0x3d => Some(self.identity.interrupt_pin),
            0x3e | 0x3f => Some(0),
            _ => None,
        }
    }

    /// Write a standard register byte, returning whether `offset` belongs
    /// to the standard header. Read-only registers accept and ignore writes.
    pub fn write_standard(&mut self, offset: u8, value: u8) -> bool {
        match offset {
            0x04 => self.command = (self.command & 0xff00) | u16::from(value & 0x47),
            0x05 => {
                self.command = (self.command & 0x00ff) | (u16::from(value & 0x07) << 8);
            }
            0x07 => self.status &= !(u16::from(value & 0xf9) << 8),
            0x0c => self.cache_line = value,
            0x0d => self.latency = value,
            0x10..=0x27 => {
                let index = (offset - 0x10) / 4;
                write_bar_byte(&mut self.bars, index, offset & 3, value);
            }
            0x3c => self.interrupt_line = value,
            0x00..=0x03
            | 0x06
            | 0x08..=0x0b
            | 0x0e..=0x0f
            | 0x28..=0x2b
            | 0x2c..=0x3b
            | 0x3d..=0x3f => {}
            _ => return false,
        }
        true
    }
}

fn write_bar_byte(bars: &mut [Bar; HEADER_BARS], index: u8, byte: u8, value: u8) {
    if let Some(bar) = bars.get_mut(usize::from(index)) {
        bar.write_byte(byte, value);
    }
}

/// Byte access to a function's configuration space.
pub trait ConfigSpace {
    /// Read one configuration byte.
    fn read_byte(&self, offset: u8) -> u8;
    /// Write one configuration byte.
    fn write_byte(&mut self, offset: u8, value: u8);
}

impl ConfigSpace for Header {
    fn read_byte(&self, offset: u8) -> u8 {
        self.read_standard(offset).unwrap_or(0xff)
    }

    fn write_byte(&mut self, offset: u8, value: u8) {
        let _ = self.write_standard(offset, value);
    }
}

/// A function attached to a [`Bus`].
pub trait Function: ConfigSpace + Debug + Send {
    /// Its standard header.
    fn header(&self) -> &Header;
    /// Its mutable standard header.
    fn header_mut(&mut self) -> &mut Header;
    /// Read an enabled memory BAR at `offset`.
    fn read_bar(&mut self, bar: u8, offset: u64, size: u8) -> u64;
    /// Write an enabled memory BAR at `offset`.
    fn write_bar(&mut self, bar: u8, offset: u64, size: u8, value: u64);
    /// Read an enabled I/O BAR at `offset`.
    fn read_io(&mut self, bar: u8, offset: u64, size: u8) -> u32;
    /// Write an enabled I/O BAR at `offset`.
    fn write_io(&mut self, bar: u8, offset: u64, size: u8, value: u32);
}

/// One entry in a configuration-space capabilities list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capability {
    /// The capability's byte offset.
    pub offset: u8,
    /// Its capability ID.
    pub id: u8,
    /// The raw next-pointer byte.
    pub next: u8,
}

/// An iterator that follows and validates a capabilities list.
pub struct Capabilities<'a, F: ConfigSpace + ?Sized> {
    space: &'a F,
    next: Option<u8>,
    remaining: u8,
}

impl<'a, F: ConfigSpace + ?Sized> Iterator for Capabilities<'a, F> {
    type Item = Capability;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            self.next = None;
            return None;
        }
        let offset = self.next?;
        self.remaining -= 1;
        let id = self.space.read_byte(offset);
        let next = self.space.read_byte(offset.wrapping_add(1));
        self.next = valid_capability(next).then_some(next);
        Some(Capability { offset, id, next })
    }
}

fn valid_capability(pointer: u8) -> bool {
    pointer >= CAPABILITY_FIRST && pointer & 3 == 0
}

/// Iterate a function's capabilities. Malformed pointers and cycles stop
/// after the 48 dword-aligned slots in the 256-byte configuration space.
pub fn capabilities<F: ConfigSpace + ?Sized>(space: &F) -> Capabilities<'_, F> {
    let present = space.read_byte(0x06) & (STATUS_CAPABILITIES as u8) != 0;
    let pointer = space.read_byte(0x34);
    let next = (present && valid_capability(pointer)).then_some(pointer);
    Capabilities {
        space,
        next,
        remaining: CAPABILITY_MAX,
    }
}

/// One function slot on a PCI bus.
#[derive(Debug)]
struct Slot<F> {
    address: Address,
    function: F,
}

/// A PCI bus with configuration mechanism #1 and enabled BAR routing.
#[derive(Debug)]
pub struct Bus<F> {
    address: u32,
    slots: Vec<Slot<F>>,
}

impl<F: Function> Default for Bus<F> {
    fn default() -> Self {
        Bus {
            address: 0,
            slots: Vec::new(),
        }
    }
}

impl<F: Function> Bus<F> {
    /// An empty bus with configuration accesses disabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a function at `address`.
    pub fn add(&mut self, address: Address, mut function: F) -> Result<(), String> {
        if Address::new(address.bus, address.device, address.function).is_none() {
            return Err(String::from(
                "PCI device or function number is out of range",
            ));
        }
        if self.slots.iter().any(|slot| slot.address == address) {
            return Err(alloc::format!(
                "PCI {:02x}:{:02x}.{} is already occupied",
                address.bus,
                address.device,
                address.function
            ));
        }
        let multi_function = self
            .slots
            .iter()
            .any(|slot| slot.address.bus == address.bus && slot.address.device == address.device);
        if multi_function {
            for slot in &mut self.slots {
                if slot.address.bus == address.bus && slot.address.device == address.device {
                    slot.function.header_mut().set_multi_function(true);
                }
            }
            function.header_mut().set_multi_function(true);
        }
        self.slots.push(Slot { address, function });
        Ok(())
    }

    /// All attached functions, for transport-specific servicing.
    pub fn functions_mut(&mut self) -> impl Iterator<Item = &mut F> {
        self.slots.iter_mut().map(|slot| &mut slot.function)
    }

    /// All attached functions and their BDF addresses.
    pub fn addressed_functions(&self) -> impl Iterator<Item = (Address, &F)> {
        self.slots.iter().map(|slot| (slot.address, &slot.function))
    }

    /// All attached functions.
    pub fn functions(&self) -> impl Iterator<Item = &F> {
        self.slots.iter().map(|slot| &slot.function)
    }

    fn function(&self, address: Address) -> Option<&F> {
        self.slots
            .iter()
            .find(|slot| slot.address == address)
            .map(|slot| &slot.function)
    }

    fn function_mut(&mut self, address: Address) -> Option<&mut F> {
        self.slots
            .iter_mut()
            .find(|slot| slot.address == address)
            .map(|slot| &mut slot.function)
    }

    /// Read a configuration port. `None` means this bus does not claim the
    /// port or access size; disabled and absent functions read all ones.
    pub fn read(&self, port: u16, size: u8) -> Option<u32> {
        match port {
            ADDRESS_PORT..=0xcfb
                if matches!(size, 1 | 2 | 4) && port - ADDRESS_PORT + u16::from(size) <= 4 =>
            {
                let start = usize::from(port - ADDRESS_PORT);
                let bytes = self.address.to_le_bytes();
                let mut value = 0u32;
                for lane in 0..size {
                    let byte = bytes
                        .get(start + usize::from(lane))
                        .copied()
                        .unwrap_or(0xff);
                    value |= u32::from(byte) << (u32::from(lane) * 8);
                }
                Some(value)
            }
            DATA_PORT..=0xcff
                if matches!(size, 1 | 2 | 4) && port - DATA_PORT + u16::from(size) <= 4 =>
            {
                let Some(address) = Address::from_config(self.address) else {
                    return Some(u32::MAX >> (u32::from(4 - size) * 8));
                };
                let base = (self.address as u8 & 0xfc).wrapping_add((port - DATA_PORT) as u8);
                let mut value = 0u32;
                for lane in 0..size {
                    let offset = base.wrapping_add(lane);
                    let byte = self
                        .function(address)
                        .map_or(0xff, |function| function.read_byte(offset));
                    value |= u32::from(byte) << (u32::from(lane) * 8);
                }
                Some(value)
            }
            _ => None,
        }
    }

    /// Write a configuration port, returning whether it was claimed.
    pub fn write(&mut self, port: u16, size: u8, value: u32) -> bool {
        match port {
            ADDRESS_PORT..=0xcfb
                if matches!(size, 1 | 2 | 4) && port - ADDRESS_PORT + u16::from(size) <= 4 =>
            {
                let start = usize::from(port - ADDRESS_PORT);
                let mut bytes = self.address.to_le_bytes();
                for (destination, source) in bytes
                    .iter_mut()
                    .skip(start)
                    .zip(value.to_le_bytes())
                    .take(usize::from(size))
                {
                    *destination = source;
                }
                self.address = u32::from_le_bytes(bytes) & ADDRESS_WRITABLE;
                true
            }
            DATA_PORT..=0xcff
                if matches!(size, 1 | 2 | 4) && port - DATA_PORT + u16::from(size) <= 4 =>
            {
                let Some(address) = Address::from_config(self.address) else {
                    return true;
                };
                let base = (self.address as u8 & 0xfc).wrapping_add((port - DATA_PORT) as u8);
                for lane in 0..size {
                    let offset = base.wrapping_add(lane);
                    let byte = (value >> (u32::from(lane) * 8)) as u8;
                    if let Some(function) = self.function_mut(address) {
                        function.write_byte(offset, byte);
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Read an enabled memory BAR containing the whole access.
    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> Option<u64> {
        for slot in &mut self.slots {
            for index in 0..HEADER_BARS {
                let command = slot.function.header().command();
                let Some(mapping) = slot.function.header().mapping(index as u8, command) else {
                    continue;
                };
                if mapping.kind == BarKind::Io {
                    continue;
                }
                if let Some(offset) = contains(mapping, gpa, size) {
                    return Some(slot.function.read_bar(index as u8, offset, size));
                }
            }
        }
        None
    }

    /// Write an enabled memory BAR containing the whole access.
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        for slot in &mut self.slots {
            for index in 0..HEADER_BARS {
                let command = slot.function.header().command();
                let Some(mapping) = slot.function.header().mapping(index as u8, command) else {
                    continue;
                };
                if mapping.kind == BarKind::Io {
                    continue;
                }
                if let Some(offset) = contains(mapping, gpa, size) {
                    slot.function.write_bar(index as u8, offset, size, value);
                    return true;
                }
            }
        }
        false
    }

    /// Read an enabled I/O BAR containing the whole access.
    pub fn io_read(&mut self, port: u16, size: u8) -> Option<u32> {
        for slot in &mut self.slots {
            for index in 0..HEADER_BARS {
                let command = slot.function.header().command();
                let Some(mapping) = slot.function.header().mapping(index as u8, command) else {
                    continue;
                };
                if mapping.kind != BarKind::Io {
                    continue;
                }
                if let Some(offset) = contains(mapping, u64::from(port), size) {
                    return Some(slot.function.read_io(index as u8, offset, size));
                }
            }
        }
        None
    }

    /// Write an enabled I/O BAR containing the whole access.
    pub fn io_write(&mut self, port: u16, size: u8, value: u32) -> bool {
        for slot in &mut self.slots {
            for index in 0..HEADER_BARS {
                let command = slot.function.header().command();
                let Some(mapping) = slot.function.header().mapping(index as u8, command) else {
                    continue;
                };
                if mapping.kind != BarKind::Io {
                    continue;
                }
                if let Some(offset) = contains(mapping, u64::from(port), size) {
                    slot.function.write_io(index as u8, offset, size, value);
                    return true;
                }
            }
        }
        false
    }
}

fn contains(mapping: Mapping, address: u64, size: u8) -> Option<u64> {
    let offset = address.checked_sub(mapping.address)?;
    let end = offset.checked_add(u64::from(size))?;
    (end <= mapping.size).then_some(offset)
}

/// The fixed APIC-address prefix in an x86 MSI address.
pub const MSI_APIC_BASE: u64 = 0xfee0_0000;

/// A raw MSI or MSI-X message address and data pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsiMessage {
    /// The message address written by the guest.
    pub address: u64,
    /// The message data written by the guest.
    pub data: u32,
}

impl MsiMessage {
    /// Decode an xAPIC MSI message. Non-xAPIC addresses are not routable here.
    pub fn to_message(self) -> Option<Message> {
        if self.address >> 32 != 0 || self.address & 0xfff0_0000 != MSI_APIC_BASE {
            return None;
        }
        let id = ((self.address >> 12) & 0xff) as u8;
        let destination = if self.address & (1 << 2) != 0 {
            Destination::Logical(id)
        } else {
            Destination::Physical(id)
        };
        Some(Message {
            vector: self.data as u8,
            delivery: Delivery::from_bits(self.data >> 8),
            level: false,
            level_assert: false,
            destination,
        })
    }
}

/// The platform's interrupt delivery interface. A multi-vCPU platform can
/// route each APIC message to all matching local APICs; INTx lines retain
/// their level until the guest acknowledges them.
pub trait InterruptRouter {
    /// Drive a PCI INTx line.
    fn set_line(&mut self, line: u8, level: bool);
    /// Deliver one MSI or MSI-X message.
    fn send(&mut self, message: Message);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: Address = Address {
        bus: 0,
        device: 1,
        function: 0,
    };

    fn identity() -> Identity {
        Identity {
            vendor: 0x1af4,
            device: 0x1042,
            class: 1,
            subclass: 2,
            prog_if: 3,
            revision: 4,
            subsystem_vendor: 0x1af4,
            subsystem_device: 0x0042,
            interrupt_pin: 1,
        }
    }

    #[derive(Debug)]
    struct TestFunction {
        header: Header,
        custom: [u8; 8],
        written: Option<(u8, u64, u8, u64)>,
    }

    impl TestFunction {
        fn new() -> Self {
            let mut header = Header::new(identity());
            header.set_capability_pointer(0x40);
            TestFunction {
                header,
                custom: [0; 8],
                written: None,
            }
        }

        fn with_bars() -> Self {
            let mut function = Self::new();
            let (low, high) = Bar::memory64(0x1000, false).unwrap();
            function.header.set_bar(0, low).unwrap();
            function.header.set_bar(1, high).unwrap();
            function
                .header
                .set_bar(2, Bar::memory32(0x100, true).unwrap())
                .unwrap();
            function.header.set_bar(3, Bar::io(0x10).unwrap()).unwrap();
            function
        }
    }

    impl ConfigSpace for TestFunction {
        fn read_byte(&self, offset: u8) -> u8 {
            self.header.read_standard(offset).unwrap_or_else(|| {
                offset
                    .checked_sub(0x40)
                    .and_then(|at| self.custom.get(usize::from(at)))
                    .copied()
                    .unwrap_or(0xff)
            })
        }

        fn write_byte(&mut self, offset: u8, value: u8) {
            if !self.header.write_standard(offset, value) {
                if let Some(byte) = offset
                    .checked_sub(0x40)
                    .and_then(|at| self.custom.get_mut(usize::from(at)))
                {
                    *byte = value;
                }
            }
        }
    }

    impl Function for TestFunction {
        fn header(&self) -> &Header {
            &self.header
        }

        fn header_mut(&mut self) -> &mut Header {
            &mut self.header
        }

        fn read_bar(&mut self, bar: u8, offset: u64, size: u8) -> u64 {
            u64::from(bar) << 56 | u64::from(size) << 48 | offset
        }

        fn write_bar(&mut self, bar: u8, offset: u64, size: u8, value: u64) {
            self.written = Some((bar, offset, size, value));
        }

        fn read_io(&mut self, bar: u8, offset: u64, size: u8) -> u32 {
            (u32::from(bar) << 24) | (u32::from(size) << 16) | offset as u32
        }

        fn write_io(&mut self, bar: u8, offset: u64, size: u8, value: u32) {
            self.written = Some((bar, offset, size, u64::from(value)));
        }
    }

    fn select(bus: &mut Bus<TestFunction>, address: Address, offset: u8) {
        assert!(bus.write(ADDRESS_PORT, 4, address.config(offset)));
    }

    fn config_write(
        bus: &mut Bus<TestFunction>,
        address: Address,
        offset: u8,
        size: u8,
        value: u32,
    ) {
        select(bus, address, offset);
        let port = DATA_PORT + u16::from(offset & 3);
        assert!(bus.write(port, size, value));
    }

    fn read_at(bus: &mut Bus<TestFunction>, address: Address, offset: u8, size: u8) -> u32 {
        select(bus, address, offset);
        let port = DATA_PORT + u16::from(offset & 3);
        bus.read(port, size).unwrap()
    }

    #[test]
    fn addresses_and_configuration_mechanism() {
        assert_eq!(
            Address::new(2, 31, 7),
            Some(Address {
                bus: 2,
                device: 31,
                function: 7
            })
        );
        assert_eq!(Address::new(0, 32, 0), None);
        assert_eq!(Address::new(0, 0, 8), None);
        assert_eq!(Address::from_config(0), None);
        let last_function = Address::new(2, 31, 7).unwrap();
        assert_eq!(
            Address::from_config(last_function.config(0xfc)),
            Some(last_function)
        );
        assert_eq!(Address::from_config(ADDRESS.config(0xfc)), Some(ADDRESS));
        assert_eq!(ADDRESS.config(0xff), 0x8000_08fc);

        let mut bus = Bus::new();
        assert_eq!(bus.read(ADDRESS_PORT, 4), Some(0));
        assert_eq!(bus.read(DATA_PORT, 1), Some(0xff));
        assert_eq!(bus.read(DATA_PORT, 2), Some(0xffff));
        assert_eq!(bus.read(DATA_PORT, 4), Some(u32::MAX));
        assert_eq!(bus.read(DATA_PORT, 3), None);
        assert_eq!(bus.read(0xcff, 2), None);
        assert!(!bus.write(0xcff, 2, 0));
        assert_eq!(bus.read(0xcf7, 4), None);
        assert_eq!(bus.read(ADDRESS_PORT, 1), Some(0));
        assert_eq!(bus.read(ADDRESS_PORT, 3), None);
        assert_eq!(bus.read(0xcfb, 2), None);
        assert!(!bus.write(DATA_PORT, 3, 0));
        assert!(!bus.write(ADDRESS_PORT, 3, 0));
        assert!(!bus.write(0xcf7, 4, 0));
        assert!(bus.write(ADDRESS_PORT, 2, 0x8000));
        assert_eq!(bus.read(ADDRESS_PORT, 2), Some(0x8000));
        assert!(bus.write(0xcfb, 1, 0x80));
        assert_eq!(bus.read(ADDRESS_PORT, 4), Some(0x8000_8000));
        assert!(!bus.write(0xcfb, 2, 0));
        assert!(bus.write(ADDRESS_PORT, 4, 0));
        assert!(bus.write(DATA_PORT, 4, 0));
        assert_eq!(
            bus.add(
                Address {
                    bus: 0,
                    device: 32,
                    function: 0,
                },
                TestFunction::new()
            ),
            Err(String::from(
                "PCI device or function number is out of range"
            ))
        );
        bus.add(ADDRESS, TestFunction::new()).unwrap();
        assert_eq!(
            bus.add(ADDRESS, TestFunction::new()),
            Err(String::from("PCI 00:01.0 is already occupied"))
        );
        let mut multifunction = Bus::new();
        let unrelated = Address::new(2, 30, 0).unwrap();
        let function_one = Address::new(2, 31, 1).unwrap();
        let function_zero = Address::new(2, 31, 0).unwrap();
        multifunction.add(unrelated, TestFunction::new()).unwrap();
        multifunction
            .add(function_one, TestFunction::new())
            .unwrap();
        multifunction
            .add(function_zero, TestFunction::new())
            .unwrap();
        assert_eq!(read_at(&mut multifunction, function_zero, 0x0e, 1), 0x80);
        assert_eq!(read_at(&mut multifunction, function_one, 0x0e, 1), 0x80);
        assert_eq!(bus.functions().count(), 1);
        assert_eq!(bus.functions_mut().count(), 1);
        assert_eq!(
            bus.addressed_functions().next().map(|(address, _)| address),
            Some(ADDRESS)
        );

        assert!(bus.write(ADDRESS_PORT, 4, 0xffff_ffff));
        assert_eq!(bus.read(ADDRESS_PORT, 4), Some(0x80ff_fffc));
        select(&mut bus, ADDRESS, 0);
        assert_eq!(bus.read(DATA_PORT, 4), Some(0x1042_1af4));
        assert_eq!(bus.read(DATA_PORT + 1, 1), Some(0x1a));
        assert_eq!(bus.read(DATA_PORT + 2, 2), Some(0x1042));
        assert_eq!(read_at(&mut bus, ADDRESS, 0x2c, 4), 0x0042_1af4);
        let absent = Address::new(0, 2, 0).unwrap();
        assert_eq!(read_at(&mut bus, absent, 0, 4), u32::MAX);
        select(&mut bus, absent, 0);
        assert!(bus.write(DATA_PORT, 1, 0xff));
        assert_eq!(bus.read(DATA_PORT, 1), Some(0xff));

        config_write(&mut bus, ADDRESS, 4, 2, 0xffff);
        assert_eq!(read_at(&mut bus, ADDRESS, 4, 2), 0x0747);
        config_write(&mut bus, ADDRESS, 0x0c, 1, 0x40);
        config_write(&mut bus, ADDRESS, 0x0d, 1, 0x20);
        config_write(&mut bus, ADDRESS, 0x3c, 1, 0x0b);
        assert_eq!(read_at(&mut bus, ADDRESS, 0x0c, 2), 0x2040);
        assert_eq!(read_at(&mut bus, ADDRESS, 0x3c, 2), 0x010b);
        config_write(&mut bus, ADDRESS, 0, 4, 0);
        assert_eq!(read_at(&mut bus, ADDRESS, 0, 4), 0x1042_1af4);
    }

    #[test]
    fn standard_header_registers() {
        let mut header = Header::new(identity());
        assert_eq!(header.identity(), &identity());
        assert_eq!(header.command(), 0);
        assert_eq!(header.read_standard(0x00), Some(0xf4));
        assert_eq!(header.read_standard(0x01), Some(0x1a));
        assert_eq!(header.read_standard(0x02), Some(0x42));
        assert_eq!(header.read_standard(0x03), Some(0x10));
        assert_eq!(header.read_standard(0x08), Some(4));
        assert_eq!(header.read_standard(0x09), Some(3));
        assert_eq!(header.read_standard(0x0a), Some(2));
        assert_eq!(header.read_standard(0x0b), Some(1));
        assert_eq!(header.read_standard(0x0e), Some(0));
        assert_eq!(header.read_standard(0x0f), Some(0));
        assert_eq!(header.read_standard(0x28), Some(0));
        assert_eq!(header.read_standard(0x30), Some(0));
        assert_eq!(header.read_standard(0x35), Some(0));
        assert_eq!(header.read_standard(0x38), Some(0));
        assert_eq!(header.read_standard(0x3d), Some(1));
        assert_eq!(header.read_standard(0x3e), Some(0));
        assert_eq!(header.read_standard(0x3f), Some(0));
        assert_eq!(header.read_standard(0x40), None);
        assert_eq!(header.read_byte(0x40), 0xff);
        assert_eq!(header.read_standard(0x3c), Some(0xff));

        header.set_multi_function(true);
        assert_eq!(header.read_standard(0x0e), Some(0x80));
        header.set_multi_function(false);
        assert_eq!(header.read_standard(0x0e), Some(0));
        header.set_capability_pointer(0x40);
        assert_eq!(header.read_standard(0x34), Some(0x40));
        assert_eq!(header.read_standard(0x06), Some(0x10));
        header.set_capability_pointer(0);
        assert_eq!(header.read_standard(0x06), Some(0));
        header.set_interrupt_pending(true);
        assert_ne!(header.read_standard(0x06), Some(0));
        header.set_interrupt_pending(false);
        assert_eq!(header.read_standard(0x06), Some(0));
        header.status = 0xffff;
        assert!(header.write_standard(0x07, 0xf9));
        assert_eq!(header.status, 0x06ff);
        assert!(header.write_standard(0x04, 0xff));
        assert!(header.write_standard(0x05, 0xff));
        assert_eq!(header.command(), 0x0747);
        assert!(header
            .set_bar(0, Bar::memory32(0x1000, false).unwrap())
            .is_ok());
        assert!(header.write_standard(0x10, 0x00));
        assert!(header.write_standard(0x0c, 0x10));
        assert!(header.write_standard(0x0d, 0x20));
        assert!(header.write_standard(0x3c, 9));
        assert_eq!(header.read_standard(0x0c), Some(0x10));
        assert_eq!(header.read_standard(0x0d), Some(0x20));
        assert_eq!(header.read_standard(0x3c), Some(9));
        for offset in [
            0x00, 0x01, 0x02, 0x03, 0x06, 0x08, 0x09, 0x0a, 0x0b, 0x0e, 0x0f, 0x28, 0x2c, 0x30,
            0x34, 0x3d, 0x3e, 0x3f,
        ] {
            assert!(header.write_standard(offset, 0xff));
        }
        assert!(!header.write_standard(0x40, 0xff));
        header.write_byte(0x40, 0xff);
        assert_eq!(header.read_byte(0x40), 0xff);
        assert_eq!(
            header.set_bar(6, Bar::unused()),
            Err(String::from("PCI BAR index is outside the header"))
        );
        write_bar_byte(&mut header.bars, HEADER_BARS as u8, 0, 0xff);
    }

    #[test]
    fn bar_sizing_and_mapping() {
        assert!(Bar::io(0).is_none());
        assert!(Bar::io(15).is_none());
        assert!(Bar::io(24).is_none());
        assert_eq!(Bar::memory32(64, false).map(|bar| bar.size()), Some(64));
        assert_eq!(Bar::memory32_4k().size(), 0x1000);
        assert_eq!(Bar::memory32_4k().kind(), BarKind::Memory32);
        assert!(Bar::memory32(0x300, false).is_none());
        assert_eq!(Bar::memory64(64, false).map(|pair| pair.0.size()), Some(64));
        assert!(Bar::memory64(0x3000, false).is_none());
        let mut unused = Bar::unused();
        assert_eq!(unused.kind(), BarKind::Unused);
        assert_eq!(unused.size(), 0);
        assert_eq!(unused.read(), 0);
        unused.write_byte(0, 0xff);
        assert_eq!(unused.mask(), 0);
        assert_eq!(unused.read(), 0);

        let mut io = Bar::io(0x100).unwrap();
        for byte in 0..4 {
            io.write_byte(byte, 0xff);
        }
        assert_eq!(io.read(), 0xffffff01);
        for (byte, value) in [0x00, 0x03, 0, 0].into_iter().enumerate() {
            io.write_byte(byte as u8, value);
        }
        assert_eq!(io.read(), 0x301);
        assert_eq!(io.kind(), BarKind::Io);
        assert_eq!(io.size(), 0x100);

        let mut memory = Bar::memory32(0x1000, true).unwrap();
        for byte in 0..4 {
            memory.write_byte(byte, 0xff);
        }
        assert_eq!(memory.read(), 0xfffff008);
        memory.write_byte(2, 0xb0);
        memory.write_byte(3, 0xfe);
        memory.write_byte(1, 0);
        memory.write_byte(0, 0);
        assert_eq!(memory.read(), 0xfeb0_0008);

        let (mut low, mut high) = Bar::memory64(0x1_0000_0000, true).unwrap();
        assert_eq!(high.kind(), BarKind::Memory64Upper);
        for byte in 0..4 {
            low.write_byte(byte, 0xff);
            high.write_byte(byte, 0xff);
        }
        assert_eq!(low.read(), 0x0000_000c);
        assert_eq!(high.read(), 0xffff_ffff);
        low.write_byte(0, 0);
        low.write_byte(1, 0);
        low.write_byte(2, 0);
        low.write_byte(3, 0);
        high.write_byte(0, 1);
        high.write_byte(1, 0);
        high.write_byte(2, 0);
        high.write_byte(3, 0);
        assert_eq!(low.read(), 0x0c);
        assert_eq!(high.read(), 1);

        let mut header = Header::new(identity());
        header.set_bar(0, low).unwrap();
        header.set_bar(1, high).unwrap();
        header.set_bar(2, memory).unwrap();
        header.set_bar(3, io).unwrap();
        assert_eq!(header.mapping(0, 0), None);
        assert_eq!(header.mapping(1, COMMAND_MEMORY), None);
        assert_eq!(header.mapping(6, COMMAND_MEMORY), None);
        assert_eq!(
            header.mapping(0, COMMAND_MEMORY),
            Some(Mapping {
                bar: 0,
                address: 0x1_0000_0000,
                size: 0x1_0000_0000,
                kind: BarKind::Memory64,
            })
        );
        assert_eq!(header.mapping(2, COMMAND_IO), None);
        assert_eq!(
            header.mapping(2, COMMAND_MEMORY).map(|m| m.address),
            Some(0xfeb0_0000)
        );
        assert_eq!(
            header.mapping(3, COMMAND_IO).map(|m| m.address),
            Some(0x300)
        );
        header
            .set_bar(5, Bar::memory64(0x1000, false).unwrap().0)
            .unwrap();
        assert_eq!(header.mapping(5, COMMAND_MEMORY), None);
    }

    #[test]
    fn capability_iteration_rejects_bad_lists() {
        let mut function = TestFunction::new();
        function.write_byte(0x40, 0x09);
        assert_eq!(function.read_byte(0x40), 0x09);
        function.header_mut().set_multi_function(true);
        assert_eq!(function.header().read_standard(0x0e), Some(0x80));
        function.custom[0] = 0x09;
        function.custom[1] = 0x44;
        function.custom[4] = 0x11;
        function.custom[5] = 0;
        function.write_byte(0x48, 0xaa);
        assert_eq!(function.read_byte(0x48), 0xff);
        let entries: Vec<Capability> = capabilities(&function).collect();
        assert_eq!(
            entries,
            [
                Capability {
                    offset: 0x40,
                    id: 9,
                    next: 0x44
                },
                Capability {
                    offset: 0x44,
                    id: 0x11,
                    next: 0
                },
            ]
        );
        function.header.set_capability_pointer(0);
        assert_eq!(capabilities(&function).count(), 0);
        for pointer in [0x3c, 0x41, 0xff] {
            function.header.set_capability_pointer(pointer);
            assert_eq!(capabilities(&function).count(), 0);
        }
        function.header.set_capability_pointer(0x40);
        function.custom[1] = 0x40;
        let mut list = capabilities(&function);
        assert_eq!(list.by_ref().count(), 48);
        assert_eq!(list.next(), None);
        assert_eq!(list.next(), None);
    }

    #[test]
    fn enabled_bars_route_memory_and_io() {
        let mut bus = Bus::new();
        bus.add(ADDRESS, TestFunction::with_bars()).unwrap();
        config_write(&mut bus, ADDRESS, 0x10, 4, 0x0000_b000);
        config_write(&mut bus, ADDRESS, 0x14, 4, 0x0000_0001);
        config_write(&mut bus, ADDRESS, 0x18, 4, 0x0000_4000);
        config_write(&mut bus, ADDRESS, 0x1c, 4, 0x0000_0300);
        assert_eq!(bus.mmio_read(0x1_0000_b020, 4), None);
        assert!(!bus.mmio_write(0x1_0000_b020, 4, 9));
        assert_eq!(bus.io_read(0x300, 1), None);
        assert!(!bus.io_write(0x300, 1, 9));
        config_write(
            &mut bus,
            ADDRESS,
            4,
            2,
            u32::from(COMMAND_IO | COMMAND_MEMORY),
        );

        assert_eq!(bus.mmio_read(0x1_0000_b020, 4), Some((4u64 << 48) | 0x20));
        assert!(bus.mmio_write(0x1_0000_b020, 2, 0x1234));
        assert_eq!(
            bus.functions().next().map(|f| f.written),
            Some(Some((0, 0x20, 2, 0x1234)))
        );
        assert_eq!(bus.mmio_read(0x1_0000_afff, 4), None);
        assert_eq!(bus.mmio_read(0x1_0000_bffe, 4), None);
        assert!(!bus.mmio_write(0x1_0000_bfff, 2, 0));
        assert_eq!(bus.mmio_read(0x4000, 1), Some((2u64 << 56) | (1u64 << 48)));
        assert_eq!(bus.io_read(0x303, 2), Some((3 << 24) | (2 << 16) | 3));
        assert!(bus.io_write(0x303, 2, 0x55aa));
        assert_eq!(
            bus.functions().next().map(|f| f.written),
            Some(Some((3, 3, 2, 0x55aa)))
        );
        assert_eq!(bus.io_read(0x30f, 2), None);
        assert!(!bus.io_write(0x30f, 2, 0));
        config_write(&mut bus, ADDRESS, 4, 2, 0);
        assert_eq!(bus.mmio_read(0x1_0000_b000, 4), None);
        assert_eq!(bus.io_read(0x300, 4), None);

        let mapping = Mapping {
            bar: 0,
            address: u64::MAX - 1,
            size: 4,
            kind: BarKind::Memory32,
        };
        assert_eq!(contains(mapping, u64::MAX, 4), None);
        assert_eq!(
            contains(
                Mapping {
                    address: 0,
                    size: u64::MAX,
                    ..mapping
                },
                u64::MAX - 1,
                4
            ),
            None
        );
        assert_eq!(contains(mapping, 0, 1), None);
        assert_eq!(contains(mapping, u64::MAX - 1, 1), Some(0));
    }

    #[derive(Default)]
    struct Router {
        lines: Vec<(u8, bool)>,
        messages: Vec<Message>,
    }

    impl InterruptRouter for Router {
        fn set_line(&mut self, line: u8, level: bool) {
            self.lines.push((line, level));
        }

        fn send(&mut self, message: Message) {
            self.messages.push(message);
        }
    }

    #[test]
    fn msi_messages_and_router_interface() {
        let physical = MsiMessage {
            address: MSI_APIC_BASE | (2 << 12),
            data: 0x40,
        }
        .to_message();
        assert_eq!(
            physical,
            Some(Message {
                vector: 0x40,
                delivery: Delivery::Fixed,
                level: false,
                level_assert: false,
                destination: Destination::Physical(2),
            })
        );
        let logical = MsiMessage {
            address: MSI_APIC_BASE | (0x0a << 12) | (1 << 2),
            data: 0x51 | (1 << 8),
        }
        .to_message();
        assert_eq!(
            logical,
            Some(Message {
                vector: 0x51,
                delivery: Delivery::LowestPriority,
                level: false,
                level_assert: false,
                destination: Destination::Logical(0x0a),
            })
        );
        assert_eq!(
            MsiMessage {
                address: MSI_APIC_BASE,
                data: 7 << 8,
            }
            .to_message()
            .map(|m| m.delivery),
            Some(Delivery::ExtInt)
        );
        assert_eq!(
            MsiMessage {
                address: MSI_APIC_BASE,
                data: 3 << 8,
            }
            .to_message()
            .map(|m| m.delivery),
            Some(Delivery::Reserved)
        );
        assert_eq!(
            MsiMessage {
                address: MSI_APIC_BASE + (1 << 32),
                data: 0,
            }
            .to_message(),
            None
        );
        assert_eq!(
            MsiMessage {
                address: 0xfd00_0000,
                data: 0,
            }
            .to_message(),
            None
        );

        let mut router = Router::default();
        router.set_line(16, true);
        router.send(physical.unwrap());
        assert_eq!(router.lines, [(16, true)]);
        assert_eq!(router.messages.len(), 1);
    }
}
