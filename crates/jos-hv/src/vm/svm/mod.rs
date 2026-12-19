// SPDX-License-Identifier: BSD-3-Clause
//! AMD-V: SVM enabled in EFER, a host save area per processor, a VMCB
//! per virtual CPU, nested page tables over the guest's memory in 2 MiB
//! pages, and the guest started in whatever state [`StartState`] says
//! (SVM has always run real-mode guests natively).
//!
//! Each VM has an ASID of its own while there are enough, so switching
//! VMs keeps their TLB entries apart without flushing; a VM's entries
//! are flushed when it moves to another processor (whose TLB may hold
//! stale ones of its) or when VMs share an ASID.
//!
//! Interrupts reach the guest through EVENTINJ. When the guest cannot
//! take one yet, a virtual interrupt request (V_IRQ) with its intercept
//! makes the CPU exit the moment it can; an event whose delivery an exit
//! interrupted (EXITINTINFO) is injected again.
//!
//! Every I/O port is intercepted through an all-ones permission map, so
//! the guest's view of devices is entirely what [`crate::vm`] emulates.
//! So is every MSR but the syscall and segment-base ones, which
//! VMLOAD/VMSAVE switch ([`jos_hv::msr::PASS_THROUGH`]). The guest's
//! control registers are its own: SVM switches paging modes natively.

mod entry;
mod shadow;
mod vmcb;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::decode::{self, IoAccess};
use jos_hv::layout::{self, PAGE};
use jos_hv::mmio::Mode;
use jos_hv::msr;
use jos_hv::seg::{Segment, StartState};
use jos_hv::walk::Paging;

use self::shadow::SvmShadow;
use self::vmcb::*;
use crate::cpu;
use crate::mem::PhysMemory;
use crate::vm::host::HostCpu;
use crate::vm::{self, Exit, ExitKind, GuestMemory, GuestRegs, Leaf, MsrAccess, Vcpu};

/// RFLAGS.IF.
const RFLAGS_IF: u64 = 1 << 9;
/// Nested page fault EXITINFO1: an instruction fetch; a fault while the
/// CPU walked the guest's own page tables.
const NPF_FETCH: u64 = 1 << 4;
const NPF_IN_WALK: u64 = 1 << 33;
/// CS attributes in the VMCB's packed form: long-mode code, 32-bit
/// default size.
const ATTRIB_L: u16 = 1 << 9;
const ATTRIB_DB: u16 = 1 << 10;

/// CPUID 8000_000A EDX: nested paging.
fn has_npt() -> bool {
    cpu::cpuid(0x8000_000a, 0).edx & 1 != 0
}

/// Is AMD-V there and usable? Returns what was found, for the log.
pub fn probe() -> Result<Vec<String>, String> {
    if cpu::cpuid(0x8000_0000, 0).eax < 0x8000_000a {
        return Err(String::from("CPUID: no SVM feature leaf"));
    }
    if cpu::cpuid(0x8000_0001, 0).ecx & (1 << 2) == 0 {
        return Err(String::from("CPUID: no SVM"));
    }
    // SAFETY: VM_CR exists on every SVM-capable CPU.
    if unsafe { cpu::rdmsr(MSR_VM_CR) } & VM_CR_SVMDIS != 0 {
        return Err(String::from(
            "SVM is disabled by the firmware (VM_CR.SVMDIS)",
        ));
    }
    let features = cpu::cpuid(0x8000_000a, 0);
    let npt = has_npt();
    Ok(alloc::vec![alloc::format!(
        "SVM revision {}, {} ASIDs, {}{}",
        features.eax & 0xff,
        features.ebx,
        if vm::shadow::wanted(npt) {
            vm::shadow::reason(npt)
        } else {
            "nested paging"
        },
        if features.edx & (1 << 3) != 0 {
            ", next-RIP save"
        } else {
            ""
        }
    )])
}

/// Turn SVM on on this processor: EFER.SVME, the host save area, and
/// the host's VMLOAD state saved for after every run.
pub fn enable(host: &HostCpu) {
    // SAFETY: probe() passed, so the MSRs exist; both pages are this
    // processor's own.
    unsafe {
        cpu::wrmsr(MSR_EFER, cpu::rdmsr(MSR_EFER) | EFER_SVME);
        cpu::wrmsr(MSR_VM_HSAVE_PA, host.area);
        core::arch::asm!("vmsave rax", in("rax") host.save, options(nostack));
    }
}

