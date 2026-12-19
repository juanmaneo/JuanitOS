// SPDX-License-Identifier: BSD-3-Clause
//! Modern virtio PCI transport (virtio 1.x, PCI transport 4.1).
//!
//! [`Devices`] attaches ordinary virtio [`super::Device`] implementations
//! to a PCI mechanism-#1 bus. Each function exposes the common, notify, ISR
//! and device configuration capabilities in one memory BAR. Interrupts use
//! one MSI vector when enabled, otherwise the function's level-triggered
//! INTx line. The router is supplied by the platform so a multi-vCPU APIC
//! implementation can deliver a message to every matching local APIC.

use crate::pci::{
    Address, Bar, Bus, ConfigSpace, Function, Header, Identity, InterruptRouter, MsiMessage,
    COMMAND_INTERRUPT_DISABLE, COMMAND_MASTER,
};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;

use super::{queue::Queue, Device, GuestRam, Transport, QUEUE_MAX};

/// The first BAR's offset of the virtio common configuration structure.
pub const COMMON_OFFSET: u64 = 0x000;
/// The notify capability's BAR offset.
pub const NOTIFY_OFFSET: u64 = 0x100;
/// Each queue's notification register stride.
pub const NOTIFY_STRIDE: u64 = 2;
/// The interrupt status and acknowledge byte's BAR offset.
pub const ISR_OFFSET: u64 = 0x200;
/// The device-specific configuration's BAR offset.
pub const DEVICE_CONFIG_OFFSET: u64 = 0x300;
/// Size of BAR0 and the maximum device-specific configuration region.
pub const BAR_SIZE: u32 = 0x1000;
/// MSI capability byte offset in PCI configuration space.
pub const MSI_CAPABILITY: u8 = 0x40;
/// Virtio common configuration capability byte offset.
pub const COMMON_CAPABILITY: u8 = 0x50;
/// Virtio notify capability byte offset.
pub const NOTIFY_CAPABILITY: u8 = 0x60;
/// Virtio ISR capability byte offset.
pub const ISR_CAPABILITY: u8 = 0x74;
/// Virtio device configuration capability byte offset.
pub const DEVICE_CONFIG_CAPABILITY: u8 = 0x84;

const CONFIG_BYTES: usize = 0x54;
const COMMON_CONFIG_LEN: u32 = 0x38;
const DEVICE_CONFIG_LEN: u32 = 0x100;
const MSI_ENABLE: u8 = 1;
const MSI_64BIT: u8 = 1 << 7;

/// A virtio device behind a modern PCI function.
#[derive(Debug)]
pub struct FunctionDevice {
    header: Header,
    config: [u8; CONFIG_BYTES],
    transport: Transport,
    irq_line: u8,
    delivered: Option<Delivery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Intx,
    Msi(MsiMessage),
}

fn pci_identity(id: u32) -> Identity {
    let (device_id, class, subclass, subsystem) = match id {
        1 => (0x1041, 0x02, 0x00, 1),
        2 => (0x1042, 0x01, 0x00, 2),
        3 => (0x1043, 0x07, 0x00, 3),
        _ => (0x1040u16.saturating_add(id as u16), 0xff, 0x00, id as u16),
    };
    Identity {
        vendor: 0x1af4,
        device: device_id,
        class,
        subclass,
        prog_if: 0,
        revision: 1,
        subsystem_vendor: 0x1af4,
        subsystem_device: subsystem,
        interrupt_pin: 1,
    }
}

impl FunctionDevice {
    fn new(device: Box<dyn Device>, irq_line: u8) -> Self {
        Self::with_bar(device, irq_line, Bar::memory32_4k())
    }

    fn with_bar(device: Box<dyn Device>, irq_line: u8, bar: Bar) -> Self {
        let id = device.id();
        let mut header = Header::new_with_bar0(pci_identity(id), bar);
        header.set_capability_pointer(MSI_CAPABILITY);
        let mut function = FunctionDevice {
            header,
            config: [0; CONFIG_BYTES],
            transport: Transport::new(device),
            irq_line,
            delivered: None,
        };
        function.install_capabilities();
        function
    }

    fn install_capabilities(&mut self) {
        self.install(
            MSI_CAPABILITY,
            &[
                0x05,
                COMMON_CAPABILITY,
                MSI_64BIT,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
        );
        self.install(
            COMMON_CAPABILITY,
            &[
                0x09,
                NOTIFY_CAPABILITY,
                16,
                1,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                COMMON_CONFIG_LEN as u8,
                0,
                0,
                0,
            ],
        );
        self.install(
            NOTIFY_CAPABILITY,
            &[
                0x09,
                ISR_CAPABILITY,
                20,
                2,
                0,
                0,
                0,
                0,
                0,
                1,
                0,
                0,
                0,
                1,
                0,
                0,
                NOTIFY_STRIDE as u8,
                0,
                0,
                0,
            ],
        );
        self.install(
            ISR_CAPABILITY,
            &[
                0x09,
                DEVICE_CONFIG_CAPABILITY,
                16,
                3,
                0,
                0,
                0,
                0,
                0,
                2,
                0,
                0,
                1,
                0,
                0,
                0,
            ],
        );
        self.install(
            DEVICE_CONFIG_CAPABILITY,
            &[
                0x09,
                0,
                16,
                4,
                0,
                0,
                0,
                0,
                0,
                3,
                0,
                0,
                DEVICE_CONFIG_LEN as u8,
                1,
                0,
                0,
            ],
        );
    }

    fn install(&mut self, offset: u8, bytes: &[u8]) {
        let Some(start) = offset.checked_sub(0x40).map(usize::from) else {
            return;
        };
        for (destination, byte) in self.config.iter_mut().skip(start).zip(bytes) {
            *destination = *byte;
        }
    }

    fn config_byte(&self, offset: u8) -> u8 {
        read_config_byte(&self.config, offset)
    }

    fn write_config_byte(&mut self, offset: u8, value: u8) {
        if offset == MSI_CAPABILITY + 2 {
            update_config_byte(&mut self.config, offset, MSI_64BIT, value, MSI_ENABLE);
            return;
        }
        if offset == MSI_CAPABILITY + 3 {
            update_config_byte(&mut self.config, offset, 0, 0, 0);
            return;
        }
        let writable = (MSI_CAPABILITY + 4..=MSI_CAPABILITY + 13).contains(&offset);
        if writable {
            update_config_byte(&mut self.config, offset, 0, value, u8::MAX);
        }
    }

    fn msi_enabled(&self) -> bool {
        self.config_byte(MSI_CAPABILITY + 2) & MSI_ENABLE != 0
    }

    fn msi_message(&self) -> MsiMessage {
        let address = (0..8u8).fold(0u64, |address, byte| {
            let value = u64::from(self.config_byte(MSI_CAPABILITY + 4 + byte));
            address | (value << (u32::from(byte) * 8))
        });
        let data = u32::from(self.config_byte(MSI_CAPABILITY + 12))
            | (u32::from(self.config_byte(MSI_CAPABILITY + 13)) << 8);
        MsiMessage { address, data }
    }

    fn queue(&self) -> Option<&Queue> {
        self.transport.queues.get(self.transport.queue_sel as usize)
    }

    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.transport
            .queues
            .get_mut(self.transport.queue_sel as usize)
    }

