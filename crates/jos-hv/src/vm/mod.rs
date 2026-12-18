// SPDX-License-Identifier: BSD-3-Clause
//! A virtual machine: guest memory, a second-level address map (EPT or
//! NPT) over it, one virtual CPU on the vendor's extensions, and the
//! loop that runs the guest and services its exits.
//!
//! The exits a guest from the reset state produces are few and the same
//! on both vendors: `cpuid` (answered from [`jos_hv::cpuid`]), `in`/`out`
//! (the console ports go to the kernel's console, everything else is an
//! empty bus), `rdmsr`/`wrmsr` (the vendor state first, then
//! [`jos_hv::msr::VirtualMsrs`]), `hlt` (the guest is done) and the
//! interrupts the host takes between two runs. Mode switches (CR0,
//! EFER, XCR0) are the backends' business. Anything else stops the
//! guest with its state printed.

pub mod guest;
pub mod svm;
pub mod vmx;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::cpuid::{guest_view, Regs};
use jos_hv::decode::IoAccess;
use jos_hv::guest_io::{self, GuestConsole};
use jos_hv::layout::{self, PAGE};
use jos_hv::msr::VirtualMsrs;
use jos_hv::stats::ExitStats;

use crate::cpu;
use crate::mem::{self, PhysMemory};
use crate::println;

/// The guest's general-purpose registers, as the entry stubs load and
/// store them: the field order is the stubs' offsets.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct GuestRegs {
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

/// Why the guest came back to us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitKind {
    Cpuid,
    Hlt,
    Io(IoAccess),
    Msr {
        write: bool,
    },
    /// A host interrupt or NMI arrived; nothing to do for the guest.
    Interrupt,
    TripleFault,
    /// The backend dealt with it (a control-register access, say).
    Internal,
    /// Something this kernel does not emulate yet.
    Unhandled(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    /// The vendor's exit code.
    pub code: u64,
    pub name: &'static str,
    pub kind: ExitKind,
}

/// What a backend did with an MSR access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsrAccess {
    /// A read of vendor state, with its value.
    Read(u64),
    /// A write to vendor state, done.
    Written,
    /// Not vendor state: [`VirtualMsrs`] answers.
    NotMine,
    /// The access faults (#GP) as it would on hardware.
    Fault,
}

/// The general-protection exception.
pub const GP: u8 = 13;

/// One virtual CPU on either vendor's extensions.
pub trait Vcpu {
    fn name(&self) -> &'static str;
    fn regs(&mut self) -> &mut GuestRegs;
    /// Enter the guest; come back at its next exit.
    fn run(&mut self) -> Result<Exit, String>;
    /// Move the guest past the instruction that caused the last exit.
    fn skip_instruction(&mut self) -> Result<(), String>;
    /// `rdmsr` (`write` is `None`) or `wrmsr` of an MSR whose state the
    /// vendor keeps (EFER, PAT).
    fn msr(&mut self, msr: u32, write: Option<u64>) -> Result<MsrAccess, String>;
    /// Deliver exception `vector` at the next entry, instead of letting
    /// the instruction that exited complete.
    fn inject_exception(&mut self, vector: u8, error: Option<u32>) -> Result<(), String>;
    /// Has the guest set CR4.OSXSAVE? (CPUID reports it.)
    fn osxsave(&self) -> bool;
    /// The guest's state, for the log.
    fn describe(&self) -> Vec<String>;
}

/// Fill `pages` pages at `phys` with ones (an all-intercepting bitmap).
pub fn fill_ones(phys: u64, pages: u64) {
    let len = usize::try_from(pages * PAGE).unwrap_or(0);
    // SAFETY: callers pass pages they just allocated for the bitmap; they
    // are identity-mapped.
    unsafe { core::ptr::write_bytes(phys as *mut u8, 0xff, len) };
}

