// SPDX-License-Identifier: BSD-3-Clause
//! A virtual machine: guest memory, a second-level address map (EPT or
//! NPT) over it, one virtual CPU on the vendor's extensions, the PC
//! around it ([`jos_hv::platform`]), and the loop that runs the guest
//! and services its exits.
//!
//! The exits are few and the same on both vendors: `cpuid` (answered
//! from [`jos_hv::cpuid`]), `in`/`out` (the platform's devices),
//! `rdmsr`/`wrmsr` (the vendor state first, then the platform's local
//! APIC, then [`jos_hv::msr::VirtualMsrs`]), `hlt`, accesses to physical addresses
//! that are not RAM (the instruction is fetched through the guest's page
//! tables, decoded by [`jos_hv::mmio`] and emulated against the
//! platform), and the host interrupts that end a run. Mode switches (CR0,
//! EFER, XCR0) are the backends' business. Anything else stops the guest
//! with its state printed.
//!
//! Time is the host's TSC. Before every entry the platform catches up
//! with it, the interrupt its controllers raise is injected (or, if the guest
//! cannot take it yet, an exit is asked for when it can), and the host
//! timer is armed for the platform's next event, or the end of the
//! guest's time slice if that comes first, so the guest comes back in
//! time for either. A `hlt` with interrupts enabled gives the processor
//! up until the next event ([`Stop::Blocked`]). The virtio devices do
//! their queues' work in guest memory before every entry and while the
//! guest waits.

pub mod fpu;
pub mod guest;
pub mod host;
pub mod shadow;
pub mod svm;
pub mod vmx;

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use jos_hv::cpuid::{guest_view_smp, Regs};
use jos_hv::decode::IoAccess;
use jos_hv::interrupts::Notification;
use jos_hv::layout::{self, PAGE, PAGE_2M};
use jos_hv::mmio::{self, Access};
use jos_hv::msr::{Answer, VirtualMsrs};
use jos_hv::platform::{Effect, Platform};
use jos_hv::seg::StartState;
use jos_hv::stats::ExitStats;
use jos_hv::virtio::GuestRam;
use jos_hv::walk::{self, GuestPhys, Paging};
use jos_hv::Vendor;

use crate::arch::timer::Timer;
use crate::cpu;
use crate::mem::{self, PhysMemory};
use crate::println;
use crate::sync::SpinLock;
use crate::vm::host::HostCpu;

/// Can this processor run guests? What was found, for the log. Run on
/// every processor: the firmware sets each one up on its own.
pub fn probe(vendor: Vendor) -> Result<Vec<String>, String> {
    match vendor {
        Vendor::Intel => vmx::probe(),
        Vendor::Amd => svm::probe(),
        Vendor::Other => Err(String::from("neither Intel nor AMD")),
    }
}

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

