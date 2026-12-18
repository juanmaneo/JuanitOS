// SPDX-License-Identifier: BSD-3-Clause
//! Shadow page tables driven like a guest drives its MMU: it edits its
//! page tables (64- and 32-bit entries, pointing at its tables, RAM, the
//! end of RAM, the APICs or anywhere), loads CR3 (PCIDs, no-flush),
//! toggles the paging bits of CR0, CR4 and EFER, runs INVLPG, flushes
//! everything, and faults (any access, any address).
//!
//! The reference is the TLB the guest's CPU would have. Every guest
//! state (its paging registers and RAM) is recorded, and so is every
//! invalidation since: INVLPG, CR3 loads that flush a PCID, mode
//! changes. After each step, every translation in the shadow tables the
//! CPU runs on must be one the guest's CPU could still have cached: the
//! guest's walk in some recorded state, of the same PCID unless global,
//! that no later invalidation covers, maps the page to the same guest
//! RAM with at least the same rights (and dirty already, if writable).
//! Nothing maps outside guest RAM (so the APICs and other device memory
//! always fault and are emulated), the table pool balances, and each
//! fault's outcome agrees with the guest's tables: a fixed fault leaves
//! a translation that allows the access, a reflected one is a walk that
//! fails, device memory is beyond RAM.

#![no_main]

use std::collections::BTreeMap;
use std::rc::Rc;

use arbitrary::Arbitrary;
use jos_hv::msr::{CR0_PE, CR0_PG, CR4_PAE, EFER_LMA, EFER_LME, EFER_NXE};
use jos_hv::shadow::guest::{self, Miss};
use jos_hv::shadow::regs::{
    CR0_CD, CR0_NW, CR0_TS, CR0_WP, CR4_PCIDE, CR4_PGE, CR4_SMAP, CR4_SMEP,
};
use jos_hv::shadow::{
    Fault, GuestRam, Shadow, Tables, CONTEXTS, PF_FETCH, PF_PRESENT, PF_USER, PF_WRITE,
};
use jos_hv::walk::{self, GuestPhys, Paging, CR4_LA57, CR4_PSE};
use jos_hv::{ioapic, lapic};
use libfuzzer_sys::fuzz_target;

/// Where guest RAM is in host-physical memory.
const HOST: u64 = 0x40_0000_0000;
/// Where the pool's pages are.
const POOL: u64 = 0x80_0000_0000;
/// The pages `Shadow::new` keeps for its roots.
const ROOTS: usize = 5 + CONTEXTS;
/// Guest page tables live in the first pages of guest RAM.
const TABLES: u64 = 16;
const MAX_OPS: usize = 48;
const K4: u64 = 0x1000;
const M2: u64 = 0x20_0000;

/// Shadow entry bits (the CPU's format).
const P: u64 = 1;
const RW: u64 = 1 << 1;
const US: u64 = 1 << 2;
const A: u64 = 1 << 5;
const D: u64 = 1 << 6;
const PS: u64 = 1 << 7;
const G: u64 = 1 << 8;
/// Bits 9-11 are the hypervisor's to use.
const AVAILABLE: u64 = 0xe00;
const NX: u64 = 1 << 63;
const ADDR: u64 = 0x000f_ffff_ffff_f000;

#[derive(Arbitrary, Debug)]
struct Input {
    ram: RamSize,
    start: Start,
    /// Pool pages beyond the roots (mod 64): few make it run dry.
    spare: u8,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug)]
enum RamSize {
    /// (1 + n % 4) × 2 MiB.
    Small(u8),
    /// Everything below the I/O APIC.
    UpToApic,
}

#[derive(Arbitrary, Debug)]
enum Mode {
    Off,
    Legacy,
    Pae,
    Long,
}

#[derive(Arbitrary, Debug)]
struct Start {
    mode: Mode,
    table: u8,
    pcid: u16,
    wp: bool,
    pse: bool,
    pge: bool,
    pcide: bool,
    smep: bool,
    smap: bool,
    nxe: bool,
}

/// What an entry points to.
#[derive(Arbitrary, Debug)]
enum Frame {
    /// One of the guest's table pages.
    Table(u8),
    /// A 4 KiB frame number.
    Ram(u16),
    /// A 2 MiB frame number.
    Large(u8),
    /// Around the end of RAM (± 1 MiB).
    End(u16),
    /// The local APIC or the I/O APIC.
    Apic(bool),
    Any(u64),
}

#[derive(Arbitrary, Debug)]
struct Pte {
    frame: Frame,
    /// Bits 11:0.
    flags: u16,
    nx: bool,
}

#[derive(Arbitrary, Debug, Clone, Copy)]
enum Cr0Bit {
    Pe,
    Pg,
    Wp,
    Ts,
    Cd,
    Nw,
}