/// The ASID of VM number `vm`, and whether it shares it with other VMs
/// (when the processor has too few, every VM uses 1).
pub fn asid(vm: usize) -> (u32, bool) {
    let count = cpu::cpuid(0x8000_000a, 0).ebx;
    match u32::try_from(vm).ok().and_then(|v| v.checked_add(1)) {
        Some(asid) if asid < count => (asid, false),
        _ => (1, true),
    }
}

pub struct SvmVcpu {
    regs: GuestRegs,
    vmcb: u64,
    /// The host state of the processor it is loaded on.
    host_vmcb: u64,
    /// The processor it last ran on.
    cpu: Option<usize>,
    /// Its address-space ID (see [`asid`]).
    asid: u32,
    asid_shared: bool,
    /// TLB_CONTROL for a flush of its entries.
    flush: u8,
    /// Loaded on another processor than last time (or sharing its
    /// ASID): flush its entries before the next run.
    moved: bool,
    has_nrip: bool,
    exit_code: u64,
    exit_info1: u64,
    exit_info2: u64,
    nmi_pending: bool,
    /// Shadow paging, without nested paging.
    shadow: Option<SvmShadow>,
}

/// # Safety
/// `vmcb` is the VMCB page.
unsafe fn write_segment(vmcb: u64, at: u64, seg: &Segment) {
    write::<u16>(vmcb, at + SEG_SELECTOR, seg.selector);
    write::<u16>(vmcb, at + SEG_ATTRIB, seg.svm_attrib());
    write::<u32>(vmcb, at + SEG_LIMIT, seg.limit);
    write::<u64>(vmcb, at + SEG_BASE, seg.base);
}

