// SPDX-License-Identifier: BSD-3-Clause
//! Booting a FreeBSD/amd64 kernel directly, the way bhyveload(8) and its
//! userboot do: no BIOS, no loader inside the guest.
//!
//! The kernel is an ELF executable linked at `KERNBASE + 2 MiB`
//! (0xffffffff80200000); each of its segments goes to guest-physical
//! `vaddr - KERNBASE`. After it, in order, each page-aligned like the
//! loader does it (`stand/common/metadata.c`, `stand/userboot`):
//!
//! | what                       | notes                                    |
//! |----------------------------|------------------------------------------|
//! | the kernel's symbols       | `.symtab` and `.strtab`, each after its  |
//! |                            | size, for DDB and stack traces           |
//! | preloaded modules          | raw files such as an `md_image` root     |
//! | the static environment     | `name=value\0...\0\0`, from defaults and |
//! |                            | a `loader.conf`-style file               |
//! | the preload metadata       | `MODINFO_*` records: the kernel (and its |
//! |                            | howto, envp, kernend, SMAP memory map,   |
//! |                            | ELF and section headers, symbols), then  |
//! |                            | each module                              |
//!
//! `kernend`, the first free page after all that, is where the kernel
//! starts allocating. The kernel is entered at `btext` in long mode on
//! the loader's page tables, with the stack holding a 32-bit return
//! address, `modulep` and `kernend` (`sys/amd64/amd64/locore.S`). The
//! page tables are userboot's: every 1 GiB slot of the address space maps
//! the first GiB of guest memory with 2 MiB pages, so both the identity
//! map and `KERNBASE` work. `hammer_time` reads them back to find where
//! the kernel was loaded (`amd64_loadaddr`).
//!
//! Low guest memory:
//!
//! | address | what                                                    |
//! |---------|---------------------------------------------------------|
//! | 0x1000  | the stack: return address, `modulep`, `kernend`         |
//! | 0x2000  | PML4, PDPT (0x3000), page directory (0x4000)            |
//! | 0x5000  | a GDT: 64-bit code at 0x08, data at 0x10 (userboot's),  |
//! |         | 32-bit code at 0x18                                     |
//! | 0x6000  | a trampoline from flat protected mode to the kernel     |
//!
//! bhyveload sets the long-mode registers of the virtual CPU directly.
//! Here the vCPU starts in flat 32-bit protected mode, like a Linux
//! guest, and the trampoline turns on PAE, the page tables, EFER.LME and
//! paging itself, then jumps to 64-bit code that loads the data segments
//! and the stack and enters the kernel: the state at `btext` is the same,
//! and no backend needs a third way to start a guest.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use crate::guest_acpi;
use crate::layout::PAGE;
use crate::linux::e820_map;
use crate::seg::{Segment, StartState, AR_CODE, AR_DATA};

/// Where the kernel's address space starts: guest-physical 0.
pub const KERNBASE: u64 = 0xffff_ffff_8000_0000;
pub const STACK_ADDR: u64 = 0x1000;
pub const PML4_ADDR: u64 = 0x2000;
const PDPT_ADDR: u64 = 0x3000;
const PD_ADDR: u64 = 0x4000;
pub const GDT_ADDR: u64 = 0x5000;
pub const TRAMPOLINE_ADDR: u64 = 0x6000;
/// Nothing of the kernel's may go below this (the boot structures and
/// the BIOS area).
pub const LOW_END: u64 = 0x10_0000;
/// What the loader's page tables map.
pub const MAPPED: u64 = 1 << 30;
/// Room the kernel needs above `kernend` for its first allocations
/// (stack, per-CPU data, page tables, message buffer) and to run at all.
pub const HEADROOM: u64 = 32 << 20;

/// The GDT: userboot's selectors, plus 32-bit code for the trampoline.
pub const CODE64: u16 = 0x08;
pub const DATA: u16 = 0x10;
pub const CODE32: u16 = 0x18;
const GDT: [u64; 4] = [
    0,
    0x00af_9b00_0000_ffff,
    0x00cf_9300_0000_ffff,
    0x00cf_9b00_0000_ffff,
];

const CR0_PE: u32 = 1;
const CR0_ET: u32 = 1 << 4;
const CR0_NE: u32 = 1 << 5;
const CR0_PG: u32 = 1 << 31;
const CR4_PAE: u32 = 1 << 5;
const MSR_EFER: u32 = 0xc000_0080;
const EFER_LME: u32 = 1 << 8;
/// Page-table entry bits: present, writable, 2 MiB page.
const PG_V: u64 = 1;
const PG_RW: u64 = 2;
const PG_PS: u64 = 0x80;

/// ELF.
const EHDR_LEN: usize = 64;
const PHDR_LEN: usize = 56;
const SHDR_LEN: usize = 64;
const ET_EXEC: u64 = 2;
const EM_X86_64: u64 = 62;
const PT_LOAD: u64 = 1;
const PT_DYNAMIC: u64 = 2;
const SHT_SYMTAB: u64 = 2;

/// `sys/sys/linker.h` and `sys/x86/include/metadata.h`.
const MODINFO_END: u32 = 0;
const MODINFO_NAME: u32 = 1;
const MODINFO_TYPE: u32 = 2;
const MODINFO_ADDR: u32 = 3;
const MODINFO_SIZE: u32 = 4;
const MODINFO_METADATA: u32 = 0x8000;
const MODINFOMD_ELFHDR: u32 = 2;
const MODINFOMD_SSYM: u32 = 3;
const MODINFOMD_ESYM: u32 = 4;
const MODINFOMD_DYNAMIC: u32 = 5;
const MODINFOMD_ENVP: u32 = 6;
const MODINFOMD_HOWTO: u32 = 7;
const MODINFOMD_KERNEND: u32 = 8;
const MODINFOMD_SHDR: u32 = 9;
const MODINFOMD_SMAP: u32 = 0x1001;

/// The kernel's name and type in the metadata (`preload_kerntype`).
pub const KERNEL_NAME: &str = "/boot/kernel/kernel";
const KERNEL_TYPE: &str = "elf kernel";

