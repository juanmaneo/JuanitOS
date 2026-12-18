// SPDX-License-Identifier: BSD-3-Clause
//! The processors of the machine, from the firmware's ACPI tables: the
//! RSDP (which UEFI hands over in its configuration table) leads to the
//! XSDT (or, on ACPI 1.0, the RSDT), which lists the MADT, whose local
//! APIC and local x2APIC entries name every processor the firmware
//! enabled. Every PC since the mid-2000s has them, Apple's included,
//! which is why this, rather than the PI MP Services protocol some
//! firmware lacks, is how the kernel finds its CPUs.
//!
//! Checksums are verified; a table that fails one is treated as absent.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

/// Physical memory, as far as the parser reads it.
pub trait Memory {
    /// Fill `buf` from physical address `addr`; `false` if it cannot.
    fn read(&self, addr: u64, buf: &mut [u8]) -> bool;
}

const RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";
const MADT_SIGNATURE: &[u8; 4] = b"APIC";
const HEADER_LEN: usize = 36;
/// MADT: the header, the local APIC address and flags, then entries.
const MADT_ENTRIES: usize = HEADER_LEN + 8;
const LOCAL_APIC: u8 = 0;
const LOCAL_X2APIC: u8 = 9;
const ENABLED: u32 = 1;
/// More is certainly a corrupt table.
const MAX_TABLE_LEN: u32 = 1 << 20;

fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) == 0
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn read_vec(mem: &dyn Memory, addr: u64, len: usize) -> Option<Vec<u8>> {
    let mut v = alloc::vec![0u8; len];
    mem.read(addr, &mut v).then_some(v)
}

/// A whole system description table at `addr`, checksum verified.
fn read_table(mem: &dyn Memory, addr: u64) -> Option<Vec<u8>> {
    let header = read_vec(mem, addr, HEADER_LEN)?;
    let len = le32(&header, 4).filter(|l| (HEADER_LEN as u32..=MAX_TABLE_LEN).contains(l))?;
    let table = read_vec(mem, addr, len as usize)?;
    checksum_ok(&table).then_some(table)
}

/// The addresses of all tables the RSDP's root table lists.
pub fn root_tables(mem: &dyn Memory, rsdp: u64) -> Result<Vec<u64>, String> {
    let v1 = read_vec(mem, rsdp, 20).ok_or("the RSDP is not readable")?;
    if v1.get(..8) != Some(&RSDP_SIGNATURE[..]) || !checksum_ok(&v1) {
        return Err(String::from("no valid RSDP"));
    }
    let revision = v1.get(15).copied().unwrap_or(0);
    let (root, entry_len) = if revision >= 2 {
        let v2 = read_vec(mem, rsdp, 36).ok_or("the ACPI 2.0 RSDP is not readable")?;
        if !checksum_ok(&v2) {
            return Err(String::from("the ACPI 2.0 RSDP fails its checksum"));
        }
        (le64(&v2, 24).unwrap_or(0), 8)
    } else {
        (u64::from(le32(&v1, 16).unwrap_or(0)), 4)
    };
    let table = read_table(mem, root).ok_or("the root system description table is invalid")?;
    let entries = table.get(HEADER_LEN..).unwrap_or(&[]);
    Ok(entries
        .chunks_exact(entry_len)
        .map(|e| {
            if entry_len == 8 {
                le64(e, 0).unwrap_or(0)
            } else {
                u64::from(le32(e, 0).unwrap_or(0))
            }
        })
        .collect())
}

/// The local APIC IDs of the enabled processors in the MADT `table`, in
/// table order (the firmware lists the boot processor first), without
/// duplicates.
pub fn madt_apic_ids(table: &[u8]) -> Vec<u32> {
    let mut ids: Vec<u32> = Vec::new();
    // A table may hold 64 Ki x2APIC entries: `ids.contains` would make
    // that billions of comparisons.
    let mut seen = BTreeSet::new();
    let mut at = MADT_ENTRIES;
    while let (Some(&kind), Some(&len)) = (table.get(at), table.get(at + 1)) {
        if len < 2 {
            break;
        }
        let entry = table.get(at..at + usize::from(len)).unwrap_or(&[]);
        let found = match kind {
            LOCAL_APIC => entry
                .get(3)
                .zip(le32(entry, 4))
                .map(|(id, flags)| (u32::from(*id), flags)),
            LOCAL_X2APIC => le32(entry, 4).zip(le32(entry, 8)),
            _ => None,
        };
        if let Some((id, flags)) = found {
            if flags & ENABLED != 0 && seen.insert(id) {
                ids.push(id);
            }
        }
        at += usize::from(len);
    }
    ids
}

