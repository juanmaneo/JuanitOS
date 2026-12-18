// SPDX-License-Identifier: BSD-3-Clause
//! AMD-V without nested paging: the guest runs on shadow tables
//! ([`crate::vm::shadow`]). The VMCB holds what the CPU runs with
//! (CR0 with PG and WP, the shadow root in CR3, CR4 with PAE, EFER with
//! LME only in long mode); the guest's own values live in the [`Mmu`]
//! and every read or write of CR0, CR3 and CR4 exits to be emulated
//! there, as do `invlpg`, page faults and EFER writes. A real-mode guest
//! runs in AMD's "paged real mode" (PG without PE, allowed under VMRUN)
//! on an identity map of its memory.
//!
//! The shadow tables use the guest's ASID: a change that invalidates
//! translations flushes them before the next VMRUN, one page with
//! `invlpga`, everything through the VMCB's TLB control.

use alloc::string::String;

use jos_hv::mmio::Mode;
use jos_hv::shadow::insn::{Op, Seg};
use jos_hv::shadow::regs;
use jos_hv::shadow::{reflect, Flush, Reflect, VECTOR_DF, VECTOR_GP, VECTOR_PF};

use super::vmcb::*;
use super::SvmVcpu;
use crate::mem::PhysMemory;
use crate::vm::shadow::{CpuView, Emulated, Mmu, PageFault};
use crate::vm::{ExitKind, GuestMemory, Vcpu};

// Control area.
const INTERCEPT_CR: u64 = 0x000;
const INTERCEPT_EXCEPTIONS: u64 = 0x008;
const TLB_CONTROL: u64 = 0x05c;
// State-save area.
const CR2: u64 = 0x640;

/// Reads (low half) and writes (high half) of CR0, CR3 and CR4.
const CR_READS: u32 = 1 | (1 << 3) | (1 << 4);
const CR_INTERCEPTS: u32 = CR_READS | (CR_READS << 16);
const INTERCEPT_INVLPG: u32 = 1 << 25;
const INTERCEPT_TASK_SWITCH: u32 = 1 << 29;

const TLB_FLUSH_ALL: u8 = 1;
/// This ASID's entries only (needs the FlushByAsid feature).
const TLB_FLUSH_GUEST: u8 = 3;
/// CPUID 8000_000A EDX: FlushByAsid.
const FLUSH_BY_ASID: u32 = 1 << 6;

const EXIT_CR0_READ: u64 = 0x00;
const EXIT_CR3_READ: u64 = 0x03;
const EXIT_CR4_READ: u64 = 0x04;
const EXIT_CR0_WRITE: u64 = 0x10;
const EXIT_CR3_WRITE: u64 = 0x13;
const EXIT_CR4_WRITE: u64 = 0x14;
const EXIT_GP: u64 = 0x40 + VECTOR_GP as u64;
const EXIT_PF: u64 = 0x40 + VECTOR_PF as u64;
const EXIT_INVLPG: u64 = 0x79;
const EXIT_TASK_SWITCH: u64 = 0x7d;

const RFLAGS_AC: u64 = 1 << 18;
const EVENT_TYPE_MASK: u64 = 7 << 8;

/// The exits only shadow paging asks for.
pub fn intercepted(code: u64) -> bool {
    matches!(
        code,
        EXIT_CR0_READ
            | EXIT_CR3_READ
            | EXIT_CR4_READ
            | EXIT_CR0_WRITE
            | EXIT_CR3_WRITE
            | EXIT_CR4_WRITE
            | EXIT_GP
            | EXIT_PF
            | EXIT_INVLPG
            | EXIT_TASK_SWITCH
    )
}

/// A virtual CPU's shadow paging state.
pub struct SvmShadow {
    mmu: Mmu,
    flush_by_asid: bool,
}

impl SvmShadow {
    pub fn new(pm: &mut PhysMemory, memory: &GuestMemory, cr0: u64) -> Result<Self, String> {
        Ok(SvmShadow {
            mmu: Mmu::new(pm, memory, cr0)?,
            flush_by_asid: crate::cpu::cpuid(0x8000_000a, 0).edx & FLUSH_BY_ASID != 0,
        })
    }