#[derive(Arbitrary, Debug, Clone, Copy)]
enum Cr4Bit {
    Pse,
    Pae,
    Pge,
    Pcide,
    Smep,
    Smap,
    La57,
}

#[derive(Arbitrary, Debug, Clone, Copy)]
enum EferBit {
    Nxe,
    Lme,
}

#[derive(Arbitrary, Debug)]
struct Cr3 {
    table: u8,
    pcid: u16,
    /// Bit 63: keep the PCID's translations.
    keep: bool,
    /// A reserved bit.
    reserved: bool,
}

#[derive(Arbitrary, Debug)]
enum Va {
    Index {
        i4: u16,
        i3: u16,
        i2: u16,
        i1: u16,
        offset: u16,
    },
    /// Few distinct addresses (so that maps, faults and INVLPGs meet):
    /// bit 0 picks the bottom or the top of the address space (of 32 bits
    /// too), then come 1, 1 and 2 bits of the indexes into the directory
    /// pointer table, the directory and the page table.
    Small(u8),
    /// One the guest mapped, faulted on or invalidated before, counting
    /// back from the last.
    Recent(u8),
    /// The page of a translation the faults filled, counting back from
    /// the last: INVLPG and faults aimed at pages that are really
    /// cached, which is where stale translations hide.
    Cached(u8),
    Any(u64),
}

/// The size of a page `Op::Map` maps.
#[derive(Arbitrary, Debug, Clone, Copy)]
enum PageSize {
    K4,
    /// 2 MiB, or 4 MiB with 32-bit paging.
    Large,
    /// 1 GiB in long mode.
    Huge,
}

#[derive(Arbitrary, Debug)]
enum Op {
    Write64 {
        table: u8,
        index: u16,
        pte: Pte,
    },
    Write32 {
        table: u8,
        index: u16,
        pte: Pte,
        /// Physical bits 39:32 of a 4 MiB page (PSE-36).
        high: u8,
    },
    /// Write the whole path to `va` in the current mode's format,
    /// following the tables already there and taking the `tables` for
    /// the levels that are missing; `pte` is the leaf.
    Map {
        va: Va,
        tables: [u8; 3],
        size: PageSize,
        pte: Pte,
    },
    /// Clear the entry that maps `va` in the current tables.
    Unmap(Va),
    Cr0(Cr0Bit),
    Cr4(Cr4Bit),
    Efer(EferBit),
    Cr3(Cr3),
    /// Back to the address space before the last CR3 load (with bit 63
    /// if `keep`).
    Back {
        keep: bool,
    },
    Invlpg(Va),
    Fault {
        va: Va,
        present: bool,
        write: bool,
        user: bool,
        fetch: bool,
        smap_override: bool,
    },
    FlushAll,
}

/// Shadow tables, at most `limit` pages at a time; every access is to a
/// live page.
struct Pool {
    pages: Vec<Option<Box<[u64; 512]>>>,
    free: Vec<usize>,
    live: usize,
    limit: usize,
}

impl Pool {
    fn slot(table: u64) -> Option<usize> {
        let off = table.checked_sub(POOL)?;
        if !off.is_multiple_of(K4) {
            return None;
        }
        usize::try_from(off / K4).ok()
    }

    fn page(&self, table: u64) -> Option<&[u64; 512]> {
        self.pages.get(Self::slot(table)?)?.as_deref()
    }

    fn page_mut(&mut self, table: u64) -> Option<&mut [u64; 512]> {
        self.pages.get_mut(Self::slot(table)?)?.as_deref_mut()
    }
}

impl Tables for Pool {
    fn alloc(&mut self) -> Option<u64> {
        if self.live >= self.limit {
            return None;
        }
        self.live += 1;
        let i = match self.free.pop() {
            Some(i) => i,
            None => {
                self.pages.push(None);
                self.pages.len() - 1
            }
        };
        if let Some(slot) = self.pages.get_mut(i) {
            *slot = Some(Box::new([0; 512]));
        }
        Some(POOL + K4 * i as u64)
    }

    fn free(&mut self, table: u64) {
        let i = Self::slot(table);
        let page = i.and_then(|i| self.pages.get_mut(i)).and_then(Option::take);
        assert!(
            page.is_some(),
            "freeing {table:#x}, which is not a live table"
        );
        if let Some(i) = i {
            self.free.push(i);
        }
        self.live -= 1;
    }

    fn read(&self, table: u64, index: usize) -> u64 {
        let e = self.page(table).and_then(|p| p.get(index)).copied();
        assert!(
            e.is_some(),
            "reading entry {index} of {table:#x}, not a live table"
        );
        e.unwrap_or(0)
    }

    fn write(&mut self, table: u64, index: usize, value: u64) {
        let e = self.page_mut(table).and_then(|p| p.get_mut(index));
        assert!(
            e.is_some(),
            "writing entry {index} of {table:#x}, not a live table"
        );
        if let Some(e) = e {
            *e = value;
        }
    }
}

