// SPDX-License-Identifier: BSD-3-Clause
//! A virtual machine: guest memory, a second-level address map (EPT or
//! NPT) over it, one virtual CPU on the vendor's extensions, and the
//! loop that runs the guest and services its exits.
//!
//! The exits a guest from the reset state produces are few and the same
//! on both vendors: `cpuid` (answered from [`jos_hv::cpuid`]), `in`/`out`
//! (the console ports go to the kernel's console, everything else is an
//! empty bus), `rdmsr`/`wrmsr` (read as zero, writes dropped), `hlt`
//! (the guest is done) and the interrupts the host takes between two
//! runs. Anything else stops the guest with its state printed.

pub mod guest;
pub mod svm;
pub mod vmx;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::cpuid::{guest_view, Regs};
use jos_hv::decode::IoAccess;
use jos_hv::guest_io::{self, GuestConsole};
use jos_hv::layout::{self, PAGE};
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

/// One virtual CPU on either vendor's extensions.
pub trait Vcpu {
    fn name(&self) -> &'static str;
    fn regs(&mut self) -> &mut GuestRegs;
    /// Enter the guest; come back at its next exit.
    fn run(&mut self) -> Result<Exit, String>;
    /// Move the guest past the instruction that caused the last exit.
    fn skip_instruction(&mut self) -> Result<(), String>;
    /// The guest's state, for the log.
    fn describe(&self) -> Vec<String>;
}

/// The guest's physical memory: one host-contiguous block.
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
                let regs = vcpu.regs();
                let leaf = regs.rax as u32;
                let sub = regs.rcx as u32;
                let g: Regs = guest_view(leaf, sub, cpu::cpuid(leaf, sub));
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
            ExitKind::Msr { write } => {
                let regs = vcpu.regs();
                if !write {
                    regs.rax = 0;
                    regs.rdx = 0;
                }
                vcpu.skip_instruction()
            }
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
    outcome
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
