// SPDX-License-Identifier: BSD-3-Clause
//! The virtio devices each Linux VM gets ([`jos_hv::virtio`]): a disk
//! (if the boot volume has an image), a console, and, with more than
//! one VM, a network card on the switch the VMs share.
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
use jos_hv::switch::Switch;
use jos_hv::virtio::blk::Blk;
use jos_hv::virtio::console::Console;
use jos_hv::virtio::disk::CowDisk;
use jos_hv::virtio::net::{Link, Net};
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
pub fn load_disk() -> Result<Option<&'static [u8]>, String> {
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

/// The VMs' switch, shared by the processors. Each port's count of
/// waiting frames is kept outside the lock, so a card with nothing to
/// receive does not have to take it every time it is polled.
pub struct Hub {
    switch: SpinLock<Switch>,
    waiting: Vec<AtomicUsize>,
}

impl Hub {
    pub fn new(ports: usize) -> &'static Hub {
        Box::leak(Box::new(Hub {
            switch: SpinLock::new(Switch::new(ports)),
            waiting: (0..ports).map(|_| AtomicUsize::new(0)).collect(),
        }))
    }

    fn refresh(&self, switch: &Switch) {
        for (port, count) in self.waiting.iter().enumerate() {
            count.store(switch.waiting(port), Ordering::Release);
        }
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

/// VM `index`'s devices: a disk on `disk`, with its overlay from `pm`;
/// the console; a network card on port `index` of `hub`.
pub fn for_vm(
    pm: &mut PhysMemory,
    index: usize,
    disk: Option<&'static [u8]>,
    hub: Option<&'static Hub>,
) -> Result<Devices, String> {
    let mut devices = Devices::new();
    if let Some(image) = disk {
        let bytes = (image.len() as u64).next_multiple_of(PAGE).min(OVERLAY_MAX);
        let at = pm
            .alloc_zeroed(bytes / PAGE, PAGE)
            .map_err(|e| alloc::format!("disk overlay: {e}"))?;
        let len = usize::try_from(bytes).map_err(|_| String::from("disk overlay too large"))?;
        // SAFETY: the frames were just taken for this VM's overlay, are
        // identity-mapped and never handed out again.
        let arena = unsafe { core::slice::from_raw_parts_mut(at as *mut u8, len) };
        devices.add(Box::new(Blk::new(CowDisk::new(image, Box::new(arena)))))?;
    }
    devices.add(Box::new(Console::new()))?;
    if let Some(hub) = hub {
        let mac = [0x02, 0x6a, 0x6f, 0x73, 0x00, index as u8];
        devices.add(Box::new(Net::new(mac, Box::new(Port { hub, port: index }))))?;
    }
    Ok(devices)
}