impl GuestRegs {
    /// Register `n` in the instruction encoding's numbering (0 = rax ...
    /// 15 = r15); `None` for 4, rsp, which the VMCB or VMCS holds.
    pub fn slot(&mut self, n: u8) -> Option<&mut u64> {
        Some(match n {
            0 => &mut self.rax,
            1 => &mut self.rcx,
            2 => &mut self.rdx,
            3 => &mut self.rbx,
            5 => &mut self.rbp,
            6 => &mut self.rsi,
            7 => &mut self.rdi,
            8 => &mut self.r8,
            9 => &mut self.r9,
            10 => &mut self.r10,
            11 => &mut self.r11,
            12 => &mut self.r12,
            13 => &mut self.r13,
            14 => &mut self.r14,
            15 => &mut self.r15,
            _ => return None,
        })
    }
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
    /// A data access to guest-physical `gpa`, which the second-level
    /// tables do not map: device memory to emulate.
    Mmio {
        gpa: u64,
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
    /// Make `host`, the current processor, the one that runs it: from
    /// here to [`Vcpu::unload`] it runs there and nowhere else.
    fn load(&mut self, host: &HostCpu) -> Result<(), String>;
    /// Let it go from the current processor, so another can load it.
    fn unload(&mut self) -> Result<(), String>;
    /// Enter the guest; come back at its next exit.
    fn run(&mut self) -> Result<Exit, String>;
    /// Move the guest past the instruction that caused the last exit.
    fn skip_instruction(&mut self) -> Result<(), String>;
    /// Move the guest's instruction pointer `len` bytes on (past an
    /// instruction emulated here, whose length the exit did not tell).
    fn advance(&mut self, len: u64) -> Result<(), String>;
    fn rsp(&self) -> u64;
    fn set_rsp(&mut self, value: u64) -> Result<(), String>;
    fn rflags(&self) -> u64;
    fn set_rflags(&mut self, value: u64) -> Result<(), String>;
    /// What translates the guest's linear addresses.
    fn paging(&self) -> Paging;
    /// The linear address of the instruction that exited, and the kind
    /// of code there.
    fn code_location(&self) -> (u64, mmio::Mode);
    /// `rdmsr` (`write` is `None`) or `wrmsr` of an MSR whose state the
    /// vendor keeps (EFER, PAT).
    fn msr(&mut self, msr: u32, write: Option<u64>) -> Result<MsrAccess, String>;
    /// Reset architectural state for INIT or SIPI. Called only while this
    /// vCPU is loaded on its owning host processor.
    fn reset(&mut self, start: &StartState) -> Result<(), String>;
    /// Deliver exception `vector` at the next entry, instead of letting
    /// the instruction that exited complete.
    fn inject_exception(&mut self, vector: u8, error: Option<u32>) -> Result<(), String>;
    /// Queue an NMI for the next guest entry.
    fn inject_nmi(&mut self) -> Result<(), String>;
    /// Is RFLAGS.IF set?
    fn interrupts_enabled(&self) -> bool;
    /// Can an external interrupt be delivered at the next entry: IF set,
    /// no interrupt shadow (after `sti` or `mov ss`), no event queued?
    fn ready_for_interrupt(&self) -> bool;
    /// Deliver external interrupt `vector` at the next entry.
    fn inject_interrupt(&mut self, vector: u8) -> Result<(), String>;
    /// Exit as soon as the guest can take an interrupt (or stop asking).
    fn set_interrupt_window_exit(&mut self, on: bool) -> Result<(), String>;
    /// Has the guest set CR4.OSXSAVE? (CPUID reports it.)
    fn osxsave(&self) -> bool;
    /// Is the guest on shadow page tables? (CPUID then reports PCIDs.)
    fn shadow_paging(&self) -> bool {
        false
    }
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
    /// `size` bytes, a whole number of 2 MiB pages, 2 MiB-aligned.
    pub fn new(pm: &mut PhysMemory, size: u64) -> Result<Self, String> {
        if size == 0 || !size.is_multiple_of(PAGE_2M) {
            return Err(alloc::format!(
                "guest memory of {size:#x} bytes is not a whole number of 2 MiB pages"
            ));
        }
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
        let mut b = [0u8; 8];
        self.read(gpa, &mut b).then(|| u64::from_le_bytes(b))
    }
}

impl GuestPhys for GuestMemory {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        let inside = gpa
            .checked_add(buf.len() as u64)
            .is_some_and(|end| end <= self.size);
        if inside {
            // SAFETY: inside the block, which is ours and identity-mapped;
            // only this CPU runs the guest, and it is here.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (self.host_base + gpa) as *const u8,
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            };
        }
        inside
    }
}

