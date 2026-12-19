// SPDX-License-Identifier: BSD-3-Clause
//! Shadow paging for the backends: what runs a guest on a CPU without
//! second-level translation (no EPT, no NPT: the Core 2 of the first
//! MacBook Airs), or on any CPU when `\EFI\JUANITOS\PAGING` says
//! `shadow`.
//!
//! [`Mmu`] owns a pool of frames for the tables and the
//! [`jos_hv::shadow::Shadow`] built in them, and does the
//! vendor-neutral half of every exit shadow paging adds: control-register
//! accesses and `invlpg` (decoded from the guest's code, so CPUs without
//! decode assists need nothing more), and page faults. The backends turn
//! the outcome into VMCB or VMCS state and flush the CPU's TLB as told.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use jos_hv::cpuid::guest_view;
use jos_hv::layout::GIB;
use jos_hv::mmio::Mode;
use jos_hv::shadow::insn::{self, Op, Seg};
use jos_hv::shadow::{self, regs, Fault, Flush, GuestRam, Shadow, Tables, PF_RESERVED};
use jos_hv::walk::{self, Paging};
use uefi::CStr16;

use super::{GuestMemory, GuestRegs};
use crate::cpu;
use crate::mem::{self, PhysMemory};
use crate::println;

/// The setting on the boot volume.
const SETTING: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\PAGING");
/// Pages for shadow tables, at most (the rest of a VM's frames).
const POOL_PAGES: usize = 1024;

static FORCED: AtomicBool = AtomicBool::new(false);

/// Read the paging setting while the firmware can still tell: a file
/// holding `shadow` makes every VM use shadow paging even where EPT or
/// NPT exist (to test this path on any machine).
pub fn read_setting() {
    let Ok(fs) = uefi::boot::get_image_file_system(uefi::boot::image_handle()) else {
        return;
    };
    let Ok(data) = uefi::fs::FileSystem::new(fs).read(SETTING) else {
        return;
    };
    let text = String::from_utf8_lossy(&data);
    match text.trim() {
        "shadow" => {
            FORCED.store(true, Ordering::Relaxed);
            println!("{SETTING}: shadow paging, even where the CPU has EPT or NPT");
        }
        "" | "nested" => {}
        other => println!("{SETTING}: {other:?} is not a setting (`shadow` is)"),
    }
}

/// Does a CPU with (`second_level`) or without EPT/NPT run its guests
/// on shadow tables?
pub fn wanted(second_level: bool) -> bool {
    !second_level || FORCED.load(Ordering::Relaxed)
}

/// Why shadow paging is in use, for the probe's line.
pub fn reason(second_level: bool) -> &'static str {
    if second_level {
        "shadow paging (forced by \\EFI\\JUANITOS\\PAGING)"
    } else {
        "shadow paging"
    }
}

/// Shadow-table pages: a free list over frames of the VM's own.
struct Pool {
    free: Vec<u64>,
}

impl Tables for Pool {
    fn alloc(&mut self) -> Option<u64> {
        let page = self.free.pop()?;
        // SAFETY: a frame of the pool, identity-mapped, unused.
        unsafe { mem::table(page).fill(0) };
        Some(page)
    }

    fn free(&mut self, table: u64) {
        self.free.push(table);
    }

    fn read(&self, table: u64, index: usize) -> u64 {
        // SAFETY: `Shadow` only passes tables it got from `alloc`.
        unsafe { *mem::slot(table, index) }
    }

    fn write(&mut self, table: u64, index: usize, value: u64) {
        // SAFETY: as in `read`.
        unsafe { *mem::slot(table, index) = value }
    }
}

impl GuestRam for GuestMemory {
    fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
        let inside = gpa
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= self.size);
        if inside {
            // SAFETY: inside the block, which is ours and identity-mapped;
            // only this CPU runs the guest, and it is here.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    (self.host_base + gpa) as *mut u8,
                    data.len(),
                )
            };
        }
        inside
    }
}

/// What an intercepted instruction sees of the guest's CPU.
pub struct CpuView<'a> {
    pub regs: &'a mut GuestRegs,
    pub rsp: &'a mut u64,
    /// The instruction's linear address and the kind of code there.
    pub code: (u64, Mode),
    pub seg_base: &'a dyn Fn(Seg) -> u64,
}

impl CpuView<'_> {
    fn get(&self, n: u8) -> u64 {
        let mut regs = *self.regs;
        regs.slot(n).map_or(*self.rsp, |v| *v)
    }

    fn set(&mut self, n: u8, value: u64) {
        match self.regs.slot(n) {
            Some(v) => *v = value,
            None => *self.rsp = value,
        }
    }
}

/// How an emulated instruction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emulated {
    /// Done: move the guest `len` bytes on.
    Next(u64),
    /// It faults: deliver #GP(0) instead.
    GeneralProtection,
}