/// `sys/sys/reboot.h`: boot flags.
pub const RB_SINGLE: u32 = 0x2;
pub const RB_VERBOSE: u32 = 0x800;
pub const RB_SERIAL: u32 = 0x1000;
pub const RB_MUTE: u32 = 0x10000;
/// The environment variables that set boot flags (`sys/kern/subr_boot.c`).
const HOWTO_NAMES: [(&str, u32); 12] = [
    ("boot_askname", 0x1),
    ("boot_cdrom", 0x2000),
    ("boot_ddb", 0x40),
    ("boot_dfltroot", 0x20),
    ("boot_gdb", 0x8000),
    ("boot_multicons", 0x2000_0000),
    ("boot_mute", RB_MUTE),
    ("boot_mutemsgs", 0x80_0000),
    ("boot_pause", 0x10_0000),
    ("boot_serial", RB_SERIAL),
    ("boot_single", RB_SINGLE),
    ("boot_verbose", RB_VERBOSE),
];

/// What every guest's environment starts with: the console on COM1
/// (what `console=comconsole` and `/boot/device.hints` give a bhyve
/// guest), the PC's clocks on the ISA bus.
const DEFAULT_ENV: [(&str, &str); 14] = [
    ("console", "comconsole"),
    ("comconsole_speed", "115200"),
    ("hw.uart.console", "io:0x3f8,br:115200"),
    ("hint.uart.0.at", "isa"),
    ("hint.uart.0.port", "0x3F8"),
    ("hint.uart.0.flags", "0x10"),
    ("hint.uart.0.irq", "4"),
    ("hint.atrtc.0.at", "isa"),
    ("hint.atrtc.0.port", "0x70"),
    ("hint.atrtc.0.irq", "8"),
    ("hint.attimer.0.at", "isa"),
    ("hint.attimer.0.port", "0x40"),
    ("hint.attimer.0.irq", "0"),
    ("kernelname", KERNEL_NAME),
];

/// The little-endian number of `len` bytes at `at`, 0 out of bounds.
fn le(b: &[u8], at: usize, len: usize) -> u64 {
    b.get(at..at.saturating_add(len))
        .unwrap_or(&[])
        .iter()
        .rev()
        .fold(0, |v, &x| (v << 8) | u64::from(x))
}

/// `len` bytes of `b` at file offset `at`, if they are all there.
fn slice(b: &[u8], at: u64, len: u64) -> Option<&[u8]> {
    let start = at as usize;
    let end = start.checked_add(len as usize)?;
    b.get(start..end)
}

fn align(v: u64, to: u64) -> u64 {
    v.div_ceil(to) * to
}

/// A FreeBSD kernel, checked and located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kernel<'a> {
    /// `btext`.
    pub entry: u64,
    /// Each loadable segment: where it goes and its bytes in the file (the
    /// rest of the segment, its BSS, is zero as fresh guest memory is).
    pub segments: Vec<(u64, &'a [u8])>,
    /// The guest-physical range the segments span (the end rounded to 8).
    pub start: u64,
    pub end: u64,
    ehdr: &'a [u8],
    shdrs: Option<&'a [u8]>,
    /// `.symtab` and its string table.
    symbols: Option<(&'a [u8], &'a [u8])>,
    dynamic: Option<u64>,
}

impl<'a> Kernel<'a> {
    pub fn parse(image: &'a [u8]) -> Result<Self, &'static str> {
        let ehdr = image.get(..EHDR_LEN).ok_or("too short for an ELF file")?;
        if ehdr.get(..4) != Some(b"\x7fELF") {
            return Err("not an ELF file");
        }
        // 64-bit, little-endian, an x86-64 executable.
        if le(ehdr, 4, 2) != 0x0102 || le(ehdr, 16, 2) != ET_EXEC || le(ehdr, 18, 2) != EM_X86_64 {
            return Err("not an x86-64 ELF executable");
        }
        let entry = le(ehdr, 24, 8);
        let phnum = le(ehdr, 56, 2);
        if le(ehdr, 54, 2) != PHDR_LEN as u64 {
            return Err("unexpected program header size");
        }
        let phdrs = slice(image, le(ehdr, 32, 8), phnum * PHDR_LEN as u64)
            .ok_or("program headers out of the file")?;

        let mut segments = Vec::new();
        let (mut start, mut end) = (u64::MAX, 0);
        let mut dynamic = None;
        for ph in phdrs.as_chunks::<PHDR_LEN>().0 {
            let vaddr = le(ph, 16, 8);
            match le(ph, 0, 4) {
                PT_LOAD => {
                    let (filesz, memsz) = (le(ph, 32, 8), le(ph, 40, 8));
                    let phys = vaddr
                        .checked_sub(KERNBASE)
                        .filter(|_| filesz <= memsz && vaddr.checked_add(memsz).is_some())
                        .ok_or("a segment is not in the kernel's address space")?;
                    let data =
                        slice(image, le(ph, 8, 8), filesz).ok_or("a segment is out of the file")?;
                    segments.push((phys, data));
                    start = start.min(phys);
                    end = end.max(phys + memsz);
                }
                PT_DYNAMIC => dynamic = Some(vaddr),
                _ => {}
            }
        }
        if segments.is_empty() {
            return Err("no loadable segment");
        }
        if !(KERNBASE + start..KERNBASE + end).contains(&entry) {
            return Err("the entry point is outside the kernel");
        }

        // The section headers, for the symbols (a kernel without them
        // boots all the same).
        let shdrs = slice(image, le(ehdr, 40, 8), le(ehdr, 60, 2) * SHDR_LEN as u64)
            .filter(|s| !s.is_empty() && le(ehdr, 58, 2) == SHDR_LEN as u64);
        let section = |s: &[u8]| slice(image, le(s, 24, 8), le(s, 32, 8));
        let symbols = shdrs.and_then(|table| {
            let all = table.as_chunks::<SHDR_LEN>().0;
            let symtab = all.iter().find(|s| le(*s, 4, 4) == SHT_SYMTAB)?;
            let strtab = all.get(le(symtab, 40, 4) as usize)?;
            Some((section(symtab)?, section(strtab)?))
        });
        Ok(Kernel {
            entry,
            segments,
            start,
            end: align(end, 8),
            ehdr,
            shdrs,
            symbols,
            dynamic,
        })
    }

    /// The size of the symbol tables, as loaded.
    pub fn symbols_len(&self) -> u64 {
        self.symbols.map_or(0, |(s, t)| {
            align(8 + s.len() as u64, 8) + align(8 + t.len() as u64, 8)
        })
    }
}

/// A file preloaded with the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Module<'a> {
    pub name: &'a str,
    /// What the kernel looks it up by, e.g. `md_image`.
    pub kind: &'a str,
    pub data: &'a [u8],
}