impl GuestRam for GuestMemory {
    fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
        let inside = gpa
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= self.size);
        if inside {
            // SAFETY: as in `read`.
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

/// The leaves of a second-level map, with the vendor's entry format.
#[derive(Debug, Clone, Copy)]
pub enum Leaf {
    /// 2 MiB pages, in the page directory.
    Huge(fn(u64) -> u64),
    /// 4 KiB pages, in page tables (for EPT without 2 MiB pages).
    Small(fn(u64) -> u64),
}

/// Build four-level nested tables mapping guest-physical `[0, size)` to
/// the host block, with the vendor's entry format.
pub fn map_guest_memory(
    pm: &mut PhysMemory,
    gm: &GuestMemory,
    table_entry: fn(u64) -> u64,
    leaf: Leaf,
) -> Result<u64, String> {
    let pml4 = pm.alloc_page()?;
    let mut gpa = 0;
    while gpa < gm.size {
        // SAFETY: every table here was just allocated and zeroed.
        unsafe {
            let pdpt = descend(pm, pml4, layout::pml4_index(gpa), table_entry)?;
            let pd = descend(pm, pdpt, layout::pdpt_index(gpa), table_entry)?;
            match leaf {
                Leaf::Huge(entry) => {
                    *mem::slot(pd, layout::pd_index(gpa)) = entry(gm.host_base + gpa);
                    gpa += PAGE_2M;
                }
                Leaf::Small(entry) => {
                    let pt = descend(pm, pd, layout::pd_index(gpa), table_entry)?;
                    *mem::slot(pt, layout::pt_index(gpa)) = entry(gm.host_base + gpa);
                    gpa += PAGE;
                }
            }
        }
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
    /// `hlt` with interrupts disabled: the guest finished its work.
    Halted,
    /// The guest reset its machine (keyboard controller or port 0xCF9).
    Reset,
    /// The guest turned its machine off (ACPI S5).
    PoweredOff,
    TripleFault,
    /// An exit this kernel cannot service (the reason is in the log).
    Stopped(String),
}

/// Why [`run_guest`] came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Its time was up; it can go on.
    Preempted,
    /// The shared interrupt controller routed CPU events that the caller
    /// must dispatch after dropping the Platform lock.
    Notifications(Vec<Notification>),
    /// `hlt` with interrupts enabled: nothing to do before TSC value
    /// `.0`, when a device of its raises an interrupt.
    Blocked(u64),
    Ended(Outcome),
}

/// Before an entry: bring the platform up to now, hand the guest the
/// interrupt it is owed (or ask to be told when it can take it), and
/// make sure the host timer brings us back for the next device event or
/// at TSC value `until`, whichever comes first.
fn prepare_entry(
    vcpu: &mut dyn Vcpu,
    platform: &mut Platform,
    timer: &mut Timer,
    until: u64,
    cpu: usize,
) -> Result<(), String> {
    platform.update(cpu::rdtsc());
    if platform.interrupt_pending_for(cpu) && vcpu.ready_for_interrupt() {
        if let Some(vector) = platform.acknowledge_for(cpu) {
            vcpu.inject_interrupt(vector)?;
        }
    }
    vcpu.set_interrupt_window_exit(platform.interrupt_pending_for(cpu))?;
    let deadline = platform.next_event_for(cpu).map_or(until, |t| t.min(until));
    timer.arm((deadline != u64::MAX).then_some(deadline));
    Ok(())
}

/// Let the devices work in guest memory, and print what they say.
fn service_devices(label: &str, platform: &mut Platform, ram: &mut GuestMemory) {
    platform.service(ram);
    while let Some(out) = platform.take_output() {
        match out {
            Ok(line) => println!("{label}> {line}"),
            Err(note) => println!("{label}: {note}"),
        }
    }
}

/// `hlt` with interrupts enabled: the guest waits for its next
/// interrupt: let the devices work, then `None` if one is already
/// there, else when it comes.
fn wait_for_interrupt(
    label: &str,
    platform: &mut Platform,
    ram: &mut GuestMemory,
    cpu: usize,
) -> Result<Option<u64>, String> {
    platform.update(cpu::rdtsc());
    service_devices(label, platform, ram);
    if platform.interrupt_pending_for(cpu) {
        return Ok(None);
    }
    match platform.next_event_for(cpu) {
        Some(deadline) => Ok(Some(deadline)),
        None => Err(String::from(
            "the guest waits for an interrupt no device will raise",
        )),
    }
}

/// General-purpose register `n` (0 = rax ... 15 = r15) of the guest.
fn read_gpr(vcpu: &mut dyn Vcpu, n: u8) -> u64 {
    match vcpu.regs().slot(n) {
        Some(v) => *v,
        None => vcpu.rsp(),
    }
}

fn write_gpr(vcpu: &mut dyn Vcpu, n: u8, value: u64) -> Result<(), String> {
    match vcpu.regs().slot(n) {
        Some(v) => {
            *v = value;
            Ok(())
        }
        None => vcpu.set_rsp(value),
    }
}

/// A load or store to device memory at `gpa`: fetch the instruction,
/// decode it, let the platform answer, move the guest past it.
fn handle_mmio(
    vcpu: &mut dyn Vcpu,
    cpu: usize,
    gpa: u64,
    memory: &GuestMemory,
    platform: &mut Platform,
) -> Result<(), String> {
    if gpa < memory.size {
        return Err(alloc::format!(
            "guest RAM at {gpa:#x} faulted in the second-level tables"
        ));
    }
    let (linear, mode) = vcpu.code_location();
    let mut bytes = [0u8; mmio::MAX_LEN];
    let fetched = walk::read_virtual(memory, &vcpu.paging(), linear, &mut bytes);
    let insn = mmio::decode(bytes.get(..fetched).unwrap_or(&[]), mode).map_err(|e| {
        alloc::format!("device memory at {gpa:#x}, accessed by the instruction at {linear:#x}: {e}")
    })?;
    match insn.access {
        Access::Read {
            dst,
            size,
            dst_size,
            sign,
        } => {
            let value = platform.mmio_read_for(cpu, gpa, size, cpu::rdtsc());
            let full = read_gpr(vcpu, dst.index);
            write_gpr(
                vcpu,
                dst.index,
                mmio::load(full, dst, value, size, dst_size, sign),
            )?;
        }
        Access::WriteReg { src, size } => {
            let value = mmio::reg_value(read_gpr(vcpu, src.index), src, size);
            platform.mmio_write_for(cpu, gpa, size, value, cpu::rdtsc());
        }
        Access::WriteImm { value, size } => {
            platform.mmio_write_for(cpu, gpa, size, value, cpu::rdtsc())
        }
        Access::Alu {
            op,
            size,
            other,
            to_memory,
        } => {
            let mem = platform.mmio_read_for(cpu, gpa, size, cpu::rdtsc());
            let reg_full = match other {
                mmio::Operand::Reg(r) => read_gpr(vcpu, r.index),
                mmio::Operand::Imm(_) => 0,
            };
            let effect = mmio::alu_effect(op, size, other, to_memory, mem, reg_full);
            if let Some(value) = effect.memory {
                platform.mmio_write_for(cpu, gpa, size, value, cpu::rdtsc());
            }
            if let Some((index, value)) = effect.register {
                write_gpr(vcpu, index, value)?;
            }
            let rflags = (vcpu.rflags() & !mmio::STATUS_FLAGS) | effect.flags;
            vcpu.set_rflags(rflags)?;
        }
    }
    vcpu.advance(u64::from(insn.len))
}

/// Guest RAM and devices shared by the guest's vCPUs. The lock protects
/// only hypervisor-side service; it is never held across a guest entry.
pub struct GuestShared {
    pub label: String,
    pub memory: GuestMemory,
    pub(crate) platform: SpinLock<Platform>,
    pub(crate) active_vcpus: AtomicUsize,
    pub(crate) peak_vcpus: AtomicUsize,
}

impl GuestShared {
    pub(crate) fn enter_vcpu(&self) {
        let active = self.active_vcpus.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_vcpus.fetch_max(active, Ordering::AcqRel);
    }

    pub(crate) fn leave_vcpu(&self) {
        self.active_vcpus.fetch_sub(1, Ordering::AcqRel);
    }

    pub(crate) fn peak_concurrent_vcpus(&self) -> usize {
        self.peak_vcpus.load(Ordering::Acquire)
    }
}

/// The guest-visible processor topology for one vCPU.
pub struct GuestTopology {
    pub index: usize,
    pub cpus: usize,
}

/// The processor's time a guest gets: its timer, and the TSC value it
/// is to be back by (`u64::MAX`: no limit).
pub struct Slice<'a> {
    pub timer: &'a mut Timer,
    pub until: u64,
}