impl SvmVcpu {
    /// Build the nested page tables and the VMCB, with the guest in
    /// `start` and the ASID [`asid`] gave.
    pub fn new(
        pm: &mut PhysMemory,
        gm: &GuestMemory,
        start: &StartState,
        (asid, asid_shared): (u32, bool),
    ) -> Result<Self, String> {
        let vmcb = pm.alloc_page()?;
        // I/O permission map: 64 Ki ports = 8 KiB of bits, plus a page the
        // CPU may read past the end. MSR permission map: 8 KiB.
        let iopm = pm.alloc_zeroed(3, PAGE)?;
        let msrpm = pm.alloc_zeroed(2, PAGE)?;
        vm::fill_ones(iopm, 3);
        vm::fill_ones(msrpm, 2);
        for m in msr::PASS_THROUGH {
            if let Some((byte, bit)) = msr::svm_msrpm_position(m) {
                vm::clear_bit(msrpm, byte, bit);
                vm::clear_bit(msrpm, byte, bit + 1);
            }
        }

        let shadow = if vm::shadow::wanted(has_npt()) {
            Some(SvmShadow::new(pm, gm, start.cr0)?)
        } else {
            None
        };
        // Every SVM CPU with nested paging walks 2 MiB nested pages.
        let npt_pml4 = match shadow {
            Some(_) => 0,
            None => vm::map_guest_memory(
                pm,
                gm,
                layout::npt_table_entry,
                Leaf::Huge(layout::npt_leaf_2m),
            )?,
        };
        let features = cpu::cpuid(0x8000_000a, 0).edx;
        let has_nrip = features & (1 << 3) != 0;
        let flush = if features & (1 << 6) != 0 {
            TLB_FLUSH_ASID
        } else {
            TLB_FLUSH_ALL
        };

        // SAFETY: `vmcb` is a zeroed page of ours; every offset is a
        // documented field.
        unsafe {
            write::<u32>(
                vmcb,
                INTERCEPT_MISC1,
                INTERCEPT_INTR
                    | INTERCEPT_NMI
                    | INTERCEPT_SMI
                    | INTERCEPT_INIT
                    | INTERCEPT_CPUID
                    | INTERCEPT_INVD
                    | INTERCEPT_HLT
                    | INTERCEPT_IOIO
                    | INTERCEPT_MSR
                    | INTERCEPT_SHUTDOWN,
            );
            write::<u32>(
                vmcb,
                INTERCEPT_MISC2,
                INTERCEPT_VMRUN
                    | INTERCEPT_VMMCALL
                    | INTERCEPT_VMLOAD
                    | INTERCEPT_VMSAVE
                    | INTERCEPT_STGI
                    | INTERCEPT_CLGI
                    | INTERCEPT_SKINIT,
            );
            write::<u64>(vmcb, IOPM_BASE_PA, iopm);
            write::<u64>(vmcb, MSRPM_BASE_PA, msrpm);
            write::<u32>(vmcb, GUEST_ASID, asid);
            write::<u64>(vmcb, NP_ENABLE, u64::from(shadow.is_none()));
            write::<u64>(vmcb, N_CR3, npt_pml4);
            write::<u64>(vmcb, V_INTR, V_INTR_MASKING);

            let s = &start.segments;
            write_segment(vmcb, SEG_ES, &s.es);
            write_segment(vmcb, SEG_CS, &s.cs);
            write_segment(vmcb, SEG_SS, &s.ss);
            write_segment(vmcb, SEG_DS, &s.ds);
            write_segment(vmcb, SEG_FS, &s.fs);
            write_segment(vmcb, SEG_GS, &s.gs);
            write_segment(vmcb, SEG_TR, &s.tr);
            write_segment(vmcb, SEG_LDTR, &s.ldtr);
            write::<u32>(vmcb, SEG_GDTR + SEG_LIMIT, start.gdtr.limit);
            write::<u64>(vmcb, SEG_GDTR + SEG_BASE, start.gdtr.base);
            write::<u32>(vmcb, SEG_IDTR + SEG_LIMIT, start.idtr.limit);
            write::<u64>(vmcb, SEG_IDTR + SEG_BASE, start.idtr.base);
            write::<u8>(vmcb, CPL, 0);
            // VMRUN insists on SVME in the guest's EFER; the guest never
            // sees it since EFER is intercepted.
            write::<u64>(vmcb, EFER, EFER_SVME);
            write::<u64>(vmcb, CR0, start.cr0);
            write::<u64>(vmcb, CR3, 0);
            write::<u64>(vmcb, CR4, 0);
            write::<u64>(vmcb, DR7, 0x400);
            write::<u64>(vmcb, DR6, 0xffff_0ff0);
            write::<u64>(vmcb, RFLAGS, 0x2);
            write::<u64>(vmcb, RIP, start.rip);
            write::<u64>(vmcb, RSP, start.rsp);
            write::<u64>(vmcb, RAX, 0);
            // The power-on PAT: WB, WT, UC-, UC, twice.
            write::<u64>(vmcb, G_PAT, 0x0007_0406_0007_0406);
        }

        let mut vcpu = SvmVcpu {
            regs: GuestRegs {
                rsi: start.rsi,
                ..GuestRegs::default()
            },
            vmcb,
            host_vmcb: 0,
            cpu: None,
            asid,
            asid_shared,
            flush,
            moved: false,
            has_nrip,
            exit_code: 0,
            exit_info1: 0,
            exit_info2: 0,
            nmi_pending: false,
            shadow,
        };
        if vcpu.shadow.is_some() {
            vcpu.enable_shadow();
        }
        Ok(vcpu)
    }

    fn reset(&mut self, start: &StartState) -> Result<(), String> {
        if let Some(shadow) = &mut self.shadow {
            shadow.reset(start.cr0)?;
        }
        let s = &start.segments;
        // SAFETY: this vCPU's VMCB is owned by it and the offsets are
        // documented architectural state-save fields.
        unsafe {
            write_segment(self.vmcb, SEG_ES, &s.es);
            write_segment(self.vmcb, SEG_CS, &s.cs);
            write_segment(self.vmcb, SEG_SS, &s.ss);
            write_segment(self.vmcb, SEG_DS, &s.ds);
            write_segment(self.vmcb, SEG_FS, &s.fs);
            write_segment(self.vmcb, SEG_GS, &s.gs);
            write_segment(self.vmcb, SEG_TR, &s.tr);
            write_segment(self.vmcb, SEG_LDTR, &s.ldtr);
            write::<u32>(self.vmcb, SEG_GDTR + SEG_LIMIT, start.gdtr.limit);
            write::<u64>(self.vmcb, SEG_GDTR + SEG_BASE, start.gdtr.base);
            write::<u32>(self.vmcb, SEG_IDTR + SEG_LIMIT, start.idtr.limit);
            write::<u64>(self.vmcb, SEG_IDTR + SEG_BASE, start.idtr.base);
            write::<u8>(self.vmcb, CPL, 0);
            write::<u64>(self.vmcb, EFER, EFER_SVME);
            write::<u64>(self.vmcb, CR0, start.cr0);
            write::<u64>(self.vmcb, CR3, 0);
            write::<u64>(self.vmcb, CR4, 0);
            write::<u64>(self.vmcb, DR7, 0x400);
            write::<u64>(self.vmcb, DR6, 0xffff_0ff0);
            write::<u64>(self.vmcb, RFLAGS, 0x2);
            write::<u64>(self.vmcb, RIP, start.rip);
            write::<u64>(self.vmcb, RSP, start.rsp);
            write::<u64>(self.vmcb, RAX, 0);
            write::<u64>(self.vmcb, EVENTINJ, 0);
            write::<u64>(self.vmcb, EXITINTINFO, 0);
            write::<u64>(self.vmcb, INTERRUPT_SHADOW, 0);
        }
        self.regs = GuestRegs {
            rsi: start.rsi,
            ..GuestRegs::default()
        };
        self.nmi_pending = false;
        if self.shadow.is_some() {
            self.sync_paging();
        }
        Ok(())
    }

