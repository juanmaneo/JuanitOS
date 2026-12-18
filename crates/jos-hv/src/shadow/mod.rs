// SPDX-License-Identifier: BSD-3-Clause
//! Shadow page tables: guest paging on a CPU without second-level
//! translation (no EPT, no NPT), such as the Core 2 of the first MacBook
//! Airs.
//!
//! The CPU walks tables the hypervisor builds, which map guest-virtual
//! addresses straight to host-physical ones: the composition of the
//! guest's own tables (guest-virtual to guest-physical, walked in
//! software by [`guest`]) and of guest memory (guest-physical to
//! host-physical, one contiguous block). They start empty and fill on
//! demand: every page fault exits, and [`Shadow::page_fault`] either
//! copies the guest's translation in ([`Fault::Fixed`]), hands the fault
//! back to the guest when its own tables say so ([`Fault::Inject`]), or
//! reports an access to device memory ([`Fault::Mmio`]), which stays
//! unmapped so every access to it is emulated.
//!
//! The format is the CPU's choice, not the guest's: four-level tables
//! while the guest is in long mode, PAE tables otherwise (32-bit paging,
//! PAE paging, and no paging at all, which is an identity map of guest
//! memory in 2 MiB pages). Every guest page of 2 MiB or more becomes
//! 2 MiB shadow pages, so a 4 MiB page is two halves and a 1 GiB page a
//! page directory, filled half by half and 2 MiB by 2 MiB.
//!
//! What the guest is told is kept exact:
//!
//! - **rights**: a shadow leaf has the rights of the whole guest path
//!   (writable and user only if every level says so, no-execute if any
//!   level does). Faults the guest's tables explain are reflected with
//!   the error code the guest's CPU would push;
//! - **accessed and dirty bits** are set in the guest's entries when a
//!   translation is copied, and a page whose dirty bit is clear is mapped
//!   read-only until the first write faults (the CPU runs with CR0.WP
//!   set; a guest with WP clear writing to a read-only page gets a
//!   writable, supervisor-only shadow entry instead, as KVM does);
//! - **TLB semantics**: the shadow tables are a TLB. Nothing is
//!   invalidated when the guest edits its tables, only when it says so:
//!   a CR3 load drops every translation of the new PCID that is not
//!   global (unless CR3 bit 63 asks not to), INVLPG drops the page (both
//!   halves of a 4 MiB page, all of a 1 GiB one), and a change of paging
//!   mode, WP, NXE, PSE, PGE, PCIDE, SMEP or SMAP drops everything. A
//!   translation the guest adds or upgrades without a flush simply
//!   faults in.
//!
//! The TLB is tagged with PCIDs, whatever the CPU has: each of the last
//! [`CONTEXTS`] PCIDs the guest ran with keeps four-level shadow tables
//! of its own, and a CR3 load that switches PCID switches tables instead
//! of dropping them. Guests that use PCIDs (Linux, FreeBSD) track which
//! PCIDs went stale themselves, so switching address spaces costs no
//! refill; [`cpuid`] advertises them to every shadow-paged guest.
//!
//! Each operation returns the hardware TLB flush it needs ([`Flush`]).
//! The tables come from a fixed pool ([`Tables`]); when it runs dry,
//! everything is dropped and filling starts over.
//!
//! [`regs`] has the guest-visible control-register rules and the values
//! the CPU runs with; [`insn`] decodes the intercepted instructions on
//! CPUs that do not describe them; [`vm86`] runs real mode on VT-x without
//! unrestricted guest.

pub mod guest;
pub mod insn;
pub mod regs;
pub mod vm86;

use core::cmp::Reverse;

use self::guest::{Miss, Size, Walk};
use crate::cpuid::Regs;
use crate::msr::{CR0_PG, CR4_PAE, EFER_LMA, EFER_NXE};
use crate::walk::{GuestPhys, Paging};

const P: u64 = 1;
const RW: u64 = 1 << 1;
const US: u64 = 1 << 2;
const A: u64 = 1 << 5;
const D: u64 = 1 << 6;
const PS: u64 = 1 << 7;
/// A leaf copied from a global guest page. The CPU runs with CR4.PGE
/// clear, so the bit is only a mark for [`Shadow::write_cr3`].
const G: u64 = 1 << 8;
/// A 2 MiB leaf that is half of a guest 4 MiB page (an available bit).
const HALF_4M: u64 = 1 << 9;
/// A page-directory-pointer entry whose directory maps a guest 1 GiB
/// page (an available bit).
const FROM_1G: u64 = 1 << 10;
const NX: u64 = 1 << 63;
const ADDR: u64 = 0x000f_ffff_ffff_f000;
/// Every table entry is fully permissive: the leaves carry the rights.
const TABLE: u64 = P | RW | US;
const PAGE_2M: u64 = 0x20_0000;
const ENTRIES: usize = 512;
/// PCIDs with shadow tables of their own: the current one and the most
/// recent others. Linux uses at most 12 (6 address spaces, twice with
/// page-table isolation).
pub const CONTEXTS: usize = 16;
/// CPUID leaf 1 ecx: PCIDs.
const LEAF1_ECX_PCID: u32 = 1 << 17;

/// What CPUID `leaf` tells a guest, given what it tells without shadow
/// paging (`regs`) and whether the guest is on shadow tables: PCIDs
/// then exist, on any CPU, since they tag shadow tables and never reach
/// the CPU.
pub fn cpuid(leaf: u32, regs: Regs, shadow: bool) -> Regs {
    if leaf == 1 && shadow {
        Regs {
            ecx: regs.ecx | LEAF1_ECX_PCID,
            ..regs
        }
    } else {
        regs
    }
}

/// Page-fault error code bits.
pub const PF_PRESENT: u32 = 1;
pub const PF_WRITE: u32 = 1 << 1;
pub const PF_USER: u32 = 1 << 2;
pub const PF_RESERVED: u32 = 1 << 3;
pub const PF_FETCH: u32 = 1 << 4;

/// The pages shadow tables live in.
pub trait Tables {
    /// A zeroed page, by host-physical address; `None` when the pool is
    /// empty.
    fn alloc(&mut self) -> Option<u64>;
    fn free(&mut self, table: u64);
    fn read(&self, table: u64, index: usize) -> u64;
    fn write(&mut self, table: u64, index: usize, value: u64);
}

/// Guest RAM, writable (for the accessed and dirty bits).
pub trait GuestRam: GuestPhys {
    /// Write `data` at guest-physical `gpa`; `false` if it is not RAM.
    fn write(&mut self, gpa: u64, data: &[u8]) -> bool;
}

/// What the CPU's TLB needs after a change to the shadow tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flush {
    None,
    /// The translations of one linear address.
    Page(u64),
    /// Everything of the guest's.
    All,
}

impl Flush {
    /// Both flushes (two pages make everything).
    pub fn and(self, other: Flush) -> Flush {
        match (self, other) {
            (Flush::None, f) | (f, Flush::None) => f,
            (Flush::Page(a), Flush::Page(b)) if a == b => self,
            _ => Flush::All,
        }
    }
}

/// The outcome of a page fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The shadow tables now map the address: run the guest again.
    Fixed(Flush),
    /// The guest's own tables fault: deliver #PF with this error code
    /// (and CR2 = the address).
    Inject { error: u32 },
    /// The address is guest-physical `gpa`, which is not RAM: emulate.
    Mmio { gpa: u64 },
    /// A guest page table is outside guest RAM.
    TableOutsideRam { gpa: u64 },
    /// No pool page even after dropping every table.
    OutOfTables,
}