/// Run the loaded guest for its `slice`, until it waits for an
/// interrupt or until its end, printing its console output as it comes,
/// each line after `label`. At its end, [`finish_guest`].
pub fn run_guest(
    label: &str,
    vcpu: &mut dyn Vcpu,
    stats: &mut ExitStats,
    shared: &GuestShared,
    msrs: &mut VirtualMsrs,
    topology: GuestTopology,
    slice: Slice,
) -> Stop {
    let Slice { timer, until } = slice;
    let outcome = loop {
        let notifications = {
            let mut platform = shared.platform.lock();
            let mut ram = shared.memory;
            service_devices(label, &mut platform, &mut ram);
            if let Err(e) = prepare_entry(vcpu, &mut platform, timer, until, topology.index) {
                break Outcome::Stopped(e);
            }
            platform.take_notifications()
        };
        if !notifications.is_empty() {
            return Stop::Notifications(notifications);
        }
        shared.enter_vcpu();
        let result = vcpu.run();
        shared.leave_vcpu();
        let exit = match result {
            Ok(exit) => exit,
            Err(e) => break Outcome::Stopped(e),
        };
        stats.record(exit.code, exit.name);

        let mut blocked = None;
        let step = match exit.kind {
            ExitKind::Cpuid => {
                let osxsave = vcpu.osxsave();
                let shadow = vcpu.shadow_paging();
                let regs = vcpu.regs();
                let leaf = regs.rax as u32;
                let sub = regs.rcx as u32;
                let g: Regs = guest_view_smp(
                    leaf,
                    sub,
                    cpu::cpuid(leaf, sub),
                    osxsave,
                    topology.index as u32,
                    topology.cpus,
                );
                let g = jos_hv::shadow::cpuid(leaf, g, shadow);
                regs.rax = u64::from(g.eax);
                regs.rbx = u64::from(g.ebx);
                regs.rcx = u64::from(g.ecx);
                regs.rdx = u64::from(g.edx);
                vcpu.skip_instruction()
            }
            ExitKind::Hlt if !vcpu.interrupts_enabled() => break Outcome::Halted,
            ExitKind::Hlt => {
                let mut platform = shared.platform.lock();
                let mut ram = shared.memory;
                match vcpu
                    .skip_instruction()
                    .and_then(|()| wait_for_interrupt(label, &mut platform, &mut ram, topology.index))
                {
                    Ok(Some(deadline)) => {
                        blocked = Some(deadline);
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            ExitKind::Io(io) => {
                let mut platform = shared.platform.lock();
                match handle_io(vcpu.regs(), io, &mut platform) {
                    Ok(Effect::Reset) => break Outcome::Reset,
                    Ok(Effect::PowerOff) => break Outcome::PoweredOff,
                    Ok(Effect::Line(line)) => {
                        println!("{label}> {line}");
                        vcpu.skip_instruction()
                    }
                    Ok(Effect::None) => vcpu.skip_instruction(),
                    Err(e) => Err(e),
                }
            }
            ExitKind::Msr { write } => {
                let mut platform = shared.platform.lock();
                handle_msr(vcpu, write, msrs, topology.index, &mut platform)
            }
            ExitKind::Mmio { gpa } => {
                let mut platform = shared.platform.lock();
                handle_mmio(vcpu, topology.index, gpa, &shared.memory, &mut platform)
            }
            ExitKind::Interrupt => {
                // Let the host take it: the IDT acknowledges and counts it.
                // SAFETY: the kernel's IDT handles every vector.
                // The handler preserves the general registers; anything
                // else a sysv64 callee may touch is declared clobbered.
                unsafe { core::arch::asm!("sti", "nop", "cli", clobber_abi("sysv64")) };
                return Stop::Preempted;
            }
            ExitKind::TripleFault => break Outcome::TripleFault,
            ExitKind::Internal => Ok(()),
            ExitKind::Unhandled(why) => Err(why),
        };
        if let Err(e) = step {
            break Outcome::Stopped(e);
        }
        let notifications = shared.platform.lock().take_notifications();
        if !notifications.is_empty() {
            return Stop::Notifications(notifications);
        }
        if let Some(deadline) = blocked {
            return Stop::Blocked(deadline);
        }
        if cpu::rdtsc() >= until {
            return Stop::Preempted;
        }
    };
    Stop::Ended(outcome)
}

/// After the guest's end: its last console line, the MSRs it looked
/// for in vain.
pub fn finish_guest(label: &str, platform: &mut Platform, msrs: &VirtualMsrs) {
    if let Some(line) = platform.flush_console() {
        println!("{label}> {line}");
    }
    if !msrs.unknown().is_empty() {
        let list: Vec<String> = msrs
            .unknown()
            .iter()
            .map(|m| alloc::format!("{m:#x}"))
            .collect();
        println!("{label}: MSRs the guest found empty: {}", list.join(" "));
    }
}

/// `rdmsr`/`wrmsr`: the MSR number is in ecx, the value in edx:eax.
fn handle_msr(
    vcpu: &mut dyn Vcpu,
    write: bool,
    msrs: &mut VirtualMsrs,
    cpu: usize,
    platform: &mut Platform,
) -> Result<(), String> {
    let regs = vcpu.regs();
    let msr = regs.rcx as u32;
    let value = (regs.rdx << 32) | (regs.rax & 0xffff_ffff);
    let write = write.then_some(value);

    let answer = match vcpu.msr(msr, write)? {
        MsrAccess::Read(v) => Answer::Read(v),
        MsrAccess::Written => Answer::Written,
        MsrAccess::Fault => Answer::Fault,
        MsrAccess::NotMine => platform.msr_for(cpu, msr, write, cpu::rdtsc()),
    };
    let read = match answer {
        Answer::Read(v) => Some(v),
        Answer::Written => None,
        Answer::Fault => return vcpu.inject_exception(GP, Some(0)),
        Answer::NotMine => match write {
            Some(value) => {
                msrs.write(msr, value);
                None
            }
            None => Some(msrs.read(msr, cpu::rdtsc())),
        },
    };
    if let Some(v) = read {
        let regs = vcpu.regs();
        regs.rax = v & 0xffff_ffff;
        regs.rdx = v >> 32;
    }
    vcpu.skip_instruction()
}

fn handle_io(
    regs: &mut GuestRegs,
    io: IoAccess,
    platform: &mut Platform,
) -> Result<Effect, String> {
    if io.string {
        return Err(alloc::format!(
            "string I/O on port {:#x} is not emulated",
            io.port
        ));
    }
    let tsc = cpu::rdtsc();
    if io.input {
        let value = u64::from(platform.read(io.port, io.size, tsc)) & io.mask();
        regs.rax = (regs.rax & !io.mask()) | value;
        Ok(Effect::None)
    } else {
        Ok(platform.write(io.port, io.size, (regs.rax & io.mask()) as u32, tsc))
    }
}