    pub fn mmu(&self) -> &Mmu {
        &self.mmu
    }
}

/// The VMCB offset of segment register `seg`.
fn segment(seg: Seg) -> u64 {
    match seg {
        Seg::Es => SEG_ES,
        Seg::Cs => SEG_CS,
        Seg::Ss => SEG_SS,
        Seg::Ds => SEG_DS,
        Seg::Fs => SEG_FS,
        Seg::Gs => SEG_GS,
    }
}

impl SvmVcpu {
    /// Turn the intercepts of shadow paging on, and the guest's paging
    /// registers into the CPU's.
    pub(super) fn enable_shadow(&mut self) {
        // SAFETY: the VMCB is ours; the offsets are documented 32-bit
        // fields.
        unsafe {
            write::<u32>(self.vmcb, INTERCEPT_CR, CR_INTERCEPTS);
            write::<u32>(
                self.vmcb,
                INTERCEPT_EXCEPTIONS,
                (1 << VECTOR_PF) | (1 << VECTOR_GP),
            );
            let misc1 = read::<u32>(self.vmcb, INTERCEPT_MISC1);
            write::<u32>(
                self.vmcb,
                INTERCEPT_MISC1,
                misc1 | INTERCEPT_INVLPG | INTERCEPT_TASK_SWITCH,
            );
        }
        self.sync_paging();
    }

    /// The VMCB's paging registers from the guest's.
    fn sync_paging(&mut self) {
        let Some(s) = &self.shadow else {
            return;
        };
        let (cr0, cr3, cr4, efer) = (
            s.mmu.hw_cr0(),
            s.mmu.hw_cr3(),
            s.mmu.hw_cr4(),
            s.mmu.hw_efer(),
        );
        self.set_field(CR0, cr0);
        self.set_field(CR3, cr3);
        self.set_field(CR4, cr4);
        self.set_field(EFER, efer | EFER_SVME);
    }

    /// Before VMRUN: flush what the shadow tables lost since the last
    /// one.
    pub(super) fn flush_shadow_tlb(&mut self) {
        let Some(s) = &mut self.shadow else {
            return;
        };
        let control = match s.mmu.take_flush() {
            Flush::None => 0,
            Flush::Page(va) => {
                // SAFETY: invlpga only drops TLB entries, of the guest's
                // ASID.
                unsafe {
                    core::arch::asm!("invlpga rax, ecx", in("rax") va, in("ecx") super::ASID,
                        options(nostack))
                };
                0
            }
            Flush::All if s.flush_by_asid => TLB_FLUSH_GUEST,
            Flush::All => TLB_FLUSH_ALL,
        };
        // SAFETY: the VMCB is ours and TLB_CONTROL a byte field.
        unsafe { write::<u8>(self.vmcb, TLB_CONTROL, control) };
    }

    /// `wrmsr EFER` in shadow mode: `None` if not in shadow mode.
    pub(super) fn shadow_efer_write(&mut self, value: u64) -> Option<bool> {
        let ok = self.shadow.as_mut()?.mmu.write_efer(value);
        self.sync_paging();
        Some(ok)
    }

    /// An exit of [`intercepted`]'s.
    pub(super) fn shadow_exit(&mut self, code: u64) -> ExitKind {
        let result = match code {
            EXIT_PF => self.page_fault(),
            EXIT_GP => self.general_protection(),
            EXIT_TASK_SWITCH => Err(String::from(
                "hardware task switch (not emulated with shadow paging)",
            )),
            _ => self.emulate(),
        };
        result.unwrap_or_else(ExitKind::Unhandled)
    }

