// SPDX-License-Identifier: BSD-3-Clause
//! The firmware's ACPI tables, as the kernel finds its processors in
//! them: an RSDP, a root table (RSDT or XSDT) and the tables it lists,
//! laid out in memory the fuzzer also fills, each with its checksum
//! fixed or not, its length field true or not. The MADT walk also runs
//! on raw bytes. Lists of processors have no duplicates.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::acpi;
use jos_hv_fuzz::Flat;
use libfuzzer_sys::fuzz_target;

/// The memory the tables live in.
const SIZE: usize = 1 << 16;

#[derive(Arbitrary, Debug)]
struct Input {
    /// Where the memory is.
    base: u32,
    rsdp_at: u16,
    revision: u8,
    fix_rsdp: bool,
    root: Table,
    /// Root-table entries: one of `tables` or an arbitrary address.
    entries: Vec<Entry>,
    tables: Vec<Table>,
    background: Vec<u8>,
}

#[derive(Arbitrary, Debug)]
enum Entry {
    Table(u8),
    Address(u64),
}

#[derive(Arbitrary, Debug)]
struct Table {
    at: u16,
    signature: Signature,
    /// The length field: the real length, or this.
    length: Option<u32>,
    fix_checksum: bool,
    body: Vec<u8>,
}

#[derive(Arbitrary, Debug)]
enum Signature {
    Madt,
    Other([u8; 4]),
}

fn put(mem: &mut [u8], at: usize, bytes: &[u8]) {
    let end = (at + bytes.len()).min(mem.len());
    if let (Some(dst), Some(src)) = (mem.get_mut(at..end), bytes.get(..end.saturating_sub(at))) {
        dst.copy_from_slice(src);
    }
}

fn checksum(bytes: &mut [u8], at: usize) {
    if let Some(b) = bytes.get_mut(at) {
        *b = 0;
    }
    let sum = bytes.iter().fold(0u8, |s, b| s.wrapping_add(*b));
    if let Some(b) = bytes.get_mut(at) {
        *b = 0u8.wrapping_sub(sum);
    }
}

fn table(t: &Table, signature: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 36];
    put(&mut v, 0, signature);
    let len = t.length.unwrap_or((36 + body.len()) as u32);
    put(&mut v, 4, &len.to_le_bytes());
    v.extend_from_slice(body);
    if t.fix_checksum {
        checksum(&mut v, 9);
    }
    v
}

fn signature(t: &Table) -> [u8; 4] {
    match t.signature {
        Signature::Madt => *b"APIC",
        Signature::Other(s) => s,
    }
}

fn no_duplicates(ids: &[u32]) {
    for (i, id) in ids.iter().enumerate() {
        assert!(!ids.iter().skip(i + 1).any(|x| x == id), "{id} twice");
    }
}

fuzz_target!(|input: Input| {
    no_duplicates(&acpi::madt_apic_ids(&input.background));

    let base = u64::from(input.base);
    let mut mem = input.background.clone();
    mem.resize(SIZE, 0);
    let address = |at: u16| base + u64::from(at);
    for t in &input.tables {
        put(
            &mut mem,
            usize::from(t.at),
            &table(t, &signature(t), &t.body),
        );
    }
    let wide = input.revision >= 2;
    let mut body = Vec::new();
    for e in &input.entries {
        let addr = match e {
            Entry::Table(i) => input
                .tables
                .get(usize::from(*i))
                .map_or(0, |t| address(t.at)),
            Entry::Address(a) => *a,
        };
        if wide {
            body.extend_from_slice(&addr.to_le_bytes());
        } else {
            body.extend_from_slice(&(addr as u32).to_le_bytes());
        }
    }
    body.extend_from_slice(&input.root.body);
    let sig = if wide { *b"XSDT" } else { *b"RSDT" };
    put(
        &mut mem,
        usize::from(input.root.at),
        &table(&input.root, &sig, &body),
    );

    let root = address(input.root.at);
    let mut rsdp = vec![0u8; 36];
    put(&mut rsdp, 0, b"RSD PTR ");
    put(&mut rsdp, 15, &[input.revision]);
    put(&mut rsdp, 16, &(root as u32).to_le_bytes());
    put(&mut rsdp, 20, &36u32.to_le_bytes());
    put(&mut rsdp, 24, &root.to_le_bytes());
    if input.fix_rsdp {
        if let Some(v1) = rsdp.get_mut(..20) {
            checksum(v1, 8);
        }
        checksum(&mut rsdp, 32);
    }
    put(&mut mem, usize::from(input.rsdp_at), &rsdp);

    let memory = Flat { base, bytes: &mem };
    let rsdp = address(input.rsdp_at);
    if let Ok(tables) = acpi::root_tables(&memory, rsdp) {
        // At most what a root table of the largest length lists.
        assert!(tables.len() <= (1 << 20) / 4);
    }
    if let Ok(ids) = acpi::cpus(&memory, rsdp) {
        no_duplicates(&ids);
    }
});