/// Guest RAM of `size` bytes, zero but for the pages written; cheap to
/// copy (pages are shared until written).
#[derive(Clone)]
struct Ram {
    size: u64,
    pages: BTreeMap<u64, Rc<[u8; 4096]>>,
}

impl Ram {
    fn inside(&self, gpa: u64, len: usize) -> bool {
        gpa.checked_add(len as u64)
            .is_some_and(|end| end <= self.size)
    }

    fn byte(&self, gpa: u64) -> u8 {
        self.pages
            .get(&(gpa >> 12))
            .and_then(|p| p.get((gpa & 0xfff) as usize))
            .copied()
            .unwrap_or(0)
    }

    fn put(&mut self, gpa: u64, data: &[u8]) -> bool {
        if !self.inside(gpa, data.len()) {
            return false;
        }
        for (a, b) in (gpa..).zip(data) {
            let page = self
                .pages
                .entry(a >> 12)
                .or_insert_with(|| Rc::new([0; 4096]));
            if let Some(slot) = Rc::make_mut(page).get_mut((a & 0xfff) as usize) {
                *slot = *b;
            }
        }
        true
    }
}

impl GuestPhys for Ram {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        if !self.inside(gpa, buf.len()) {
            return false;
        }
        for (a, b) in (gpa..).zip(buf.iter_mut()) {
            *b = self.byte(a);
        }
        true
    }
}

impl GuestRam for Ram {
    fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
        self.put(gpa, data)
    }
}

/// What the guest's TLB may have been filled from, and what emptied it.
enum Event {
    State {
        paging: Paging,
        ram: Ram,
    },
    /// INVLPG of `va` with PCID `pcid` current.
    Invlpg {
        pcid: u16,
        va: u64,
    },
    /// A CR3 load that flushes the translations of `pcid` (not global).
    Flush {
        pcid: u16,
    },
    /// Everything.
    FlushAll,
}

/// A translation in the shadow tables.
#[derive(Debug, Clone, Copy)]
struct Leaf {
    va: u64,
    size: u64,
    entry: u64,
}

fn pcid(p: &Paging) -> u16 {
    if p.cr4 & CR4_PCIDE != 0 {
        (p.cr3 & 0xfff) as u16
    } else {
        0
    }
}

/// A top-level table from fuzzer bits: one of two mostly (address
/// spaces that share tables), any table page more rarely.
fn root(n: u8) -> u64 {
    let n = if n & 0x80 != 0 { n } else { n % 2 };
    (u64::from(n) % TABLES) * K4
}

/// CR3's low 12 bits from fuzzer bits: PCID 0 or 1 mostly (so that the
/// guest comes back to them), any, more rarely (so that contexts get
/// recycled).
fn pcid_bits(n: u16) -> u64 {
    if n & 0x8000 != 0 {
        u64::from(n & 0xfff)
    } else {
        u64::from(n % 2)
    }
}

fn paging(p: &Paging) -> bool {
    p.cr0 & CR0_PG != 0
}

fn long_mode(p: &Paging) -> bool {
    paging(p) && p.efer & EFER_LMA != 0
}

/// The address the guest's CPU translates for `va` in its mode.
fn linear(p: &Paging, va: u64) -> u64 {
    if long_mode(p) {
        va
    } else {
        va & 0xffff_ffff
    }
}

/// The paging registers the meaning of a translation depends on (all
/// equal while paging is off: the identity map does not change).
fn mode(p: &Paging) -> (u64, u64, u64) {
    if !paging(p) {
        return (0, 0, 0);
    }
    (
        p.cr0 & CR0_WP,
        p.cr4 & (CR4_PSE | CR4_PAE | CR4_PGE | CR4_PCIDE | CR4_SMEP | CR4_SMAP),
        p.efer & (EFER_NXE | EFER_LMA),
    )
}

/// Are `a` and `b` in the same `size` page (of the 48-bit address
/// space: the walk ignores the bits above)?
fn same_page(a: u64, b: u64, size: u64) -> bool {
    (a ^ b) & 0x0000_ffff_ffff_ffff & !(size - 1) == 0
}

/// Every leaf of the tables the CPU runs on.
fn leaves(t: &Pool, s: &Shadow) -> Vec<Leaf> {
    let mut out = Vec::new();
    if s.long_mode() {
        for i4 in 0..512u64 {
            let e = t.read(s.root(), i4 as usize);
            if e & P == 0 {
                continue;
            }
            assert!(e & PS == 0, "a PML4 entry with PS");
            let mut va = i4 << 39;
            if i4 >= 256 {
                va |= 0xffff_0000_0000_0000;
            }
            pointers(t, e & ADDR, va, 512, &mut out);
        }
    } else {
        pointers(t, s.root(), 0, 4, &mut out);
        for i in 0..4 {
            let e = t.read(s.root(), i);
            assert!(
                e & P != 0 && e & !(ADDR | P) == 0,
                "PAE root entry {i}: {e:#x}"
            );
        }
    }
    out
}

