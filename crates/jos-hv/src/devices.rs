// SPDX-License-Identifier: BSD-3-Clause
//! The virtio devices each Linux VM gets ([`jos_hv::virtio`]): a disk
//! (if present), a console, and only the explicitly assigned network
//! interfaces. The shared switch enforces the network roles and segments
//! configured in `\EFI\JUANITOS\VMS`.
//!
//! The disk image is read into memory while the firmware can still read
//! files, once for every VM: each VM sees its own copy-on-write view of
//! it, and what a VM writes lasts as long as the VM (there is no storage
//! driver to write it back with).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

use jos_hv::layout::PAGE;
use jos_hv::policy::{PortRole, MAX_PORTS};
use jos_hv::sched::NetworkPort;
use jos_hv::switch::{ConfigError, Switch};
use jos_hv::virtio::blk::Blk;
use jos_hv::virtio::console::Console;
use jos_hv::virtio::disk::CowDisk;
use jos_hv::virtio::net::{Link, Net};
use jos_hv::virtio::pci::Devices as PciDevices;
use jos_hv::virtio::Devices;
use uefi::boot::{self, AllocateType, MemoryType};
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode};
use uefi::CStr16;

use crate::mem::PhysMemory;
use crate::sync::SpinLock;

const DISK_FILE: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\GUEST\\DISK");
/// The most a VM may write to its disk (its copies of the chunks it
/// changed).
const OVERLAY_MAX: u64 = 64 << 20;
/// Where the image goes: below 4 GiB, which the kernel's identity map
/// always covers.
const BELOW_4G: u64 = 0xffff_ffff;

/// The disk image from the boot volume, if there is one. Must run
/// before boot services end.
pub(crate) fn load_disk() -> Result<Option<&'static [u8]>, String> {
    let Ok(mut fs) = boot::get_image_file_system(boot::image_handle()) else {
        return Ok(None);
    };
    let mut root = fs
        .open_volume()
        .map_err(|e| alloc::format!("opening the boot volume: {e:?}"))?;
    let Ok(handle) = root.open(DISK_FILE, FileMode::Read, FileAttribute::empty()) else {
        return Ok(None);
    };
    let mut file = handle
        .into_regular_file()
        .ok_or_else(|| alloc::format!("{DISK_FILE} is a directory"))?;
    let size = file
        .get_boxed_info::<FileInfo>()
        .map_err(|e| alloc::format!("{DISK_FILE}: {e:?}"))?
        .file_size();
    if size == 0 {
        return Ok(None);
    }
    let len = usize::try_from(size).map_err(|_| alloc::format!("{DISK_FILE}: too large"))?;
    let pages = len.div_ceil(PAGE as usize);
    let at = boot::allocate_pages(
        AllocateType::MaxAddress(BELOW_4G),
        MemoryType::LOADER_DATA,
        pages,
    )
    .map_err(|e| alloc::format!("{DISK_FILE}: no memory for {} MiB: {e:?}", size >> 20))?;
    // SAFETY: the pages were just allocated for this and are kept for
    // good (LOADER_DATA outlives the boot services); nothing else
    // refers to them.
    let image: &'static mut [u8] = unsafe { core::slice::from_raw_parts_mut(at.as_ptr(), len) };
    let mut done = 0;
    while let Some(rest) = image.get_mut(done..).filter(|r| !r.is_empty()) {
        match file.read(rest) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) => return Err(alloc::format!("reading {DISK_FILE}: {e:?}")),
        }
    }
    if done != len {
        return Err(alloc::format!("{DISK_FILE}: read {done} of {len} bytes"));
    }
    Ok(Some(image))
}

/// The qubes' isolated switch, shared by processors and external network
/// backends. Receive counts are cached outside the lock so idle cards can
/// poll cheaply.
pub struct Hub {
    switch: SpinLock<Switch>,
    waiting: Vec<AtomicUsize>,
    external: Vec<bool>,
}

