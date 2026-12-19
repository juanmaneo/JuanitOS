// SPDX-License-Identifier: BSD-3-Clause
//! The ACPI tables a guest finds: how an OS learns that its PC has local
//! APICs, an I/O APIC, a PM timer and a way to switch itself off.
//!
//! [`tables`] lays them out in one block for guest-physical
//! [`RSDP_ADDR`], in the BIOS area where an OS without firmware
//! interfaces scans for the RSDP (Linux is also told the address in its
//! zero page):
//!
//! | table | what it says                                                 |
//! |-------|--------------------------------------------------------------|
//! | RSDP  | revision 2: where the RSDT and XSDT are                      |
//! | RSDT, XSDT | the FADT and the MADT                                   |
//! | FADT  | ACPI 6 fixed hardware ([`crate::pm`]): PM1a event and control |
//! |       | blocks, the 32-bit PM timer, SCI on IRQ 9, reset through port |
//! |       | 0xCF9, the CMOS century, legacy devices but no 8042 or VGA  |
//! | FACS  | empty (no sleep states to wake from)                         |
//! | DSDT  | a processor device per CPU, COM1, the RTC and the PIT with    |
//! |       | their resources, optional virtio-mmio devices (`LNRO0005`) or |
//! |       | a PCI root bridge (`PNP0A08`) with bus, I/O and MMIO resources |
//! |       | and direct interrupt routes, and `\_S5` (soft off)             |
//! | MADT  | a local APIC per CPU (ACPI UID = APIC ID), the I/O APIC at    |
//! |       | GSI 0, IRQ 0 on GSI 2, the SCI level-triggered, and LINT1 as  |
//! |       | every processor's NMI input                                  |
//!
//! The DSDT is AML written byte by byte here (no AML compiler at build
//! time); `iasl -d` on the output gives back the source in the tests'
//! comments.

use alloc::vec::Vec;

use crate::interrupts::{IOAPIC_ID, PIT_PIN};
use crate::ioapic;
use crate::lapic;
use crate::pci::Address;
use crate::pm;

/// Where the tables go: the RSDP first, 16-byte aligned in the
/// 0xE0000-0xFFFFF BIOS area (reserved in the guest's memory map).
pub const RSDP_ADDR: u64 = 0xf_0000;
/// The most the block may take: up to the end of the BIOS area.
pub const MAX_SIZE: usize = 0x1_0000;

const OEM_ID: &[u8; 6] = b"JUANIT";
const OEM_TABLE_ID: &[u8; 8] = b"JOS-HV  ";
const CREATOR_ID: &[u8; 4] = b"JOS ";
const HEADER_LEN: usize = 36;

/// FADT flags: WBINVD works, C1 on every processor, the power and sleep
/// buttons are not fixed hardware, the PM timer has 32 bits, the reset
/// register works.
const FADT_FLAGS: u32 = 1 | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 8) | (1 << 10);
/// IA-PC boot architecture: legacy devices (ISA), no 8042 (bit 1 clear),
/// no VGA.
const IAPC_BOOT_ARCH: u16 = 1 | (1 << 2);
/// The reset register: one byte at port 0xCF9, written 6 (hard reset).
const RESET_PORT: u64 = 0xcf9;
const RESET_VALUE: u8 = 6;
/// The CMOS register holding the century.
const CENTURY: u8 = 0x32;

/// MADT interrupt source override flags: bus-conformant (IRQ 0), and
/// active-high level-triggered (the SCI).
const ISO_CONFORMING: u16 = 0;
const ISO_LEVEL_HIGH: u16 = 1 | (3 << 2);

/// The PCI root bridge's I/O-port aperture. It does not cover legacy
/// devices or PCI configuration mechanism #1 at 0xCF8-0xCFF.
pub const PCI_IO_START: u16 = 0x1000;
pub const PCI_IO_END: u16 = 0xffff;
/// The PCI root bridge's 32-bit MMIO aperture: above supported guest RAM,
/// ending immediately before the virtio-mmio range and both APIC pages.
pub const PCI_MMIO_START: u64 = 0xc000_0000;
pub const PCI_MMIO_END: u64 = 0xfeaf_ffff;
const PCI_MMIO_LENGTH: u64 = PCI_MMIO_END - PCI_MMIO_START + 1;