/// How a page fault ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageFault {
    /// The shadow tables map the address now: run the guest again.
    Retry,
    /// The guest's tables fault: deliver #PF with this error code.
    Reflect { error: u32 },
    /// Device memory at guest-physical `gpa`: emulate the access.
    Mmio { gpa: u64 },
}

/// One virtual CPU's shadow paging.
pub struct Mmu {
    pool: Pool,
    shadow: Shadow,
    memory: GuestMemory,
    cr4_supported: u64,
    /// What the CPU's TLB needs before the next entry.
    flush: Flush,
}

impl Mmu {
    /// Shadow tables over `memory` in frames from `pm`, for a guest
    /// starting with `cr0` (and the other paging registers clear).
    pub fn new(pm: &mut PhysMemory, memory: &GuestMemory, cr0: u64) -> Result<Self, String> {
        let mut pool = Pool { free: Vec::new() };
        while pool.free.len() < POOL_PAGES {
            match pm.alloc_page() {
                Ok(page) => pool.free.push(page),
                Err(_) => break,
            }
        }
        // Hand out the lowest frames first: the PAE root is the first.
        pool.free.reverse();
        let guest = Paging {
            cr0,
            ..Paging::default()
        };
        let shadow = Shadow::new(&mut pool, memory.host_base, memory.size, guest)
            .map_err(|e| alloc::format!("shadow paging: {e}"))?;
        if shadow.pae_root() >= 4 * GIB {
            return Err(String::from(
                "shadow paging: no frame below 4 GiB for the PAE root",
            ));
        }
        let leaf1 = shadow::cpuid(1, guest_view(1, 0, cpu::cpuid(1, 0), false), true);
        let leaf7 = guest_view(7, 0, cpu::cpuid(7, 0), false);
        Ok(Mmu {
            pool,
            shadow,
            memory: *memory,
            cr4_supported: regs::cr4_supported(leaf1.ecx, leaf1.edx, leaf7.ebx, leaf7.ecx),
            flush: Flush::All,
        })
    }

    /// Return the guest's paging state to the architectural reset values.
    pub fn reset(&mut self, cr0: u64) -> Result<(), String> {
        if !self.write_cr(0, cr0)? || !self.write_efer(0) {
            return Err(String::from("shadow paging rejected INIT reset state"));
        }
        if !self.write_cr(4, 0)? || !self.write_cr(3, 0)? {
            return Err(String::from("shadow paging rejected INIT reset registers"));
        }
        self.flush = Flush::All;
        Ok(())
    }

    /// The guest's paging registers, as it set them.
    pub fn guest(&self) -> Paging {
        self.shadow.guest()
    }

    pub fn hw_cr0(&self) -> u64 {
        self.shadow.hw_cr0()
    }

    pub fn hw_cr3(&self) -> u64 {
        self.shadow.root()
    }

    pub fn hw_cr4(&self) -> u64 {
        self.shadow.hw_cr4()
    }

    pub fn hw_efer(&self) -> u64 {
        self.shadow.hw_efer()
    }

    /// The TLB flush owed before the next entry, now done by the caller.
    pub fn take_flush(&mut self) -> Flush {
        core::mem::replace(&mut self.flush, Flush::None)
    }

    fn owe(&mut self, flush: Flush) {
        self.flush = self.flush.and(flush);
    }

    /// `wrmsr EFER`; `false` for a #GP.
    pub fn write_efer(&mut self, value: u64) -> bool {
        match self.shadow.write_efer(&mut self.pool, value) {
            Some(flush) => {
                self.owe(flush);
                true
            }
            None => false,
        }
    }

    /// `mov crN` (CR0, CR3 or CR4) with `value`: `false` for a #GP.
    pub fn write_cr(&mut self, cr: u8, value: u64) -> Result<bool, String> {
        let t = &mut self.pool;
        let flush = match cr {
            0 => self.shadow.write_cr0(t, value),
            3 => self.shadow.write_cr3(t, value),
            4 => self.shadow.write_cr4(t, value, self.cr4_supported),
            _ => return Err(alloc::format!("mov to cr{cr} with shadow paging")),
        };
        Ok(match flush {
            Some(flush) => {
                self.owe(flush);
                true
            }
            None => false,
        })
    }

    /// `invlpg` of linear address `va`.
    pub fn invlpg(&mut self, va: u64) {
        let flush = self.shadow.invlpg(&mut self.pool, va);
        self.owe(flush);
    }

    /// The instruction at the guest's instruction pointer.
    pub fn fetch(&self, code: (u64, Mode)) -> Result<insn::Insn, String> {
        let (linear, mode) = code;
        let mut bytes = [0u8; 15];
        let fetched = walk::read_virtual(&self.memory, &self.guest(), linear, &mut bytes);
        insn::decode(bytes.get(..fetched).unwrap_or(&[]), mode)
            .map_err(|e| alloc::format!("intercepted instruction at {linear:#x}: {e}"))
    }

