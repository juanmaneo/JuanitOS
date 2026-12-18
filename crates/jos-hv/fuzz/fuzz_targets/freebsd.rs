// SPDX-License-Identifier: BSD-3-Clause
//! A FreeBSD kernel from the ESP, its loader.conf and preloaded modules,
//! and the boot plan made for them. The ELF file is built from fuzzed
//! program and section headers (and also parsed as raw bytes). A plan
//! keeps everything it adds clear of the kernel and of each other, below
//! `kernend`, which leaves the kernel room inside what its page tables
//! map; the preload metadata parses back to what the plan says (kernel,
//! envp, kernend, howto, each module where its bytes are), and the
//! environment block to the variables.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::freebsd::{
    self, Env, Kernel, Module, HEADROOM, KERNBASE, KERNEL_NAME, LOW_END, MAPPED, PML4_ADDR,
    STACK_ADDR, TRAMPOLINE_ADDR,
};
use jos_hv::layout::PAGE;
use libfuzzer_sys::fuzz_target;

const MODINFO_END: u32 = 0;
const MODINFO_NAME: u32 = 1;
const MODINFO_TYPE: u32 = 2;
const MODINFO_ADDR: u32 = 3;
const MODINFO_SIZE: u32 = 4;
const MODINFOMD_ENVP: u32 = 0x8006;
const MODINFOMD_HOWTO: u32 = 0x8007;
const MODINFOMD_KERNEND: u32 = 0x8008;

#[derive(Arbitrary, Debug)]
struct Phdr {
    /// 0: PT_LOAD, 1: PT_DYNAMIC, else PT_NOTE.
    kind: u8,
    offset: u16,
    /// Above `KERNBASE` (wrapping), or this address outright.
    vaddr: u32,
    raw_vaddr: Option<u64>,
    filesz: u16,
    memsz: u32,
}

#[derive(Arbitrary, Debug)]
struct Shdr {
    symtab: bool,
    link: u8,
    offset: u16,
    size: u16,
}

#[derive(Arbitrary, Debug)]
struct Input {
    raw: Vec<u8>,
    /// Above `KERNBASE` (wrapping), or this address outright.
    entry: u32,
    raw_entry: Option<u64>,
    phdrs: Vec<Phdr>,
    shdrs: Vec<Shdr>,
    bad_shentsize: bool,
    truncate: Option<u16>,
    body: Vec<u8>,
    modules: Vec<(bool, Vec<u8>)>,
    conf: String,
    ram_mib: u16,
}

fn put(b: &mut Vec<u8>, at: usize, v: u64, len: usize) {
    if b.len() < at + len {
        b.resize(at + len, 0);
    }
    if let Some(dst) = b.get_mut(at..at + len) {
        dst.copy_from_slice(v.to_le_bytes().get(..len).unwrap_or_default());
    }
}

fn le(b: &[u8], at: usize, len: usize) -> Option<u64> {
    let mut v = [0u8; 8];
    v.get_mut(..len)?.copy_from_slice(b.get(at..at + len)?);
    Some(u64::from_le_bytes(v))
}

/// An ELF64 x86-64 executable with those headers, `body` after them.
fn elf(input: &Input) -> Vec<u8> {
    let phdrs: Vec<&Phdr> = input.phdrs.iter().take(8).collect();
    let shdrs: Vec<&Shdr> = input.shdrs.iter().take(8).collect();
    let phoff = 64;
    let shoff = phoff + 56 * phdrs.len();
    let mut b = vec![0u8; shoff + 64 * shdrs.len()];
    put(&mut b, 0, 0x464c_457f, 4);
    put(&mut b, 4, 0x0102, 2);
    put(&mut b, 16, 2, 2);
    put(&mut b, 18, 62, 2);
    let entry = input
        .raw_entry
        .unwrap_or(KERNBASE.wrapping_add(u64::from(input.entry)));
    put(&mut b, 24, entry, 8);
    put(&mut b, 32, phoff as u64, 8);
    put(
        &mut b,
        40,
        if shdrs.is_empty() { 0 } else { shoff as u64 },
        8,
    );
    put(&mut b, 54, 56, 2);
    put(&mut b, 56, phdrs.len() as u64, 2);
    put(&mut b, 58, if input.bad_shentsize { 40 } else { 64 }, 2);
    put(&mut b, 60, shdrs.len() as u64, 2);
    for (i, p) in phdrs.iter().enumerate() {
        let at = phoff + 56 * i;
        let kind = match p.kind {
            0 => 1,
            1 => 2,
            _ => 4,
        };
        put(&mut b, at, kind, 4);
        put(&mut b, at + 8, u64::from(p.offset), 8);
        let vaddr = p
            .raw_vaddr
            .unwrap_or(KERNBASE.wrapping_add(u64::from(p.vaddr)));
        put(&mut b, at + 16, vaddr, 8);
        put(&mut b, at + 32, u64::from(p.filesz), 8);
        put(&mut b, at + 40, u64::from(p.memsz), 8);
    }
    for (i, s) in shdrs.iter().enumerate() {
        let at = shoff + 64 * i;
        put(&mut b, at + 4, if s.symtab { 2 } else { 3 }, 4);
        put(&mut b, at + 24, u64::from(s.offset), 8);
        put(&mut b, at + 32, u64::from(s.size), 8);
        put(&mut b, at + 40, u64::from(s.link), 4);
    }
    b.extend_from_slice(&input.body);
    if let Some(n) = input.truncate {
        b.truncate(usize::from(n));
    }
    b
}