/// Counters, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Translations copied in.
    pub fills: u64,
    /// Page faults reflected to the guest.
    pub injected: u64,
    pub mmio: u64,
    /// Every table dropped (mode changes, CR3 loads without PGE).
    pub resets: u64,
    /// CR3 loads that kept the global translations.
    pub sweeps: u64,
    /// CR3 loads that changed PCID, and those that found its tables.
    pub switches: u64,
    pub hits: u64,
    pub invlpgs: u64,
    /// The pool ran dry.
    pub exhausted: u64,
    /// Tables in use now, and at most.
    pub tables: u64,
    pub peak_tables: u64,
}

/// One virtual CPU's shadow tables.
#[derive(Debug)]
pub struct Shadow {
    host_base: u64,
    ram_size: u64,
    guest: Paging,
    /// The PAE root: four entries, each to one of `pds`.
    pdpt: u64,
    pds: [u64; 4],
    /// The four-level root, of PCID `pcid`.
    pml4: u64,
    pcid: u16,
    /// Whether the current tables may hold translations that are not
    /// global (a CR3 load has something to drop).
    local: bool,
    /// The four-level tables of other PCIDs.
    others: [Context; CONTEXTS - 1],
    /// Counts PCID switches, to find the least recently used context.
    clock: u64,
    stats: Stats,
}

/// The shadow tables of a PCID the guest is not running with.
#[derive(Debug, Clone, Copy, Default)]
struct Context {
    root: u64,
    /// `None`: the tables are empty and belong to no PCID.
    pcid: Option<u16>,
    /// When the guest left the PCID.
    stamp: u64,
    local: bool,
}

/// What a fault asked for.
#[derive(Debug, Clone, Copy)]
struct Access {
    write: bool,
    user: bool,
    fetch: bool,
}