impl<'a> Module<'a> {
    /// A disk image for md(4), the way `mfsroot_load="YES"` brings it.
    pub fn md_image(data: &'a [u8]) -> Self {
        Module {
            name: "/boot/mfsroot",
            kind: "md_image",
            data,
        }
    }
}

/// Whether a disk image is ISO 9660 (a volume descriptor at sector 16).
pub fn is_iso9660(image: &[u8]) -> bool {
    image.get(0x8001..0x8006) == Some(b"CD001")
}

/// The kernel's static environment, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Env {
    vars: Vec<(String, String)>,
}

impl Env {
    /// [`DEFAULT_ENV`].
    pub fn defaults() -> Self {
        let mut env = Env::default();
        for (name, value) in DEFAULT_ENV {
            env.set(name, value);
        }
        // Where the ACPI tables are, as the loader tells the kernel
        // (`acpi_get_root_from_loader`): no need to scan for them.
        env.set(
            "acpi.rsdp",
            &alloc::format!("{:#010x}", guest_acpi::RSDP_ADDR),
        );
        env
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Set `name`, in place if it is there already.
    pub fn set(&mut self, name: &str, value: &str) {
        match self.vars.iter_mut().find(|(n, _)| n == name) {
            Some((_, v)) => *v = String::from(value),
            None => self.vars.push((String::from(name), String::from(value))),
        }
    }

    /// Add the settings of a `loader.conf`: `name=value` or
    /// `name="value"` lines, `#` comments. Malformed lines are skipped,
    /// as the loader does after a complaint; so are lines with a NUL,
    /// which would end the variable early in the kernel's copy.
    pub fn parse_conf(&mut self, text: &str) {
        for line in text.lines().filter(|l| !l.contains('\0')) {
            let Some((name, rest)) = line.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() || name.starts_with('#') || name.contains(char::is_whitespace) {
                continue;
            }
            let rest = rest.trim_start();
            let value = match rest.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next().unwrap_or(""),
                None => rest
                    .split(|c: char| c.is_whitespace() || c == '#')
                    .next()
                    .unwrap_or(""),
            };
            self.set(name, value);
        }
    }

    /// Root on md(4) from a preloaded image, unless the environment
    /// names a root already.
    pub fn default_root(&mut self, image: &[u8]) {
        if self.get("vfs.root.mountfrom").is_none() {
            let fs = if is_iso9660(image) { "cd9660" } else { "ufs" };
            self.set("vfs.root.mountfrom", &alloc::format!("{fs}:/dev/md0"));
        }
    }

    /// `boothowto`, as the loader derives it (`md_getboothowto`).
    pub fn howto(&self) -> u32 {
        let mut howto = 0;
        for (name, flag) in HOWTO_NAMES {
            if self
                .get(name)
                .is_some_and(|v| !v.eq_ignore_ascii_case("no"))
            {
                howto |= flag;
            }
        }
        match self.get("console") {
            Some("comconsole") => howto | RB_SERIAL,
            Some("nullconsole") => howto | RB_MUTE,
            _ => howto,
        }
    }

    /// `name=value\0...\0\0`, as `md_copyenv` lays it out.
    pub fn bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        for (name, value) in &self.vars {
            b.extend_from_slice(name.as_bytes());
            b.push(b'=');
            b.extend_from_slice(value.as_bytes());
            b.push(0);
        }
        b.push(0);
        b
    }

    /// One line per variable, `name="value"`.
    pub fn lines(&self) -> impl Iterator<Item = String> + '_ {
        self.vars.iter().map(|(n, v)| alloc::format!("{n}=\"{v}\""))
    }
}

/// Preload metadata records, 8-byte aligned (`md_copymodules`).
#[derive(Default)]
struct Metadata(Vec<u8>);

impl Metadata {
    fn put(&mut self, kind: u32, data: &[u8]) {
        self.0.extend_from_slice(&kind.to_le_bytes());
        self.0.extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.0.extend_from_slice(data);
        self.0.resize(align(self.0.len() as u64, 8) as usize, 0);
    }

    fn string(&mut self, kind: u32, s: &str) {
        let mut data = Vec::from(s.as_bytes());
        data.push(0);
        self.put(kind, &data);
    }

    fn u64(&mut self, kind: u32, v: u64) {
        self.put(kind, &v.to_le_bytes());
    }

    fn file(&mut self, name: &str, kind: &str, addr: u64, size: u64) {
        self.string(MODINFO_NAME, name);
        self.string(MODINFO_TYPE, kind);
        self.u64(MODINFO_ADDR, addr);
        self.u64(MODINFO_SIZE, size);
    }
}

/// A piece of guest memory to fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk<'a> {
    pub gpa: u64,
    pub bytes: Cow<'a, [u8]>,
}

/// Everything that goes into guest memory, and the first CPU state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPlan<'a> {
    pub chunks: Vec<Chunk<'a>>,
    pub start: StartState,
    pub envp: u64,
    pub modulep: u64,
    pub kernend: u64,
    pub howto: u32,
}

/// The memory map in `struct bios_smap` form (20 packed bytes each).
fn smap(ram: u64) -> Vec<u8> {
    let mut b = Vec::new();
    for e in e820_map(ram) {
        b.extend_from_slice(&e.addr.to_le_bytes());
        b.extend_from_slice(&e.size.to_le_bytes());
        b.extend_from_slice(&e.kind.to_le_bytes());
    }
    b
}

/// userboot's page tables: every PML4 and PDPT entry leads to one page
/// directory mapping the first GiB with 2 MiB pages.
pub fn page_tables() -> Vec<u8> {
    let pml4 = core::iter::repeat_n(PDPT_ADDR | PG_V | PG_RW, 512);
    let pdpt = core::iter::repeat_n(PD_ADDR | PG_V | PG_RW, 512);
    let pd = (0..512u64).map(|i| (i << 21) | PG_V | PG_RW | PG_PS);
    pml4.chain(pdpt)
        .chain(pd)
        .flat_map(u64::to_le_bytes)
        .collect()
}