/// The local APIC IDs of the machine's enabled processors.
pub fn cpus(mem: &dyn Memory, rsdp: u64) -> Result<Vec<u32>, String> {
    for addr in root_tables(mem, rsdp)? {
        let Some(sig) = read_vec(mem, addr, 4) else {
            continue;
        };
        if sig == MADT_SIGNATURE {
            let table = read_table(mem, addr).ok_or("the MADT is invalid")?;
            return Ok(madt_apic_ids(&table));
        }
    }
    Err(String::from("no MADT"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// 64 KiB of "physical memory" at address 0.
    struct Mem(Vec<u8>);

    impl Memory for Mem {
        fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
            let at = addr as usize;
            match self.0.get(at..at + buf.len()) {
                Some(s) => {
                    buf.copy_from_slice(s);
                    true
                }
                None => false,
            }
        }
    }

    fn fix_checksum(b: &mut [u8], sum_at: usize) {
        if let Some(slot) = b.get_mut(sum_at) {
            *slot = 0;
        }
        let sum = b.iter().fold(0u8, |s, x| s.wrapping_add(*x));
        if let Some(slot) = b.get_mut(sum_at) {
            *slot = 0u8.wrapping_sub(sum);
        }
    }

    fn table(sig: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; HEADER_LEN];
        t[..4].copy_from_slice(sig);
        let len = (HEADER_LEN + body.len()) as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        t.extend_from_slice(body);
        fix_checksum(&mut t, 9);
        t
    }

    fn madt_body(entries: &[&[u8]]) -> Vec<u8> {
        let mut b = vec![0u8; 8];
        b[..4].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
        for e in entries {
            b.extend_from_slice(e);
        }
        b
    }

    fn local_apic(id: u8, flags: u32) -> Vec<u8> {
        let mut e = vec![LOCAL_APIC, 8, id, id];
        e.extend_from_slice(&flags.to_le_bytes());
        e
    }

    fn x2apic(id: u32, flags: u32) -> Vec<u8> {
        let mut e = vec![LOCAL_X2APIC, 16, 0, 0];
        e.extend_from_slice(&id.to_le_bytes());
        e.extend_from_slice(&flags.to_le_bytes());
        e.extend_from_slice(&0u32.to_le_bytes());
        e
    }

    fn put(mem: &mut Mem, at: usize, bytes: &[u8]) {
        if let Some(d) = mem.0.get_mut(at..at + bytes.len()) {
            d.copy_from_slice(bytes);
        }
    }

    fn rsdp(revision: u8, root: u64) -> Vec<u8> {
        let mut r = vec![0u8; 36];
        r[..8].copy_from_slice(RSDP_SIGNATURE);
        r[15] = revision;
        r[16..20].copy_from_slice(&(root as u32).to_le_bytes());
        r[20..24].copy_from_slice(&36u32.to_le_bytes());
        r[24..32].copy_from_slice(&root.to_le_bytes());
        // The v1 checksum covers 20 bytes, the extended one all 36.
        let mut v1 = r[..20].to_vec();
        fix_checksum(&mut v1, 8);
        r[8] = v1[8];
        fix_checksum(&mut r, 32);
        r
    }

    /// RSDP at 0x100, root table at 0x1000, an "HPET" at 0x2000 and the
    /// MADT at 0x3000.
    fn machine(revision: u8, madt_entries: &[&[u8]]) -> Mem {
        let mut mem = Mem(vec![0; 0x1_0000]);
        put(&mut mem, 0x100, &rsdp(revision, 0x1000));
        let (sig, width) = if revision >= 2 {
            (b"XSDT", 8)
        } else {
            (b"RSDT", 4)
        };
        let mut body = Vec::new();
        for addr in [0x2000u64, 0x3000] {
            body.extend_from_slice(&addr.to_le_bytes()[..width]);
        }
        put(&mut mem, 0x1000, &table(sig, &body));
        put(&mut mem, 0x2000, &table(b"HPET", &[0; 20]));
        put(
            &mut mem,
            0x3000,
            &table(MADT_SIGNATURE, &madt_body(madt_entries)),
        );
        mem
    }

    #[test]
    fn finds_enabled_cpus_acpi2() {
        let ioapic = [1u8, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0];
        let mem = machine(
            2,
            &[
                &local_apic(0, 1),
                &local_apic(2, 1),
                &ioapic,
                &local_apic(4, 2), // online-capable, not enabled
                &local_apic(6, 1),
                &x2apic(2, 1), // listed twice
                &x2apic(300, 1),
            ],
        );
        assert_eq!(cpus(&mem, 0x100), Ok(vec![0, 2, 6, 300]));
        assert_eq!(root_tables(&mem, 0x100), Ok(vec![0x2000, 0x3000]));
    }

    #[test]
    fn acpi1_rsdt() {
        let mem = machine(0, &[&local_apic(0, 1), &local_apic(1, 1)]);
        assert_eq!(cpus(&mem, 0x100), Ok(vec![0, 1]));
    }

    #[test]
    fn broken_tables() {
        let mem = Mem(vec![0; 64]);
        assert_eq!(cpus(&mem, 0x100), Err("the RSDP is not readable".into()));
        assert_eq!(cpus(&mem, 0), Err("no valid RSDP".into()));

        let mut mem = machine(2, &[&local_apic(0, 1)]);
        // A bad MADT checksum.
        if let Some(b) = mem.0.get_mut(0x3000 + 40) {
            *b ^= 1;
        }
        assert_eq!(cpus(&mem, 0x100), Err("the MADT is invalid".into()));
        // A bad extended RSDP checksum.
        if let Some(b) = mem.0.get_mut(0x100 + 32) {
            *b ^= 1;
        }
        assert_eq!(
            cpus(&mem, 0x100),
            Err("the ACPI 2.0 RSDP fails its checksum".into())
        );
        // The ACPI 2.0 part beyond the end of memory.
        let mut mem = Mem(vec![0; 0x110]);
        put(&mut mem, 0xf0, &rsdp(2, 0x1000)[..20]);
        assert_eq!(
            cpus(&mem, 0xf0),
            Err("the ACPI 2.0 RSDP is not readable".into())
        );
        // A root table that is not there.
        let mut mem = Mem(vec![0; 0x1000]);
        put(&mut mem, 0x100, &rsdp(2, 0x8000));
        assert_eq!(
            cpus(&mem, 0x100),
            Err("the root system description table is invalid".into())
        );
    }

    #[test]
    fn no_madt() {
        let mut mem = Mem(vec![0; 0x1_0000]);
        put(&mut mem, 0x100, &rsdp(2, 0x1000));
        // One entry beyond memory, one table without a MADT.
        let mut body = Vec::new();
        body.extend_from_slice(&0x10_0000u64.to_le_bytes());
        body.extend_from_slice(&0x2000u64.to_le_bytes());
        put(&mut mem, 0x1000, &table(b"XSDT", &body));
        put(&mut mem, 0x2000, &table(b"FACP", &[0; 8]));
        assert_eq!(cpus(&mem, 0x100), Err("no MADT".into()));
    }

    #[test]
    fn madt_edge_cases() {
        // A zero-length entry ends the walk; a truncated entry is skipped.
        let t = table(MADT_SIGNATURE, &madt_body(&[&local_apic(3, 1), &[0, 0]]));
        assert_eq!(madt_apic_ids(&t), vec![3]);
        let t = table(MADT_SIGNATURE, &madt_body(&[&[LOCAL_APIC, 4, 0, 7]]));
        assert_eq!(madt_apic_ids(&t), Vec::<u32>::new());
        assert_eq!(madt_apic_ids(&[]), Vec::<u32>::new());
        // A table header claiming an absurd length.
        let mut mem = Mem(vec![0; 0x100]);
        let mut h = table(b"APIC", &[]);
        h[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        put(&mut mem, 0, &h);
        assert_eq!(read_table(&mem, 0), None);
    }

    #[test]
    fn the_largest_madt() {
        // 1 MiB of distinct x2APIC entries, then one repeated: with a
        // quadratic dedupe this took billions of comparisons.
        let count = (MAX_TABLE_LEN as usize - MADT_ENTRIES) / 16;
        let mut body = vec![0u8; 8];
        for id in 0..count as u32 - 1 {
            body.extend_from_slice(&x2apic(id, 1));
        }
        body.extend_from_slice(&x2apic(7, 1));
        let ids = madt_apic_ids(&table(MADT_SIGNATURE, &body));
        assert_eq!(ids.len(), count - 1);
        assert!(ids.iter().copied().eq(0..count as u32 - 1));
    }
}