impl Shadow {
    /// Shadow tables for guest memory of `ram_size` bytes (a multiple of
    /// 2 MiB) at host-physical `host_base` (2 MiB-aligned), the guest
    /// starting with `guest`. The roots (5 + [`CONTEXTS`] pages) come
    /// from `t` and stay; the PAE root, the first, must be below 4 GiB,
    /// which is the caller's to check.
    pub fn new(
        t: &mut dyn Tables,
        host_base: u64,
        ram_size: u64,
        guest: Paging,
    ) -> Result<Self, &'static str> {
        if ram_size == 0 || !ram_size.is_multiple_of(PAGE_2M) || !host_base.is_multiple_of(PAGE_2M)
        {
            return Err("guest memory is not in whole 2 MiB pages");
        }
        if ram_size > crate::ioapic::BASE {
            // The APICs must stay device memory, never mapped.
            return Err("guest memory reaches the APICs at 0xfec00000");
        }
        let mut page = || t.alloc().ok_or("no pages for the shadow roots");
        let pdpt = page()?;
        let pds = [page()?, page()?, page()?, page()?];
        let pml4 = page()?;
        let mut others = [Context::default(); CONTEXTS - 1];
        for c in &mut others {
            c.root = page()?;
        }
        for (i, pd) in pds.iter().enumerate() {
            // PAE root entries have only P: no rights, no accessed bit.
            t.write(pdpt, i, pd | P);
        }
        Ok(Shadow {
            host_base,
            ram_size,
            guest,
            pdpt,
            pds,
            pml4,
            pcid: regs::pcid(&guest),
            local: false,
            others,
            clock: 0,
            stats: Stats::default(),
        })
    }

    /// The guest's paging registers, as it set them.
    pub fn guest(&self) -> Paging {
        self.guest
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    fn paging(&self) -> bool {
        self.guest.cr0 & CR0_PG != 0
    }

    /// Four-level tables (the guest is in long mode), or PAE.
    pub fn long_mode(&self) -> bool {
        self.paging() && self.guest.efer & EFER_LMA != 0
    }

    /// The PAE root, which the CPU needs below 4 GiB.
    pub fn pae_root(&self) -> u64 {
        self.pdpt
    }

    /// The CR3 the CPU runs with.
    pub fn root(&self) -> u64 {
        if self.long_mode() {
            self.pml4
        } else {
            self.pdpt
        }
    }

    pub fn hw_cr0(&self) -> u64 {
        regs::hw_cr0(self.guest.cr0)
    }

    pub fn hw_cr4(&self) -> u64 {
        regs::hw_cr4(&self.guest)
    }

    pub fn hw_efer(&self) -> u64 {
        regs::hw_efer(self.guest.efer)
    }

    /// The guest's paging registers change to `new` (all of them but
    /// CR3, which [`Shadow::write_cr3`] loads).
    fn set(&mut self, t: &mut dyn Tables, new: Paging) -> Flush {
        let changed = regs::key(&self.guest) != regs::key(&new);
        self.guest = new;
        if changed {
            self.reset(t);
            Flush::All
        } else {
            Flush::None
        }
    }

    /// `mov cr0`: the flush, or `None` for a #GP.
    pub fn write_cr0(&mut self, t: &mut dyn Tables, value: u64) -> Option<Flush> {
        let (cr0, efer) = regs::cr0_write(&self.guest, value)?;
        Some(self.set(
            t,
            Paging {
                cr0,
                efer,
                ..self.guest
            },
        ))
    }

    /// `mov cr4`, given the bits the CPU implements: the flush, or
    /// `None` for a #GP.
    pub fn write_cr4(&mut self, t: &mut dyn Tables, value: u64, supported: u64) -> Option<Flush> {
        let cr4 = regs::cr4_write(&self.guest, value, supported)?;
        Some(self.set(t, Paging { cr4, ..self.guest }))
    }

    /// `wrmsr EFER`: the flush, or `None` for a #GP.
    pub fn write_efer(&mut self, t: &mut dyn Tables, value: u64) -> Option<Flush> {
        let efer = crate::msr::efer_write(self.guest.efer, value, self.paging())?;
        Some(self.set(t, Paging { efer, ..self.guest }))
    }

    /// `mov cr3`: a new address space. The tables of the new PCID are
    /// kept if they exist, and lose their translations that are not
    /// global unless the guest asked to keep them (global ones survive
    /// while it has CR4.PGE set).
    /// `None` is a #GP.
    pub fn write_cr3(&mut self, t: &mut dyn Tables, value: u64) -> Option<Flush> {
        let keep = regs::no_flush(&self.guest, value);
        self.guest.cr3 = regs::cr3_write(&self.guest, value)?;
        if !self.paging() {
            return Some(Flush::None);
        }
        let mut flush = Flush::None;
        let pcid = regs::pcid(&self.guest);
        if pcid != self.pcid {
            self.switch(t, pcid);
            flush = Flush::All;
        }
        if !keep && self.local {
            if self.guest.cr4 & regs::CR4_PGE != 0 {
                self.stats.sweeps += 1;
                self.sweep(t);
            } else {
                self.clear(t);
            }
            self.local = false;
            flush = Flush::All;
        }
        Some(flush)
    }

    /// Make `pcid`'s tables the current ones: its own if it has some,
    /// else the least recently used context's, emptied.
    fn switch(&mut self, t: &mut dyn Tables, pcid: u16) {
        self.clock += 1;
        self.stats.switches += 1;
        let target = self
            .others
            .iter()
            .enumerate()
            .max_by_key(|(_, c)| (c.pcid == Some(pcid), Reverse(c.stamp)))
            .map_or(0, |(i, _)| i);
        let mut next = Context {
            root: self.pml4,
            pcid: Some(self.pcid),
            stamp: self.clock,
            local: self.local,
        };
        for (i, c) in self.others.iter_mut().enumerate() {
            if i == target {
                core::mem::swap(c, &mut next);
            }
        }
        self.pml4 = next.root;
        self.pcid = pcid;
        self.local = next.local;
        if next.pcid == Some(pcid) {
            self.stats.hits += 1;
        } else {
            self.clear_root(t, next.root);
            self.local = false;
        }
    }

    /// Drop every translation, global ones included.
    pub fn flush_all(&mut self, t: &mut dyn Tables) -> Flush {
        self.reset(t);
        Flush::All
    }

    /// `invlpg`: drop the translations of the guest page holding `va`.
    pub fn invlpg(&mut self, t: &mut dyn Tables, va: u64) -> Flush {
        if !self.paging() {
            return Flush::None;
        }
        self.stats.invlpgs += 1;
        let va = self.linear(va);
        if !self.long_mode() {
            return Self::drop_from_pd(t, self.pae_pd(va), va);
        }
        // The page's global translations go for every PCID, and its other
        // ones may (only the current tables are in the CPU's TLB).
        for c in self.others {
            self.drop_from_root(t, c.root, va);
        }
        self.drop_from_root(t, self.pml4, va)
    }

    /// Drop the translations of the page holding `va` from the
    /// four-level tables at `root`.
    fn drop_from_root(&mut self, t: &mut dyn Tables, root: u64, va: u64) -> Flush {
        let Some(pdpt) = present(t.read(root, index(va, 39))) else {
            return Flush::Page(va);
        };
        let pdpte = t.read(pdpt, index(va, 30));
        let Some(pd) = present(pdpte) else {
            return Flush::Page(va);
        };
        if pdpte & FROM_1G != 0 {
            self.free_table(t, pd, 2);
            t.write(pdpt, index(va, 30), 0);
            return Flush::All;
        }
        Self::drop_from_pd(t, pd, va)
    }

    /// Drop the translations of the page holding `va` from the page
    /// directory `pd` and the page table under it.
    fn drop_from_pd(t: &mut dyn Tables, pd: u64, va: u64) -> Flush {
        let i = index(va, 21);
        let mut flush = Flush::Page(va);
        // The other half of a 4 MiB page.
        let buddy = i ^ 1;
        if t.read(pd, buddy) & (P | HALF_4M) == P | HALF_4M {
            t.write(pd, buddy, 0);
            flush = Flush::All;
        }
        let pde = t.read(pd, i);
        match present(pde) {
            Some(pt) if pde & PS == 0 => t.write(pt, index(va, 12), 0),
            _ => t.write(pd, i, 0),
        }
        flush
    }

    /// A page fault at linear address `va` with the CPU's error code;
    /// `smap_override` is whether a supervisor data access may touch
    /// user pages despite SMAP (CPL below 3 with RFLAGS.AC set).
    pub fn page_fault(
        &mut self,
        t: &mut dyn Tables,
        mem: &mut dyn GuestRam,
        va: u64,
        error: u32,
        smap_override: bool,
    ) -> Fault {
        let access = Access {
            write: error & PF_WRITE != 0,
            user: error & PF_USER != 0,
            fetch: error & PF_FETCH != 0,
        };
        let va = self.linear(va);
        if !self.paging() {
            let gpa = va;
            if gpa >= self.ram_size {
                return self.mmio(gpa);
            }
            let leaf = (self.host_base + (gpa & !(PAGE_2M - 1))) | P | RW | US | A | D | PS;
            return self.install(t, va, leaf, true, false);
        }
        let walk = match guest::walk(mem, &self.guest, va) {
            Ok(walk) => walk,
            Err(Miss::NotPresent) => return self.inject(access, false),
            Err(Miss::Outside { gpa }) => return Fault::TableOutsideRam { gpa },
        };
        if !self.allowed(&walk, access, smap_override) {
            return self.inject(access, true);
        }
        set_accessed_dirty(mem, &walk, access.write);
        let gpa = walk.gpa(va);
        let large = walk.size != Size::K4;
        let chunk = if large {
            gpa & !(PAGE_2M - 1)
        } else {
            gpa & !0xfff
        };
        if chunk >= self.ram_size {
            return self.mmio(gpa);
        }
        let mut writable = walk.writable && (walk.dirty || access.write);
        let mut user = walk.user;
        let mut nx = walk.nx;
        if access.write && !walk.writable {
            // A supervisor write with CR0.WP clear (anything else failed
            // the rights check): writable, but then not for user mode,
            // and not executable where SMEP would have forbidden it.
            writable = true;
            user = false;
            nx |= walk.user
                && self.guest.cr4 & regs::CR4_SMEP != 0
                && self.guest.efer & EFER_NXE != 0;
        }
        let mut leaf = (self.host_base + chunk) | P | A;
        if writable {
            leaf |= RW | D;
        }
        if user {
            leaf |= US;
        }
        if nx {
            leaf |= NX;
        }
        if walk.global && self.guest.cr4 & regs::CR4_PGE != 0 {
            leaf |= G;
        }
        if large {
            leaf |= PS;
        }
        if walk.size == Size::M4 {
            leaf |= HALF_4M;
        }
        self.install(t, va, leaf, large, walk.size == Size::G1)
    }

    /// The linear address as the guest's mode has it.
    fn linear(&self, va: u64) -> u64 {
        if self.long_mode() {
            va
        } else {
            va & 0xffff_ffff
        }
    }

    fn mmio(&mut self, gpa: u64) -> Fault {
        self.stats.mmio += 1;
        Fault::Mmio { gpa }
    }

    /// Does the guest's path allow the access?
    fn allowed(&self, walk: &Walk, access: Access, smap_override: bool) -> bool {
        let cr4 = self.guest.cr4;
        let wp = self.guest.cr0 & regs::CR0_WP != 0;
        if access.user && !walk.user {
            return false;
        }
        if access.write && !walk.writable && (access.user || wp) {
            return false;
        }
        if access.fetch && (walk.nx || (!access.user && walk.user && cr4 & regs::CR4_SMEP != 0)) {
            return false;
        }
        let smap = cr4 & regs::CR4_SMAP != 0 && !smap_override;
        !(smap && !access.user && !access.fetch && walk.user)
    }

    /// Reflect the fault to the guest, with its CPU's error code.
    fn inject(&mut self, access: Access, present: bool) -> Fault {
        self.stats.injected += 1;
        let mut error = 0;
        if present {
            error |= PF_PRESENT;
        }
        if access.write {
            error |= PF_WRITE;
        }
        if access.user {
            error |= PF_USER;
        }
        let nx =
            self.guest.efer & EFER_NXE != 0 && (self.guest.cr4 & CR4_PAE != 0 || self.long_mode());
        if access.fetch && (nx || self.guest.cr4 & regs::CR4_SMEP != 0) {
            error |= PF_FETCH;
        }
        Fault::Inject { error }
    }

    /// Put `leaf` in for `va`, starting over once if the pool is dry.
    fn install(&mut self, t: &mut dyn Tables, va: u64, leaf: u64, large: bool, g1: bool) -> Fault {
        if let Some(flush) = self.try_install(t, va, leaf, large, g1) {
            self.stats.fills += 1;
            return Fault::Fixed(flush);
        }
        self.stats.exhausted += 1;
        self.reset(t);
        match self.try_install(t, va, leaf, large, g1) {
            Some(_) => {
                self.stats.fills += 1;
                Fault::Fixed(Flush::All)
            }
            None => Fault::OutOfTables,
        }
    }

    fn try_install(
        &mut self,
        t: &mut dyn Tables,
        va: u64,
        leaf: u64,
        large: bool,
        g1: bool,
    ) -> Option<Flush> {
        self.local |= leaf & G == 0;
        let pd = if self.long_mode() {
            let pdpt = self.descend(t, self.pml4, index(va, 39), 0)?;
            self.descend(t, pdpt, index(va, 30), if g1 { FROM_1G } else { 0 })?
        } else {
            self.pae_pd(va)
        };
        let i = index(va, 21);
        let pde = t.read(pd, i);
        if large {
            let flush = match present(pde) {
                None => Flush::None,
                Some(_) if pde & PS != 0 => Flush::Page(va),
                Some(pt) => {
                    self.free_table(t, pt, 1);
                    Flush::All
                }
            };
            t.write(pd, i, leaf);
            return Some(flush);
        }
        let (pt, flush) = match present(pde) {
            Some(pt) if pde & PS == 0 => (pt, Flush::None),
            old => {
                let pt = self.alloc(t)?;
                t.write(pd, i, pt | TABLE);
                (
                    pt,
                    if old.is_some() {
                        Flush::All
                    } else {
                        Flush::None
                    },
                )
            }
        };
        let old = t.read(pt, index(va, 12));
        t.write(pt, index(va, 12), leaf);
        Some(flush.and(if old & P != 0 {
            Flush::Page(va)
        } else {
            Flush::None
        }))
    }

    /// The table entry `i` of `table` points to, allocated if missing;
    /// `mark` is or-ed into the entry.
    fn descend(&mut self, t: &mut dyn Tables, table: u64, i: usize, mark: u64) -> Option<u64> {
        let e = t.read(table, i);
        if let Some(next) = present(e) {
            if e & mark != mark {
                t.write(table, i, e | mark);
            }
            return Some(next);
        }
        let next = self.alloc(t)?;
        t.write(table, i, next | TABLE | mark);
        Some(next)
    }

    fn pae_pd(&self, va: u64) -> u64 {
        let [pd0, pd1, pd2, pd3] = self.pds;
        match (va >> 30) & 3 {
            0 => pd0,
            1 => pd1,
            2 => pd2,
            _ => pd3,
        }
    }

    fn alloc(&mut self, t: &mut dyn Tables) -> Option<u64> {
        let page = t.alloc()?;
        self.stats.tables += 1;
        self.stats.peak_tables = self.stats.peak_tables.max(self.stats.tables);
        Some(page)
    }

    /// Free `table` (`level` 1 is a page table, 2 a directory, 3 a
    /// directory-pointer table) and everything below it.
    fn free_table(&mut self, t: &mut dyn Tables, table: u64, level: u32) {
        if level > 1 {
            for i in 0..ENTRIES {
                let e = t.read(table, i);
                if let Some(next) = present(e) {
                    if e & PS == 0 {
                        self.free_table(t, next, level - 1);
                    }
                }
            }
        }
        t.free(table);
        self.stats.tables = self.stats.tables.saturating_sub(1);
    }

    /// Drop every translation of every PCID, keeping the roots.
    fn reset(&mut self, t: &mut dyn Tables) {
        for c in &mut self.others {
            c.pcid = None;
            c.local = false;
        }
        for c in self.others {
            self.clear_root(t, c.root);
        }
        self.clear(t);
        self.pcid = regs::pcid(&self.guest);
    }

    /// Drop every translation of the current tables.
    fn clear(&mut self, t: &mut dyn Tables) {
        self.stats.resets += 1;
        self.local = false;
        self.clear_root(t, self.pml4);
        for pd in self.pds {
            for i in 0..ENTRIES {
                let e = t.read(pd, i);
                if let Some(pt) = present(e) {
                    if e & PS == 0 {
                        self.free_table(t, pt, 1);
                    }
                    t.write(pd, i, 0);
                }
            }
        }
    }

    /// Empty the four-level tables at `root`.
    fn clear_root(&mut self, t: &mut dyn Tables, root: u64) {
        for i in 0..ENTRIES {
            if let Some(pdpt) = present(t.read(root, i)) {
                self.free_table(t, pdpt, 3);
                t.write(root, i, 0);
            }
        }
    }

    /// Drop every translation that is not global, and the tables left
    /// empty.
    fn sweep(&mut self, t: &mut dyn Tables) {
        if self.long_mode() {
            let pml4 = self.pml4;
            self.sweep_table(t, pml4, 4);
        } else {
            for pd in self.pds {
                self.sweep_table(t, pd, 2);
            }
        }
    }

    /// Sweep `table` of `level` (4 is the root); `true` if it is empty
    /// afterwards.
    fn sweep_table(&mut self, t: &mut dyn Tables, table: u64, level: u32) -> bool {
        let mut empty = true;
        for i in 0..ENTRIES {
            let e = t.read(table, i);
            let Some(next) = present(e) else {
                continue;
            };
            let leaf = level == 1 || (level == 2 && e & PS != 0);
            let keep = if leaf {
                e & G != 0
            } else if self.sweep_table(t, next, level - 1) {
                t.free(next);
                self.stats.tables = self.stats.tables.saturating_sub(1);
                false
            } else {
                true
            };
            if keep {
                empty = false;
            } else {
                t.write(table, i, 0);
            }
        }
        empty
    }
}