pub fn gdt_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for (chunk, d) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(GDT) {
        *chunk = d.to_le_bytes();
    }
    bytes
}

/// From flat 32-bit protected mode to `entry` in long mode (at
/// [`TRAMPOLINE_ADDR`]).
pub fn trampoline(entry: u64) -> Vec<u8> {
    let imm = |op: &[u8], v: u32| [op, &v.to_le_bytes()].concat();
    let mut c = [
        imm(&[0xb8], CR4_PAE),                           // mov eax, CR4.PAE
        alloc::vec![0x0f, 0x22, 0xe0],                   // mov cr4, eax
        imm(&[0xb8], PML4_ADDR as u32),                  // mov eax, PML4
        alloc::vec![0x0f, 0x22, 0xd8],                   // mov cr3, eax
        imm(&[0xb9], MSR_EFER),                          // mov ecx, EFER
        alloc::vec![0x0f, 0x32],                         // rdmsr
        imm(&[0x0d], EFER_LME),                          // or eax, LME
        alloc::vec![0x0f, 0x30],                         // wrmsr
        imm(&[0xb8], CR0_PG | CR0_NE | CR0_ET | CR0_PE), // mov eax, cr0 value
        alloc::vec![0x0f, 0x22, 0xc0],                   // mov cr0, eax: long mode
    ]
    .concat();
    // jmp far CODE64:next, then 64-bit code.
    let next = TRAMPOLINE_ADDR as u32 + c.len() as u32 + 7;
    c.extend([imm(&[0xea], next), CODE64.to_le_bytes().to_vec()].concat());
    c.extend(imm(&[0xb8], u32::from(DATA))); // mov eax, DATA
    for modrm in [0xd8, 0xc0, 0xd0, 0xe0, 0xe8] {
        c.extend([0x8e, modrm]); // mov ds/es/ss/fs/gs, ax
    }
    c.extend(imm(&[0x48, 0xc7, 0xc4], STACK_ADDR as u32)); // mov rsp, STACK
    c.extend([0x48, 0xb8]); // mov rax, entry
    c.extend(entry.to_le_bytes());
    c.extend([0xff, 0xe0]); // jmp rax
    c
}

impl BootPlan<'_> {
    /// What the log says about the guest.
    pub fn about(&self, kernel: &Kernel, modules: &[Module], env: &Env) -> Vec<String> {
        let mut lines = alloc::vec![alloc::format!(
            "Guest: FreeBSD kernel, {} KiB at {:#x}, entry {:#x}, {} KiB of symbols",
            (kernel.end - kernel.start) >> 10,
            kernel.start,
            kernel.entry,
            kernel.symbols_len() >> 10
        )];
        for m in modules {
            lines.push(alloc::format!(
                "  module {} ({}), {} KiB",
                m.name,
                m.kind,
                m.data.len() >> 10
            ));
        }
        lines.push(alloc::format!(
            "  environment at {:#x}, metadata at {:#x}, kernend {:#x}, howto {:#x}",
            self.envp,
            self.modulep,
            self.kernend,
            self.howto
        ));
        lines.extend(env.lines().map(|l| alloc::format!("  kenv {l}")));
        lines
    }
}