fuzz_target!(|input: Input| {
    // Whatever the bytes, on their own.
    let _ = Kernel::parse(&input.raw);

    let mut env = Env::defaults();
    env.parse_conf(&input.conf);
    let named_root = env.get("vfs.root.mountfrom").is_some();
    let images: Vec<Vec<u8>> = input
        .modules
        .iter()
        .take(3)
        .map(|(iso, data)| {
            let mut data = data.clone();
            if *iso {
                data.resize(data.len().max(0x8006), 0);
                data.splice(0x8001..0x8006, *b"CD001");
            }
            data
        })
        .collect();
    let modules: Vec<Module> = images.iter().map(|d| Module::md_image(d)).collect();
    if let Some(m) = modules.first() {
        env.default_root(m.data);
        if !named_root {
            let fs = if freebsd::is_iso9660(m.data) {
                "cd9660"
            } else {
                "ufs"
            };
            assert_eq!(
                env.get("vfs.root.mountfrom"),
                Some(format!("{fs}:/dev/md0").as_str())
            );
        }
    }
    check_env(&env);

    let image = elf(&input);
    let Ok(kernel) = Kernel::parse(&image) else {
        return;
    };
    assert!(!kernel.segments.is_empty());
    assert_eq!(kernel.end % 8, 0);
    for &(gpa, data) in &kernel.segments {
        assert!(gpa >= kernel.start && gpa + data.len() as u64 <= kernel.end);
    }
    assert!((KERNBASE + kernel.start..KERNBASE + kernel.end).contains(&kernel.entry));

    let ram = u64::from(input.ram_mib) << 20;
    let plan = freebsd::plan(&kernel, &modules, &env, ram);
    let Ok(plan) = plan else {
        // Only a kernel too low, or too much for the guest, is refused:
        // a small one in a big guest always fits.
        let small = kernel.end + kernel.symbols_len() + (1 << 20) < 64 << 20
            && images.iter().all(|d| d.len() < 1 << 20)
            && env.bytes().len() < 1 << 20;
        assert!(kernel.start < LOW_END || !small || ram < 128 << 20);
        return;
    };
    let limit = ram.min(MAPPED);
    for at in [plan.envp, plan.modulep, plan.kernend] {
        assert_eq!(at % PAGE, 0);
    }
    assert!(kernel.end <= plan.envp && plan.envp < plan.modulep && plan.modulep < plan.kernend);
    assert!(plan.kernend + HEADROOM <= limit);
    assert_eq!(plan.howto, env.howto());
    assert_eq!(plan.start.rip, TRAMPOLINE_ADDR);

    // Everything below kernend; what the plan adds overlaps nothing.
    let n = kernel.segments.len();
    let mut added: Vec<(u64, u64)> = Vec::new();
    for (i, c) in plan.chunks.iter().enumerate() {
        let end = c.gpa + c.bytes.len() as u64;
        assert!(end <= plan.kernend, "chunk {i} at {:#x}", c.gpa);
        if i < n {
            continue;
        }
        assert!(
            end <= kernel.start || c.gpa >= kernel.end,
            "chunk {i} on the kernel"
        );
        for &(s, e) in &added {
            assert!(
                end <= s || c.gpa >= e || c.bytes.is_empty(),
                "chunk {i} overlaps"
            );
        }
        if !c.bytes.is_empty() {
            added.push((c.gpa, end));
        }
    }
    // An empty module may share its address with what follows it.
    let at = |gpa: u64| {
        plan.chunks
            .iter()
            .skip(n)
            .find(|c| c.gpa == gpa && !c.bytes.is_empty())
    };
    assert_eq!(at(plan.envp).map(|c| c.bytes.to_vec()), Some(env.bytes()));
    let stack = at(STACK_ADDR).map(|c| c.bytes.to_vec()).unwrap_or_default();
    assert_eq!(le(&stack, 4, 4), Some(plan.modulep));
    assert_eq!(le(&stack, 8, 4), Some(plan.kernend));
    assert!(at(PML4_ADDR).is_some());
    let tramp = at(TRAMPOLINE_ADDR)
        .map(|c| c.bytes.to_vec())
        .unwrap_or_default();
    assert_eq!(
        le(&tramp, tramp.len().saturating_sub(10), 8),
        Some(kernel.entry)
    );

    // The metadata, record by record.
    let md = at(plan.modulep)
        .map(|c| c.bytes.to_vec())
        .unwrap_or_default();
    let mut records = Vec::new();
    let mut pos = 0;
    loop {
        let (kind, len) = (le(&md, pos, 4), le(&md, pos + 4, 4));
        assert!(kind.is_some() && len.is_some(), "metadata cut at {pos}");
        let (kind, len) = (kind.unwrap_or_default(), len.unwrap_or_default());
        let data = md.get(pos + 8..pos + 8 + len as usize);
        assert!(data.is_some(), "record at {pos} cut");
        let data = data.unwrap_or_default();
        if kind as u32 == MODINFO_END {
            assert_eq!(pos + 8, md.len());
            break;
        }
        records.push((kind as u32, data.to_vec()));
        pos = (pos + 8 + len as usize).next_multiple_of(8);
    }
    let value = |kind: u32| records.iter().find(|r| r.0 == kind).map(|r| r.1.clone());
    assert_eq!(
        value(MODINFO_NAME),
        Some(format!("{KERNEL_NAME}\0").into_bytes())
    );
    let u64_of = |d: Option<Vec<u8>>| d.and_then(|d| le(&d, 0, 8));
    assert_eq!(u64_of(value(MODINFOMD_KERNEND)), Some(plan.kernend));
    assert_eq!(u64_of(value(MODINFOMD_ENVP)), Some(plan.envp));
    assert_eq!(
        value(MODINFOMD_HOWTO).and_then(|d| le(&d, 0, 4)),
        Some(u64::from(plan.howto))
    );
    let names = records.iter().filter(|r| r.0 == MODINFO_NAME).count();
    assert_eq!(names, 1 + modules.len());
    let addrs: Vec<u64> = records
        .iter()
        .filter(|r| r.0 == MODINFO_ADDR)
        .filter_map(|r| le(&r.1, 0, 8))
        .collect();
    let sizes: Vec<u64> = records
        .iter()
        .filter(|r| r.0 == MODINFO_SIZE)
        .filter_map(|r| le(&r.1, 0, 8))
        .collect();
    assert_eq!(addrs.first(), Some(&kernel.start));
    assert_eq!(
        records.iter().filter(|r| r.0 == MODINFO_TYPE).count(),
        names
    );
    for (i, m) in modules.iter().enumerate() {
        let (addr, size) = (addrs.get(i + 1).copied(), sizes.get(i + 1).copied());
        assert_eq!(size, Some(m.data.len() as u64));
        assert_eq!(addr.map(|a| a % PAGE), Some(0));
        if !m.data.is_empty() {
            let chunk = addr.and_then(at);
            assert_eq!(chunk.map(|c| &*c.bytes), Some(m.data));
        }
    }
});

/// The environment block: `name=value` strings, then an empty one.
fn check_env(env: &Env) {
    let bytes = env.bytes();
    assert_eq!(bytes.last(), Some(&0));
    let lines: Vec<String> = env.lines().collect();
    let body = bytes.get(..bytes.len() - 1).unwrap_or_default();
    let vars: Vec<&[u8]> = if body.is_empty() {
        Vec::new()
    } else {
        body.strip_suffix(&[0])
            .unwrap_or(body)
            .split(|&b| b == 0)
            .collect()
    };
    assert_eq!(vars.len(), lines.len(), "a NUL inside a variable");
    for (var, line) in vars.iter().zip(&lines) {
        let var = String::from_utf8_lossy(var);
        let (name, value) = var.split_once('=').unwrap_or_default();
        assert!(!name.is_empty());
        assert_eq!(*line, format!("{name}=\"{value}\""));
    }
}