    fn read_common_byte(&self, offset: u64) -> u8 {
        match offset {
            0x00..=0x03 => read_u64_byte(u64::from(self.transport.device_features_sel), offset),
            0x04..=0x07 => read_u64_byte(
                u64::from(super::half(
                    self.transport.offered(),
                    self.transport.device_features_sel,
                )),
                offset - 4,
            ),
            0x08..=0x0b => read_u64_byte(u64::from(self.transport.driver_features_sel), offset - 8),
            0x0c..=0x0f => read_u64_byte(
                u64::from(super::half(
                    self.transport.driver_features,
                    self.transport.driver_features_sel,
                )),
                offset - 0x0c,
            ),
            0x10..=0x11 => read_u64_byte(u64::from(u16::MAX), offset - 0x10),
            0x12..=0x13 => read_u64_byte(self.transport.queues.len() as u64, offset - 0x12),
            0x14 => self.transport.status as u8,
            0x15 => 0,
            0x16..=0x17 => read_u64_byte(u64::from(self.transport.queue_sel), offset - 0x16),
            0x18..=0x19 => self.queue().map_or(0, |queue| {
                let size = if queue.size == 0 {
                    QUEUE_MAX
                } else {
                    queue.size
                };
                read_u64_byte(u64::from(size), offset - 0x18)
            }),
            0x1a..=0x1b => read_u64_byte(u64::from(u16::MAX), offset - 0x1a),
            0x1c..=0x1d => self.queue().map_or(0, |queue| {
                read_u64_byte(u64::from(queue.ready), offset - 0x1c)
            }),
            0x1e..=0x1f => self.queue().map_or(0, |_| {
                read_u64_byte(
                    u64::from(self.transport.queue_sel) * NOTIFY_STRIDE,
                    offset - 0x1e,
                )
            }),
            0x20..=0x27 => self
                .queue()
                .map_or(0, |queue| read_u64_byte(queue.desc, offset - 0x20)),
            0x28..=0x2f => self
                .queue()
                .map_or(0, |queue| read_u64_byte(queue.driver, offset - 0x28)),
            0x30..=0x37 => self
                .queue()
                .map_or(0, |queue| read_u64_byte(queue.device, offset - 0x30)),
            _ => 0,
        }
    }

    fn write_common_byte(&mut self, offset: u64, value: u8) {
        match offset {
            0x00..=0x03 => {
                let selector = update_u32_byte(self.transport.device_features_sel, offset, value);
                self.transport.device_features_sel = selector;
            }
            0x08..=0x0b => {
                self.transport.driver_features_sel =
                    update_u32_byte(self.transport.driver_features_sel, offset - 8, value);
            }
            0x0c..=0x0f if self.transport.driver_features_sel < 2 => {
                let byte = offset - 0x0c;
                let shift = u32::try_from(byte % 4).unwrap_or(0) * 8;
                let half = (self.transport.driver_features
                    >> (self.transport.driver_features_sel * 32)) as u32;
                let updated = (half & !(0xff << shift)) | (u32::from(value) << shift);
                self.transport.driver_features = super::set_half(
                    self.transport.driver_features,
                    self.transport.driver_features_sel == 1,
                    updated,
                );
            }
            0x14 => self.transport.write(super::R_STATUS, 4, u32::from(value)),
            0x16..=0x17 => {
                self.transport.queue_sel =
                    update_u16_byte(self.transport.queue_sel as u16, offset - 0x16, value) as u32;
            }
            0x18..=0x19 => {
                if let Some(queue) = self.queue_mut() {
                    queue.size = update_u16_byte(queue.size, offset - 0x18, value).min(QUEUE_MAX);
                }
            }
            0x1c..=0x1d => {
                if let Some(queue) = self.queue_mut() {
                    let ready = update_u16_byte(u16::from(queue.ready), offset - 0x1c, value);
                    queue.enable(ready & 1 != 0);
                }
            }
            0x20..=0x27 => {
                if let Some(queue) = self.queue_mut() {
                    queue.desc = update_u64_byte(queue.desc, offset - 0x20, value);
                }
            }
            0x28..=0x2f => {
                if let Some(queue) = self.queue_mut() {
                    queue.driver = update_u64_byte(queue.driver, offset - 0x28, value);
                }
            }
            0x30..=0x37 => {
                if let Some(queue) = self.queue_mut() {
                    queue.device = update_u64_byte(queue.device, offset - 0x30, value);
                }
            }
            _ => {}
        }
    }

    fn read_bar_byte(&mut self, offset: u64) -> u8 {
        match offset {
            0x000..=0x037 => self.read_common_byte(offset),
            0x100..=0x1ff => 0,
            ISR_OFFSET => {
                let status = self.transport.interrupt_status;
                self.transport.interrupt_status = 0;
                status as u8
            }
            0x300..=0x3ff => self.transport.device.config(offset - DEVICE_CONFIG_OFFSET),
            _ => 0,
        }
    }

    fn write_bar_byte(&mut self, offset: u64, value: u8) {
        match offset {
            0x000..=0x037 => self.write_common_byte(offset, value),
            ISR_OFFSET => self.transport.interrupt_status &= !u32::from(value),
            DEVICE_CONFIG_OFFSET..=0x3ff => {}
            _ => {}
        }
    }

    fn read_bar_region(&mut self, offset: u64, size: u8) -> u64 {
        let mut value = 0u64;
        for lane in 0..size.min(8) {
            if let Some(at) = offset.checked_add(u64::from(lane)) {
                value |= u64::from(self.read_bar_byte(at)) << (u32::from(lane) * 8);
            }
        }
        value
    }

    fn write_bar_region(&mut self, offset: u64, size: u8, value: u64) {
        if (NOTIFY_OFFSET..0x200).contains(&offset) {
            self.transport.queue_sel = (value as u16).into();
            self.transport.kicked = true;
            return;
        }
        for lane in 0..size.min(8) {
            if let Some(at) = offset.checked_add(u64::from(lane)) {
                let byte = (value >> (u32::from(lane) * 8)) as u8;
                self.write_bar_byte(at, byte);
            }
        }
    }