/// Clear bit `bit` of byte `byte` of the bitmap at `phys`.
pub fn clear_bit(phys: u64, byte: usize, bit: u8) {
    let at = (phys as *mut u8).wrapping_add(byte);
    // SAFETY: callers pass a byte offset inside the bitmap they own.
    unsafe { at.write_volatile(at.read_volatile() & !(1 << bit)) };
}

/// The guest's physical memory: one host-contiguous block.
#[derive(Debug, Clone, Copy)]
pub struct GuestMemory {
    pub host_base: u64,
    pub size: u64,
}

impl GuestMemory {
    pub fn new(pm: &mut PhysMemory, size: u64) -> Result<Self, String> {
        let host_base = pm
            .alloc_zeroed(size / PAGE, layout::PAGE_2M)
            .map_err(|e| alloc::format!("guest memory: {e}"))?;
        Ok(GuestMemory { host_base, size })
    }

    /// Copy an image into guest memory at `gpa`.
    pub fn load(&self, gpa: u64, image: &[u8]) -> Result<(), String> {
        let end = gpa
            .checked_add(image.len() as u64)
            .filter(|end| *end <= self.size)
            .ok_or_else(|| {
                alloc::format!("image of {} bytes does not fit at {gpa:#x}", image.len())
            })?;
        let _ = end;
        // SAFETY: the block is ours, identity-mapped, and `gpa + len` is
        // within it.
        unsafe {
            core::ptr::copy_nonoverlapping(
                image.as_ptr(),
                (self.host_base + gpa) as *mut u8,
                image.len(),
            )
        };
        Ok(())
    }

    /// The 8 bytes at `gpa`, if they are inside guest memory.
    pub fn read_u64(&self, gpa: u64) -> Option<u64> {
        gpa.checked_add(8).filter(|end| *end <= self.size)?;
        // SAFETY: inside the block, which is ours and identity-mapped;
        // the guest may change it concurrently only on another CPU, and
        // it has one.
        Some(unsafe { core::ptr::read_unaligned((self.host_base + gpa) as *const u64) })
    }
}

/// Build four-level nested tables mapping guest-physical `[0, size)` to
/// the host block, 4 KiB leaves, with the vendor's entry format.
pub fn map_guest_memory(
    pm: &mut PhysMemory,
    gm: &GuestMemory,
    table_entry: fn(u64) -> u64,
    leaf: fn(u64) -> u64,
) -> Result<u64, String> {
    let pml4 = pm.alloc_page()?;
    let mut gpa = 0;
    while gpa < gm.size {
        // SAFETY: every table here was just allocated and zeroed.
        unsafe {
            let pdpt = descend(pm, pml4, layout::pml4_index(gpa), table_entry)?;
            let pd = descend(pm, pdpt, layout::pdpt_index(gpa), table_entry)?;
            let pt = descend(pm, pd, layout::pd_index(gpa), table_entry)?;
            *mem::slot(pt, layout::pt_index(gpa)) = leaf(gm.host_base + gpa);
        }
        gpa += PAGE;
    }
    Ok(pml4)
}

/// The table `entry` of `table_phys` points at, allocated if missing.
///
/// # Safety
/// `table_phys` must be a page table the caller owns.
unsafe fn descend(
    pm: &mut PhysMemory,
    table_phys: u64,
    index: usize,
    table_entry: fn(u64) -> u64,
) -> Result<u64, String> {
    let slot = mem::slot(table_phys, index);
    if *slot == 0 {
        *slot = table_entry(pm.alloc_page()?);
    }
    Ok(layout::entry_addr(*slot))
}

/// How the guest ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `hlt`: the guest finished its work.
    Halted,
    TripleFault,
    /// An exit this kernel cannot service (the reason is in the log).
    Stopped(String),
}

/// A guest that exits this often is looping on something we cannot see.
const MAX_EXITS: u64 = 5_000_000;