fn pointers(t: &Pool, table: u64, base: u64, n: u64, out: &mut Vec<Leaf>) {
    for i3 in 0..n {
        let e = t.read(table, i3 as usize);
        if e & P == 0 {
            continue;
        }
        assert!(e & PS == 0, "a 1 GiB shadow page");
        let va = base | i3 << 30;
        for i2 in 0..512u64 {
            let pde = t.read(e & ADDR, i2 as usize);
            if pde & P == 0 {
                continue;
            }
            let va = va | i2 << 21;
            if pde & PS != 0 {
                out.push(Leaf {
                    va,
                    size: M2,
                    entry: pde,
                });
                continue;
            }
            for i1 in 0..512u64 {
                let pte = t.read(pde & ADDR, i1 as usize);
                if pte & P != 0 {
                    out.push(Leaf {
                        va: va | i1 << 12,
                        size: K4,
                        entry: pte,
                    });
                }
            }
        }
    }
}

/// Does `leaf` agree with the guest's walk `w` in registers `p`: same
/// RAM, rights no wider, writable only once dirty?
fn agrees(leaf: &Leaf, w: &guest::Walk, p: &Paging) -> bool {
    let e = leaf.entry;
    let wp = p.cr0 & CR0_WP != 0;
    let user = e & US != 0;
    let gpa = w.gpa(leaf.va);
    if leaf.size > w.size.bytes() || (e & ADDR).wrapping_sub(HOST) != gpa & !(leaf.size - 1) {
        return false;
    }
    if e & RW != 0 && !(w.dirty && (w.writable || (!wp && !user))) {
        return false;
    }
    if user && !w.user {
        return false;
    }
    if e & NX == 0 && w.nx {
        return false;
    }
    if e & G != 0 && !(w.global && p.cr4 & CR4_PGE != 0) {
        return false;
    }
    // A user page made supervisor-only (a write with WP clear) must not
    // become executable to the supervisor if SMEP forbids it.
    let smep = p.cr4 & CR4_SMEP != 0 && p.efer & EFER_NXE != 0;
    !(w.user && !user && smep && e & NX == 0)
}

struct Run {
    pool: Pool,
    ram: Ram,
    shadow: Shadow,
    events: Vec<Event>,
    /// Addresses faulted on or invalidated, for `Va::Recent`.
    recent: Vec<u64>,
    /// Addresses the faults filled, for `Va::Cached`.
    cached: Vec<u64>,
    goal: Goal,
    spare: usize,
    /// CR3 before the last load.
    previous: u64,
}

/// How far a run got towards a translation that outlives the
/// invalidation meant to kill it: a global page filled under one PCID,
/// the guest running under another, that page invalidated there, and
/// the guest back under the first. Reached by chance this sequence is
/// far too unlikely, and each stage is a branch of its own so that
/// libFuzzer keeps the inputs that get further.
#[derive(Debug, Default, Clone, Copy)]
struct Goal {
    pcid: u16,
    va: u64,
    stage: u8,
}

/// What moves `Goal` along.
enum Step {
    Filled { pcid: u16, va: u64, global: bool },
    Switched { pcid: u16 },
    Invalidated { pcid: u16, va: u64 },
    Flushed,
}

impl Run {
    fn progress(&mut self, step: Step) {
        let g = &mut self.goal;
        match (g.stage, step) {
            (_, Step::Flushed) => *g = Goal::default(),
            (
                _,
                Step::Filled {
                    pcid,
                    va,
                    global: true,
                },
            ) => {
                *g = Goal { pcid, va, stage: 1 };
            }
            (1, Step::Switched { pcid }) if pcid != g.pcid => g.stage = 2,
            (2, Step::Invalidated { pcid, va }) if pcid != g.pcid && same_page(va, g.va, K4) => {
                g.stage = 3;
            }
            (3, Step::Switched { pcid }) if pcid == g.pcid => g.stage = 4,
            _ => {}
        }
        match g.stage {
            1 => std::hint::black_box(1),
            2 => std::hint::black_box(2),
            3 => std::hint::black_box(3),
            4 => std::hint::black_box(4),
            _ => 0,
        };
    }

    fn event(&mut self, e: Event) {
        match e {
            Event::FlushAll => self.progress(Step::Flushed),
            Event::Invlpg { pcid, va } => self.progress(Step::Invalidated { pcid, va }),
            _ => {}
        }
        self.events.push(e);
    }

    fn state(&mut self) {
        self.events.push(Event::State {
            paging: self.shadow.guest(),
            ram: self.ram.clone(),
        });
    }