/// A table: the standard header, then `body`, with its checksum.
fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut t = Vec::with_capacity(HEADER_LEN + body.len());
    t.extend_from_slice(signature);
    t.extend_from_slice(&((HEADER_LEN + body.len()) as u32).to_le_bytes());
    t.push(revision);
    t.extend_from_slice(OEM_ID);
    t.extend_from_slice(OEM_TABLE_ID);
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(CREATOR_ID);
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(body);
    // The checksum byte goes in after the revision.
    t.insert(9, checksum(&t));
    t
}

/// The byte that makes `bytes` sum to zero.
fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |a, b| a.wrapping_sub(*b))
}

fn put(buf: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dst) = buf.get_mut(at..at + bytes.len()) {
        dst.copy_from_slice(bytes);
    }
}

/// A generic address structure for an I/O port of `bits` bits.
fn gas_io(bits: u8, port: u64) -> [u8; 12] {
    let mut g = [0u8; 12];
    g[0] = 1;
    g[1] = bits;
    g[3] = bits / 8;
    g[4..].copy_from_slice(&port.to_le_bytes());
    g
}

/// The Firmware ACPI Control Structure: no header, no checksum.
fn facs() -> [u8; 64] {
    let mut f = [0u8; 64];
    f[..4].copy_from_slice(b"FACS");
    f[4] = 64;
    // Version 2 (ACPI 4 and later).
    f[32] = 2;
    f
}

fn fadt(facs: u32, dsdt: u32) -> Vec<u8> {
    let mut b = [0u8; 276 - HEADER_LEN];
    let at = |offset: usize| offset - HEADER_LEN;
    put(&mut b, at(36), &facs.to_le_bytes());
    put(&mut b, at(40), &dsdt.to_le_bytes());
    put(&mut b, at(46), &u16::from(pm::SCI_IRQ).to_le_bytes());
    put(&mut b, at(56), &u32::from(pm::PM1_EVENT).to_le_bytes());
    put(&mut b, at(64), &u32::from(pm::PM1_CONTROL).to_le_bytes());
    put(&mut b, at(76), &u32::from(pm::PM_TIMER).to_le_bytes());
    put(&mut b, at(88), &[4, 2, 0, 4]);
    // C2 and C3 latencies above their maxima: not supported.
    put(&mut b, at(96), &101u16.to_le_bytes());
    put(&mut b, at(98), &1001u16.to_le_bytes());
    put(&mut b, at(108), &[CENTURY]);
    put(&mut b, at(109), &IAPC_BOOT_ARCH.to_le_bytes());
    put(&mut b, at(112), &FADT_FLAGS.to_le_bytes());
    put(&mut b, at(116), &gas_io(8, RESET_PORT));
    put(&mut b, at(128), &[RESET_VALUE]);
    put(&mut b, at(140), &u64::from(dsdt).to_le_bytes());
    table(b"FACP", 6, &b)
}

