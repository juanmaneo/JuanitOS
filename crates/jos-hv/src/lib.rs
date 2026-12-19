// SPDX-License-Identifier: BSD-3-Clause
//! The hardware-independent half of `jos-hv`, the JuanitOS hypervisor
//! kernel: everything that is plain arithmetic on the values the
//! virtualisation extensions hand us, so it can be unit-tested on the
//! development host. `main.rs` and its modules wire this to the firmware,
//! the CPU and the guest.
//!
//! What lives here:
//!
//! - [`acpi`]: the machine's processors, from the firmware's MADT;
//! - [`ctrl`]: fitting the VMX controls we want into what the CPU allows;
//! - [`decode`]: the exit qualification of VM exits (I/O ports, control
//!   registers) in both the Intel and the AMD encoding;
//! - [`cpuid`]: the CPUID the guest sees;
//! - [`msr`]: the model-specific registers the guest sees, and the
//!   checks on the control-register and EFER writes that switch modes;
//! - [`layout`]: physical memory (the firmware memory map, page-table
//!   arithmetic, EPT and NPT entries) and the guest's address space;
//! - [`seg`]: the state a guest's CPU starts in (real mode for a boot
//!   sector, flat protected mode for Linux);
//! - [`walk`] and [`mmio`]: the guest's page tables walked in software,
//!   and the instructions that touch device memory decoded, so those
//!   accesses can be emulated;
//! - [`linux`]: Linux's x86 boot protocol (bzImage header, zero page,
//!   e820 map, where the kernel, command line and initrd go);
//! - [`freebsd`]: a FreeBSD/amd64 kernel booted as bhyveload does it
//!   (ELF segments at their physical addresses, symbols, preloaded
//!   modules, the static environment, the preload metadata, the
//!   loader's page tables and the long-mode entry);
//! - the guest's platform, the legacy PC devices every x86 kernel
//!   expects: [`pic`] (8259 pair), [`pit`] (8254 timer), [`rtc`] (CMOS
//!   clock), [`uart`] (16550 serial port), wired together on the I/O
//!   bus by [`platform`];
//! - the guest's modern interrupt and power plumbing: [`lapic`] (local
//!   APIC and its timer), [`ioapic`] (I/O APIC), wired with the 8259s by
//!   [`interrupts`] (devices raise numbered lines there), [`pm`] (ACPI
//!   PM registers and timer) and [`guest_acpi`] (the RSDP, MADT, FADT and
//!   DSDT the guest finds);
//! - [`pci`]: PCI configuration mechanism #1, standard headers and BARs;
//! - [`virtio`]: virtio devices on MMIO and PCI transports (disk, console,
//!   network card), [`policy`] and [`switch`], the isolated Ethernet
//!   segments between qube interfaces;
//! - [`shadow`]: shadow page tables, for CPUs without EPT or NPT;
//! - [`guest_io`]: the guest's serial output, line by line;
//! - [`stats`]: counting VM exits for the summary at the end;
//! - [`sched`]: which VM runs on which processor, and for how long, when
//!   there are more VMs than processors.
//!
//! # Why a hypervisor kernel
//!
//! JuanitOS runs its qubes under FreeBSD's bhyve today. This crate is the
//! long-term replacement: a type-1 hypervisor written in Rust, booted
//! straight from UEFI firmware (the same way Xen or xhyve's ancestor, the
//! Darwin kernel, take the machine), with FreeBSD and the qubes as its
//! guests. Like bhyve it needs second-level address translation (EPT on
//! Intel, NPT on AMD) and runs guests from the reset state, so a guest
//! needs no paravirtualised boot path.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod acpi;
pub mod cpuid;
pub mod ctrl;
pub mod decode;
pub mod freebsd;
pub mod guest_acpi;
pub mod guest_io;
pub mod interrupts;
pub mod ioapic;
pub mod lapic;
pub mod layout;
pub mod linux;
pub mod mmio;
pub mod msr;
pub mod pci;
pub mod pic;
pub mod pit;
pub mod platform;
pub mod pm;
pub mod policy;
pub mod rtc;
pub mod sched;
pub mod seg;
pub mod shadow;
pub mod stats;
pub mod switch;
pub mod uart;
pub mod virtio;
pub mod walk;

/// The CPU vendor, from CPUID leaf 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    /// "GenuineIntel": VT-x (VMX) with EPT.
    Intel,
    /// "AuthenticAMD" (and Hygon's "HygonGenuine"): AMD-V (SVM) with NPT.
    Amd,
    Other,
}

impl Vendor {
    /// The vendor from the CPUID leaf 0 registers, in the order the
    /// string is spelled (ebx, edx, ecx).
    pub fn from_cpuid(ebx: u32, edx: u32, ecx: u32) -> Self {
        let mut s = [0u8; 12];
        s[..4].copy_from_slice(&ebx.to_le_bytes());
        s[4..8].copy_from_slice(&edx.to_le_bytes());
        s[8..].copy_from_slice(&ecx.to_le_bytes());
        match &s {
            b"GenuineIntel" => Vendor::Intel,
            b"AuthenticAMD" | b"HygonGenuine" => Vendor::Amd,
            _ => Vendor::Other,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Vendor::Intel => "Intel VT-x",
            Vendor::Amd => "AMD-V",
            Vendor::Other => "unknown vendor",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_strings() {
        // "GenuineIntel" = "Genu" "ineI" "ntel" in ebx, edx, ecx.
        let w = |s: &[u8]| u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        assert_eq!(
            Vendor::from_cpuid(w(b"Genu"), w(b"ineI"), w(b"ntel")),
            Vendor::Intel
        );
        assert_eq!(
            Vendor::from_cpuid(w(b"Auth"), w(b"enti"), w(b"cAMD")),
            Vendor::Amd
        );
        assert_eq!(
            Vendor::from_cpuid(w(b"Hygo"), w(b"nGen"), w(b"uine")),
            Vendor::Amd
        );
        assert_eq!(Vendor::from_cpuid(0, 0, 0), Vendor::Other);
        assert_eq!(Vendor::Intel.name(), "Intel VT-x");
        assert_eq!(Vendor::Amd.name(), "AMD-V");
        assert_eq!(Vendor::Other.name(), "unknown vendor");
    }
}