    /// Could the guest's TLB hold `leaf`, the current PCID being
    /// `current`?
    fn justified(&self, leaf: &Leaf, current: u16) -> bool {
        let global = leaf.entry & G != 0;
        let mut invlpgs = Vec::new();
        for event in self.events.iter().rev() {
            match event {
                Event::FlushAll => return false,
                Event::Flush { pcid: p } if !global && *p == current => return false,
                Event::Flush { .. } => {}
                Event::Invlpg { pcid: p, va } => {
                    if global || *p == current {
                        invlpgs.push(*va);
                    }
                }
                Event::State { paging, ram } => {
                    if !global && pcid(paging) != current {
                        continue;
                    }
                    let Ok(w) = guest::walk(ram, paging, leaf.va) else {
                        continue;
                    };
                    let span = w.size.bytes().max(leaf.size);
                    if invlpgs.iter().any(|&va| same_page(va, leaf.va, span)) {
                        continue;
                    }
                    if agrees(leaf, &w, paging) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// The invariants that hold between any two steps.
    fn check(&self) {
        let stats = self.shadow.stats();
        assert_eq!(
            self.pool.live as u64,
            ROOTS as u64 + stats.tables,
            "pool pages in use against the tables counted"
        );
        let p = self.shadow.guest();
        for leaf in &leaves(&self.pool, &self.shadow) {
            let e = leaf.entry;
            let host = e & ADDR;
            assert!(
                e & !(P | RW | US | A | D | PS | G | AVAILABLE | ADDR | NX) == 0,
                "reserved bits in {leaf:x?}"
            );
            assert!(e & A != 0, "{leaf:x?} not accessed");
            assert!(e & RW == 0 || e & D != 0, "{leaf:x?} writable, not dirty");
            assert_eq!(e & PS != 0, leaf.size == M2, "{leaf:x?}");
            assert!(
                e & NX == 0 || p.efer & EFER_NXE != 0,
                "{leaf:x?} NX without NXE"
            );
            assert!(
                host >= HOST && host - HOST + leaf.size <= self.ram.size,
                "{leaf:x?} maps outside guest RAM"
            );
            assert!(host.is_multiple_of(leaf.size), "{leaf:x?} misaligned");
            if !paging(&p) {
                assert_eq!(host - HOST, leaf.va, "{leaf:x?} is not the identity");
                continue;
            }
            assert!(
                self.justified(leaf, pcid(&p)),
                "{leaf:x?} is not a translation the guest's TLB could hold (PCID {})",
                pcid(&p)
            );
        }
    }

    /// Point a fuzzed entry at something.
    fn frame(&self, frame: &Frame) -> u64 {
        match *frame {
            Frame::Table(n) => (u64::from(n) % TABLES) * K4,
            Frame::Ram(n) => u64::from(n) * K4,
            Frame::Large(n) => u64::from(n) * M2,
            Frame::End(n) => self.ram.size - 0x10_0000 + (u64::from(n) % 0x200) * K4,
            Frame::Apic(local) => {
                if local {
                    lapic::DEFAULT_BASE
                } else {
                    ioapic::BASE
                }
            }
            Frame::Any(a) => a & ADDR,
        }
    }

    fn va(&self, va: &Va) -> u64 {
        match *va {
            Va::Index {
                i4,
                i3,
                i2,
                i1,
                offset,
            } => {
                let i = |n: u16| u64::from(n & 511);
                let v = i(i4) << 39 | i(i3) << 30 | i(i2) << 21 | i(i1) << 12;
                let v = v | u64::from(offset & 0xfff);
                if i4 & 256 != 0 {
                    v | 0xffff_0000_0000_0000
                } else {
                    v
                }
            }
            Va::Small(n) => {
                let n = u64::from(n);
                let top = if n & 1 != 0 { 0xffff_ff80_c000_0000 } else { 0 };
                top | ((n >> 1) & 1) << 30 | ((n >> 2) & 1) << 21 | ((n >> 3) & 3) << 12
            }
            Va::Recent(n) => {
                // 0 is the last one, 1 the one before, ...
                let len = self.recent.len();
                let back = usize::from(n) % len.max(1);
                self.recent
                    .get(len.wrapping_sub(back + 1))
                    .copied()
                    .unwrap_or(0)
            }
            Va::Cached(n) => {
                let len = self.cached.len();
                let back = usize::from(n) % len.max(1);
                self.cached
                    .get(len.wrapping_sub(back + 1))
                    .copied()
                    .unwrap_or(0)
            }
            Va::Any(v) => v,
        }
    }

    /// A CR0, CR4 or EFER write: refused without a trace, or the new
    /// registers, everything gone if the mode changed.
    fn control(&mut self, before: Paging, done: Option<jos_hv::shadow::Flush>) {
        let after = self.shadow.guest();
        let Some(_) = done else {
            assert_eq!(before, after, "a refused write changed the registers");
            return;
        };
        if mode(&before) != mode(&after) {
            self.event(Event::FlushAll);
            assert!(
                leaves(&self.pool, &self.shadow).is_empty(),
                "translations survived a paging mode change"
            );
        }
        self.state();
    }

    /// `Op::Map`, or `Op::Unmap` without `pte`: clear the entry that maps
    /// `va`, if there is one.
    fn map(&mut self, p: Paging, va: u64, tables: [u8; 3], size: PageSize, pte: Option<&Pte>) {
        if !paging(&p) {
            return;
        }
        let lin = linear(&p, va);
        // The levels as (shift, index mask), the entry width, the first
        // table, and the level a large page is at.
        const LONG: &[(u32, u64)] = &[(39, 511), (30, 511), (21, 511), (12, 511)];
        const PAE: &[(u32, u64)] = &[(30, 3), (21, 511), (12, 511)];
        const LEGACY: &[(u32, u64)] = &[(22, 1023), (12, 1023)];
        let long = long_mode(&p);
        let (levels, wide, mut table, large) = if long {
            (LONG, true, p.cr3 & ADDR, 21)
        } else if p.cr4 & CR4_PAE != 0 {
            (PAE, true, p.cr3 & 0xffff_ffe0, 21)
        } else {
            (LEGACY, false, p.cr3 & 0xffff_f000, 22)
        };
        let leaf = match size {
            PageSize::K4 => 12,
            PageSize::Large => large,
            PageSize::Huge if long => 30,
            PageSize::Huge => large,
        };
        // PAE's directory-pointer entries are neither large nor carry
        // rights.
        let pdpte = |shift: u32| shift == 30 && !long;
        let width = if wide { 8 } else { 4 };
        let addr = if wide { ADDR } else { 0xffff_f000 };
        for (&(shift, mask), next) in levels.iter().zip(tables.iter().cycle()) {
            let at = table + width * ((lin >> shift) & mask);
            let mut b = [0u8; 8];
            let cur = if self.ram.read(at, &mut b) {
                u64::from_le_bytes(b)
            } else {
                0
            };
            let cur = if wide { cur } else { cur & 0xffff_ffff };
            let follow = cur & addr;
            let Some(pte) = pte else {
                if cur & P == 0 {
                    break;
                }
                if shift == 12 || (!pdpte(shift) && cur & PS != 0) {
                    self.put(at, 0, wide);
                    break;
                }
                table = follow;
                continue;
            };
            if shift == leaf {
                let mut v = self.frame(&pte.frame) | u64::from(pte.flags & 0xfff) | P;
                if shift != 12 {
                    v |= PS;
                }
                if pte.nx && wide {
                    v |= NX;
                }
                self.put(at, v, wide);
                break;
            }
            if cur & P != 0 && (pdpte(shift) || cur & PS == 0) && follow < TABLES * K4 {
                table = follow;
                continue;
            }
            table = (u64::from(*next) % TABLES) * K4;
            let rights = if pdpte(shift) { 0 } else { RW | US };
            self.put(at, table | P | rights, wide);
        }
        self.state();
    }

    /// Store an entry (8 or 4 bytes) into guest RAM, if it is there.
    fn put(&mut self, at: u64, v: u64, wide: bool) {
        if wide {
            self.ram.put(at, &v.to_le_bytes());
        } else {
            self.ram.put(at, &(v as u32).to_le_bytes());
        }
    }

    fn step(&mut self, op: &Op) {
        let before = self.shadow.guest();
        match op {
            Op::Map {
                va,
                tables,
                size,
                pte,
            } => {
                let va = self.va(va);
                self.recent.push(va);
                self.map(before, va, *tables, *size, Some(pte));
            }
            Op::Unmap(va) => {
                let va = self.va(va);
                self.map(before, va, [0; 3], PageSize::K4, None);
            }
            Op::Write64 { table, index, pte } => {
                let at = (u64::from(*table) % TABLES) * K4 + 8 * u64::from(index % 512);
                let mut v = self.frame(&pte.frame) | u64::from(pte.flags & 0xfff);
                if pte.nx {
                    v |= NX;
                }
                assert!(self.ram.put(at, &v.to_le_bytes()));
                self.state();
            }
            Op::Write32 {
                table,
                index,
                pte,
                high,
            } => {
                let at = (u64::from(*table) % TABLES) * K4 + 4 * u64::from(index % 1024);
                let mut v = (self.frame(&pte.frame) | u64::from(pte.flags & 0xfff)) as u32;
                if pte.flags & 0x80 != 0 {
                    v |= u32::from(*high) << 13;
                }
                assert!(self.ram.put(at, &v.to_le_bytes()));
                self.state();
            }
            Op::Cr0(bit) => {
                let bit = match bit {
                    Cr0Bit::Pe => CR0_PE,
                    Cr0Bit::Pg => CR0_PG,
                    Cr0Bit::Wp => CR0_WP,
                    Cr0Bit::Ts => CR0_TS,
                    Cr0Bit::Cd => CR0_CD,
                    Cr0Bit::Nw => CR0_NW,
                };
                let done = self.shadow.write_cr0(&mut self.pool, before.cr0 ^ bit);
                self.control(before, done);
            }
            Op::Cr4(bit) => {
                let bit = match bit {
                    Cr4Bit::Pse => CR4_PSE,
                    Cr4Bit::Pae => CR4_PAE,
                    Cr4Bit::Pge => CR4_PGE,
                    Cr4Bit::Pcide => CR4_PCIDE,
                    Cr4Bit::Smep => CR4_SMEP,
                    Cr4Bit::Smap => CR4_SMAP,
                    Cr4Bit::La57 => CR4_LA57,
                };
                let done = self
                    .shadow
                    .write_cr4(&mut self.pool, before.cr4 ^ bit, u64::MAX);
                self.control(before, done);
            }
            Op::Efer(bit) => {
                let bit = match bit {
                    EferBit::Nxe => EFER_NXE,
                    EferBit::Lme => EFER_LME,
                };
                let done = self.shadow.write_efer(&mut self.pool, before.efer ^ bit);
                self.control(before, done);
            }
            Op::Cr3(cr3) => {
                let mut value = root(cr3.table) | pcid_bits(cr3.pcid);
                if cr3.keep {
                    value |= 1 << 63;
                }
                if cr3.reserved {
                    value |= 1 << 52;
                }
                self.cr3(before, value);
            }
            Op::Back { keep } => {
                let keep = if *keep { 1 << 63 } else { 0 };
                self.cr3(before, self.previous | keep);
            }
            Op::Invlpg(va) => {
                let va = self.va(va);
                self.shadow.invlpg(&mut self.pool, va);
                self.recent.push(va);
                if paging(&before) {
                    let va = linear(&before, va);
                    self.event(Event::Invlpg {
                        pcid: pcid(&before),
                        va,
                    });
                    let left = leaves(&self.pool, &self.shadow);
                    let hit = left.iter().find(|l| same_page(l.va, va, l.size));
                    assert!(hit.is_none(), "{hit:x?} survived INVLPG {va:#x}");
                }
            }
            Op::Fault {
                va,
                present,
                write,
                user,
                fetch,
                smap_override,
            } => {
                let va = self.va(va);
                self.recent.push(va);
                let mut error = 0;
                for (on, bit) in [
                    (present, PF_PRESENT),
                    (write, PF_WRITE),
                    (user, PF_USER),
                    (fetch, PF_FETCH),
                ] {
                    if *on {
                        error |= bit;
                    }
                }
                self.fault(before, va, error, *smap_override);
            }
            Op::FlushAll => {
                self.shadow.flush_all(&mut self.pool);
                self.event(Event::FlushAll);
                assert!(
                    leaves(&self.pool, &self.shadow).is_empty(),
                    "translations survived a full flush"
                );
            }
        }
    }

    /// `mov cr3, value`.
    fn cr3(&mut self, before: Paging, value: u64) {
        let pcide = before.cr4 & CR4_PCIDE != 0;
        let keep = pcide && value & 1 << 63 != 0;
        let reserved = value & 0x7ff0_0000_0000_0000 != 0 || (!pcide && value & 1 << 63 != 0);
        let done = self.shadow.write_cr3(&mut self.pool, value);
        assert_eq!(done.is_none(), reserved, "CR3 {value:#x}");
        let after = self.shadow.guest();
        if done.is_none() {
            assert_eq!(before, after, "a refused CR3 load changed it");
            return;
        }
        assert_eq!(after.cr3, value & !(1 << 63), "CR3 {value:#x}");
        self.previous = before.cr3;
        if paging(&before) && !keep {
            self.event(Event::Flush { pcid: pcid(&after) });
        }
        self.progress(Step::Switched { pcid: pcid(&after) });
        self.state();
    }

    fn fault(&mut self, p: Paging, va: u64, error: u32, smap_override: bool) {
        let exhausted = self.shadow.stats().exhausted;
        let before = self.ram.clone();
        let fault = self
            .shadow
            .page_fault(&mut self.pool, &mut self.ram, va, error, smap_override);
        if self.shadow.stats().exhausted != exhausted {
            self.event(Event::FlushAll);
        }
        self.state();
        let lin = linear(&p, va);
        let walk = paging(&p).then(|| guest::walk(&before, &p, lin));
        if let Some(Ok(w)) = walk {
            // The independent walk agrees on where the address goes.
            assert_eq!(
                walk::translate(&before, &p, lin),
                Some(w.gpa(lin)),
                "the two walks disagree on {lin:#x}"
            );
        }
        match fault {
            Fault::Fixed(_) => {
                let all = leaves(&self.pool, &self.shadow);
                let leaf = all.iter().find(|l| same_page(l.va, lin, l.size));
                assert!(leaf.is_some(), "fixed, yet nothing maps {lin:#x}");
                if let Some(leaf) = leaf {
                    let e = leaf.entry;
                    let va = lin & !(leaf.size - 1);
                    self.cached.push(va);
                    self.progress(Step::Filled {
                        pcid: pcid(&p),
                        va,
                        global: e & G != 0,
                    });
                    let user = error & PF_USER != 0;
                    let fetch = error & PF_FETCH != 0;
                    assert!(error & PF_WRITE == 0 || e & RW != 0, "{leaf:x?} read-only");
                    assert!(!user || e & US != 0, "{leaf:x?} supervisor-only");
                    assert!(!fetch || e & NX == 0, "{leaf:x?} not executable");
                    if paging(&p) && !user && e & US != 0 {
                        let smep = p.cr4 & CR4_SMEP != 0;
                        let smap = p.cr4 & CR4_SMAP != 0 && !smap_override;
                        assert!(!(fetch && smep), "{leaf:x?}: SMEP faults again");
                        assert!(fetch || !smap, "{leaf:x?}: SMAP faults again");
                    }
                }
            }
            Fault::Inject { error: e } => {
                assert!(walk.is_some(), "a fault reflected with paging off");
                let same = PF_WRITE | PF_USER;
                assert_eq!(e & same, error & same, "error code {e:#x} for {error:#x}");
                if e & PF_PRESENT == 0 {
                    assert_eq!(walk, Some(Err(Miss::NotPresent)), "{lin:#x}");
                } else {
                    assert!(matches!(walk, Some(Ok(_))), "{lin:#x}: {walk:?}");
                }
            }
            Fault::Mmio { gpa } => {
                assert!(gpa >= self.ram.size, "RAM at {gpa:#x} treated as a device");
                match walk {
                    None => assert_eq!(gpa, lin),
                    Some(w) => assert_eq!(w.map(|w| w.gpa(lin)), Ok(gpa), "{lin:#x}"),
                }
            }
            Fault::TableOutsideRam { gpa } => {
                assert_eq!(walk, Some(Err(Miss::Outside { gpa })), "{lin:#x}");
            }
            Fault::OutOfTables => {
                assert!(self.spare < 3, "out of tables with {} spare", self.spare);
            }
        }
    }
}

fn start(s: &Start) -> Paging {
    let mut cr0 = CR0_PE | (1 << 4);
    if s.wp {
        cr0 |= CR0_WP;
    }
    let mut cr4 = 0;
    for (on, bit) in [
        (s.pse, CR4_PSE),
        (s.pge, CR4_PGE),
        (s.smep, CR4_SMEP),
        (s.smap, CR4_SMAP),
    ] {
        if on {
            cr4 |= bit;
        }
    }
    let mut efer = if s.nxe { EFER_NXE } else { 0 };
    let mut cr3 = root(s.table);
    match s.mode {
        Mode::Off => {}
        Mode::Legacy => cr0 |= CR0_PG,
        Mode::Pae => {
            cr0 |= CR0_PG;
            cr4 |= CR4_PAE;
        }
        Mode::Long => {
            cr0 |= CR0_PG;
            cr4 |= CR4_PAE;
            efer |= EFER_LME | EFER_LMA;
            if s.pcide {
                cr4 |= CR4_PCIDE;
                cr3 |= pcid_bits(s.pcid);
            }
        }
    }
    Paging {
        cr0,
        cr3,
        cr4,
        efer,
    }
}

fuzz_target!(|input: Input| {
    let size = match input.ram {
        RamSize::Small(n) => (1 + u64::from(n % 4)) * M2,
        RamSize::UpToApic => ioapic::BASE,
    };
    let spare = usize::from(input.spare % 64);
    let mut pool = Pool {
        pages: Vec::new(),
        free: Vec::new(),
        live: 0,
        limit: ROOTS + spare,
    };
    let guest = start(&input.start);
    let shadow = Shadow::new(&mut pool, HOST, size, guest);
    assert!(shadow.is_ok(), "{shadow:?}");
    let Ok(shadow) = shadow else {
        return;
    };
    let mut run = Run {
        pool,
        ram: Ram {
            size,
            pages: BTreeMap::new(),
        },
        shadow,
        events: Vec::new(),
        recent: Vec::new(),
        cached: Vec::new(),
        goal: Goal::default(),
        spare,
        previous: guest.cr3,
    };
    run.state();
    run.check();
    for op in input.ops.iter().take(MAX_OPS) {
        run.step(op);
        run.check();
    }
});