fn madt(cpus: u8) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&(lapic::DEFAULT_BASE as u32).to_le_bytes());
    // PCAT_COMPAT: there are 8259s too.
    b.extend_from_slice(&1u32.to_le_bytes());
    for id in 0..cpus {
        b.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
    }
    b.extend_from_slice(&[1, 12, IOAPIC_ID, 0]);
    b.extend_from_slice(&(ioapic::BASE as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    for (irq, gsi, flags) in [
        (0, PIT_PIN, ISO_CONFORMING),
        (pm::SCI_IRQ, pm::SCI_IRQ, ISO_LEVEL_HIGH),
    ] {
        b.extend_from_slice(&[2, 10, 0, irq]);
        b.extend_from_slice(&u32::from(gsi).to_le_bytes());
        b.extend_from_slice(&flags.to_le_bytes());
    }
    // Every processor's (UID 0xFF) LINT1 is its NMI input.
    b.extend_from_slice(&[4, 6, 0xff, 0, 0, 1]);
    table(b"APIC", 1, &b)
}

/// The tables for a VM of `cpus` processors (APIC IDs 0 to `cpus` - 1,
/// at least one) and the virtio devices `virtio` (register window base
/// and I/O APIC line, see [`crate::virtio::Devices::windows`]), to be
/// loaded at [`RSDP_ADDR`].
pub fn tables(cpus: u8, virtio: &[(u64, u8)]) -> Vec<u8> {
    tables_inner(cpus, virtio, None)
}

/// The tables for a PCI guest. The root bridge's MMIO aperture begins at
/// [`PCI_MMIO_START`], so RAM must end at or below it. `routes` contains
/// `(BDF, zero-based INTx pin, GSI)` entries for the root bus.
pub fn tables_with_pci(
    cpus: u8,
    guest_memory_size: u64,
    virtio: &[(u64, u8)],
    routes: &[(Address, u8, u8)],
) -> Result<Vec<u8>, alloc::string::String> {
    if guest_memory_size > PCI_MMIO_START {
        return Err(alloc::format!(
            "guest RAM of {guest_memory_size:#x} bytes overlaps the PCI MMIO aperture at {PCI_MMIO_START:#x}"
        ));
    }
    if routes.len() > usize::from(u8::MAX) {
        return Err(alloc::string::String::from(
            "PCI _PRT cannot encode more than 255 routes",
        ));
    }
    let invalid_route = routes.iter().copied().find(|(address, pin, gsi)| {
        Address::new(address.bus, address.device, address.function).is_none()
            || address.bus != 0
            || *pin >= 4
            || *gsi >= ioapic::PINS
    });
    if let Some((address, pin, gsi)) = invalid_route {
        return Err(alloc::format!(
            "PCI _PRT route {:02x}:{:02x}.{} pin {pin} GSI {gsi} is outside the root bus resources",
            address.bus,
            address.device,
            address.function
        ));
    }
    Ok(tables_inner(cpus, virtio, Some(routes)))
}

fn tables_inner(
    cpus: u8,
    virtio: &[(u64, u8)],
    pci_routes: Option<&[(Address, u8, u8)]>,
) -> Vec<u8> {
    let cpus = cpus.max(1);
    let base = RSDP_ADDR as u32;
    let mut out = alloc::vec![0u8; 64];
    let place = |out: &mut Vec<u8>, bytes: &[u8], align: usize| -> u32 {
        out.resize(out.len().next_multiple_of(align), 0);
        let at = base + out.len() as u32;
        out.extend_from_slice(bytes);
        at
    };
    let facs = place(&mut out, &facs(), 64);
    let dsdt = place(&mut out, &aml::dsdt(cpus, virtio, pci_routes), 16);
    let fadt = place(&mut out, &fadt(facs, dsdt), 16);
    let madt = place(&mut out, &madt(cpus), 16);
    let mut rsdt = Vec::new();
    let mut xsdt = Vec::new();
    for t in [fadt, madt] {
        rsdt.extend_from_slice(&t.to_le_bytes());
        xsdt.extend_from_slice(&u64::from(t).to_le_bytes());
    }
    let rsdt = place(&mut out, &table(b"RSDT", 1, &rsdt), 16);
    let xsdt = place(&mut out, &table(b"XSDT", 1, &xsdt), 16);

    let mut rsdp = [0u8; 36];
    rsdp[..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(OEM_ID);
    rsdp[15] = 2;
    rsdp[16..20].copy_from_slice(&rsdt.to_le_bytes());
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&u64::from(xsdt).to_le_bytes());
    rsdp[8] = checksum(&rsdp[..20]);
    rsdp[32] = checksum(&rsdp);
    put(&mut out, 0, &rsdp);
    out
}

/// Just enough AML for the DSDT.
mod aml {
    use alloc::vec::Vec;

    use super::{Address, PCI_IO_END, PCI_IO_START, PCI_MMIO_END, PCI_MMIO_LENGTH, PCI_MMIO_START};
    use crate::pm;
    use crate::virtio;

    const ZERO: u8 = 0x00;
    const ONE: u8 = 0x01;
    const BYTE: u8 = 0x0a;
    const WORD: u8 = 0x0b;
    const DWORD: u8 = 0x0c;
    const STRING: u8 = 0x0d;
    const SCOPE: u8 = 0x10;
    const NAME: u8 = 0x08;
    const BUFFER: u8 = 0x11;
    const PACKAGE: u8 = 0x12;
    const EXT: u8 = 0x5b;
    const DEVICE: u8 = 0x82;
    const ROOT: u8 = b'\\';

    /// `content` behind its PkgLength (which counts itself).
    pub fn package(op: &[u8], content: &[u8]) -> Vec<u8> {
        let mut out = op.to_vec();
        let n = content.len();
        if n + 1 < 0x40 {
            out.push((n + 1) as u8);
        } else if n + 2 < 0x1000 {
            let len = n + 2;
            out.extend_from_slice(&[0x40 | (len & 0xf) as u8, (len >> 4) as u8]);
        } else {
            let len = n + 3;
            out.extend_from_slice(&[
                0x80 | (len & 0xf) as u8,
                (len >> 4) as u8,
                (len >> 12) as u8,
            ]);
        }
        out.extend_from_slice(content);
        out
    }

    /// The smallest encoding of integer `v`.
    pub fn integer(v: u32) -> Vec<u8> {
        match v {
            0 => alloc::vec![ZERO],
            1 => alloc::vec![ONE],
            2..=0xff => alloc::vec![BYTE, v as u8],
            0x100..=0xffff => {
                let mut o = alloc::vec![WORD];
                o.extend_from_slice(&(v as u16).to_le_bytes());
                o
            }
            _ => {
                let mut o = alloc::vec![DWORD];
                o.extend_from_slice(&v.to_le_bytes());
                o
            }
        }
    }

    fn string(s: &[u8]) -> Vec<u8> {
        let mut o = alloc::vec![STRING];
        o.extend_from_slice(s);
        o.push(0);
        o
    }

    /// The compressed EISA ID of a seven-character PNP ID such as
    /// "PNP0501": three letters of five bits, four hex digits, stored
    /// big-endian.
    pub fn eisa_id(id: &[u8; 7]) -> u32 {
        let [a, b, c, d @ ..] = *id;
        let letters =
            (u16::from(a & 0x1f) << 10) | (u16::from(b & 0x1f) << 5) | u16::from(c & 0x1f);
        let digits = d.iter().fold(0u16, |v, h| {
            let n = match h {
                b'0'..=b'9' => h - b'0',
                _ => (h & !0x20) - b'A' + 10,
            };
            (v << 4) | u16::from(n)
        });
        let [l0, l1] = letters.to_be_bytes();
        let [d0, d1] = digits.to_be_bytes();
        u32::from_le_bytes([l0, l1, d0, d1])
    }

    fn name(seg: &[u8; 4], value: &[u8]) -> Vec<u8> {
        let mut o = alloc::vec![NAME];
        o.extend_from_slice(seg);
        o.extend_from_slice(value);
        o
    }

    fn device(seg: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut content = seg.to_vec();
        content.extend_from_slice(body);
        package(&[EXT, DEVICE], &content)
    }

    /// A resource template: one I/O range (16-bit decode) and one IRQ.
    fn resources(port: u16, len: u8, irq: u8) -> Vec<u8> {
        let [lo, hi] = port.to_le_bytes();
        let [m0, m1] = (1u16 << irq).to_le_bytes();
        let template = [0x47, 1, lo, hi, lo, hi, 1, len, 0x22, m0, m1, 0x79, 0];
        let mut content = integer(template.len() as u32);
        content.extend_from_slice(&template);
        package(&[BUFFER], &content)
    }

    /// A resource template: a 32-bit memory range (read-write) and one
    /// extended interrupt (a consumer, level-triggered, active-high,
    /// exclusive) on `gsi`.
    fn mmio_resources(base: u32, len: u32, gsi: u8) -> Vec<u8> {
        let mut template = alloc::vec![0x86, 9, 0, 1];
        template.extend_from_slice(&base.to_le_bytes());
        template.extend_from_slice(&len.to_le_bytes());
        template.extend_from_slice(&[0x89, 6, 0, 1, 1]);
        template.extend_from_slice(&u32::from(gsi).to_le_bytes());
        template.extend_from_slice(&[0x79, 0]);
        let mut content = integer(template.len() as u32);
        content.extend_from_slice(&template);
        package(&[BUFFER], &content)
    }

    /// The PCI root bridge's bus, I/O and MMIO windows, encoded as one
    /// ACPI resource template.
    pub(super) fn pci_resources() -> Vec<u8> {
        let mut template = alloc::vec![0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00];
        for value in [0u16, 0, 0, 0, 1] {
            template.extend_from_slice(&value.to_le_bytes());
        }

        template.extend_from_slice(&[0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03]);
        let io_length = PCI_IO_END - PCI_IO_START + 1;
        for value in [0, PCI_IO_START, PCI_IO_END, 0, io_length] {
            template.extend_from_slice(&value.to_le_bytes());
        }

        template.extend_from_slice(&[0x87, 0x17, 0x00, 0x00, 0x0c, 0x01]);
        for value in [
            0u32,
            PCI_MMIO_START as u32,
            PCI_MMIO_END as u32,
            0,
            PCI_MMIO_LENGTH as u32,
        ] {
            template.extend_from_slice(&value.to_le_bytes());
        }
        template.extend_from_slice(&[0x79, 0]);

        let mut content = integer(template.len() as u32);
        content.extend_from_slice(&template);
        package(&[BUFFER], &content)
    }

    /// Direct PCI INTx routes, one package per function and pin.
    pub(super) fn pci_routes(routes: &[(Address, u8, u8)]) -> Vec<u8> {
        let mut content = alloc::vec![routes.len() as u8];
        for &(address, pin, gsi) in routes {
            let mut entry = alloc::vec![4];
            entry.extend(integer(
                (u32::from(address.device) << 16) | u32::from(address.function),
            ));
            entry.extend(integer(u32::from(pin)));
            entry.push(ZERO);
            entry.extend(integer(u32::from(gsi)));
            content.extend(package(&[PACKAGE], &entry));
        }
        package(&[PACKAGE], &content)
    }

    /// The ACPI PCI Express root bridge and compatibility ID.
    fn pci_root(routes: &[(Address, u8, u8)]) -> Vec<u8> {
        let mut body = name(b"_HID", &{
            let mut value = alloc::vec![DWORD];
            value.extend_from_slice(&eisa_id(b"PNP0A08").to_le_bytes());
            value
        });
        let mut compatible = alloc::vec![DWORD];
        compatible.extend_from_slice(&eisa_id(b"PNP0A03").to_le_bytes());
        body.extend(name(b"_CID", &compatible));
        body.extend(name(b"_SEG", &integer(0)));
        body.extend(name(b"_BBN", &integer(0)));
        body.extend(name(b"_CRS", &pci_resources()));
        body.extend(name(b"_PRT", &pci_routes(routes)));
        device(b"PCI0", &body)
    }

    /// Virtio-mmio device `n`, the way Linux's virtio_mmio driver finds
    /// it in ACPI: `_HID` "LNRO0005", `_CRS` its registers and line, and
    /// `_CCA` (coherent DMA).
    fn virtio_mmio(n: u8, base: u64, gsi: u8) -> Vec<u8> {
        let mut body = name(b"_HID", &string(b"LNRO0005"));
        body.extend(name(b"_UID", &integer(u32::from(n))));
        body.extend(name(b"_CCA", &integer(1)));
        let crs = mmio_resources(base as u32, virtio::STRIDE as u32, gsi);
        body.extend(name(b"_CRS", &crs));
        device(&numbered(b'V', n), &body)
    }

    /// A legacy device with its `_HID`, `_UID` and `_CRS`.
    fn legacy(seg: &[u8; 4], hid: &[u8; 7], port: u16, len: u8, irq: u8) -> Vec<u8> {
        let mut body = name(b"_HID", &{
            let mut v = alloc::vec![DWORD];
            v.extend_from_slice(&eisa_id(hid).to_le_bytes());
            v
        });
        body.extend(name(b"_UID", &integer(1)));
        body.extend(name(b"_CRS", &resources(port, len, irq)));
        device(seg, &body)
    }

    /// The name of device `n` of a kind: its letter and three hex digits
    /// ("C000" for CPU 0).
    fn numbered(letter: u8, n: u8) -> [u8; 4] {
        let hex = |d: u8| {
            b"0123456789ABCDEF"
                .get(usize::from(d & 0xf))
                .copied()
                .unwrap_or(b'0')
        };
        [letter, b'0', hex(n >> 4), hex(n)]
    }

    /// The DSDT of a VM with `cpus` processors and the virtio devices
    /// `virtio`, optionally including a PCI root bridge.
    pub fn dsdt(
        cpus: u8,
        virtio: &[(u64, u8)],
        pci_routes: Option<&[(Address, u8, u8)]>,
    ) -> Vec<u8> {
        let mut sb = alloc::vec![ROOT, b'_', b'S', b'B', b'_'];
        for n in 0..cpus {
            let mut body = name(b"_HID", &string(b"ACPI0007"));
            body.extend(name(b"_UID", &integer(u32::from(n))));
            sb.extend(device(&numbered(b'C', n), &body));
        }
        sb.extend(legacy(b"COM1", b"PNP0501", 0x3f8, 8, 4));
        sb.extend(legacy(b"RTC_", b"PNP0B00", 0x70, 2, 8));
        sb.extend(legacy(b"TIMR", b"PNP0100", 0x40, 4, 0));
        if let Some(routes) = pci_routes {
            sb.extend(pci_root(routes));
        }
        for (n, &(base, gsi)) in (0..=u8::MAX).zip(virtio) {
            sb.extend(virtio_mmio(n, base, gsi));
        }
        let mut aml = package(&[SCOPE], &sb);
        let s5 = u32::from(pm::SLP_TYP_S5);
        let mut pkg = alloc::vec![4];
        for v in [s5, s5, 0, 0] {
            pkg.extend(integer(v));
        }
        aml.extend(name(b"_S5_", &package(&[PACKAGE], &pkg)));
        super::table(b"DSDT", 2, &aml)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn encodings() {
            assert_eq!(eisa_id(b"PNP0501"), 0x0105_d041);
            assert_eq!(eisa_id(b"PNP0B00"), 0x000b_d041);
            assert_eq!(eisa_id(b"PNP0b00"), 0x000b_d041);
            assert_eq!(integer(0), [0]);
            assert_eq!(integer(1), [1]);
            assert_eq!(integer(5), [0x0a, 5]);
            assert_eq!(integer(0x1234), [0x0b, 0x34, 0x12]);
            assert_eq!(integer(0x12_3456), [0x0c, 0x56, 0x34, 0x12, 0]);
            assert_eq!(numbered(b'C', 0x2a), *b"C02A");
            // PkgLength in one, two and three bytes.
            assert_eq!(package(&[0x12], &[7; 0x3e])[1], 0x3f);
            let p = package(&[0x12], &[7; 0x3f]);
            assert_eq!(p[1..3], [0x41, 0x04]);
            assert_eq!(p.len(), 0x42);
            let p = package(&[0x12], &[7; 0x1000]);
            assert_eq!(p[1..4], [0x83, 0x00, 0x01]);
        }

        #[test]
        fn pci_resource_descriptors_are_non_overlapping() {
            assert_eq!(PCI_MMIO_START, 0xc000_0000);
            assert_eq!(PCI_MMIO_END + 1, virtio::MMIO_BASE);
            const {
                assert!(PCI_MMIO_END < crate::ioapic::BASE);
                assert!(PCI_MMIO_END < crate::lapic::DEFAULT_BASE);
                assert!(PCI_IO_START > 0xcf9);
            }

            let expected = alloc::vec![
                0x11, 0x3f, 0x0a, 0x3c, 0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03, 0x00, 0x00,
                0x00, 0x10, 0xff, 0xff, 0x00, 0x00, 0x00, 0xf0, 0x87, 0x17, 0x00, 0x00, 0x0c, 0x01,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0xff, 0xff, 0xaf, 0xfe, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0xb0, 0x3e, 0x79, 0x00,
            ];
            assert_eq!(pci_resources(), expected);
        }

        #[test]
        fn pci_prt_encodes_device_pin_and_gsi() {
            let routes = [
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
            ];
            assert_eq!(
                pci_routes(&routes),
                [
                    0x12, 0x1a, 0x02, 0x12, 0x0b, 0x04, 0x0c, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
                    0x0a, 0x10, 0x12, 0x0b, 0x04, 0x0c, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x0a,
                    0x11,
                ]
            );
            assert_eq!(pci_routes(&[]), [0x12, 0x02, 0x00]);
            assert!(pci_root(&[])
                .windows(pci_routes(&routes).len())
                .all(|w| w != pci_routes(&routes)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn u64_at(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    /// The table at guest address `addr`, its checksum checked.
    fn at(block: &[u8], addr: u64) -> &[u8] {
        let off = (addr - RSDP_ADDR) as usize;
        let len = u32_at(block, off + 4) as usize;
        let t = &block[off..off + len];
        assert_eq!(t.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
        t
    }

    #[test]
    fn put_stays_inside() {
        let mut buf = [0u8; 4];
        put(&mut buf, 2, &[1, 2]);
        assert_eq!(buf, [0, 0, 1, 2]);
        put(&mut buf, 3, &[3, 4]);
        assert_eq!(buf, [0, 0, 1, 2]);
    }

    #[test]
    fn rsdp_rsdt_and_xsdt() {
        let block = tables(2, &[]);
        assert!(block.len() <= MAX_SIZE);
        assert_eq!(&block[..8], b"RSD PTR ");
        let sum = |b: &[u8]| b.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        assert_eq!(sum(&block[..20]), 0);
        assert_eq!(sum(&block[..36]), 0);
        assert_eq!(block[15], 2);
        let rsdt = at(&block, u64::from(u32_at(&block, 16)));
        let xsdt = at(&block, u64_at(&block, 24));
        assert_eq!(&rsdt[..4], b"RSDT");
        assert_eq!(&xsdt[..4], b"XSDT");
        assert_eq!(rsdt.len(), 36 + 8);
        assert_eq!(xsdt.len(), 36 + 16);
        let sigs: Vec<&[u8]> = (0..2)
            .map(|i| {
                let a = u64_at(xsdt, 36 + 8 * i);
                assert_eq!(u64::from(u32_at(rsdt, 36 + 4 * i)), a);
                &at(&block, a)[..4]
            })
            .collect();
        assert_eq!(sigs, [b"FACP", b"APIC"]);
    }

    #[test]
    fn fadt_facs_and_dsdt() {
        let block = tables(1, &[]);
        let xsdt = at(&block, u64_at(&block, 24));
        let fadt = at(&block, u64_at(xsdt, 36));
        assert_eq!(&fadt[..4], b"FACP");
        assert_eq!(fadt.len(), 276);
        assert_eq!(fadt[8], 6);
        let facs = u32_at(fadt, 36);
        assert_eq!(facs % 64, 0);
        let off = (u64::from(facs) - RSDP_ADDR) as usize;
        assert_eq!(&block[off..off + 4], b"FACS");
        assert_eq!(u32_at(&block, off + 4), 64);
        let dsdt = at(&block, u64::from(u32_at(fadt, 40)));
        assert_eq!(u64_at(fadt, 140), u64::from(u32_at(fadt, 40)));
        assert_eq!(&dsdt[..4], b"DSDT");
        assert_eq!(u16::from_le_bytes([fadt[46], fadt[47]]), 9);
        assert_eq!(u32_at(fadt, 56), 0x600);
        assert_eq!(u32_at(fadt, 64), 0x604);
        assert_eq!(u32_at(fadt, 76), 0x608);
        assert_eq!(fadt[91], 4);
        assert_eq!(fadt[108], 0x32);
        assert_eq!(u32_at(fadt, 112) & (1 << 8), 1 << 8, "32-bit PM timer");
        assert_eq!(fadt[116..120], [1, 8, 0, 1]);
        assert_eq!(u64_at(fadt, 120), 0xcf9);
        assert_eq!(fadt[128], 6);
        // The processor device, COM1 and the \_S5 package are there.
        let find = |needle: &[u8]| dsdt.windows(needle.len()).any(|w| w == needle);
        assert!(find(b"C000\x08_HID\x0dACPI0007\x00"));
        assert!(find(b"COM1\x08_HID\x0c\x41\xd0\x05\x01"));
        assert!(find(b"_S5_\x12\x08\x04\x0a\x05\x0a\x05\x00\x00"));
        assert!(!find(b"LNRO0005"));
    }

    #[test]
    fn virtio_devices_in_the_dsdt() {
        let block = tables(1, &[(0xfeb0_0000, 16), (0xfeb0_1000, 17)]);
        let xsdt = at(&block, u64_at(&block, 24));
        let fadt = at(&block, u64_at(xsdt, 36));
        let dsdt = at(&block, u64::from(u32_at(fadt, 40)));
        let find = |needle: &[u8]| dsdt.windows(needle.len()).any(|w| w == needle);
        // Device (V000) { Name (_HID, "LNRO0005") Name (_UID, Zero)
        //   Name (_CCA, One) Name (_CRS, ResourceTemplate () {
        //     Memory32Fixed (ReadWrite, 0xFEB00000, 0x00001000)
        //     Interrupt (ResourceConsumer, Level, ActiveHigh, Exclusive)
        //       { 16 } }) }
        let v000: &[u8] = b"V000\x08_HID\x0dLNRO0005\x00\x08_UID\x00\x08_CCA\x01\
            \x08_CRS\x11\x1a\x0a\x17\x86\x09\x00\x01\x00\x00\xb0\xfe\x00\x10\x00\x00\
            \x89\x06\x00\x01\x01\x10\x00\x00\x00\x79\x00";
        assert!(find(v000));
        assert!(find(b"V001\x08_HID\x0dLNRO0005\x00\x08_UID\x01"));
        assert!(find(
            b"\x00\x10\xb0\xfe\x00\x10\x00\x00\x89\x06\x00\x01\x01\x11"
        ));
    }

    #[test]
    fn pci_root_bridge_and_interrupts_are_in_the_dsdt() {
        let routes = [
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
        ];
        let block = tables_with_pci(1, 512 << 20, &[], &routes).expect("valid PCI tables");
        let xsdt = at(&block, u64_at(&block, 24));
        let fadt = at(&block, u64_at(xsdt, 36));
        let dsdt = at(&block, u64::from(u32_at(fadt, 40)));
        let find = |needle: &[u8]| dsdt.windows(needle.len()).any(|w| w == needle);

        assert!(find(b"PCI0\x08_HID\x0c\x41\xd0\x0a\x08"));
        assert!(find(b"_CID\x0c\x41\xd0\x0a\x03"));
        assert!(find(b"_SEG\x00\x08_BBN\x00\x08_CRS"));
        assert!(find(b"_PRT\x12"));
        assert!(find(&aml::pci_resources()));
        assert!(find(&aml::pci_routes(&routes)));
        assert!(!find(b"LNRO0005"));
        const { assert!(PCI_MMIO_START >= 512 << 20) };

        let empty = tables_with_pci(1, 512 << 20, &[], &[]).expect("empty PCI root");
        let empty_xsdt = at(&empty, u64_at(&empty, 24));
        let empty_fadt = at(&empty, u64_at(empty_xsdt, 36));
        let empty_dsdt = at(&empty, u64::from(u32_at(empty_fadt, 40)));
        assert!(empty_dsdt.windows(3).any(|w| w == [0x12, 0x02, 0x00]));

        for (route, message) in [
            (
                (
                    Address {
                        bus: 1,
                        device: 1,
                        function: 0,
                    },
                    0,
                    16,
                ),
                "outside the root bus resources",
            ),
            (
                (
                    Address {
                        bus: 0,
                        device: 32,
                        function: 0,
                    },
                    0,
                    16,
                ),
                "outside the root bus resources",
            ),
            (
                (
                    Address {
                        bus: 0,
                        device: 1,
                        function: 8,
                    },
                    0,
                    16,
                ),
                "outside the root bus resources",
            ),
            (
                (
                    Address {
                        bus: 0,
                        device: 1,
                        function: 0,
                    },
                    4,
                    16,
                ),
                "outside the root bus resources",
            ),
            (
                (
                    Address {
                        bus: 0,
                        device: 1,
                        function: 0,
                    },
                    0,
                    ioapic::PINS,
                ),
                "outside the root bus resources",
            ),
        ] {
            let error = tables_with_pci(1, 512 << 20, &[], &[route])
                .expect_err("invalid route must be rejected");
            assert!(error.contains(message));
        }
        assert!(tables_with_pci(1, PCI_MMIO_START + 1, &[], &[]).is_err());
        let too_many = alloc::vec![
            (
                Address {
                    bus: 0,
                    device: 1,
                    function: 0,
                },
                0,
                16,
            );
            256
        ];
        assert!(tables_with_pci(1, 512 << 20, &[], &too_many).is_err());
    }

    #[test]
    fn madt() {
        let block = tables(3, &[]);
        let xsdt = at(&block, u64_at(&block, 24));
        let madt = at(&block, u64_at(xsdt, 44));
        assert_eq!(&madt[..4], b"APIC");
        assert_eq!(u32_at(madt, 36), 0xfee0_0000);
        assert_eq!(u32_at(madt, 40), 1);
        let mut entries = Vec::new();
        let mut i = 44;
        while i < madt.len() {
            let len = usize::from(madt[i + 1]);
            entries.push(&madt[i..i + len]);
            i += len;
        }
        assert_eq!(i, madt.len());
        assert_eq!(entries.len(), 3 + 1 + 2 + 1);
        assert_eq!(entries[2], [0, 8, 2, 2, 1, 0, 0, 0]);
        assert_eq!(entries[3], [1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(entries[4], [2, 10, 0, 0, 2, 0, 0, 0, 0, 0]);
        assert_eq!(entries[5], [2, 10, 0, 9, 9, 0, 0, 0, 0xd, 0]);
        assert_eq!(entries[6], [4, 6, 0xff, 0, 0, 1]);
        // No processors still means one; the most fit.
        assert_eq!(tables(0, &[]), tables(1, &[]));
        assert!(tables(255, &[]).len() <= MAX_SIZE);
    }

    /// The tables in guest memory at [`RSDP_ADDR`].
    struct Bios(Vec<u8>);

    impl crate::acpi::Memory for Bios {
        fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
            let Some(off) = addr.checked_sub(RSDP_ADDR) else {
                return false;
            };
            let off = off as usize;
            self.0
                .get(off..off + buf.len())
                .map(|src| buf.copy_from_slice(src))
                .is_some()
        }
    }

    #[test]
    fn the_host_parser_agrees() {
        // What jos-hv reads from the firmware, it reads from its guests.
        let bios = Bios(tables(4, &[]));
        assert_eq!(
            crate::acpi::cpus(&bios, RSDP_ADDR),
            Ok(alloc::vec![0, 1, 2, 3])
        );
        let mut buf = [0u8; 4];
        assert!(!crate::acpi::Memory::read(&bios, 0, &mut buf));
    }
}