    fn field(&self, offset: u64) -> u64 {
        // SAFETY: the VMCB is ours and `offset` a documented 64-bit field.
        unsafe { read::<u64>(self.vmcb, offset) }
    }

    fn set_field(&mut self, offset: u64, value: u64) {
        // SAFETY: as in `field`.
        unsafe { write::<u64>(self.vmcb, offset, value) }
    }
}

impl Vcpu for SvmVcpu {
    fn name(&self) -> &'static str {
        match self.shadow {
            Some(_) => "AMD-V with shadow paging",
            None => "AMD-V with nested paging",
        }
    }

    fn regs(&mut self) -> &mut GuestRegs {
        &mut self.regs
    }

    fn load(&mut self, host: &HostCpu) -> Result<(), String> {
        self.host_vmcb = host.save;
        self.moved |= self.asid_shared || self.cpu != Some(host.index);
        self.cpu = Some(host.index);
        Ok(())
    }

    fn unload(&mut self) -> Result<(), String> {
        // The VMCB holds everything; any processor can run it next.
        Ok(())
    }

    fn run(&mut self) -> Result<Exit, String> {
        self.flush_shadow_tlb();
        // SAFETY: the VMCB built in `new`, loaded on this processor (so
        // `host_vmcb` is its host state).
        unsafe {
            if self.nmi_pending && read::<u64>(self.vmcb, EVENTINJ) & EVENT_VALID == 0 {
                write::<u64>(self.vmcb, EVENTINJ, 2 << 8 | EVENT_VALID);
                self.nmi_pending = false;
            }
            if core::mem::take(&mut self.moved) {
                // Whatever the shadow tables asked for, all of the VM's
                // entries go: this processor may hold stale ones.
                write::<u8>(self.vmcb, TLB_CONTROL, self.flush);
            }
            write::<u64>(self.vmcb, RAX, self.regs.rax);
            entry::run(self.vmcb, &mut self.regs, self.host_vmcb);
            self.regs.rax = read::<u64>(self.vmcb, RAX);
            write::<u8>(self.vmcb, TLB_CONTROL, 0);
        }
        let code = self.field(EXITCODE);
        self.exit_code = code;
        self.exit_info1 = self.field(EXITINFO1);
        self.exit_info2 = self.field(EXITINFO2);
        // An event the exit cut short is delivered at the next entry;
        // whatever was injected for this one is spent. A software one
        // (`int n`, `int3`, `into`) is not: RIP is still on the
        // instruction, which raises it again.
        let interrupted = self.field(EXITINTINFO);
        let soft = match (interrupted >> 8) & 7 {
            3 => matches!(interrupted & 0xff, 3 | 4),
            4 => true,
            _ => false,
        };
        self.set_field(
            EVENTINJ,
            if interrupted & EVENT_VALID != 0 && !soft {
                interrupted
            } else {
                0
            },
        );
        let name = decode::svm_exit_name(code);
        let kind = match code {
            EXIT_INTR | EXIT_NMI => ExitKind::Interrupt,
            EXIT_VINTR => {
                // The guest can take an interrupt: drop the request that
                // asked for this exit, the run loop injects the real one.
                self.set_interrupt_window_exit(false)?;
                ExitKind::Internal
            }
            EXIT_CPUID => ExitKind::Cpuid,
            EXIT_HLT => ExitKind::Hlt,
            EXIT_IOIO => ExitKind::Io(IoAccess::from_svm(self.exit_info1)),
            EXIT_MSR => ExitKind::Msr {
                write: self.exit_info1 & 1 != 0,
            },
            EXIT_SHUTDOWN => ExitKind::TripleFault,
            EXIT_NPF if self.exit_info1 & (NPF_FETCH | NPF_IN_WALK) == 0 => ExitKind::Mmio {
                gpa: self.exit_info2,
            },
            EXIT_NPF => ExitKind::Unhandled(alloc::format!(
                "nested page fault at guest-physical {:#x} (error {:#x})",
                self.exit_info2,
                self.exit_info1
            )),
            code if self.shadow.is_some() && shadow::intercepted(code) => self.shadow_exit(code),
            EXIT_INVALID => ExitKind::Unhandled(String::from("VMRUN rejected the VMCB")),
            _ => ExitKind::Unhandled(alloc::format!(
                "{name} (code {code:#x}, info {:#x}/{:#x})",
                self.exit_info1,
                self.exit_info2
            )),
        };
        Ok(Exit { code, name, kind })
    }

    fn skip_instruction(&mut self) -> Result<(), String> {
        let next = match self.exit_code {
            // The I/O exit always reports the next instruction.
            EXIT_IOIO => self.exit_info2,
            _ if self.has_nrip => self.field(NRIP),
            // Without next-RIP save, the lengths of the few instructions
            // we intercept are fixed.
            EXIT_CPUID | EXIT_MSR => self.field(RIP) + 2,
            EXIT_HLT => self.field(RIP) + 1,
            other => {
                return Err(alloc::format!(
                    "cannot skip the instruction of exit {other:#x}"
                ))
            }
        };
        self.set_field(RIP, next);
        // The shadow of an `sti` or `mov ss` covered only the skipped
        // instruction.
        self.set_field(INTERRUPT_SHADOW, 0);
        Ok(())
    }

    fn advance(&mut self, len: u64) -> Result<(), String> {
        let rip = self.field(RIP).wrapping_add(len);
        self.set_field(RIP, rip);
        self.set_field(INTERRUPT_SHADOW, 0);
        Ok(())
    }

    fn rsp(&self) -> u64 {
        self.field(RSP)
    }

    fn set_rsp(&mut self, value: u64) -> Result<(), String> {
        self.set_field(RSP, value);
        Ok(())
    }

    fn rflags(&self) -> u64 {
        self.field(RFLAGS)
    }

    fn set_rflags(&mut self, value: u64) -> Result<(), String> {
        self.set_field(RFLAGS, value);
        Ok(())
    }

    fn paging(&self) -> Paging {
        if let Some(s) = &self.shadow {
            return s.mmu().guest();
        }
        Paging {
            cr0: self.field(CR0),
            cr3: self.field(CR3),
            cr4: self.field(CR4),
            efer: self.field(EFER),
        }
    }

    fn code_location(&self) -> (u64, Mode) {
        // SAFETY: the VMCB is ours.
        let attrib = unsafe { read::<u16>(self.vmcb, SEG_CS + SEG_ATTRIB) };
        let rip = self.field(RIP);
        if self.field(EFER) & msr::EFER_LMA != 0 && attrib & ATTRIB_L != 0 {
            return (rip, Mode::Bits64);
        }
        let base = self.field(SEG_CS + SEG_BASE);
        let mode = if self.field(CR0) & msr::CR0_PE != 0 && attrib & ATTRIB_DB != 0 {
            Mode::Bits32
        } else {
            Mode::Bits16
        };
        (base.wrapping_add(rip) & 0xffff_ffff, mode)
    }

    fn msr(&mut self, which: u32, write: Option<u64>) -> Result<MsrAccess, String> {
        Ok(match (which, write) {
            (msr::EFER, None) => MsrAccess::Read(self.paging().efer & !EFER_SVME),
            (msr::EFER, Some(value)) if self.shadow.is_some() => {
                match self.shadow_efer_write(value) {
                    Some(true) => MsrAccess::Written,
                    _ => MsrAccess::Fault,
                }
            }
            (msr::EFER, Some(value)) => {
                let current = self.field(EFER) & !EFER_SVME;
                let paging = self.field(CR0) & msr::CR0_PG != 0;
                match msr::efer_write(current, value, paging) {
                    Some(efer) => {
                        self.set_field(EFER, efer | EFER_SVME);
                        MsrAccess::Written
                    }
                    None => MsrAccess::Fault,
                }
            }
            (msr::PAT, None) => MsrAccess::Read(self.field(G_PAT)),
            (msr::PAT, Some(value)) if msr::pat_valid(value) => {
                self.set_field(G_PAT, value);
                MsrAccess::Written
            }
            (msr::PAT, Some(_)) => MsrAccess::Fault,
            _ => MsrAccess::NotMine,
        })
    }

    fn reset(&mut self, start: &StartState) -> Result<(), String> {
        SvmVcpu::reset(self, start)
    }

    fn inject_exception(&mut self, vector: u8, error: Option<u32>) -> Result<(), String> {
        // Real mode pushes no error code.
        let error = match error {
            Some(code) if self.field(CR0) & msr::CR0_PE != 0 => {
                EVENT_ERROR_VALID | (u64::from(code) << 32)
            }
            _ => 0,
        };
        self.set_field(
            EVENTINJ,
            u64::from(vector) | EVENT_TYPE_EXCEPTION | EVENT_VALID | error,
        );
        Ok(())
    }

    fn inject_nmi(&mut self) -> Result<(), String> {
        self.nmi_pending = true;
        Ok(())
    }

    fn interrupts_enabled(&self) -> bool {
        self.field(RFLAGS) & RFLAGS_IF != 0
    }

    fn ready_for_interrupt(&self) -> bool {
        self.interrupts_enabled()
            && self.field(INTERRUPT_SHADOW) & 1 == 0
            && self.field(EVENTINJ) & EVENT_VALID == 0
    }

    fn inject_interrupt(&mut self, vector: u8) -> Result<(), String> {
        self.set_field(EVENTINJ, u64::from(vector) | EVENT_TYPE_INTR | EVENT_VALID);
        Ok(())
    }

    fn set_interrupt_window_exit(&mut self, on: bool) -> Result<(), String> {
        let request = V_IRQ | V_INTR_PRIO_MAX | V_IGN_TPR;
        let v_intr = self.field(V_INTR) & !request;
        // SAFETY: the VMCB is ours and INTERCEPT_MISC1 a 32-bit field.
        let misc1 = unsafe { read::<u32>(self.vmcb, INTERCEPT_MISC1) } & !INTERCEPT_VINTR;
        let (v_intr, misc1) = if on {
            (v_intr | request, misc1 | INTERCEPT_VINTR)
        } else {
            (v_intr, misc1)
        };
        self.set_field(V_INTR, v_intr);
        // SAFETY: as above.
        unsafe { write::<u32>(self.vmcb, INTERCEPT_MISC1, misc1) };
        Ok(())
    }

    fn osxsave(&self) -> bool {
        self.field(CR4) & msr::CR4_OSXSAVE != 0
    }

    fn shadow_paging(&self) -> bool {
        self.shadow.is_some()
    }

    fn describe(&self) -> Vec<String> {
        // SAFETY: the VMCB is ours.
        let sel = |at: u64| unsafe { read::<u16>(self.vmcb, at + SEG_SELECTOR) };
        let mut lines = alloc::vec![
            alloc::format!(
                "cs:rip={:#x}:{:#x} ss:rsp={:#x}:{:#x} rflags={:#x}",
                sel(SEG_CS),
                self.field(RIP),
                sel(SEG_SS),
                self.field(RSP),
                self.field(RFLAGS)
            ),
            alloc::format!(
                "cr0={:#x} cr3={:#x} cr4={:#x} efer={:#x}",
                self.field(CR0),
                self.field(CR3),
                self.field(CR4),
                self.field(EFER)
            ),
            alloc::format!(
                "rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x}",
                self.regs.rax,
                self.regs.rbx,
                self.regs.rcx,
                self.regs.rdx,
                self.regs.rsi,
                self.regs.rdi
            ),
            alloc::format!(
                "last exit: code {:#x}, info1 {:#x}, info2 {:#x}",
                self.exit_code,
                self.exit_info1,
                self.exit_info2
            ),
        ];
        if let Some(s) = &self.shadow {
            lines.push(s.mmu().describe());
        }
        lines
    }
}