    fn active_delivery(&self) -> Option<Delivery> {
        if !self.transport.irq() {
            return None;
        }
        if self.msi_enabled() {
            Some(Delivery::Msi(self.msi_message()))
        } else if self.header.command() & COMMAND_INTERRUPT_DISABLE == 0 {
            Some(Delivery::Intx)
        } else {
            None
        }
    }

    fn update_interrupt<R: InterruptRouter>(&mut self, router: &mut R) {
        let next = self.active_delivery();
        self.header
            .set_interrupt_pending(next == Some(Delivery::Intx));
        if self.delivered == next {
            return;
        }
        if self.delivered == Some(Delivery::Intx) {
            router.set_line(self.irq_line, false);
        }
        match next {
            Some(Delivery::Intx) => router.set_line(self.irq_line, true),
            Some(Delivery::Msi(message)) => {
                if let Some(message) = message.to_message() {
                    router.send(message);
                }
            }
            None => {}
        }
        self.delivered = next;
    }

    fn service(&mut self, ram: &mut dyn GuestRam) -> Result<(), String> {
        if self.header.command() & COMMAND_MASTER == 0 {
            return Ok(());
        }
        self.transport.service(ram)
    }

    fn irq(&self) -> bool {
        self.transport.irq()
    }

    fn polled(&self) -> bool {
        self.transport.device.polled()
    }

    fn take_line(&mut self) -> Option<String> {
        self.transport.device.take_line()
    }
}

impl ConfigSpace for FunctionDevice {
    fn read_byte(&self, offset: u8) -> u8 {
        self.header
            .read_standard(offset)
            .unwrap_or_else(|| self.config_byte(offset))
    }

    fn write_byte(&mut self, offset: u8, value: u8) {
        if !self.header.write_standard(offset, value) {
            self.write_config_byte(offset, value);
        }
    }
}

impl Function for FunctionDevice {
    fn header(&self) -> &Header {
        &self.header
    }

    fn header_mut(&mut self) -> &mut Header {
        &mut self.header
    }

    fn read_bar(&mut self, _bar: u8, offset: u64, size: u8) -> u64 {
        self.read_bar_region(offset, size)
    }

    fn write_bar(&mut self, _bar: u8, offset: u64, size: u8, value: u64) {
        self.write_bar_region(offset, size, value);
    }

    fn read_io(&mut self, _bar: u8, _offset: u64, _size: u8) -> u32 {
        u32::MAX
    }

    fn write_io(&mut self, _bar: u8, _offset: u64, _size: u8, _value: u32) {}
}

/// The virtio PCI functions and their configuration/BAR bus.
#[derive(Debug, Default)]
pub struct Devices {
    bus: Bus<FunctionDevice>,
    notes: VecDeque<String>,
}

impl Devices {
    /// Create an empty virtio PCI bus.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a virtio device at the next bus-0 device number and PCI INTx
    /// line (starting at device 1 and line 16).
    pub fn add(&mut self, device: Box<dyn Device>) -> Result<Address, String> {
        let slot = self.bus.functions().count();
        let line = *super::IRQS
            .get(slot)
            .ok_or_else(|| String::from("no PCI INTx line left for virtio devices"))?;
        let address = Address {
            bus: 0,
            device: (slot + 1) as u8,
            function: 0,
        };
        self.add_at(address, line, device).map(|()| address)
    }

    /// Attach a virtio device at a chosen BDF and INTx line.
    pub fn add_at(
        &mut self,
        address: Address,
        irq_line: u8,
        device: Box<dyn Device>,
    ) -> Result<(), String> {
        self.bus.add(address, FunctionDevice::new(device, irq_line))
    }

    /// Read a mechanism-#1 configuration port.
    pub fn config_read(&self, port: u16, size: u8) -> Option<u32> {
        self.bus.read(port, size)
    }

    /// Write a mechanism-#1 configuration port.
    pub fn config_write(&mut self, port: u16, size: u8, value: u32) -> bool {
        self.bus.write(port, size, value)
    }

    /// Read an enabled PCI memory BAR.
    pub fn mmio_read(&mut self, address: u64, size: u8) -> Option<u64> {
        self.bus.mmio_read(address, size)
    }

    /// Write an enabled PCI memory BAR.
    pub fn mmio_write(&mut self, address: u64, size: u8, value: u64) -> bool {
        self.bus.mmio_write(address, size, value)
    }

    /// Read an enabled PCI I/O BAR.
    pub fn io_read(&mut self, port: u16, size: u8) -> Option<u32> {
        self.bus.io_read(port, size)
    }

    /// Write an enabled PCI I/O BAR.
    pub fn io_write(&mut self, port: u16, size: u8, value: u32) -> bool {
        self.bus.io_write(port, size, value)
    }

    /// Service guest queue work and synchronize line/MSI delivery.
    pub fn service<R: InterruptRouter>(&mut self, ram: &mut dyn GuestRam, router: &mut R) {
        for function in self.bus.functions_mut() {
            if let Err(error) = function.service(ram) {
                self.notes.push_back(error);
            }
            function.update_interrupt(router);
        }
    }

    /// Synchronize interrupt delivery after guest configuration changes.
    pub fn update_interrupts<R: InterruptRouter>(&mut self, router: &mut R) {
        for function in self.bus.functions_mut() {
            function.update_interrupt(router);
        }
    }

    /// A console line completed by a virtio-console function.
    pub fn take_line(&mut self) -> Option<String> {
        self.bus.functions_mut().find_map(FunctionDevice::take_line)
    }

    /// A service error, oldest first.
    pub fn take_note(&mut self) -> Option<String> {
        self.notes.pop_front()
    }

    /// Whether a device needs polling without queue notifications.
    pub fn polled(&self) -> bool {
        self.bus.functions().any(FunctionDevice::polled)
    }

    /// INTx line levels for diagnostic and integration use.
    pub fn irqs(&self) -> impl Iterator<Item = (u8, bool)> + '_ {
        self.bus
            .functions()
            .map(|function| (function.irq_line, function.irq()))
    }

    /// The attached PCI functions, for enumeration and diagnostics.
    pub fn functions(&self) -> impl Iterator<Item = (Address, &Header)> {
        self.bus
            .addressed_functions()
            .map(|(address, function)| (address, function.header()))
    }

    /// The root-bus INTx routes as `(BDF, zero-based pin, GSI)` entries
    /// for the guest's ACPI `_PRT` table.
    pub fn interrupt_routes(&self) -> impl Iterator<Item = (Address, u8, u8)> + '_ {
        self.bus
            .addressed_functions()
            .filter_map(|(address, function)| {
                (address.bus == 0).then_some((
                    address,
                    function.header().identity().interrupt_pin.saturating_sub(1),
                    function.irq_line,
                ))
            })
    }
}