/// What an exception handed back to the guest becomes, given the
/// exception whose delivery it interrupted (SDM vol. 3 table 6-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reflect {
    /// The exception itself.
    Deliver,
    /// A page fault or contributory exception while delivering a page
    /// fault, a contributory one while delivering a contributory one.
    DoubleFault,
    /// Any fault while delivering a double fault.
    Shutdown,
}

pub const VECTOR_DF: u8 = 8;
pub const VECTOR_GP: u8 = 13;
pub const VECTOR_PF: u8 = 14;

/// #DE, #TS, #NP, #SS and #GP.
fn contributory(vector: u8) -> bool {
    matches!(vector, 0 | 10..=13)
}

/// How to deliver exception `vector` (a page fault or a contributory
/// one) that interrupted the delivery of exception `interrupted`
/// (`None`: no exception, or an interrupt, which the new exception
/// simply replaces, as on hardware).
pub fn reflect(vector: u8, interrupted: Option<u8>) -> Reflect {
    match interrupted {
        Some(VECTOR_DF) => Reflect::Shutdown,
        Some(VECTOR_PF) => Reflect::DoubleFault,
        Some(first) if contributory(first) && contributory(vector) => Reflect::DoubleFault,
        _ => Reflect::Deliver,
    }
}

/// The table or page an entry points to, if it is present.
fn present(entry: u64) -> Option<u64> {
    (entry & P != 0).then_some(entry & ADDR)
}

/// The index of `va` in a table whose entries cover `1 << shift` bytes.
fn index(va: u64, shift: u32) -> usize {
    ((va >> shift) & 511) as usize
}