/// Lay out `kernel`, its `modules` and `env` in a guest with `ram` bytes.
pub fn plan<'a>(
    kernel: &Kernel<'a>,
    modules: &[Module<'a>],
    env: &Env,
    ram: u64,
) -> Result<BootPlan<'a>, String> {
    if kernel.start < LOW_END {
        return Err(alloc::format!(
            "the kernel starts at {:#x}, below {LOW_END:#x}",
            kernel.start
        ));
    }
    let mut chunks: Vec<Chunk<'a>> = kernel
        .segments
        .iter()
        .map(|&(gpa, data)| Chunk {
            gpa,
            bytes: Cow::Borrowed(data),
        })
        .collect();
    let mut kernel_md = Metadata::default();
    kernel_md.put(MODINFO_METADATA | MODINFOMD_ELFHDR, kernel.ehdr);
    if let Some(shdrs) = kernel.shdrs {
        kernel_md.put(MODINFO_METADATA | MODINFOMD_SHDR, shdrs);
    }

    let mut addr = kernel.end;
    if let Some((symtab, strtab)) = kernel.symbols {
        kernel_md.u64(MODINFO_METADATA | MODINFOMD_SSYM, addr);
        for table in [symtab, strtab] {
            chunks.push(Chunk {
                gpa: addr,
                bytes: Cow::Owned((table.len() as u64).to_le_bytes().to_vec()),
            });
            chunks.push(Chunk {
                gpa: addr + 8,
                bytes: Cow::Borrowed(table),
            });
            addr = align(addr + 8 + table.len() as u64, 8);
        }
        kernel_md.u64(MODINFO_METADATA | MODINFOMD_ESYM, addr);
    }
    if let Some(dynamic) = kernel.dynamic {
        kernel_md.u64(MODINFO_METADATA | MODINFOMD_DYNAMIC, dynamic);
    }
    let kernel_size = addr - kernel.start;

    let mut modules_md = Metadata::default();
    for m in modules {
        addr = align(addr, PAGE);
        modules_md.file(m.name, m.kind, addr, m.data.len() as u64);
        chunks.push(Chunk {
            gpa: addr,
            bytes: Cow::Borrowed(m.data),
        });
        addr += m.data.len() as u64;
    }

    let envp = align(addr, PAGE);
    let env_bytes = env.bytes();
    let modulep = align(envp + env_bytes.len() as u64, PAGE);
    chunks.push(Chunk {
        gpa: envp,
        bytes: Cow::Owned(env_bytes),
    });

    let howto = env.howto();
    let metadata = |kernend: u64| {
        let mut md = Metadata::default();
        md.file(KERNEL_NAME, KERNEL_TYPE, kernel.start, kernel_size);
        md.0.extend_from_slice(&kernel_md.0);
        md.put(MODINFO_METADATA | MODINFOMD_HOWTO, &howto.to_le_bytes());
        md.u64(MODINFO_METADATA | MODINFOMD_ENVP, envp);
        md.u64(MODINFO_METADATA | MODINFOMD_KERNEND, kernend);
        md.put(MODINFO_METADATA | MODINFOMD_SMAP, &smap(ram));
        md.0.extend_from_slice(&modules_md.0);
        md.0.extend_from_slice(&MODINFO_END.to_le_bytes());
        md.0.extend_from_slice(&0u32.to_le_bytes());
        md.0
    };
    let kernend = align(modulep + metadata(0).len() as u64, PAGE);
    let limit = ram.min(MAPPED);
    if kernend + HEADROOM > limit {
        return Err(alloc::format!(
            "the kernel, its modules and metadata end at {} MiB; with room to start, \
             they need more than the {} MiB the guest can map",
            kernend >> 20,
            limit >> 20
        ));
    }
    chunks.push(Chunk {
        gpa: modulep,
        bytes: Cow::Owned(metadata(kernend)),
    });

    // The stack: a 32-bit return address, modulep, kernend.
    let stack = [0, modulep as u32, kernend as u32];
    chunks.push(Chunk {
        gpa: STACK_ADDR,
        bytes: Cow::Owned(stack.iter().flat_map(|w| w.to_le_bytes()).collect()),
    });
    chunks.push(Chunk {
        gpa: PML4_ADDR,
        bytes: Cow::Owned(page_tables()),
    });
    chunks.push(Chunk {
        gpa: GDT_ADDR,
        bytes: Cow::Owned(gdt_bytes().to_vec()),
    });
    chunks.push(Chunk {
        gpa: TRAMPOLINE_ADDR,
        bytes: Cow::Owned(trampoline(kernel.entry)),
    });

    let mut start =
        StartState::protected_flat(TRAMPOLINE_ADDR as u32, STACK_ADDR as u32, 0, GDT_ADDR);
    let data = Segment::flat(DATA, AR_DATA);
    start.segments.cs = Segment::flat(CODE32, AR_CODE);
    start.segments.ds = data;
    start.segments.es = data;
    start.segments.fs = data;
    start.segments.gs = data;
    start.segments.ss = data;
    start.gdtr.limit = (GDT.len() * 8 - 1) as u32;
    Ok(BootPlan {
        chunks,
        start,
        envp,
        modulep,
        kernend,
        howto,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: u64 = KERNBASE + 0x20_1000;

    fn put(b: &mut Vec<u8>, at: usize, v: u64, len: usize) {
        if b.len() < at + len {
            b.resize(at + len, 0);
        }
        b[at..at + len].copy_from_slice(&v.to_le_bytes()[..len]);
    }

    /// A program header: type, virtual address, bytes, memory size.
    type Ph<'a> = (u64, u64, &'a [u8], u64);

    /// An ELF executable with `phdrs`, and section headers for a symbol
    /// table and its strings if `symbols`.
    fn elf(entry: u64, phdrs: &[Ph], symbols: bool) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"\x7fELF\x02\x01\x01");
        put(&mut b, 16, ET_EXEC, 2);
        put(&mut b, 18, EM_X86_64, 2);
        put(&mut b, 20, 1, 4);
        put(&mut b, 24, entry, 8);
        put(&mut b, 32, EHDR_LEN as u64, 8);
        put(&mut b, 52, EHDR_LEN as u64, 2);
        put(&mut b, 54, PHDR_LEN as u64, 2);
        put(&mut b, 56, phdrs.len() as u64, 2);
        put(&mut b, 58, SHDR_LEN as u64, 2);
        let mut data_at = EHDR_LEN + phdrs.len() * PHDR_LEN;
        for (i, (kind, vaddr, data, memsz)) in phdrs.iter().enumerate() {
            let ph = EHDR_LEN + i * PHDR_LEN;
            put(&mut b, ph, *kind, 4);
            put(&mut b, ph + 8, data_at as u64, 8);
            put(&mut b, ph + 16, *vaddr, 8);
            put(&mut b, ph + 32, data.len() as u64, 8);
            put(&mut b, ph + 40, *memsz, 8);
            b.resize(data_at, 0);
            b.extend_from_slice(data);
            data_at = b.len();
        }
        if symbols {
            let symtab_at = b.len() as u64;
            b.extend_from_slice(&[0x11; 48]);
            let strtab_at = b.len() as u64;
            b.extend_from_slice(b"\0btext\0");
            let shoff = b.len();
            put(&mut b, 40, shoff as u64, 8);
            put(&mut b, 60, 3, 2);
            // Null, .symtab (linked to 2), .strtab.
            let sh = shoff + SHDR_LEN;
            put(&mut b, sh + 4, SHT_SYMTAB, 4);
            put(&mut b, sh + 24, symtab_at, 8);
            put(&mut b, sh + 32, 48, 8);
            put(&mut b, sh + 40, 2, 4);
            let sh = shoff + 2 * SHDR_LEN;
            put(&mut b, sh + 4, 3, 4);
            put(&mut b, sh + 24, strtab_at, 8);
            put(&mut b, sh + 32, 7, 8);
            b.resize(shoff + 3 * SHDR_LEN, 0);
        }
        b
    }

    /// Text at KERNBASE + 2 MiB, data with BSS after it, a dynamic
    /// section and a note.
    fn kernel_image(symbols: bool) -> Vec<u8> {
        elf(
            ENTRY,
            &[
                (PT_LOAD, KERNBASE + 0x20_0000, &[0x90; 0x2000], 0x2000),
                (PT_LOAD, KERNBASE + 0x40_0000, &[1, 2, 3], 0x1003),
                (PT_DYNAMIC, KERNBASE + 0x40_0000, &[], 0),
                (4, 0, &[], 0),
            ],
            symbols,
        )
    }

    /// The section-header offset of `image` (built by [`elf`]).
    fn shoff(image: &[u8]) -> usize {
        le(image, 40, 8) as usize
    }

    #[test]
    fn parses_a_kernel() {
        let img = kernel_image(true);
        let k = Kernel::parse(&img).unwrap();
        assert_eq!(k.entry, ENTRY);
        assert_eq!(k.segments.len(), 2);
        assert_eq!(k.segments[0].0, 0x20_0000);
        assert_eq!(k.segments[0].1.len(), 0x2000);
        assert_eq!(k.segments[1], (0x40_0000, &[1u8, 2, 3][..]));
        assert_eq!((k.start, k.end), (0x20_0000, 0x40_1008));
        assert_eq!(k.dynamic, Some(KERNBASE + 0x40_0000));
        assert_eq!(k.shdrs.map(<[u8]>::len), Some(3 * SHDR_LEN));
        assert_eq!(
            k.symbols.map(|(s, t)| (s.len(), t)),
            Some((48, &b"\0btext\0"[..]))
        );
        assert_eq!(k.symbols_len(), 56 + 16);
        assert_eq!(k.ehdr.len(), EHDR_LEN);
    }

    #[test]
    fn rejects_what_is_not_a_kernel() {
        let parse = |img: &[u8]| Kernel::parse(img).map(|k| k.entry);
        assert_eq!(parse(&[0x7f; 10]), Err("too short for an ELF file"));
        assert_eq!(parse(&[0; 64]), Err("not an ELF file"));
        let not_x86 = "not an x86-64 ELF executable";
        for (at, len, v) in [(4, 1, 1), (5, 1, 2), (16, 2, 3), (18, 2, 183)] {
            let mut img = kernel_image(false);
            put(&mut img, at, v, len);
            assert_eq!(parse(&img), Err(not_x86));
        }
        let mut img = kernel_image(false);
        put(&mut img, 54, 32, 2);
        assert_eq!(parse(&img), Err("unexpected program header size"));
        let mut img = kernel_image(false);
        put(&mut img, 56, 1000, 2);
        assert_eq!(parse(&img), Err("program headers out of the file"));

        let outside = Err("a segment is not in the kernel's address space");
        let low = elf(ENTRY, &[(PT_LOAD, 0x20_0000, &[1], 1)], false);
        assert_eq!(parse(&low), outside);
        let bss_short = elf(ENTRY, &[(PT_LOAD, KERNBASE, &[1, 2], 1)], false);
        assert_eq!(parse(&bss_short), outside);
        let wraps = elf(ENTRY, &[(PT_LOAD, u64::MAX - 1, &[1], 4)], false);
        assert_eq!(parse(&wraps), outside);
        let mut img = elf(ENTRY, &[(PT_LOAD, KERNBASE, &[1], 1)], false);
        put(&mut img, EHDR_LEN + 32, 0x1000, 8);
        put(&mut img, EHDR_LEN + 40, 0x1000, 8);
        assert_eq!(parse(&img), Err("a segment is out of the file"));

        let none = elf(ENTRY, &[(PT_DYNAMIC, KERNBASE, &[], 0)], false);
        assert_eq!(parse(&none), Err("no loadable segment"));
        let img = elf(KERNBASE, &[(PT_LOAD, ENTRY, &[1], 1)], false);
        assert_eq!(parse(&img), Err("the entry point is outside the kernel"));
        let img = elf(ENTRY + 1, &[(PT_LOAD, ENTRY, &[1], 1)], false);
        assert_eq!(parse(&img), Err("the entry point is outside the kernel"));
    }

    #[test]
    fn boots_without_usable_symbols() {
        let img = kernel_image(false);
        let k = Kernel::parse(&img).unwrap();
        assert_eq!((k.shdrs, k.symbols, k.symbols_len()), (None, None, 0));

        // Section headers of another size, or none listed.
        let mut img = kernel_image(true);
        put(&mut img, 58, 40, 2);
        assert_eq!(Kernel::parse(&img).unwrap().shdrs, None);
        let mut img = kernel_image(true);
        put(&mut img, 60, 0, 2);
        assert_eq!(Kernel::parse(&img).unwrap().shdrs, None);

        // Headers, but no symbol table; a link to no section; tables
        // out of the file.
        let mut img = kernel_image(true);
        let sh = shoff(&img) + SHDR_LEN;
        put(&mut img, sh + 4, 1, 4);
        let k = Kernel::parse(&img).unwrap();
        assert!(k.shdrs.is_some() && k.symbols.is_none());
        let mut img = kernel_image(true);
        put(&mut img, sh + 40, 7, 4);
        assert_eq!(Kernel::parse(&img).unwrap().symbols, None);
        let mut img = kernel_image(true);
        put(&mut img, sh + 24, 1 << 40, 8);
        assert_eq!(Kernel::parse(&img).unwrap().symbols, None);
        let mut img = kernel_image(true);
        put(&mut img, sh + SHDR_LEN + 32, 1 << 40, 8);
        assert_eq!(Kernel::parse(&img).unwrap().symbols, None);
    }

    #[test]
    fn helpers() {
        assert_eq!(le(&[1, 2, 3], 1, 2), 0x0302);
        assert_eq!(le(&[1, 2, 3], 2, 2), 0);
        assert_eq!(le(&[1], usize::MAX, 8), 0);
        assert_eq!(slice(&[1, 2, 3], 1, 2), Some(&[2u8, 3][..]));
        assert_eq!(slice(&[1, 2, 3], u64::MAX, 1), None);
        assert_eq!(slice(&[1, 2, 3], 1, u64::MAX), None);
        assert_eq!((align(0, 8), align(1, 8), align(8, 8)), (0, 8, 8));
        let mut iso = alloc::vec![0u8; 0x9000];
        assert!(!is_iso9660(&iso));
        iso[0x8001..0x8006].copy_from_slice(b"CD001");
        assert!(is_iso9660(&iso));
        assert!(!is_iso9660(&[]));
        let m = Module::md_image(&[1, 2]);
        assert_eq!(
            (m.name, m.kind, m.data),
            ("/boot/mfsroot", "md_image", &[1u8, 2][..])
        );
    }

    #[test]
    fn environment() {
        let mut env = Env::defaults();
        assert_eq!(env.get("console"), Some("comconsole"));
        assert_eq!(env.get("hw.uart.console"), Some("io:0x3f8,br:115200"));
        assert_eq!(env.get("acpi.rsdp"), Some("0x000f0000"));
        assert_eq!(env.howto(), RB_SERIAL);
        env.parse_conf(
            "# a comment=with an equals sign\n\
             \n\
             boot_verbose=\"YES\"  # trailing\n\
             boot_single=no\n\
             kern.hz=100# tight\n\
             console = \"nullconsole\"\n\
             not a setting\n\
             two words=x\n\
             =x\n\
             empty=\n\
             nul=a\0b\n\
             open=\"unterminated\n",
        );
        assert_eq!(env.get("nul"), None);
        assert_eq!(env.get("boot_verbose"), Some("YES"));
        assert_eq!(env.get("boot_single"), Some("no"));
        assert_eq!(env.get("kern.hz"), Some("100"));
        assert_eq!(env.get("console"), Some("nullconsole"));
        assert_eq!(env.get("empty"), Some(""));
        assert_eq!(env.get("open"), Some("unterminated"));
        assert_eq!(env.get("two words"), None);
        assert_eq!(env.get(""), None);
        assert_eq!(env.howto(), RB_VERBOSE | RB_MUTE);
        env.set("console", "vidconsole");
        assert_eq!(env.howto(), RB_VERBOSE);
        // The variables keep their first place.
        assert_eq!(
            env.lines().next().as_deref(),
            Some("console=\"vidconsole\"")
        );

        let mut small = Env::default();
        assert_eq!(small.bytes(), [0]);
        assert_eq!(small.howto(), 0);
        small.set("a", "1");
        small.set("b", "");
        assert_eq!(small.bytes(), b"a=1\0b=\0\0");
    }

    #[test]
    fn root_on_md() {
        let mut env = Env::default();
        env.default_root(&[0; 16]);
        assert_eq!(env.get("vfs.root.mountfrom"), Some("ufs:/dev/md0"));
        let mut iso = alloc::vec![0u8; 0x8006];
        iso[0x8001..].copy_from_slice(b"CD001");
        let mut env = Env::default();
        env.default_root(&iso);
        assert_eq!(env.get("vfs.root.mountfrom"), Some("cd9660:/dev/md0"));
        env.default_root(&[]);
        assert_eq!(env.get("vfs.root.mountfrom"), Some("cd9660:/dev/md0"));
    }

    /// The records of preload metadata: type and data.
    fn records(md: &[u8]) -> Vec<(u32, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        loop {
            let (kind, size) = (le(md, at, 4) as u32, le(md, at + 4, 4) as usize);
            if kind == MODINFO_END && size == 0 {
                assert_eq!(at + 8, md.len(), "MODINFO_END ends the metadata");
                return out;
            }
            out.push((kind, &md[at + 8..at + 8 + size]));
            at = align((at + 8 + size) as u64, 8) as usize;
        }
    }

    fn chunk<'p>(plan: &'p BootPlan, gpa: u64) -> &'p [u8] {
        let found = plan.chunks.iter().find(|c| c.gpa == gpa);
        &found.unwrap().bytes
    }

    #[test]
    fn plans_a_boot() {
        let img = kernel_image(true);
        let k = Kernel::parse(&img).unwrap();
        let disk = [0xdd; 5000];
        let modules = [Module::md_image(&disk)];
        let mut env = Env::defaults();
        env.set("boot_verbose", "YES");
        let ram = 256 << 20;
        let p = plan(&k, &modules, &env, ram).unwrap();

        // The segments, then each table after its size.
        assert_eq!(chunk(&p, 0x20_0000).len(), 0x2000);
        assert_eq!(chunk(&p, 0x40_0000), [1, 2, 3]);
        assert_eq!(chunk(&p, 0x40_1008), 48u64.to_le_bytes());
        assert_eq!(chunk(&p, 0x40_1010), [0x11; 48]);
        assert_eq!(chunk(&p, 0x40_1040), 7u64.to_le_bytes());
        assert_eq!(chunk(&p, 0x40_1048), b"\0btext\0");
        // The module, the environment, the metadata on their own pages.
        assert_eq!(chunk(&p, 0x40_2000), disk);
        assert_eq!(p.envp, 0x40_4000);
        assert_eq!(chunk(&p, p.envp), env.bytes());
        assert_eq!(p.modulep, 0x40_5000);
        assert_eq!(p.kernend, 0x40_6000);
        assert_eq!(p.howto, RB_SERIAL | RB_VERBOSE);

        let md = records(chunk(&p, p.modulep));
        let kinds: Vec<u32> = md.iter().map(|r| r.0).collect();
        let m = |t: u32| MODINFO_METADATA | t;
        assert_eq!(
            kinds,
            [
                MODINFO_NAME,
                MODINFO_TYPE,
                MODINFO_ADDR,
                MODINFO_SIZE,
                m(MODINFOMD_ELFHDR),
                m(MODINFOMD_SHDR),
                m(MODINFOMD_SSYM),
                m(MODINFOMD_ESYM),
                m(MODINFOMD_DYNAMIC),
                m(MODINFOMD_HOWTO),
                m(MODINFOMD_ENVP),
                m(MODINFOMD_KERNEND),
                m(MODINFOMD_SMAP),
                MODINFO_NAME,
                MODINFO_TYPE,
                MODINFO_ADDR,
                MODINFO_SIZE,
            ]
        );
        let data = |i: usize| md[i].1;
        let num = |i: usize| le(md[i].1, 0, 8);
        assert_eq!(data(0), b"/boot/kernel/kernel\0");
        assert_eq!(data(1), b"elf kernel\0");
        assert_eq!((num(2), num(3)), (0x20_0000, 0x40_1050 - 0x20_0000));
        assert_eq!(data(4), &img[..EHDR_LEN]);
        assert_eq!(data(5).len(), 3 * SHDR_LEN);
        assert_eq!((num(6), num(7)), (0x40_1008, 0x40_1050));
        assert_eq!(num(8), KERNBASE + 0x40_0000);
        assert_eq!(data(9), (RB_SERIAL | RB_VERBOSE).to_le_bytes());
        assert_eq!((num(10), num(11)), (p.envp, p.kernend));
        // SMAP: 20-byte entries; the last is the RAM above 1 MiB.
        let smap = data(12);
        assert_eq!(smap.len(), 4 * 20);
        assert_eq!(
            (le(smap, 60, 8), le(smap, 68, 8), le(smap, 76, 4)),
            (0x10_0000, ram - 0x10_0000, 1)
        );
        assert_eq!(
            (data(13), data(14)),
            (&b"/boot/mfsroot\0"[..], &b"md_image\0"[..])
        );
        assert_eq!((num(15), num(16)), (0x40_2000, 5000));

        // What btext finds on the stack.
        let stack = chunk(&p, STACK_ADDR);
        assert_eq!(stack.len(), 12);
        assert_eq!(
            (le(stack, 0, 4), le(stack, 4, 4), le(stack, 8, 4)),
            (0, p.modulep, p.kernend)
        );
        assert_eq!(chunk(&p, PML4_ADDR), page_tables());
        assert_eq!(chunk(&p, GDT_ADDR), gdt_bytes());
        assert_eq!(chunk(&p, TRAMPOLINE_ADDR), trampoline(ENTRY));

        // The vCPU starts on the trampoline, flat, with the GDT's own
        // selectors.
        let s = p.start;
        assert_eq!((s.rip, s.rsp, s.cr0 & 1), (TRAMPOLINE_ADDR, STACK_ADDR, 1));
        assert_eq!(s.gdtr.base, GDT_ADDR);
        assert_eq!(s.gdtr.limit, 31);
        assert_eq!(s.segments.cs.selector, CODE32);
        for seg in [
            s.segments.ds,
            s.segments.es,
            s.segments.fs,
            s.segments.gs,
            s.segments.ss,
        ] {
            assert_eq!(seg.selector, DATA);
            assert_eq!(seg.ar & 0xff, ((GDT[2] >> 40) & 0xff) as u32);
        }
        assert_eq!(s.segments.cs.ar & 0xff, ((GDT[3] >> 40) & 0xff) as u32);

        let about = p.about(&k, &modules, &env);
        assert_eq!(
            about.first().map(String::as_str),
            Some("Guest: FreeBSD kernel, 2052 KiB at 0x200000, entry 0xffffffff80201000, 0 KiB of symbols")
        );
        assert_eq!(
            about.get(1).map(String::as_str),
            Some("  module /boot/mfsroot (md_image), 4 KiB")
        );
        assert_eq!(
            about.get(2).map(String::as_str),
            Some("  environment at 0x404000, metadata at 0x405000, kernend 0x406000, howto 0x1800")
        );
        assert_eq!(about.len(), 3 + env.lines().count());
    }

    #[test]
    fn plans_a_bare_kernel() {
        let img = elf(ENTRY, &[(PT_LOAD, ENTRY, &[0xf4], 0x10)], false);
        let k = Kernel::parse(&img).unwrap();
        let p = plan(&k, &[], &Env::default(), 64 << 20).unwrap();
        assert_eq!(
            (p.envp, p.modulep, p.kernend),
            (0x20_2000, 0x20_3000, 0x20_4000)
        );
        assert_eq!(chunk(&p, p.envp), [0]);
        let md = records(chunk(&p, p.modulep));
        let kinds: Vec<u32> = md.iter().map(|r| r.0 & 0xff).collect();
        assert_eq!(kinds, [1, 2, 3, 4, 2, 7, 6, 8, 1]);
        assert_eq!(le(md[3].1, 0, 8), 0x10);
        assert_eq!(p.howto, 0);
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let img = elf(
            ENTRY,
            &[(PT_LOAD, KERNBASE + 0x1000, &[1], 0x30_0000)],
            false,
        );
        let k = Kernel::parse(&img).unwrap();
        let e = plan(&k, &[], &Env::default(), 256 << 20).err();
        assert_eq!(
            e.as_deref(),
            Some("the kernel starts at 0x1000, below 0x100000")
        );

        let img = kernel_image(false);
        let k = Kernel::parse(&img).unwrap();
        assert!(plan(&k, &[], &Env::default(), 40 << 20).is_ok());
        let e = plan(&k, &[], &Env::default(), 32 << 20).err();
        assert_eq!(
            e.as_deref(),
            Some(
                "the kernel, its modules and metadata end at 4 MiB; with room to start, \
                 they need more than the 32 MiB the guest can map"
            )
        );
        // Past the first GiB the loader's page tables do not reach.
        let big = alloc::vec![0u8; 1 << 30];
        let e = plan(&k, &[Module::md_image(&big)], &Env::default(), 4 << 30).err();
        assert!(e.is_some_and(|e| e.contains("the 1024 MiB the guest can map")));
    }

    #[test]
    fn boot_structures() {
        let pt = page_tables();
        assert_eq!(pt.len(), 3 * PAGE as usize);
        let entry = |i: usize| le(&pt, i * 8, 8);
        assert_eq!((entry(0), entry(511)), (0x3003, 0x3003));
        assert_eq!((entry(512), entry(1023)), (0x4003, 0x4003));
        assert_eq!(
            (entry(1024), entry(1025), entry(1535)),
            (0x83, 0x20_0083, 0x3fe0_0083)
        );
        // KERNBASE + 2 MiB: PML4 511, PDPT 510, PD 1 -> 2 MiB.
        let va = KERNBASE + 0x20_0000;
        let (l4, l3, l2) = ((va >> 39) & 511, (va >> 30) & 511, (va >> 21) & 511);
        assert_eq!((l4, l3, l2), (511, 510, 1));
        assert_eq!(entry(1024 + l2 as usize) & !0xfff, 0x20_0000);

        let gdt = gdt_bytes();
        assert_eq!(le(&gdt, usize::from(CODE64), 8), 0x00af_9b00_0000_ffff);
        assert_eq!(le(&gdt, usize::from(DATA), 8), 0x00cf_9300_0000_ffff);
        assert_eq!(le(&gdt, usize::from(CODE32), 8), 0x00cf_9b00_0000_ffff);
        // L set, D clear for 64-bit code.
        assert_eq!((GDT[1] >> 53) & 3, 1);

        // The far jump lands on the 64-bit half; the entry is the last
        // immediate before `jmp rax`.
        let t = trampoline(ENTRY);
        let jmp = 0x26;
        assert_eq!(t[jmp], 0xea);
        assert_eq!(le(&t, jmp + 1, 4), TRAMPOLINE_ADDR + jmp as u64 + 7);
        assert_eq!(le(&t, jmp + 5, 2), u64::from(CODE64));
        assert_eq!(le(&t, t.len() - 10, 8), ENTRY);
        assert_eq!(t[t.len() - 2..], [0xff, 0xe0]);
        assert_eq!(le(&t, 0x1f, 4), 0x8000_0031);
    }
}