#[inline(never)]
fn read_u64_byte(value: u64, offset: u64) -> u8 {
    if offset < 8 {
        (value >> (offset as u32 * 8)) as u8
    } else {
        0
    }
}

fn update_u32_byte(value: u32, offset: u64, byte: u8) -> u32 {
    let shift = (offset % 4) as u32 * 8;
    let mask = 0xffu32 << shift;
    (value & !mask) | (u32::from(byte) << shift)
}

fn update_u16_byte(value: u16, offset: u64, byte: u8) -> u16 {
    let shift = (offset % 2) as u32 * 8;
    let mask = 0xffu16 << shift;
    (value & !mask) | (u16::from(byte) << shift)
}

fn update_u64_byte(value: u64, offset: u64, byte: u8) -> u64 {
    let shift = (offset % 8) as u32 * 8;
    let mask = 0xffu64 << shift;
    (value & !mask) | (u64::from(byte) << shift)
}

fn read_config_byte(config: &[u8; CONFIG_BYTES], offset: u8) -> u8 {
    offset
        .checked_sub(0x40)
        .and_then(|at| config.get(usize::from(at)))
        .copied()
        .unwrap_or(0)
}

fn update_config_byte(
    config: &mut [u8; CONFIG_BYTES],
    offset: u8,
    preserve: u8,
    value: u8,
    writable: u8,
) {
    if let Some(byte) = offset
        .checked_sub(0x40)
        .and_then(|at| config.get_mut(usize::from(at)))
    {
        *byte = (*byte & preserve) | (value & writable);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lapic::Message;
    use crate::pci::{
        self, capabilities, Address, BarKind, COMMAND_IO, COMMAND_MEMORY, MSI_APIC_BASE,
    };
    use crate::virtio::blk::Blk;
    use crate::virtio::disk::CowDisk;
    use crate::virtio::net::{Link, Net};
    use crate::virtio::testing::{Driver, Ram};
    use crate::virtio::{
        Device as CoreDevice, F_INDIRECT_DESC, F_VERSION_1, INT_CONFIG, STATUS_DRIVER_OK,
    };
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    use std::sync::Mutex;
    extern crate std;
    use std::collections::VecDeque;

    #[derive(Debug, Default)]
    struct Signal {
        fail: bool,
    }

    impl CoreDevice for Signal {
        fn name(&self) -> &'static str {
            "virtio-signal"
        }

        fn id(&self) -> u32 {
            3
        }

        fn features(&self) -> u64 {
            0
        }

        fn queues(&self) -> usize {
            0
        }

        fn config(&self, _offset: u64) -> u8 {
            0
        }

        fn polled(&self) -> bool {
            true
        }

        fn process(
            &mut self,
            _queues: &mut [Queue],
            _ram: &mut dyn GuestRam,
        ) -> Result<bool, String> {
            if self.fail {
                Err(String::from("injected device error"))
            } else {
                Ok(true)
            }
        }
    }

    #[derive(Debug, Default)]
    struct Capture {
        lines: Vec<(u8, bool)>,
        messages: Vec<Message>,
    }

    impl InterruptRouter for Capture {
        fn set_line(&mut self, line: u8, level: bool) {
            self.lines.push((line, level));
        }

        fn send(&mut self, message: Message) {
            self.messages.push(message);
        }
    }

    #[derive(Debug, Default)]
    struct EmptyLink {
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        incoming: VecDeque<Vec<u8>>,
    }

    impl Link for EmptyLink {
        fn send(&mut self, frame: &[u8]) {
            if let Ok(mut sent) = self.sent.lock() {
                sent.push(frame.to_vec());
            }
        }

        fn receive(&mut self) -> Option<Vec<u8>> {
            self.incoming.pop_front()
        }
    }

    fn device_bus(device: Box<dyn CoreDevice>) -> Devices {
        let mut devices = Devices::new();
        assert_eq!(
            devices.add(device),
            Ok(Address {
                bus: 0,
                device: 1,
                function: 0
            })
        );
        devices
    }

    fn write_cfg(devices: &mut Devices, address: Address, offset: u8, size: u8, value: u32) {
        assert!(devices.config_write(pci::ADDRESS_PORT, 4, address.config(offset)));
        assert!(devices.config_write(pci::DATA_PORT + u16::from(offset & 3), size, value,));
    }

    fn read_cfg(devices: &mut Devices, address: Address, offset: u8, size: u8) -> u32 {
        assert!(devices.config_write(pci::ADDRESS_PORT, 4, address.config(offset)));
        devices
            .config_read(pci::DATA_PORT + u16::from(offset & 3), size)
            .unwrap_or(0)
    }

    fn map_bar(devices: &mut Devices, address: Address, base: u32) {
        write_cfg(devices, address, 0x10, 4, base);
        write_cfg(
            devices,
            address,
            4,
            2,
            u32::from(COMMAND_MEMORY | COMMAND_IO | COMMAND_MASTER),
        );
    }

    fn status_write(devices: &mut Devices, base: u64, offset: u64, value: u64) {
        assert!(devices.mmio_write(base + offset, 1, value));
    }

    fn start_transport(devices: &mut Devices, base: u64, features: u64) {
        status_write(devices, base, 0x14, 1);
        status_write(devices, base, 0x14, 3);
        assert!(devices.mmio_write(base + 0x08, 4, 0));
        assert!(devices.mmio_write(base + 0x0c, 4, features as u32 as u64));
        assert!(devices.mmio_write(base + 0x08, 4, 1));
        assert!(devices.mmio_write(base + 0x0c, 4, (features >> 32) as u32 as u64));
        status_write(devices, base, 0x14, 0x0b);
    }

    fn setup_queue(devices: &mut Devices, base: u64, driver: &Driver, queue: u8) {
        assert!(devices.mmio_write(base + 0x16, 2, u64::from(queue)));
        assert!(devices.mmio_write(base + 0x18, 2, u64::from(driver.size)));
        for (offset, address) in [
            (0x20, driver.desc),
            (0x28, driver.avail),
            (0x30, driver.used),
        ] {
            for (byte, value) in address.to_le_bytes().into_iter().enumerate() {
                assert!(devices.mmio_write(base + offset + byte as u64, 1, u64::from(value),));
            }
        }
        assert!(devices.mmio_write(base + 0x1c, 2, 1));
    }

    #[test]
    fn interrupt_routes_describe_root_bus_devices() {
        let mut devices = device_bus(Box::new(Net::new(
            [2, 0, 0, 0, 0, 1],
            Box::new(EmptyLink::default()),
        )));
        assert_eq!(
            devices.add(Box::new(Signal::default())),
            Ok(Address {
                bus: 0,
                device: 2,
                function: 0,
            })
        );
        assert_eq!(
            devices.interrupt_routes().collect::<Vec<_>>(),
            [
                (
                    Address {
                        bus: 0,
                        device: 1,
                        function: 0,
                    },
                    0,
                    16,
                ),
                (
                    Address {
                        bus: 0,
                        device: 2,
                        function: 0,
                    },
                    0,
                    17,
                ),
            ]
        );

        let mut downstream = Devices::new();
        assert!(downstream
            .add_at(
                Address {
                    bus: 1,
                    device: 1,
                    function: 0,
                },
                23,
                Box::new(Signal::default()),
            )
            .is_ok());
        assert_eq!(downstream.interrupt_routes().count(), 0);
    }

    #[test]
    fn unknown_pci_identity_uses_generic_class() {
        let identity = pci_identity(4);
        assert_eq!(
            (
                identity.device,
                identity.class,
                identity.subclass,
                identity.subsystem_device,
            ),
            (0x1044, 0xff, 0, 4)
        );
    }

    #[test]
    fn ids_capabilities_bar_and_command_decode() {
        let mut devices = device_bus(Box::new(Net::new(
            [2, 0, 0, 0, 0, 1],
            Box::new(EmptyLink::default()),
        )));
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        assert_eq!(devices.config_read(pci::ADDRESS_PORT, 4), Some(0));
        assert_eq!(devices.config_read(pci::ADDRESS_PORT, 3), None);
        assert!(!devices.config_write(pci::ADDRESS_PORT, 3, 0));
        assert_eq!(read_cfg(&mut devices, address, 0, 4), 0x1041_1af4);
        assert_eq!(read_cfg(&mut devices, address, 0x0b, 1), 2);
        assert_eq!(read_cfg(&mut devices, address, 0x0a, 1), 0);
        assert_eq!(
            read_cfg(&mut devices, address, 0x34, 1),
            u32::from(MSI_CAPABILITY)
        );
        let caps: Vec<_> =
            capabilities(devices.bus.functions().next().expect("function")).collect();
        assert_eq!(
            caps.iter().map(|cap| cap.id).collect::<Vec<_>>(),
            [5, 9, 9, 9, 9]
        );
        assert_eq!(
            caps.iter().map(|cap| cap.offset).collect::<Vec<_>>(),
            [0x40, 0x50, 0x60, 0x74, 0x84]
        );
        assert_eq!(
            read_cfg(&mut devices, address, NOTIFY_CAPABILITY + 8, 4),
            0x100
        );
        assert_eq!(
            read_cfg(&mut devices, address, NOTIFY_CAPABILITY + 12, 4),
            0x100
        );
        assert_eq!(
            read_cfg(&mut devices, address, NOTIFY_CAPABILITY + 16, 4),
            2
        );
        assert_eq!(read_cfg(&mut devices, address, 0x10, 4), 0);
        write_cfg(&mut devices, address, 0x10, 4, u32::MAX);
        assert_eq!(read_cfg(&mut devices, address, 0x10, 4), 0xffff_f000);
        write_cfg(&mut devices, address, 0x10, 4, 0xfeb0_0000);
        assert_eq!(devices.mmio_read(0xfeb0_0000, 4), None);
        write_cfg(&mut devices, address, 4, 2, u32::from(COMMAND_MEMORY));
        assert_eq!(devices.mmio_read(0xfeb0_0000, 4), Some(0));
        assert_eq!(devices.mmio_read(0xfeb0_1000, 1), None);
        assert!(!devices.mmio_write(0xfeb0_1000, 1, 0));
        assert_eq!(devices.io_read(0xfeb0_0000u64 as u16, 4), None);
        assert!(!devices.io_write(0, 1, 0));
        assert_eq!(devices.config_read(pci::DATA_PORT, 4), Some(0x0010_0002));
        assert_eq!(devices.config_read(0xcf7, 4), None);
        assert_eq!(devices.config_read(pci::ADDRESS_PORT, 1), Some(4));
        assert_eq!(devices.functions().count(), 1);
        assert!(!devices.config_write(0xcf7, 4, 0));
        assert!(devices.config_write(pci::ADDRESS_PORT, 1, 0));
        write_cfg(&mut devices, address, 4, 2, u32::from(COMMAND_IO));
        assert_eq!(devices.mmio_read(0xfeb0_0000, 4), None);
        assert_eq!(devices.io_read(0x1000, 1), None);
    }

    #[test]
    fn common_configuration_feature_negotiation_and_queues() {
        let mut devices = device_bus(Box::new(Net::new(
            [2, 0, 0, 0, 0, 1],
            Box::new(EmptyLink::default()),
        )));
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        map_bar(&mut devices, address, 0xfeb0_0000);
        let base = 0xfeb0_0000;
        assert_eq!(
            devices.mmio_read(base + 4, 4),
            Some(u64::from(0x1001_0020u32))
        );
        assert_eq!(devices.mmio_read(base + 0x12, 2), Some(2));
        assert_eq!(devices.mmio_read(base + 0x10, 2), Some(u64::from(u16::MAX)));
        assert_eq!(devices.mmio_read(base + 0x1a, 2), Some(u64::from(u16::MAX)));
        assert_eq!(devices.mmio_read(base + 0x15, 1), Some(0));
        assert_eq!(
            devices.mmio_read(base + 0x18, 2),
            Some(u64::from(QUEUE_MAX))
        );
        assert_eq!(devices.mmio_read(base + 0x38, 1), Some(0));
        assert_eq!(devices.mmio_read(base + 0x1e, 2), Some(0));
        assert_eq!(devices.mmio_read(base + 0x0c, 4), Some(0));
        assert_eq!(devices.mmio_read(base + 0x14, 4), Some(0));
        assert!(devices.mmio_write(base + 0x14, 1, 1));
        assert!(devices.mmio_write(base + 0x14, 1, 3));
        assert!(devices.mmio_write(base, 4, 0));
        assert_eq!(
            devices.mmio_read(base + 0x04, 4),
            Some(u64::from(0x1001_0020u32))
        );
        assert!(devices.mmio_write(base, 4, 1));
        assert_eq!(devices.mmio_read(base + 0x04, 4), Some(1));
        assert!(devices.mmio_write(base, 4, 0));
        assert!(devices.mmio_write(base + 0x08, 4, 0));
        assert!(devices.mmio_write(base + 0x0c, 4, (1 << 5) | (1 << 28)));
        assert!(devices.mmio_write(base + 0x08, 4, 1));
        assert!(devices.mmio_write(base + 0x0c, 4, 1));
        assert!(devices.mmio_write(base + 0x14, 1, 0x0b));
        assert_eq!(devices.mmio_read(base + 0x14, 1), Some(0x0b));
        assert!(devices.mmio_write(base + 0x16, 2, 1));
        assert_eq!(devices.mmio_read(base + 0x18, 2), Some(QUEUE_MAX.into()));
        assert_eq!(devices.mmio_read(base + 0x1e, 2), Some(NOTIFY_STRIDE));
        assert_eq!(devices.mmio_read(base + 0x1c, 2), Some(0));
        assert!(devices.mmio_write(base + 0x18, 2, 8));
        assert_eq!(devices.mmio_read(base + 0x18, 2), Some(8));
        assert!(devices.mmio_write(base + 0x20, 4, 0x1000));
        assert!(devices.mmio_write(base + 0x24, 4, 0));
        assert!(devices.mmio_write(base + 0x28, 4, 0x2000));
        assert!(devices.mmio_write(base + 0x30, 4, 0x3000));
        assert!(devices.mmio_write(base + 0x1c, 2, 1));
        assert_eq!(devices.mmio_read(base + 0x1c, 2), Some(1));
        assert_eq!(devices.mmio_read(base + 0x20, 8), Some(0x1000));
        assert_eq!(devices.mmio_read(base + 0x28, 8), Some(0x2000));
        assert_eq!(devices.mmio_read(base + 0x30, 8), Some(0x3000));
        assert!(devices.mmio_write(base + 0x20, 8, 0x1_0000_1000));
        assert_eq!(devices.mmio_read(base + 0x20, 8), Some(0x1_0000_1000));
        assert!(devices.mmio_write(base + 0x16, 2, 7));
        assert_eq!(devices.mmio_read(base + 0x18, 2), Some(0));
        assert_eq!(devices.mmio_read(base + 0x1c, 2), Some(0));
        assert_eq!(devices.mmio_read(base + 0x36, 1), Some(0));
        assert!(devices.mmio_write(base + 0x14, 1, 0));
        assert_eq!(devices.mmio_read(base + 0x14, 1), Some(0));
        assert!(devices.mmio_write(base + 0x14, 1, 3));
        assert!(devices.mmio_write(base + 0x08, 4, 0));
        assert!(devices.mmio_write(base + 0x0c, 4, 1 << 28));
        assert!(devices.mmio_write(base + 0x08, 4, 1));
        assert!(devices.mmio_write(base + 0x0c, 4, 1));
        assert!(devices.mmio_write(base + 0x14, 1, 0x0b));
        assert!(devices.mmio_write(base + 0x08, 4, 2));
        let before = devices
            .bus
            .functions()
            .next()
            .map(|function| function.transport.driver_features);
        assert!(devices.mmio_write(base + 0x0c, 4, u64::from(u32::MAX)));
        assert_eq!(
            devices
                .bus
                .functions()
                .next()
                .map(|function| function.transport.driver_features),
            before
        );
        assert!(devices.mmio_write(base + NOTIFY_OFFSET, 2, 1));
        assert_eq!(
            devices
                .bus
                .functions()
                .next()
                .map(|function| function.transport.queue_sel),
            Some(1)
        );
    }

    #[test]
    fn block_queue_notify_isr_and_msi_delivery() {
        let image: &'static [u8] = Box::leak(alloc::vec![0x5a; 4096].into_boxed_slice());
        let arena = Box::new(alloc::vec![0; 4096]);
        let block = Blk::new(CowDisk::new(image, arena));
        let mut devices = device_bus(Box::new(block));
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        map_bar(&mut devices, address, 0xfeb0_0000);
        let base = 0xfeb0_0000;
        start_transport(&mut devices, base, F_VERSION_1 | F_INDIRECT_DESC);
        let mut driver = Driver::new(8);
        setup_queue(&mut devices, base, &driver, 0);
        status_write(&mut devices, base, 0x14, u64::from(STATUS_DRIVER_OK | 0x0b));
        let mut ram = Ram::new(0x10000);
        let mut request = Vec::new();
        request.extend_from_slice(&0u32.to_le_bytes());
        request.extend_from_slice(&0u32.to_le_bytes());
        request.extend_from_slice(&0u64.to_le_bytes());
        ram.put(0x8000, &request);
        driver.chain(
            &mut ram,
            0,
            &[(0x8000, 16, false), (0x9000, 512, true), (0xa000, 1, true)],
        );
        let mut router = Capture::default();
        assert!(devices.mmio_write(base + NOTIFY_OFFSET, 2, 0));
        devices.service(&mut ram, &mut router);
        assert_eq!(ram.get(0x9000, 512), [0x5a; 512]);
        assert_eq!(ram.get(0xa000, 1), [0]);
        assert_eq!(driver.used(&ram), [(0, 513)]);
        assert_eq!(devices.irqs().collect::<Vec<_>>(), [(16, true)]);
        assert_eq!(router.lines, [(16, true)]);
        assert_ne!(
            read_cfg(&mut devices, address, 0x06, 2) & u32::from(crate::pci::STATUS_INTERRUPT),
            0
        );
        assert_eq!(devices.mmio_read(base + ISR_OFFSET, 1), Some(1));
        devices.update_interrupts(&mut router);
        assert_eq!(router.lines, [(16, true), (16, false)]);
        assert_eq!(
            read_cfg(&mut devices, address, 0x06, 2) & u32::from(crate::pci::STATUS_INTERRUPT),
            0
        );
        assert_eq!(devices.mmio_read(base + ISR_OFFSET, 1), Some(0));

        let msi_address = MSI_APIC_BASE;
        for (index, byte) in msi_address.to_le_bytes().into_iter().enumerate() {
            write_cfg(
                &mut devices,
                address,
                MSI_CAPABILITY + 4 + index as u8,
                1,
                u32::from(byte),
            );
        }
        write_cfg(&mut devices, address, MSI_CAPABILITY + 12, 2, 0x45);
        write_cfg(&mut devices, address, MSI_CAPABILITY + 2, 2, 0x81);
        let mut next_request = Vec::new();
        next_request.extend_from_slice(&0u32.to_le_bytes());
        next_request.extend_from_slice(&0u32.to_le_bytes());
        next_request.extend_from_slice(&1u64.to_le_bytes());
        ram.put(0x8100, &next_request);
        driver.chain(
            &mut ram,
            3,
            &[(0x8100, 16, false), (0x9200, 512, true), (0xa001, 1, true)],
        );
        assert!(devices.mmio_write(base + NOTIFY_OFFSET, 2, 0));
        devices.service(&mut ram, &mut router);
        assert_eq!(
            router.messages.last().map(|message| message.vector),
            Some(0x45)
        );
        assert_eq!(
            router.messages.last().map(|message| message.destination),
            Some(crate::lapic::Destination::Physical(0))
        );
        assert_eq!(devices.mmio_read(base + ISR_OFFSET, 1), Some(1));
        devices.update_interrupts(&mut router);
        assert_eq!(router.messages.len(), 1);
        assert_eq!(devices.mmio_read(base + ISR_OFFSET, 1), Some(0));

        write_cfg(
            &mut devices,
            address,
            4,
            2,
            u32::from(COMMAND_MEMORY | COMMAND_INTERRUPT_DISABLE),
        );
        assert!(devices.mmio_write(base + NOTIFY_OFFSET, 2, 0));
        devices.service(&mut ram, &mut router);
        assert_eq!(devices.take_note(), None);
    }

    #[test]
    fn network_device_config_and_polling() {
        let wire = EmptyLink::default();
        let sent = Arc::clone(&wire.sent);
        let net = Net::new([2, 0x6a, 0x6f, 0x73, 0, 1], Box::new(wire));
        let mut devices = device_bus(Box::new(net));
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        map_bar(&mut devices, address, 0xfeb0_0000);
        assert!(devices.polled());
        assert_eq!(devices.mmio_read(0xfeb0_0300, 6), Some(0x0100_736f_6a02));
        assert_eq!(devices.mmio_read(0xfeb0_0306, 1), Some(1));
        assert_eq!(devices.mmio_read(0xfeb0_0400, 1), Some(0));
        assert_eq!(devices.mmio_read(0xfeb0_0200, 4), Some(0));
        assert!(devices.mmio_write(0xfeb0_0200, 1, u64::from(INT_CONFIG)));
        let mut ram = Ram::new(0x10000);
        let mut router = Capture::default();
        devices.service(&mut ram, &mut router);
        assert_eq!(devices.take_note(), None);
        assert_eq!(devices.take_line(), None);
        assert!(sent.lock().is_ok_and(|frames| frames.is_empty()));
        assert_eq!(read_cfg(&mut devices, address, 0x3d, 1), 1);
    }

    #[test]
    fn config_writes_and_router_transitions() {
        let mut devices = device_bus(Box::new(Signal::default()));
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        map_bar(&mut devices, address, 0xfeb0_0000);
        let base = 0xfeb0_0000;
        let mut ram = Ram::new(0x10000);
        let mut router = Capture::default();
        start_transport(&mut devices, base, F_VERSION_1);
        status_write(&mut devices, base, 0x14, 0xf);
        assert!(devices.mmio_write(base + NOTIFY_OFFSET + 2, 2, 1));
        devices.service(&mut ram, &mut router);
        assert_eq!(devices.take_note(), None);
        assert_eq!(devices.take_line(), None);
        assert_eq!(router.lines, [(16, true)]);
        write_cfg(
            &mut devices,
            address,
            4,
            2,
            u32::from(COMMAND_MEMORY | COMMAND_INTERRUPT_DISABLE),
        );
        devices.update_interrupts(&mut router);
        assert_eq!(router.lines, [(16, true), (16, false)]);
        write_cfg(&mut devices, address, 4, 2, u32::from(COMMAND_MEMORY));
        devices.update_interrupts(&mut router);
        assert_eq!(router.lines, [(16, true), (16, false), (16, true)]);
        status_write(&mut devices, base, 0x14, 0);
        devices.update_interrupts(&mut router);
        assert_eq!(router.lines.last(), Some(&(16, false)));
        assert!(!devices.config_write(pci::DATA_PORT, 3, 0));
        assert_eq!(devices.config_read(pci::DATA_PORT, 3), None);
        assert_eq!(devices.io_read(0, 3), None);
        assert!(!devices.io_write(0, 3, 0));

        let mut empty = Devices::new();
        let mut empty_ram = Ram::new(0x1000);
        let mut empty_interrupts = crate::interrupts::Interrupts::new(1_000_000_000);
        empty.service(&mut empty_ram, &mut empty_interrupts);
        assert_eq!(empty.functions().count(), 0);
        assert!(!empty.polled());
        assert!(empty.irqs().next().is_none());
        let mut too_many = Devices::new();
        for _ in 0..8 {
            assert!(too_many
                .add(Box::new(Net::new(
                    [2, 0, 0, 0, 0, 1],
                    Box::new(EmptyLink::default()),
                )))
                .is_ok());
        }
        assert_eq!(
            too_many.add(Box::new(Net::new(
                [2, 0, 0, 0, 0, 1],
                Box::new(EmptyLink::default()),
            ))),
            Err(String::from("no PCI INTx line left for virtio devices"))
        );

        let mut duplicate = Devices::new();
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        let unrelated = Address {
            device: 2,
            ..address
        };
        duplicate
            .add_at(unrelated, 18, Box::new(Signal::default()))
            .unwrap();
        duplicate
            .add_at(address, 16, Box::new(Signal::default()))
            .unwrap();
        assert_eq!(
            duplicate.add_at(address, 16, Box::new(Signal::default())),
            Err(String::from("PCI 00:01.0 is already occupied"))
        );
        let function_one = Address {
            function: 1,
            ..address
        };
        duplicate
            .add_at(function_one, 17, Box::new(Signal::default()))
            .unwrap();
        assert_eq!(read_cfg(&mut duplicate, address, 0x0e, 1), 0x80);
        assert_eq!(read_cfg(&mut duplicate, function_one, 0x0e, 1), 0x80);
    }

    #[test]
    fn invalid_setup_and_unusual_config_accesses() {
        assert!(Bar::memory32(0, false).is_none());
        let mut function = FunctionDevice::new(Box::new(Signal::default()), 16);
        function.install(0x3f, &[0xaa]);
        function.install(0x90, &[0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
        assert_eq!(function.config_byte(0x3f), 0);
        assert_eq!(function.config_byte(0x93), 0xdd);
        assert_eq!(read_config_byte(&function.config, 0x3f), 0);
        assert_eq!(read_config_byte(&function.config, 0x94), 0);
        update_config_byte(&mut function.config, 0x40, 0, 0x0a, u8::MAX);
        update_config_byte(&mut function.config, 0x3f, 0, u8::MAX, u8::MAX);
        update_config_byte(&mut function.config, 0x94, 0, u8::MAX, u8::MAX);
        assert_eq!(function.config_byte(0x40), 0x0a);
        assert_eq!(function.read_common_byte(0x38), 0);
        assert_eq!(function.read_bar_region(NOTIFY_OFFSET, 1), 0);
        function.transport.queue_sel = u32::MAX;
        function.transport.driver_features_sel = 0x0302_0100;
        assert_eq!(function.read_common_byte(0x08), 0x00);
        assert_eq!(function.read_common_byte(0x09), 0x01);
        assert_eq!(function.read_common_byte(0x0a), 0x02);
        assert_eq!(function.read_common_byte(0x0b), 0x03);
        for offset in [0x18, 0x1c, 0x20, 0x28, 0x30] {
            function.write_common_byte(offset, 0xff);
        }
        function.write_config_byte(MSI_CAPABILITY + 3, 0xff);
        assert_eq!(function.config_byte(MSI_CAPABILITY + 2), MSI_64BIT);
        function.write_config_byte(MSI_CAPABILITY + 14, 0xff);
        assert_eq!(function.config_byte(MSI_CAPABILITY + 14), 0);
        assert_eq!(function.read_bar_region(u64::MAX, 2), 0);
        function.write_bar_region(u64::MAX, 2, u64::MAX);
        assert_eq!(function.read_bar_region(0x250, 1), 0);
        function.write_bar_region(0x250, 1, 0xff);
        function.write_bar_region(DEVICE_CONFIG_OFFSET, 1, 0xff);
        function
            .header_mut()
            .set_bar(1, Bar::io(0x10).unwrap())
            .unwrap();
        function.header_mut().write_standard(0x04, COMMAND_IO as u8);
        assert_eq!(function.read_io(1, 0, 4), u32::MAX);
        function.write_io(1, 0, 4, 0);

        let signal = Signal::default();
        assert_eq!(signal.name(), "virtio-signal");
        assert_eq!(signal.id(), 3);
        assert_eq!(signal.features(), 0);
        assert_eq!(signal.queues(), 0);
        assert_eq!(signal.config(0), 0);
        assert!(signal.polled());
        let mut broken = Signal { fail: true };
        let mut ram = Ram::new(0x1000);
        assert_eq!(
            broken.process(&mut [], &mut ram),
            Err(String::from("injected device error"))
        );

        let mut link = EmptyLink::default();
        link.send(&[1, 2, 3]);
        assert_eq!(link.receive(), None);
        assert!(link
            .sent
            .lock()
            .is_ok_and(|frames| frames.as_slice() == [&[1, 2, 3]]));

        let poisoned = link.sent.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the test mutex");
        })
        .join();
        link.send(&[4]);
    }

    #[test]
    fn bus_master_gates_guest_memory_access() {
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        let mut devices = device_bus(Box::new(Signal { fail: true }));
        write_cfg(&mut devices, address, 0x10, 4, 0xfeb0_0000);
        write_cfg(&mut devices, address, 4, 2, u32::from(COMMAND_MEMORY));
        let base = 0xfeb0_0000;
        start_transport(&mut devices, base, F_VERSION_1);
        status_write(&mut devices, base, 0x14, u64::from(STATUS_DRIVER_OK | 0x0b));
        assert!(devices.mmio_write(base + NOTIFY_OFFSET, 2, 0));
        let mut ram = Ram::new(0x10000);
        let mut router = Capture::default();
        devices.service(&mut ram, &mut router);
        assert_eq!(devices.take_note(), None);
        write_cfg(
            &mut devices,
            address,
            4,
            2,
            u32::from(COMMAND_MEMORY | COMMAND_MASTER),
        );
        assert!(devices.mmio_write(base + NOTIFY_OFFSET, 2, 0));
        devices.service(&mut ram, &mut router);
        assert_eq!(
            devices.take_note(),
            Some(String::from(
                "virtio-signal: injected device error; the device needs a reset"
            ))
        );
    }

    #[test]
    fn invalid_msi_address_and_service_errors_are_reported() {
        let address = Address {
            bus: 0,
            device: 1,
            function: 0,
        };
        let mut devices = device_bus(Box::new(Signal::default()));
        map_bar(&mut devices, address, 0xfeb0_0000);
        let base = 0xfeb0_0000;
        start_transport(&mut devices, base, F_VERSION_1);
        status_write(&mut devices, base, 0x14, 0x0f);
        write_cfg(&mut devices, address, MSI_CAPABILITY + 4, 4, 0xfd00_0000);
        write_cfg(&mut devices, address, MSI_CAPABILITY + 12, 2, 0x55);
        write_cfg(&mut devices, address, MSI_CAPABILITY + 2, 2, 0x81);
        let mut ram = Ram::new(0x10000);
        let mut router = Capture::default();
        devices.service(&mut ram, &mut router);
        assert!(router.messages.is_empty());
        assert!(router.lines.is_empty());

        let mut failing = device_bus(Box::new(Signal { fail: true }));
        map_bar(&mut failing, address, 0xfeb0_0000);
        status_write(&mut failing, base, 0x14, 0x0f);
        failing.service(&mut ram, &mut router);
        assert_eq!(
            failing.take_note(),
            Some(String::from(
                "virtio-signal: injected device error; the device needs a reset"
            ))
        );
    }

    #[test]
    fn utility_byte_operations_and_status_bits() {
        assert_eq!(read_u64_byte(0x0807_0605_0403_0201, 0), 1);
        assert_eq!(read_u64_byte(0x0807_0605_0403_0201, 7), 8);
        assert_eq!(read_u64_byte(0x0807_0605_0403_0201, 8), 0);
        assert_eq!(update_u32_byte(0, 0, 0xaa), 0xaa);
        assert_eq!(update_u32_byte(0, 3, 0xaa), 0xaa00_0000);
        assert_eq!(update_u16_byte(0, 0, 0xaa), 0xaa);
        assert_eq!(update_u16_byte(0, 1, 0xaa), 0xaa00);
        assert_eq!(update_u64_byte(0, 7, 0xaa), 0xaa00_0000_0000_0000);
        assert_eq!(update_u64_byte(0, 8, 0xaa), 0xaa);

        assert_eq!(
            BarKind::Memory32,
            Bar::memory32(0x1000, false).unwrap().kind()
        );
    }
}