/// Run the guest to its end, printing its console output as it comes.
pub fn run_guest(vcpu: &mut dyn Vcpu, stats: &mut ExitStats) -> Outcome {
    let mut console = GuestConsole::new();
    let mut msrs = VirtualMsrs::new();
    let outcome = loop {
        let exit = match vcpu.run() {
            Ok(exit) => exit,
            Err(e) => break Outcome::Stopped(e),
        };
        stats.record(exit.code, exit.name);

        if stats.total() > MAX_EXITS {
            break Outcome::Stopped(alloc::format!("more than {MAX_EXITS} exits"));
        }
        let step = match exit.kind {
            ExitKind::Cpuid => {
                let osxsave = vcpu.osxsave();
                let regs = vcpu.regs();
                let leaf = regs.rax as u32;
                let sub = regs.rcx as u32;
                let g: Regs = guest_view(leaf, sub, cpu::cpuid(leaf, sub), osxsave);
                regs.rax = u64::from(g.eax);
                regs.rbx = u64::from(g.ebx);
                regs.rcx = u64::from(g.ecx);
                regs.rdx = u64::from(g.edx);
                vcpu.skip_instruction()
            }
            ExitKind::Hlt => break Outcome::Halted,
            ExitKind::Io(io) => match handle_io(vcpu.regs(), io, &mut console) {
                Ok(()) => vcpu.skip_instruction(),
                Err(e) => Err(e),
            },
            ExitKind::Msr { write } => handle_msr(vcpu, write, &mut msrs),
            ExitKind::Interrupt => {
                // Let the host take it: the IDT acknowledges and counts it.
                // SAFETY: the kernel's IDT handles every vector.
                // The handler preserves the general registers; anything
                // else a sysv64 callee may touch is declared clobbered.
                unsafe { core::arch::asm!("sti", "nop", "cli", clobber_abi("sysv64")) };
                Ok(())
            }
            ExitKind::TripleFault => break Outcome::TripleFault,
            ExitKind::Internal => Ok(()),
            ExitKind::Unhandled(why) => Err(why),
        };
        if let Err(e) = step {
            break Outcome::Stopped(e);
        }
    };
    if let Some(line) = console.flush() {
        println!("guest> {line}");
    }
    if !msrs.unknown().is_empty() {
        let list: Vec<String> = msrs
            .unknown()
            .iter()
            .map(|m| alloc::format!("{m:#x}"))
            .collect();
        println!("MSRs the guest found empty: {}", list.join(" "));
    }
    outcome
}

/// `rdmsr`/`wrmsr`: the MSR number is in ecx, the value in edx:eax.
fn handle_msr(vcpu: &mut dyn Vcpu, write: bool, msrs: &mut VirtualMsrs) -> Result<(), String> {
    let regs = vcpu.regs();
    let msr = regs.rcx as u32;
    let value = (regs.rdx << 32) | (regs.rax & 0xffff_ffff);
    let read = match vcpu.msr(msr, write.then_some(value))? {
        MsrAccess::Read(v) => Some(v),
        MsrAccess::Written => None,
        MsrAccess::Fault => return vcpu.inject_exception(GP, Some(0)),
        MsrAccess::NotMine if write => {
            msrs.write(msr, value);
            None
        }
        MsrAccess::NotMine => Some(msrs.read(msr, cpu::rdtsc())),
    };
    if let Some(v) = read {
        let regs = vcpu.regs();
        regs.rax = v & 0xffff_ffff;
        regs.rdx = v >> 32;
    }
    vcpu.skip_instruction()
}

fn handle_io(regs: &mut GuestRegs, io: IoAccess, console: &mut GuestConsole) -> Result<(), String> {
    if io.string {
        return Err(alloc::format!(
            "string I/O on port {:#x} is not emulated",
            io.port
        ));
    }
    if io.input {
        let value = u64::from(guest_io::read_port(io.port)) & io.mask();
        regs.rax = (regs.rax & !io.mask()) | value;
    } else if guest_io::is_console_port(io.port) {
        if let Some(line) = console.push(regs.rax as u8) {
            println!("guest> {line}");
        }
    }
    Ok(())
}