    /// A control-register access or `invlpg`.
    fn emulate(&mut self) -> Result<ExitKind, String> {
        let code: (u64, Mode) = self.code_location();
        let vmcb = self.vmcb;
        // SAFETY: the VMCB is ours; segment bases are 64-bit fields.
        let seg_base = move |seg: Seg| unsafe { read::<u64>(vmcb, segment(seg) + SEG_BASE) };
        let mut rsp = self.field(RSP);
        let Some(s) = &mut self.shadow else {
            return Err(String::from("shadow paging exit without shadow paging"));
        };
        let done = s.mmu.emulate(&mut CpuView {
            regs: &mut self.regs,
            rsp: &mut rsp,
            code,
            seg_base: &seg_base,
        })?;
        self.set_field(RSP, rsp);
        self.sync_paging();
        match done {
            Emulated::Next(len) => self.advance(len)?,
            Emulated::GeneralProtection => return Ok(self.deliver(VECTOR_GP, 0, None)),
        }
        Ok(ExitKind::Internal)
    }

    /// Deliver exception `vector` with `error` (and `cr2`, for a page
    /// fault) in place of the event the guest's CPU was delivering, if
    /// any, which `run` queued again: on hardware it would have become a
    /// double fault, a shutdown, or been lost.
    fn deliver(&mut self, vector: u8, error: u32, cr2: Option<u64>) -> ExitKind {
        let interrupted = self.field(EXITINTINFO);
        let exception = (interrupted & EVENT_VALID != 0
            && interrupted & EVENT_TYPE_MASK == EVENT_TYPE_EXCEPTION)
            .then_some(interrupted as u8);
        let (vector, error) = match reflect(vector, exception) {
            Reflect::Deliver => (vector, error),
            Reflect::DoubleFault => (VECTOR_DF, 0),
            Reflect::Shutdown => return ExitKind::TripleFault,
        };
        if let Some(cr2) = cr2 {
            self.set_field(CR2, cr2);
        }
        // Real mode pushes no error code.
        let error = if self.field(CR0) & jos_hv::msr::CR0_PE != 0 {
            EVENT_ERROR_VALID | (u64::from(error) << 32)
        } else {
            0
        };
        self.set_field(
            EVENTINJ,
            u64::from(vector) | EVENT_TYPE_EXCEPTION | EVENT_VALID | error,
        );
        ExitKind::Internal
    }

    /// A #GP. The CPU runs with CR4.PCIDE clear, where CR3 bit 63 is
    /// reserved, and checks that before the CR3-write intercept: a guest
    /// with PCIDs loading CR3 without a flush lands here, and the load is
    /// emulated. Any other #GP is the guest's.
    fn general_protection(&mut self) -> Result<ExitKind, String> {
        let delivering = self.field(EXITINTINFO) & EVENT_VALID != 0;
        let code = self.code_location();
        let cr3_load = self.shadow.as_ref().is_some_and(|s| {
            s.mmu.guest().cr4 & regs::CR4_PCIDE != 0
                && matches!(
                    s.mmu.fetch(code).map(|i| i.op),
                    Ok(Op::MovToCr { cr: 3, .. })
                )
        });
        if cr3_load && !delivering {
            return self.emulate();
        }
        Ok(self.deliver(VECTOR_GP, self.exit_info1 as u32, None))
    }

    /// A page fault: fill the shadow tables, or hand it to the guest.
    fn page_fault(&mut self) -> Result<ExitKind, String> {
        let error = self.exit_info1 as u32;
        let va = self.exit_info2;
        // SAFETY: the VMCB is ours; CPL is a byte field.
        let cpl = unsafe { read::<u8>(self.vmcb, CPL) };
        let smap_override = cpl < 3 && self.field(RFLAGS) & RFLAGS_AC != 0;
        let interrupted = self.field(EXITINTINFO);
        let delivering = interrupted & EVENT_VALID != 0;
        let Some(s) = &mut self.shadow else {
            return Err(String::from("page fault exit without shadow paging"));
        };
        match s.mmu.page_fault(va, error, smap_override)? {
            PageFault::Retry => Ok(ExitKind::Internal),
            PageFault::Mmio { gpa } if !delivering => Ok(ExitKind::Mmio { gpa }),
            PageFault::Mmio { gpa } => Err(alloc::format!(
                "device memory at {gpa:#x} touched while delivering event {interrupted:#x}"
            )),
            PageFault::Reflect { error } => Ok(self.deliver(VECTOR_PF, error, Some(va))),
        }
    }
}