/// Set the accessed bit of every entry on the path, and the dirty bit of
/// the leaf for a write, as the guest's CPU would.
fn set_accessed_dirty(mem: &mut dyn GuestRam, walk: &Walk, write: bool) {
    let leaf_gpa = walk.entries().last().map(|e| e.gpa);
    for e in walk.entries() {
        let mut bits = 0u8;
        if e.has_accessed && e.value & A == 0 {
            bits |= A as u8;
        }
        if write && Some(e.gpa) == leaf_gpa && e.value & D == 0 {
            bits |= D as u8;
        }
        if bits != 0 {
            // The walk just read the entry: its low byte is `e.value`'s.
            mem.write(e.gpa, &[e.value as u8 | bits]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::guest::tests::{Ram, LEGACY, LONG, PAE};
    use super::guest::{ACCESSED, DIRTY, GLOBAL, NO_EXECUTE};
    use super::regs::{CR0_WP, CR4_PCIDE, CR4_PGE, CR4_SMAP, CR4_SMEP};
    use super::*;
    use crate::msr::{CR0_PE, EFER_LME};
    use crate::walk::CR4_PSE;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    /// Shadow tables in a map; at most `limit` pages at a time.
    struct Pool {
        pages: BTreeMap<u64, Vec<u64>>,
        free: Vec<u64>,
        next: u64,
        limit: usize,
    }

    impl Pool {
        fn new(limit: usize) -> Self {
            Pool {
                pages: BTreeMap::new(),
                free: Vec::new(),
                next: 0x100_0000_0000,
                limit,
            }
        }
    }

    impl Tables for Pool {
        fn alloc(&mut self) -> Option<u64> {
            if self.pages.len() >= self.limit {
                return None;
            }
            let page = self.free.pop().unwrap_or_else(|| {
                self.next += 0x1000;
                self.next
            });
            self.pages.insert(page, alloc::vec![0; 512]);
            Some(page)
        }
        fn free(&mut self, table: u64) {
            assert!(self.pages.remove(&table).is_some(), "double free");
            self.free.push(table);
        }
        fn read(&self, table: u64, index: usize) -> u64 {
            self.pages[&table][index]
        }
        fn write(&mut self, table: u64, index: usize, value: u64) {
            self.pages.get_mut(&table).unwrap()[index] = value;
        }
    }

    impl GuestRam for Ram {
        fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
            let at = gpa as usize;
            match self.0.get_mut(at..at + data.len()) {
                Some(dst) => {
                    dst.copy_from_slice(data);
                    true
                }
                None => false,
            }
        }
    }

    /// The pages `Shadow::new` takes.
    const ROOTS: usize = 5 + CONTEXTS;
    const HOST: u64 = 0x8000_0000;
    const RAM: u64 = 16 << 20;
    const R: u32 = 0;
    const W: u32 = PF_WRITE;
    const U: u32 = PF_USER;
    const F: u32 = PF_FETCH;

    fn shadow(pool: &mut Pool, guest: Paging) -> Shadow {
        Shadow::new(pool, HOST, RAM, guest).unwrap()
    }

    /// The shadow leaf for `va`: (entry, is 2 MiB).
    fn leaf(s: &Shadow, t: &Pool, va: u64) -> Option<(u64, bool)> {
        let pd = if s.long_mode() {
            let pdpt = present(t.read(s.pml4, index(va, 39)))?;
            present(t.read(pdpt, index(va, 30)))?
        } else {
            s.pae_pd(va)
        };
        let pde = t.read(pd, index(va, 21));
        let pt = present(pde)?;
        if pde & PS != 0 {
            return Some((pde, true));
        }
        let pte = t.read(pt, index(va, 12));
        present(pte).map(|_| (pte, false))
    }

    /// Long-mode tables at 0x1000: PML4 0x1000 -> PDPT 0x2000 -> PD
    /// 0x3000 -> PT 0x4000, all user and writable.
    fn long_tables() -> Ram {
        let mut ram = Ram::new();
        ram.put64(0x1000, 0x2000 | 7);
        ram.put64(0x2000, 0x3000 | 7);
        ram.put64(0x3000, 0x4000 | 7);
        ram
    }

    #[test]
    fn construction() {
        assert!(Shadow::new(&mut Pool::new(64), HOST, 0, LONG).is_err());
        assert!(Shadow::new(&mut Pool::new(64), HOST, RAM + 0x1000, LONG).is_err());
        assert!(Shadow::new(&mut Pool::new(64), HOST + 0x1000, RAM, LONG).is_err());
        assert!(Shadow::new(&mut Pool::new(64), HOST, 0xfee0_0000, LONG).is_err());
        assert!(Shadow::new(&mut Pool::new(64), HOST, 0xfec0_0000, LONG).is_ok());
        for limit in 0..ROOTS {
            assert!(Shadow::new(&mut Pool::new(limit), HOST, RAM, LONG).is_err());
        }
        let mut t = Pool::new(ROOTS);
        let s = shadow(&mut t, Paging::default());
        assert_eq!(s.root(), s.pdpt);
        assert_eq!(s.pae_root(), s.pdpt);
        assert!(!s.long_mode());
        for (i, pd) in s.pds.iter().enumerate() {
            assert_eq!(t.read(s.pdpt, i), pd | P);
        }
        let s = shadow(&mut Pool::new(ROOTS), LONG);
        assert_eq!(s.root(), s.pml4);
        assert_eq!(s.guest(), LONG);
        assert_eq!(s.hw_cr0(), LONG.cr0 | CR0_WP);
        assert_eq!(s.hw_cr4(), CR4_PAE);
        assert_eq!(s.hw_efer(), LONG.efer);
    }

    #[test]
    fn flush_merges() {
        use Flush::{All, Page};
        assert_eq!(Flush::None.and(Flush::None), Flush::None);
        assert_eq!(Flush::None.and(Page(1)), Page(1));
        assert_eq!(Page(1).and(Flush::None), Page(1));
        assert_eq!(Page(1).and(Page(1)), Page(1));
        assert_eq!(Page(1).and(Page(2)), All);
        assert_eq!(All.and(Page(2)), All);
    }

    #[test]
    fn reflected_faults() {
        assert_eq!(reflect(VECTOR_PF, None), Reflect::Deliver);
        assert_eq!(reflect(VECTOR_PF, Some(VECTOR_GP)), Reflect::Deliver);
        assert_eq!(reflect(VECTOR_PF, Some(VECTOR_PF)), Reflect::DoubleFault);
        assert_eq!(reflect(VECTOR_PF, Some(VECTOR_DF)), Reflect::Shutdown);
        assert_eq!(reflect(VECTOR_GP, Some(VECTOR_PF)), Reflect::DoubleFault);
        assert_eq!(reflect(VECTOR_GP, Some(0)), Reflect::DoubleFault);
        assert_eq!(reflect(VECTOR_GP, Some(3)), Reflect::Deliver);
        assert_eq!(reflect(VECTOR_GP, Some(VECTOR_DF)), Reflect::Shutdown);
    }

    #[test]
    fn identity_without_paging() {
        let mut t = Pool::new(64);
        let mut ram = Ram::new();
        let mut s = shadow(&mut t, Paging::default());
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x1_0030_1234, W, false),
            Fault::Fixed(Flush::None)
        );
        let (e, large) = leaf(&s, &t, 0x30_1234).unwrap();
        assert!(large);
        assert_eq!(e, (HOST + 0x20_0000) | P | RW | US | A | D | PS);
        // Again: the leaf is replaced, the CPU may have cached it.
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x30_0000, R, false),
            Fault::Fixed(Flush::Page(0x30_0000))
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0xfee0_0030, R, false),
            Fault::Mmio { gpa: 0xfee0_0030 }
        );
        assert_eq!(s.invlpg(&mut t, 0x1000), Flush::None);
        assert_eq!(s.write_cr3(&mut t, 0x5000), Some(Flush::None));
        assert_eq!(s.guest().cr3, 0x5000);
        let st = s.stats();
        assert_eq!((st.fills, st.mmio, st.invlpgs), (2, 1, 0));
    }

    #[test]
    fn into_long_mode() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        ram.put64(0x4000 + 8 * 5, 0x9000 | 7);
        let start = Paging {
            cr0: CR0_PE | regs::CR0_ET,
            ..Paging::default()
        };
        let mut s = shadow(&mut t, start);
        s.page_fault(&mut t, &mut ram, 0x1000, R, false);
        // Paging-related changes while paging is off cost nothing.
        assert_eq!(s.write_cr4(&mut t, CR4_PAE, u64::MAX), Some(Flush::None));
        assert_eq!(s.write_efer(&mut t, EFER_LME | EFER_NXE), Some(Flush::None));
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::None));
        assert!(leaf(&s, &t, 0x1000).is_some());
        // Paging on: long mode, everything dropped.
        assert_eq!(s.write_cr0(&mut t, CR0_PE | CR0_PG), Some(Flush::All));
        assert!(s.long_mode());
        assert_eq!(s.guest().efer, EFER_LME | EFER_LMA | EFER_NXE);
        assert_eq!(s.root(), s.pml4);
        assert!(leaf(&s, &t, 0x1000).is_none());
        assert_eq!(s.stats().resets, 1);
        // Faults now go through the guest's tables.
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5123, R, false),
            Fault::Fixed(Flush::None)
        );
        // #GP cases.
        assert_eq!(s.write_cr0(&mut t, CR0_PG), None);
        assert_eq!(s.write_cr4(&mut t, 0, u64::MAX), None);
        assert_eq!(s.write_efer(&mut t, 0), None);
        // A change outside the key (TS) keeps the tables.
        assert_eq!(
            s.write_cr0(&mut t, CR0_PE | CR0_PG | regs::CR0_TS),
            Some(Flush::None)
        );
        assert!(leaf(&s, &t, 0x5000).is_some());
        assert_eq!(s.flush_all(&mut t), Flush::All);
        assert!(leaf(&s, &t, 0x5000).is_none());
        assert_eq!(s.stats().tables, 0);
    }

    #[test]
    fn accessed_and_dirty() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        ram.put64(0x4000 + 8 * 5, 0x9000 | 7);
        let mut s = shadow(&mut t, LONG);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5123, R, false),
            Fault::Fixed(Flush::None)
        );
        for gpa in [0x1000, 0x2000, 0x3000, 0x4028] {
            assert_ne!(ram.get64(gpa) & ACCESSED, 0, "{gpa:#x}");
        }
        assert_eq!(ram.get64(0x4028) & DIRTY, 0);
        // Clean: read-only for now.
        let (e, _) = leaf(&s, &t, 0x5000).unwrap();
        assert_eq!(e, (HOST + 0x9000) | P | US | A);
        // The first write sets the dirty bit and the shadow's RW.
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5123, W | PF_PRESENT, false),
            Fault::Fixed(Flush::Page(0x5123))
        );
        assert_ne!(ram.get64(0x4028) & DIRTY, 0);
        let (e, _) = leaf(&s, &t, 0x5000).unwrap();
        assert_eq!(e, (HOST + 0x9000) | P | RW | US | A | D);
        // A dirty page is writable from its first read on.
        ram.put64(0x4000 + 8 * 6, 0x9000 | 7 | DIRTY | ACCESSED);
        s.page_fault(&mut t, &mut ram, 0x6000, R, false);
        assert_ne!(leaf(&s, &t, 0x6000).unwrap().0 & RW, 0);
        let st = s.stats();
        assert_eq!((st.fills, st.tables, st.peak_tables), (3, 3, 3));
    }

    #[test]
    fn rights_are_reflected() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        let p = Paging {
            cr0: LONG.cr0 | CR0_WP,
            cr4: CR4_PAE | CR4_SMEP | CR4_SMAP,
            ..LONG
        };
        let mut s = shadow(&mut t, p);
        // Not present.
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, W | U, false),
            Fault::Inject { error: W | U }
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, F, false),
            Fault::Inject { error: F }
        );
        // Supervisor-only, read-only, no-execute.
        ram.put64(0x4000 + 8 * 5, 0x9000 | 1 | NO_EXECUTE);
        for (error, injected) in [
            (U, PF_PRESENT | U),
            (W, PF_PRESENT | W),
            (F, PF_PRESENT | F),
        ] {
            assert_eq!(
                s.page_fault(&mut t, &mut ram, 0x5000, error, false),
                Fault::Inject { error: injected }
            );
        }
        // Nothing was set or mapped.
        assert_eq!(ram.get64(0x4028) & ACCESSED, 0);
        assert!(leaf(&s, &t, 0x5000).is_none());
        // A user page: SMEP forbids supervisor fetches, SMAP supervisor
        // data accesses unless RFLAGS.AC allows them.
        ram.put64(0x4000 + 8 * 5, 0x9000 | 7);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, F, false),
            Fault::Inject {
                error: PF_PRESENT | F
            }
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, R, false),
            Fault::Inject { error: PF_PRESENT }
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, R, true),
            Fault::Fixed(Flush::None)
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, U | F, false),
            Fault::Fixed(Flush::Page(0x5000))
        );
        assert_eq!(s.stats().injected, 7);
    }

    #[test]
    fn supervisor_writes_without_wp() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        ram.put64(0x4000 + 8 * 5, 0x9000 | 5);
        let p = Paging {
            cr4: CR4_PAE | CR4_SMEP,
            ..LONG
        };
        let mut s = shadow(&mut t, p);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, W, false),
            Fault::Fixed(Flush::None)
        );
        let (e, _) = leaf(&s, &t, 0x5000).unwrap();
        assert_eq!(e, (HOST + 0x9000) | P | RW | A | D | NX);
        assert_ne!(ram.get64(0x4028) & DIRTY, 0);
        // User writes still fault; user reads get the page back.
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x5000, W | U | PF_PRESENT, false),
            Fault::Inject {
                error: PF_PRESENT | W | U
            }
        );
        s.page_fault(&mut t, &mut ram, 0x5000, U | PF_PRESENT, false);
        let (e, _) = leaf(&s, &t, 0x5000).unwrap();
        assert_eq!(e, (HOST + 0x9000) | P | US | A);
        // Without SMEP (or NX) the page stays executable, and so does a
        // supervisor page.
        ram.put64(0x4000 + 8 * 7, 0xa000 | 1);
        let smep = CR4_PAE | CR4_SMEP;
        for (cr4, efer, va) in [
            (CR4_PAE, LONG.efer, 0x5000),
            (smep, LONG.efer, 0x7000),
            (smep, EFER_LMA, 0x5000),
        ] {
            let mut t = Pool::new(64);
            let p = Paging { cr4, efer, ..LONG };
            let mut s = shadow(&mut t, p);
            s.page_fault(&mut t, &mut ram, va, W, false);
            assert_eq!(leaf(&s, &t, va).unwrap().0 & NX, 0);
        }
    }

    #[test]
    fn large_pages_and_device_memory() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        // 2 MiB at 0x40_0000 (PD 2) and at 0x8000_0000 (outside RAM).
        ram.put64(0x3000 + 16, 0x60_0000 | 0x87 | GLOBAL);
        ram.put64(0x3000 + 24, 0x8000_0000 | 0x83 | NO_EXECUTE);
        // A 4 KiB page outside RAM.
        ram.put64(0x4000 + 8 * 9, 0xfee0_0000 | 3);
        // 1 GiB at 0x4000_0000 (PDPT 1), mapping guest-physical 0.
        ram.put64(0x2000 + 8, 0x83);
        let p = Paging {
            cr4: CR4_PAE | CR4_PGE,
            ..LONG
        };
        let mut s = shadow(&mut t, p);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x41_2345, R, false),
            Fault::Fixed(Flush::None)
        );
        let (e, large) = leaf(&s, &t, 0x40_0000).unwrap();
        assert!(large);
        assert_eq!(e, (HOST + 0x60_0000) | P | US | A | PS | G);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x61_2345, W, false),
            Fault::Mmio { gpa: 0x8001_2345 }
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x9030, R, false),
            Fault::Mmio { gpa: 0xfee0_0030 }
        );
        assert_eq!(s.stats().mmio, 2);
        // Two 2 MiB halves of the 1 GiB page, under one marked entry.
        s.page_fault(&mut t, &mut ram, 0x4020_0000, R, false);
        s.page_fault(&mut t, &mut ram, 0x4060_0000, R, false);
        let (e, large) = leaf(&s, &t, 0x4060_0000).unwrap();
        assert!(large);
        assert_eq!(e & ADDR, HOST + 0x60_0000);
        let pdpt = present(t.read(s.pml4, 0)).unwrap();
        assert_ne!(t.read(pdpt, 1) & FROM_1G, 0);
        // INVLPG anywhere in it drops all of it.
        let tables = s.stats().tables;
        assert_eq!(s.invlpg(&mut t, 0x4000_0000), Flush::All);
        assert_eq!(t.read(pdpt, 1), 0);
        assert!(leaf(&s, &t, 0x4060_0000).is_none());
        assert_eq!(s.stats().tables, tables - 1);
        // A 1 GiB page whose directory already exists gets the mark.
        ram.put64(0x2000 + 16, 0x4000 | 7);
        ram.put64(0x4000, 0x7000 | 7);
        ram.put64(0x7000, 0x9000 | 7);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x8000_0000, R, false),
            Fault::Fixed(Flush::None)
        );
        assert_eq!(t.read(pdpt, 2) & FROM_1G, 0);
        ram.put64(0x2000 + 16, 0x83);
        s.page_fault(&mut t, &mut ram, 0x8040_0000, R, false);
        assert_ne!(t.read(pdpt, 2) & FROM_1G, 0);
    }

    #[test]
    fn replacing_leaves_and_tables() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        ram.put64(0x4000, 0x9000 | 7);
        let mut s = shadow(&mut t, LONG);
        s.page_fault(&mut t, &mut ram, 0x0, R, false);
        assert_eq!(s.stats().tables, 3);
        // The guest turns the range into a 2 MiB page: the shadow page
        // table goes.
        ram.put64(0x3000, 0x20_0000 | 0x87);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x1000, R, false),
            Fault::Fixed(Flush::All)
        );
        assert_eq!(s.stats().tables, 2);
        // And back to 4 KiB pages: a new page table replaces the leaf.
        ram.put64(0x3000, 0x4000 | 7);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x0, R, false),
            Fault::Fixed(Flush::All)
        );
        assert_eq!(s.stats().tables, 3);
        // INVLPG of a 4 KiB page, of a 2 MiB page, of nothing.
        assert_eq!(s.invlpg(&mut t, 0x0), Flush::Page(0));
        assert!(leaf(&s, &t, 0x0).is_none());
        ram.put64(0x3000 + 8, 0x40_0000 | 0x87);
        s.page_fault(&mut t, &mut ram, 0x20_0000, R, false);
        assert_eq!(s.invlpg(&mut t, 0x20_1000), Flush::Page(0x20_1000));
        assert!(leaf(&s, &t, 0x20_0000).is_none());
        assert_eq!(s.invlpg(&mut t, 0x40_0000), Flush::Page(0x40_0000));
        assert_eq!(s.invlpg(&mut t, 0x4000_0000), Flush::Page(0x4000_0000));
        assert_eq!(
            s.invlpg(&mut t, 0x8000_0000_0000),
            Flush::Page(0x8000_0000_0000)
        );
        assert_eq!(s.stats().invlpgs, 5);
    }

    #[test]
    fn cr3_loads_keep_global_pages() {
        let mut t = Pool::new(64);
        let mut ram = long_tables();
        ram.put64(0x4000 + 8, 0x9000 | 7 | GLOBAL);
        ram.put64(0x4000 + 16, 0xa000 | 7);
        ram.put64(0x1000 + 8, 0x2000 | 7);
        let p = Paging {
            cr4: CR4_PAE | CR4_PGE,
            ..LONG
        };
        let mut s = shadow(&mut t, p);
        s.page_fault(&mut t, &mut ram, 0x1000, R, false);
        s.page_fault(&mut t, &mut ram, 0x2000, R, false);
        // Same tables at PML4 slot 1 (512 GiB up), nothing global.
        s.page_fault(&mut t, &mut ram, 0x80_0000_2000, R, false);
        assert_eq!(s.stats().tables, 6);
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::All));
        assert!(leaf(&s, &t, 0x1000).is_some());
        assert!(leaf(&s, &t, 0x2000).is_none());
        assert!(leaf(&s, &t, 0x80_0000_2000).is_none());
        assert_eq!(s.stats().tables, 3);
        assert_eq!(s.stats().sweeps, 1);
        // Without PGE, a CR3 load drops everything.
        assert_eq!(s.write_cr4(&mut t, CR4_PAE, u64::MAX), Some(Flush::All));
        s.page_fault(&mut t, &mut ram, 0x1000, R, false);
        assert_eq!(leaf(&s, &t, 0x1000).unwrap().0 & G, 0);
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::All));
        assert!(leaf(&s, &t, 0x1000).is_none());
        assert_eq!(s.stats().tables, 0);
        // Nothing left to drop: the next load costs nothing.
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::None));
        assert_eq!(s.stats().resets, 2);
    }

    #[test]
    fn tables_per_pcid() {
        const KEEP: u64 = 1 << 63;
        let mut t = Pool::new(1024);
        let mut ram = long_tables();
        ram.put64(0x4000 + 8, 0x9000 | 7 | GLOBAL);
        ram.put64(0x4000 + 16, 0xa000 | 7);
        let p = Paging {
            cr4: CR4_PAE | CR4_PGE | CR4_PCIDE,
            ..LONG
        };
        let mut s = shadow(&mut t, p);
        let in_use = |s: &Shadow, t: &Pool| t.pages.len() == ROOTS + s.stats().tables as usize;
        s.page_fault(&mut t, &mut ram, 0x1000, R, false);
        s.page_fault(&mut t, &mut ram, 0x2000, R, false);
        // PCID 1 starts empty; PCID 0 keeps its tables meanwhile.
        assert_eq!(s.write_cr3(&mut t, KEEP | 0x1001), Some(Flush::All));
        assert_eq!(s.guest().cr3, 0x1001);
        assert!(leaf(&s, &t, 0x1000).is_none());
        s.page_fault(&mut t, &mut ram, 0x2000, R, false);
        assert_eq!(s.write_cr3(&mut t, KEEP | 0x1000), Some(Flush::All));
        assert!(leaf(&s, &t, 0x1000).is_some());
        assert!(leaf(&s, &t, 0x2000).is_some());
        assert_eq!((s.stats().switches, s.stats().hits), (2, 1));
        // The same PCID kept: nothing to do.
        assert_eq!(s.write_cr3(&mut t, KEEP | 0x1000), Some(Flush::None));
        // Flushed: the global page stays, then nothing is left to drop.
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::All));
        assert!(leaf(&s, &t, 0x1000).is_some());
        assert!(leaf(&s, &t, 0x2000).is_none());
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::None));
        assert_eq!(s.stats().sweeps, 1);
        // Back to PCID 1, flushed on the way in.
        assert_eq!(s.write_cr3(&mut t, 0x1001), Some(Flush::All));
        assert!(leaf(&s, &t, 0x2000).is_none());
        assert_eq!((s.stats().sweeps, s.stats().hits), (2, 2));
        // INVLPG drops the page from every PCID's tables.
        s.page_fault(&mut t, &mut ram, 0x1000, R, false);
        assert_eq!(s.write_cr3(&mut t, KEEP | 0x1000), Some(Flush::All));
        assert!(leaf(&s, &t, 0x1000).is_some());
        assert_eq!(s.invlpg(&mut t, 0x1000), Flush::Page(0x1000));
        assert!(leaf(&s, &t, 0x1000).is_none());
        assert_eq!(s.write_cr3(&mut t, KEEP | 0x1001), Some(Flush::All));
        assert!(leaf(&s, &t, 0x1000).is_none());
        assert!(in_use(&s, &t));
        // Sixteen more PCIDs push 0 and 1 out, least recently used first.
        for pcid in 2..2 + CONTEXTS as u64 {
            s.write_cr3(&mut t, KEEP | 0x1000 | pcid);
            s.page_fault(&mut t, &mut ram, 0x2000, R, false);
        }
        let hits = s.stats().hits;
        s.write_cr3(&mut t, KEEP | 0x1000);
        assert!(leaf(&s, &t, 0x2000).is_none());
        s.write_cr3(&mut t, KEEP | 0x1001);
        assert!(leaf(&s, &t, 0x2000).is_none());
        assert_eq!(s.stats().hits, hits);
        // 2 and 3 made room for them; 17 is still there.
        s.write_cr3(&mut t, KEEP | 0x1011);
        assert!(leaf(&s, &t, 0x2000).is_some());
        assert_eq!(s.stats().hits, hits + 1);
        assert!(in_use(&s, &t));
        // PCIDs off: every PCID's tables go.
        assert_eq!(
            s.write_cr4(&mut t, CR4_PAE | CR4_PGE, u64::MAX),
            Some(Flush::All)
        );
        assert_eq!(s.stats().tables, 0);
        assert!(in_use(&s, &t));
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::None));
        assert_eq!(s.stats().switches, 5 + CONTEXTS as u64 + 3);
        // Bit 63 is reserved again.
        assert_eq!(s.write_cr3(&mut t, KEEP | 0x1000), None);
        assert_eq!(s.guest().cr3, 0x1000);
    }

    #[test]
    fn pcids_in_cpuid() {
        let host = Regs {
            ecx: 1,
            ..Regs::default()
        };
        assert_eq!(cpuid(1, host, true).ecx, 1 | LEAF1_ECX_PCID);
        assert_eq!(cpuid(1, host, false), host);
        assert_eq!(cpuid(7, host, true), host);
    }

    #[test]
    fn pae_guest() {
        let mut t = Pool::new(64);
        let mut ram = Ram::new();
        // 0xc0400123: PDPTE 3, PDE 2, PTE 0; 0xc0600000 a 2 MiB page.
        ram.put64(0x1000 + 24, 0x2000 | 1);
        ram.put64(0x2000 + 16, 0x3000 | 7);
        ram.put64(0x2000 + 24, 0x20_0000 | 0x83 | GLOBAL);
        ram.put64(0x3000, 0x9000 | 3 | NO_EXECUTE);
        let p = Paging {
            cr4: CR4_PAE | CR4_PGE,
            ..PAE
        };
        let mut s = shadow(&mut t, p);
        assert!(!s.long_mode());
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0xc040_0123, W, false),
            Fault::Fixed(Flush::None)
        );
        let (e, _) = leaf(&s, &t, 0xc040_0000).unwrap();
        assert_eq!(e, (HOST + 0x9000) | P | RW | A | D | NX);
        // The PDPTE has no accessed bit to set.
        assert_eq!(ram.get64(0x1018), 0x2001);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0xc040_0123, F | PF_PRESENT, false),
            Fault::Inject {
                error: PF_PRESENT | F
            }
        );
        s.page_fault(&mut t, &mut ram, 0xc060_0000, R, false);
        assert_eq!(s.write_cr3(&mut t, 0x1000), Some(Flush::All));
        assert!(leaf(&s, &t, 0xc040_0000).is_none());
        assert!(leaf(&s, &t, 0xc060_0000).is_some());
        assert_eq!(s.stats().tables, 0);
        assert_eq!(s.invlpg(&mut t, 0xc060_0000), Flush::Page(0xc060_0000));
        assert!(leaf(&s, &t, 0xc060_0000).is_none());
        // Every quarter of the address space has its directory.
        for va in [0x4000_0000, 0x8000_0000] {
            assert_eq!(s.invlpg(&mut t, va), Flush::Page(va));
        }
        s.page_fault(&mut t, &mut ram, 0xc040_0123, R, false);
        assert_eq!(s.stats().tables, 1);
        assert_eq!(s.flush_all(&mut t), Flush::All);
        assert_eq!(s.stats().tables, 0);
    }

    #[test]
    fn legacy_guest_with_4m_pages() {
        let mut t = Pool::new(64);
        let mut ram = Ram::new();
        // 0xc0000000: a 4 MiB page at 0x40_0000; 0x400000: 4 KiB pages.
        ram.put32(0x1000 + 4 * 768, 0x40_0000 | 0x87);
        ram.put32(0x1000 + 4, 0x2000 | 7);
        ram.put32(0x2000, 0x9000 | 7);
        let p = Paging {
            efer: EFER_NXE,
            ..LEGACY
        };
        let mut s = shadow(&mut t, p);
        s.page_fault(&mut t, &mut ram, 0xc000_1000, R, false);
        s.page_fault(&mut t, &mut ram, 0xc020_1000, R, false);
        s.page_fault(&mut t, &mut ram, 0x40_0000, R, false);
        let (lo, _) = leaf(&s, &t, 0xc000_0000).unwrap();
        let (hi, _) = leaf(&s, &t, 0xc020_0000).unwrap();
        assert_eq!(lo, (HOST + 0x40_0000) | P | US | A | PS | HALF_4M);
        assert_eq!(hi & ADDR, HOST + 0x60_0000);
        assert_eq!(ram.get64(0x1000 + 4 * 768) & 0xff, 0xa7);
        // INVLPG of either half drops both.
        assert_eq!(s.invlpg(&mut t, 0xc030_0000), Flush::All);
        assert!(leaf(&s, &t, 0xc000_0000).is_none());
        assert!(leaf(&s, &t, 0xc020_0000).is_none());
        assert_eq!(s.invlpg(&mut t, 0x40_0000), Flush::Page(0x40_0000));
        // No I bit without PAE (NX does not exist), unless SMEP.
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x8000_0000, F, false),
            Fault::Inject { error: 0 }
        );
        let p = Paging {
            cr4: CR4_PSE | CR4_SMEP,
            ..LEGACY
        };
        let mut s = shadow(&mut t, p);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x8000_0000, F, false),
            Fault::Inject { error: F }
        );
        // A guest page table outside RAM.
        ram.put32(0x1000 + 4 * 512, 0x4000_0000 | 7);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x8000_0000, R, false),
            Fault::TableOutsideRam { gpa: 0x4000_0000 }
        );
    }

    #[test]
    fn running_out_of_tables() {
        // The roots plus three tables: one 4 KiB translation fits.
        let mut t = Pool::new(ROOTS + 3);
        let mut ram = long_tables();
        ram.put64(0x4000, 0x9000 | 7);
        ram.put64(0x1000 + 8, 0x2000 | 7);
        let mut s = shadow(&mut t, LONG);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x0, R, false),
            Fault::Fixed(Flush::None)
        );
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x80_0000_0000, R, false),
            Fault::Fixed(Flush::All)
        );
        assert_eq!(s.stats().exhausted, 1);
        assert!(leaf(&s, &t, 0x0).is_none());
        assert!(leaf(&s, &t, 0x80_0000_0000).is_some());
        // A new page directory (PDPT 1), then a new page table (PD 1),
        // each with the pool full.
        ram.put64(0x2000 + 8, 0x3000 | 7);
        ram.put64(0x3000 + 8, 0x4000 | 7);
        for (n, va) in [(2, 0x80_4000_0000), (3, 0x80_4020_0000)] {
            assert_eq!(
                s.page_fault(&mut t, &mut ram, va, R, false),
                Fault::Fixed(Flush::All)
            );
            assert_eq!(s.stats().exhausted, n);
            assert!(leaf(&s, &t, va).is_some());
        }
        // With room for the roots only, nothing fits at all.
        let mut t = Pool::new(ROOTS);
        let mut s = shadow(&mut t, LONG);
        assert_eq!(
            s.page_fault(&mut t, &mut ram, 0x0, R, false),
            Fault::OutOfTables
        );
        // The A/D writes of a table outside RAM go nowhere.
        let mut tiny = Ram(alloc::vec![0; 8]);
        assert!(!GuestRam::write(&mut tiny, 8, &[1]));
    }
}