impl Hub {
    /// Build the switch from explicit global port IDs. Guest interfaces are
    /// pinned to their configured MAC; external ports are available to a
    /// host-side backend through [`Hub::send_external`] and
    /// [`Hub::receive_external`].
    pub fn new(network: &[NetworkPort]) -> Result<&'static Hub, String> {
        let mut switch = Switch::new(MAX_PORTS);
        let mut configured = alloc::vec![false; MAX_PORTS];
        let mut external = alloc::vec![false; MAX_PORTS];
        for port in network {
            let Some(seen) = configured.get_mut(port.switch_port) else {
                return Err(alloc::format!(
                    "network switch port {} is out of range",
                    port.switch_port
                ));
            };
            if *seen {
                return Err(alloc::format!(
                    "network switch port {} is configured twice",
                    port.switch_port
                ));
            }
            *seen = true;
            match (port.vm, port.config.mac(), port.config.role()) {
                (Some(_), Some(_), Some(_)) => {}
                (None, None, Some(PortRole::Upstream)) => {
                    if let Some(upstream) = external.get_mut(port.switch_port) {
                        *upstream = true;
                    }
                }
                _ => {
                    return Err(alloc::format!(
                        "network switch port {} has an inconsistent endpoint",
                        port.switch_port
                    ))
                }
            }
            switch
                .set_port(port.switch_port, port.config)
                .map_err(|error: ConfigError| {
                    alloc::format!("network switch port {}: {error:?}", port.switch_port)
                })?;
        }
        Ok(Box::leak(Box::new(Hub {
            switch: SpinLock::new(switch),
            waiting: (0..MAX_PORTS).map(|_| AtomicUsize::new(0)).collect(),
            external,
        })))
    }

    fn refresh(&self, switch: &Switch) {
        for (port, count) in self.waiting.iter().enumerate() {
            count.store(switch.waiting(port), Ordering::Release);
        }
    }

    /// Inject a frame received from the external backend on `port`.
    /// Returns `false` if that switch port is not an external endpoint.
    pub fn send_external(&self, port: usize, frame: &[u8]) -> bool {
        if !self.external.get(port).is_some_and(|external| *external) {
            return false;
        }
        let mut switch = self.switch.lock();
        switch.send(port, frame);
        self.refresh(&switch);
        true
    }

    /// Take a frame queued for external backend `port`.
    pub fn receive_external(&self, port: usize) -> Option<Vec<u8>> {
        if !self.external.get(port).is_some_and(|external| *external) {
            return None;
        }
        let count = self.waiting.get(port)?;
        if count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut switch = self.switch.lock();
        let frame = switch.receive(port);
        count.store(switch.waiting(port), Ordering::Release);
        frame
    }
}

/// A VM's port on the hub.
struct Port {
    hub: &'static Hub,
    port: usize,
}

impl fmt::Debug for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "switch port {}", self.port)
    }
}

impl Link for Port {
    fn send(&mut self, frame: &[u8]) {
        let mut switch = self.hub.switch.lock();
        switch.send(self.port, frame);
        self.hub.refresh(&switch);
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        let count = self.hub.waiting.get(self.port)?;
        if count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut switch = self.hub.switch.lock();
        let frame = switch.receive(self.port);
        count.store(switch.waiting(self.port), Ordering::Release);
        frame
    }
}

/// Which virtio transport this guest uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeviceBus {
    Mmio,
    Pci,
}

/// VM `index`'s disk and explicitly configured network cards, on the
/// selected transport. Only MMIO guests get the Linux virtio-console.
pub(crate) fn for_vm(
    pm: &mut PhysMemory,
    index: usize,
    disk: Option<&'static [u8]>,
    network: &[NetworkPort],
    hub: Option<&'static Hub>,
    bus: DeviceBus,
) -> Result<(Devices, PciDevices), String> {
    let mut devices = Devices::new();
    let mut pci = PciDevices::new();
    if let Some(image) = disk {
        let bytes = (image.len() as u64).next_multiple_of(PAGE).min(OVERLAY_MAX);
        let at = pm
            .alloc_zeroed(bytes / PAGE, PAGE)
            .map_err(|e| alloc::format!("disk overlay: {e}"))?;
        let len = usize::try_from(bytes).map_err(|_| String::from("disk overlay too large"))?;
        // SAFETY: the frames were just taken for this VM's overlay, are
        // identity-mapped and never handed out again.
        let arena = unsafe { core::slice::from_raw_parts_mut(at as *mut u8, len) };
        let block = Box::new(Blk::new(CowDisk::new(image, Box::new(arena))));
        match bus {
            DeviceBus::Mmio => {
                devices.add(block)?;
            }
            DeviceBus::Pci => {
                pci.add(block)?;
            }
        }
    }
    if bus == DeviceBus::Mmio {
        devices.add(Box::new(Console::new()))?;
    }
    let mut interfaces: Vec<&NetworkPort> = network
        .iter()
        .filter(|port| port.vm == Some(index))
        .collect();
    interfaces.sort_by_key(|port| port.device);
    if !interfaces.is_empty() && hub.is_none() {
        return Err(alloc::format!("VM {index} has network cards but no switch"));
    }
    for interface in interfaces {
        let Some(mac) = interface.config.mac() else {
            return Err(alloc::format!(
                "VM {index} network card {} has no pinned MAC",
                interface.device
            ));
        };
        let Some(hub) = hub else {
            return Err(alloc::format!(
                "VM {index} network card {} has no switch",
                interface.device
            ));
        };
        let network = Box::new(Net::new(
            mac,
            Box::new(Port {
                hub,
                port: interface.switch_port,
            }),
        ));
        match bus {
            DeviceBus::Mmio => {
                devices.add(network)?;
            }
            DeviceBus::Pci => {
                pci.add(network)?;
            }
        }
    }
    Ok((devices, pci))
}