    /// Emulate the control-register access or `invlpg` at the guest's
    /// instruction pointer.
    pub fn emulate(&mut self, cpu: &mut CpuView) -> Result<Emulated, String> {
        let insn = self.fetch(cpu.code)?;
        self.execute(&insn, cpu)
    }

    /// Emulate `insn`, a control-register access or `invlpg` the guest
    /// is at.
    pub fn execute(&mut self, insn: &insn::Insn, cpu: &mut CpuView) -> Result<Emulated, String> {
        let (linear, mode) = cpu.code;
        let mask = if insn.size == 8 {
            u64::MAX
        } else {
            0xffff_ffff
        };
        if let Op::MovToCr { cr, gpr } = insn.op {
            return Ok(if self.write_cr(cr, cpu.get(gpr) & mask)? {
                Emulated::Next(u64::from(insn.len))
            } else {
                Emulated::GeneralProtection
            });
        }
        let guest = self.guest();
        let t = &mut self.pool;
        let done = match insn.op {
            Op::MovFromCr { cr, gpr } => {
                let value = match cr {
                    0 => guest.cr0,
                    3 => guest.cr3,
                    4 => guest.cr4,
                    _ => return Err(alloc::format!("mov from cr{cr} at {linear:#x}")),
                };
                cpu.set(gpr, value & mask);
                Some(Flush::None)
            }
            Op::Clts => self.shadow.write_cr0(t, regs::clts(guest.cr0)),
            Op::Lmsw { gpr } => self
                .shadow
                .write_cr0(t, regs::lmsw(guest.cr0, cpu.get(gpr) as u16)),
            Op::Smsw { gpr } => {
                let value = match insn.size {
                    2 => (cpu.get(gpr) & !0xffff) | (guest.cr0 & 0xffff),
                    4 => guest.cr0 & 0xffff_ffff,
                    _ => guest.cr0,
                };
                cpu.set(gpr, value);
                Some(Flush::None)
            }
            Op::Invlpg(operand) => {
                let get = |n| cpu.get(n);
                let next = linear.wrapping_add(u64::from(insn.len));
                let va = operand.linear(mode, &get, next, cpu.seg_base);
                Some(self.shadow.invlpg(t, va))
            }
            other => {
                return Err(alloc::format!(
                    "{other:?} at {linear:#x} is not a paging instruction"
                ))
            }
        };
        Ok(match done {
            Some(flush) => {
                self.owe(flush);
                Emulated::Next(u64::from(insn.len))
            }
            None => Emulated::GeneralProtection,
        })
    }

    /// A page fault at linear `va` with the CPU's error code;
    /// `smap_override` is CPL < 3 with RFLAGS.AC set.
    pub fn page_fault(
        &mut self,
        va: u64,
        error: u32,
        smap_override: bool,
    ) -> Result<PageFault, String> {
        if error & PF_RESERVED != 0 {
            return Err(alloc::format!(
                "reserved bit in the shadow tables at {va:#x} (error {error:#x})"
            ));
        }
        let mut memory = self.memory;
        match self
            .shadow
            .page_fault(&mut self.pool, &mut memory, va, error, smap_override)
        {
            Fault::Fixed(flush) => {
                self.owe(flush);
                Ok(PageFault::Retry)
            }
            Fault::Inject { error } => Ok(PageFault::Reflect { error }),
            Fault::Mmio { gpa } => Ok(PageFault::Mmio { gpa }),
            Fault::TableOutsideRam { gpa } => Err(alloc::format!(
                "the guest's page table at {gpa:#x} is not RAM (walking {va:#x})"
            )),
            Fault::OutOfTables => Err(String::from("no pages left for shadow tables")),
        }
    }

    /// For the log.
    pub fn describe(&self) -> String {
        let g = self.guest();
        let s = self.shadow.stats();
        alloc::format!(
            "shadow paging: guest cr0={:#x} cr3={:#x} cr4={:#x} efer={:#x}; \
             {} fills, {} faults reflected, {} device accesses, {} invlpg, \
             {} resets, {} sweeps, {} PCID switches ({} kept tables), \
             {} pool exhaustions, {} of {} tables (peak {})",
            g.cr0,
            g.cr3,
            g.cr4,
            g.efer,
            s.fills,
            s.injected,
            s.mmio,
            s.invlpgs,
            s.resets,
            s.sweeps,
            s.switches,
            s.hits,
            s.exhausted,
            s.tables,
            self.pool.free.len() as u64 + s.tables,
            s.peak_tables
        )
    }
}
