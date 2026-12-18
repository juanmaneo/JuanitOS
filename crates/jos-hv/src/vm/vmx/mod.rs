// SPDX-License-Identifier: BSD-3-Clause
//! Intel VT-x: VMX root operation, one VMCS, an EPT over the guest's
//! memory, and the guest started in real mode with the unrestricted-
//! guest control (so no virtual-8086 trickery: the CPU runs real-mode
//! code itself, as every Intel core since Westmere can).
//!
//! The host side of the VMCS is this kernel as it is when the VM is
//! created: its GDT/TSS, its IDT, its identity page tables and the exit
//! stub of [`entry`]. The guest side is the reset state of [`jos_hv::seg`]
//! with RIP at the loaded image.

mod entry;
mod vmcs;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::ctrl;
use jos_hv::decode::{self, CrAccess, CrAccessKind, IoAccess};
use jos_hv::layout::{self, GUEST_ENTRY_IP, GUEST_STACK_SP};
use jos_hv::seg::{Segment, Segments};

use self::vmcs::*;
use crate::arch::gdt;
use crate::cpu;
use crate::mem::PhysMemory;
use crate::vm::{self, Exit, ExitKind, GuestMemory, GuestRegs, Vcpu};

/// What the host looks like when the VM is built.
pub struct HostState {
    pub gdt: gdt::Loaded,
    pub cr3: u64,
}

/// Is VT-x there and usable? Returns what was found, for the log.
pub fn probe() -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    if cpu::cpuid(1, 0).ecx & (1 << 5) == 0 {
        return Err(String::from("CPUID: no VMX"));
    }
    // SAFETY: the MSR exists on every VMX-capable CPU.
    let fc = unsafe { cpu::rdmsr(IA32_FEATURE_CONTROL) };
    if fc & FEATURE_CONTROL_LOCK != 0 {
        if fc & FEATURE_CONTROL_VMXON_OUTSIDE_SMX == 0 {
            return Err(String::from(
                "VMX is disabled and locked by the firmware (IA32_FEATURE_CONTROL)",
            ));
        }
        found.push(String::from("VMX enabled and locked by the firmware"));
    } else {
        // SAFETY: unlocked, so the bits may be set; locking is what an OS does.
        unsafe {
            cpu::wrmsr(
                IA32_FEATURE_CONTROL,
                fc | FEATURE_CONTROL_LOCK | FEATURE_CONTROL_VMXON_OUTSIDE_SMX,
            )
        };
        found.push(String::from(
            "VMX enabled by this kernel (IA32_FEATURE_CONTROL was unlocked)",
        ));
    }
    // SAFETY: capability MSRs of a VMX-capable CPU.
    let (basic, proc_caps, proc2_caps, ept_caps) = unsafe {
        (
            cpu::rdmsr(IA32_VMX_BASIC),
            cpu::rdmsr(IA32_VMX_PROCBASED_CTLS),
            cpu::rdmsr(IA32_VMX_PROCBASED_CTLS2),
            cpu::rdmsr(IA32_VMX_EPT_VPID_CAP),
        )
    };
    if !ctrl::allows(proc_caps, PROC_ACTIVATE_SECONDARY) {
        return Err(String::from("no secondary processor-based controls"));
    }
    if !ctrl::allows(proc2_caps, PROC2_ENABLE_EPT) {
        return Err(String::from("no EPT (second-level address translation)"));
    }
    if !ctrl::allows(proc2_caps, PROC2_UNRESTRICTED_GUEST) {
        return Err(String::from(
            "no unrestricted guest (real-mode guests need it)",
        ));
    }
    if ept_caps & EPT_CAP_WALK_4 == 0 || ept_caps & EPT_CAP_WB == 0 {
        return Err(String::from("EPT without 4-level write-back tables"));
    }
    found.push(alloc::format!(
        "VMCS revision {:#x}, {}, EPT with unrestricted guest",
        ctrl::vmcs_revision(basic),
        if ctrl::has_true_controls(basic) {
            "TRUE capability MSRs"
        } else {
            "default capability MSRs"
        }
    ));
    Ok(found)
}

pub struct VmxVcpu {
    regs: GuestRegs,
    launched: bool,
    cr0_fixed0: u64,
    cr0_fixed1: u64,
    cr4_fixed0: u64,
    cr4_fixed1: u64,
    exit_reason: u32,
    exit_qualification: u64,
    exit_instruction_len: u64,
}

fn w(field: u64, value: u64) -> Result<(), String> {
    // SAFETY: callers only write once a VMCS is current.
    unsafe { vmwrite(field, value) }
        .map_err(|e| alloc::format!("vmwrite {field:#x}: {}", e.describe()))
}

fn r(field: u64) -> Result<u64, String> {
    // SAFETY: callers only read once a VMCS is current.
    unsafe { vmread(field) }.map_err(|e| alloc::format!("vmread {field:#x}: {}", e.describe()))
}

/// Controls, fitted to the TRUE MSR when there is one.
fn fit(wanted: u32, cap: u32, true_cap: u32, has_true: bool, what: &str) -> Result<u32, String> {
    // SAFETY: capability MSRs of a VMX-capable CPU.
    let msr = unsafe { cpu::rdmsr(if has_true { true_cap } else { cap }) };
    ctrl::adjust(wanted, msr)
        .map_err(|refused| alloc::format!("{what} controls: the CPU refuses bits {refused:#x}"))
}

/// General-purpose register `n` in the exit-qualification numbering
/// (rsp, number 4, is not in the structure).
fn gpr(regs: &GuestRegs, n: u8) -> Option<u64> {
    Some(match n {
        0 => regs.rax,
        1 => regs.rcx,
        2 => regs.rdx,
        3 => regs.rbx,
        5 => regs.rbp,
        6 => regs.rsi,
        7 => regs.rdi,
        8 => regs.r8,
        9 => regs.r9,
        10 => regs.r10,
        11 => regs.r11,
        12 => regs.r12,
        13 => regs.r13,
        14 => regs.r14,
        15 => regs.r15,
        _ => return None,
    })
}

fn write_segment(seg: &Segment, sel: u64, base: u64, limit: u64, ar: u64) -> Result<(), String> {
    w(sel, u64::from(seg.selector))?;
    w(base, seg.base)?;
    w(limit, u64::from(seg.limit))?;
    w(ar, u64::from(seg.ar))
}

impl VmxVcpu {
    /// Enter VMX operation, build the EPT and the VMCS. The VM is ready
    /// to run afterwards.
    pub fn new(pm: &mut PhysMemory, gm: &GuestMemory, host: &HostState) -> Result<Self, String> {
        // SAFETY: capability MSRs of a VMX-capable CPU (probe() passed).
        let (basic, cr0_fixed0, cr0_fixed1, cr4_fixed0, cr4_fixed1, ept_caps) = unsafe {
            (
                cpu::rdmsr(IA32_VMX_BASIC),
                cpu::rdmsr(IA32_VMX_CR0_FIXED0),
                cpu::rdmsr(IA32_VMX_CR0_FIXED1),
                cpu::rdmsr(IA32_VMX_CR4_FIXED0),
                cpu::rdmsr(IA32_VMX_CR4_FIXED1),
                cpu::rdmsr(IA32_VMX_EPT_VPID_CAP),
            )
        };
        let revision = u64::from(ctrl::vmcs_revision(basic));
        let has_true = ctrl::has_true_controls(basic);

        // VMX operation: fixed CR bits, VMXE, then VMXON.
        // SAFETY: the fixed-bit MSRs say exactly what the CPU wants.
        unsafe {
            cpu::write_cr0(ctrl::fixed_cr(cpu::read_cr0(), cr0_fixed0, cr0_fixed1));
            cpu::write_cr4(ctrl::fixed_cr(
                cpu::read_cr4() | CR4_VMXE,
                cr4_fixed0,
                cr4_fixed1,
            ));
        }
        let vmxon_region = pm.alloc_page()?;
        let vmcs_region = pm.alloc_page()?;
        // SAFETY: fresh, zeroed, page-aligned pages; the revision goes first.
        unsafe {
            core::ptr::write_volatile(vmxon_region as *mut u32, revision as u32);
            core::ptr::write_volatile(vmcs_region as *mut u32, revision as u32);
            vmxon(vmxon_region).map_err(|e| alloc::format!("vmxon: {}", e.describe()))?;
            vmclear(vmcs_region).map_err(|e| alloc::format!("vmclear: {}", e.describe()))?;
            vmptrld(vmcs_region).map_err(|e| alloc::format!("vmptrld: {}", e.describe()))?;
        }

        // Second-level translation.
        let ept_pml4 = vm::map_guest_memory(pm, gm, layout::ept_table_entry, layout::ept_leaf_4k)?;
        if ept_caps & EPT_CAP_INVEPT != 0 && ept_caps & EPT_CAP_INVEPT_ALL != 0 {
            // SAFETY: in VMX operation with all-context INVEPT supported.
            unsafe { invept_all() }.map_err(|e| alloc::format!("invept: {}", e.describe()))?;
        }
        w(EPT_POINTER, layout::eptp(ept_pml4))?;

        // Controls.
        let pin = fit(
            PIN_EXTERNAL_INTERRUPT_EXITING | PIN_NMI_EXITING,
            IA32_VMX_PINBASED_CTLS,
            IA32_VMX_TRUE_PINBASED_CTLS,
            has_true,
            "pin-based",
        )?;
        let proc = fit(
            PROC_HLT_EXITING | PROC_UNCONDITIONAL_IO_EXITING | PROC_ACTIVATE_SECONDARY,
            IA32_VMX_PROCBASED_CTLS,
            IA32_VMX_TRUE_PROCBASED_CTLS,
            has_true,
            "processor-based",
        )?;
        // SAFETY: capability MSR of a VMX-capable CPU.
        let proc2_caps = unsafe { cpu::rdmsr(IA32_VMX_PROCBASED_CTLS2) };
        let mut proc2_wanted = PROC2_ENABLE_EPT | PROC2_UNRESTRICTED_GUEST;
        if ctrl::allows(proc2_caps, PROC2_ENABLE_RDTSCP) {
            proc2_wanted |= PROC2_ENABLE_RDTSCP;
        }
        let proc2 = ctrl::adjust(proc2_wanted, proc2_caps).map_err(|refused| {
            alloc::format!("secondary controls: the CPU refuses bits {refused:#x}")
        })?;
        // SAFETY: capability MSRs of a VMX-capable CPU.
        let (exit_caps, entry_caps) = unsafe {
            if has_true {
                (
                    cpu::rdmsr(IA32_VMX_TRUE_EXIT_CTLS),
                    cpu::rdmsr(IA32_VMX_TRUE_ENTRY_CTLS),
                )
            } else {
                (
                    cpu::rdmsr(IA32_VMX_EXIT_CTLS),
                    cpu::rdmsr(IA32_VMX_ENTRY_CTLS),
                )
            }
        };
        let mut exit_wanted = EXIT_HOST_ADDRESS_SPACE_SIZE;
        let load_efer = ctrl::allows(exit_caps, EXIT_LOAD_HOST_EFER)
            && ctrl::allows(entry_caps, ENTRY_LOAD_EFER);
        if load_efer {
            exit_wanted |= EXIT_LOAD_HOST_EFER | EXIT_SAVE_EFER;
        }
        let exit_ctls = ctrl::adjust(exit_wanted, exit_caps).map_err(|refused| {
            alloc::format!("exit controls: the CPU refuses bits {refused:#x}")
        })?;
        let entry_wanted = if load_efer { ENTRY_LOAD_EFER } else { 0 };
        let entry_ctls = ctrl::adjust(entry_wanted, entry_caps).map_err(|refused| {
            alloc::format!("entry controls: the CPU refuses bits {refused:#x}")
        })?;

        w(PIN_BASED_CONTROLS, u64::from(pin))?;
        w(PROC_BASED_CONTROLS, u64::from(proc))?;
        w(PROC_BASED_CONTROLS2, u64::from(proc2))?;
        w(EXIT_CONTROLS, u64::from(exit_ctls))?;
        w(ENTRY_CONTROLS, u64::from(entry_ctls))?;
        w(EXCEPTION_BITMAP, 0)?;
        w(PF_ERROR_MASK, 0)?;
        w(PF_ERROR_MATCH, 0)?;
        w(CR3_TARGET_COUNT, 0)?;
        w(EXIT_MSR_STORE_COUNT, 0)?;
        w(EXIT_MSR_LOAD_COUNT, 0)?;
        w(ENTRY_MSR_LOAD_COUNT, 0)?;
        w(ENTRY_INTERRUPTION_INFO, 0)?;
        w(TSC_OFFSET, 0)?;
        // CR0: the guest may change anything but NE, which VMX needs set;
        // CR4: VMXE is ours. Writes to those bits exit and are shadowed.
        const CR0_NE: u64 = 1 << 5;
        w(CR0_GUEST_HOST_MASK, CR0_NE)?;
        w(CR0_READ_SHADOW, 0)?;
        w(CR4_GUEST_HOST_MASK, CR4_VMXE)?;
        w(CR4_READ_SHADOW, 0)?;

        // Host state: this kernel, now.
        w(HOST_CR0, cpu::read_cr0())?;
        w(HOST_CR3, host.cr3)?;
        w(HOST_CR4, cpu::read_cr4())?;
        w(HOST_CS_SEL, u64::from(gdt::CODE))?;
        for sel in [
            HOST_SS_SEL,
            HOST_DS_SEL,
            HOST_ES_SEL,
            HOST_FS_SEL,
            HOST_GS_SEL,
        ] {
            w(sel, u64::from(gdt::DATA))?;
        }
        w(HOST_TR_SEL, u64::from(gdt::TSS))?;
        // SAFETY: architectural MSRs.
        unsafe {
            w(HOST_FS_BASE, cpu::rdmsr(IA32_FS_BASE))?;
            w(HOST_GS_BASE, cpu::rdmsr(IA32_GS_BASE))?;
            w(HOST_SYSENTER_CS, cpu::rdmsr(IA32_SYSENTER_CS))?;
            w(HOST_SYSENTER_ESP, cpu::rdmsr(IA32_SYSENTER_ESP))?;
            w(HOST_SYSENTER_EIP, cpu::rdmsr(IA32_SYSENTER_EIP))?;
            if load_efer {
                w(HOST_EFER, cpu::rdmsr(IA32_EFER))?;
            }
        }
        w(HOST_TR_BASE, host.gdt.tss_base)?;
        w(HOST_GDTR_BASE, host.gdt.gdt_base)?;
        w(HOST_IDTR_BASE, cpu::sidt().base)?;
        w(HOST_RIP, entry::exit_handler_address())?;

        // Guest state: real mode at the image.
        let s = Segments::real_mode_start();
        write_segment(
            &s.cs,
            GUEST_CS_SEL,
            GUEST_CS_BASE,
            GUEST_CS_LIMIT,
            GUEST_CS_AR,
        )?;
        write_segment(
            &s.ds,
            GUEST_DS_SEL,
            GUEST_DS_BASE,
            GUEST_DS_LIMIT,
            GUEST_DS_AR,
        )?;
        write_segment(
            &s.es,
            GUEST_ES_SEL,
            GUEST_ES_BASE,
            GUEST_ES_LIMIT,
            GUEST_ES_AR,
        )?;
        write_segment(
            &s.fs,
            GUEST_FS_SEL,
            GUEST_FS_BASE,
            GUEST_FS_LIMIT,
            GUEST_FS_AR,
        )?;
        write_segment(
            &s.gs,
            GUEST_GS_SEL,
            GUEST_GS_BASE,
            GUEST_GS_LIMIT,
            GUEST_GS_AR,
        )?;
        write_segment(
            &s.ss,
            GUEST_SS_SEL,
            GUEST_SS_BASE,
            GUEST_SS_LIMIT,
            GUEST_SS_AR,
        )?;
        write_segment(
            &s.tr,
            GUEST_TR_SEL,
            GUEST_TR_BASE,
            GUEST_TR_LIMIT,
            GUEST_TR_AR,
        )?;
        write_segment(
            &s.ldtr,
            GUEST_LDTR_SEL,
            GUEST_LDTR_BASE,
            GUEST_LDTR_LIMIT,
            GUEST_LDTR_AR,
        )?;
        w(GUEST_GDTR_BASE, 0)?;
        w(GUEST_GDTR_LIMIT, 0xffff)?;
        w(GUEST_IDTR_BASE, 0)?;
        w(GUEST_IDTR_LIMIT, 0xffff)?;
        w(GUEST_CR0, ctrl::guest_real_mode_cr0(cr0_fixed0, cr0_fixed1))?;
        w(GUEST_CR3, 0)?;
        w(GUEST_CR4, ctrl::fixed_cr(0, cr4_fixed0, cr4_fixed1))?;
        w(GUEST_DR7, 0x400)?;
        w(GUEST_RSP, GUEST_STACK_SP)?;
        w(GUEST_RIP, GUEST_ENTRY_IP)?;
        w(GUEST_RFLAGS, 0x2)?;
        w(GUEST_PENDING_DEBUG, 0)?;
        w(GUEST_SYSENTER_CS, 0)?;
        w(GUEST_SYSENTER_ESP, 0)?;
        w(GUEST_SYSENTER_EIP, 0)?;
        w(GUEST_INTERRUPTIBILITY, 0)?;
        w(GUEST_ACTIVITY_STATE, 0)?;
        w(GUEST_DEBUGCTL, 0)?;
        if load_efer {
            w(GUEST_EFER, 0)?;
        }
        w(VMCS_LINK_POINTER, u64::MAX)?;

        Ok(VmxVcpu {
            regs: GuestRegs::default(),
            launched: false,
            cr0_fixed0,
            cr0_fixed1,
            cr4_fixed0,
            cr4_fixed1,
            exit_reason: 0,
            exit_qualification: 0,
            exit_instruction_len: 0,
        })
    }

    /// A `mov crN` the CPU trapped because it touched a masked bit:
    /// apply it to the real register under the fixed bits and let the
    /// guest read back what it wrote.
    fn cr_access(&mut self, access: CrAccess) -> Result<ExitKind, String> {
        let value = match access.kind {
            CrAccessKind::MovToCr => {
                // Register 4 is rsp, which lives in the VMCS.
                match gpr(&self.regs, access.reg) {
                    Some(v) => v,
                    None => r(GUEST_RSP)?,
                }
            }
            CrAccessKind::Lmsw(bits) => (r(CR0_READ_SHADOW)? & !0xf) | u64::from(bits & 0xf),
            CrAccessKind::Clts => r(CR0_READ_SHADOW)? & !(1 << 3),
            CrAccessKind::MovFromCr => {
                // Only CR3 and CR8 can exit this way; neither is masked.
                return Ok(ExitKind::Unhandled(alloc::format!(
                    "mov from cr{}",
                    access.cr
                )));
            }
        };
        match (access.cr, access.kind) {
            (0, _) => {
                const PE_PG: u64 = 1 | (1 << 31);
                w(CR0_READ_SHADOW, value)?;
                w(
                    GUEST_CR0,
                    ctrl::fixed_cr(value, self.cr0_fixed0 & !PE_PG, self.cr0_fixed1),
                )?;
            }
            (4, CrAccessKind::MovToCr) => {
                w(CR4_READ_SHADOW, value)?;
                w(
                    GUEST_CR4,
                    ctrl::fixed_cr(value, self.cr4_fixed0, self.cr4_fixed1),
                )?;
            }
            (3, CrAccessKind::MovToCr) => w(GUEST_CR3, value)?,
            _ => {
                return Ok(ExitKind::Unhandled(alloc::format!(
                    "access to cr{}",
                    access.cr
                )))
            }
        }
        self.skip_instruction()?;
        Ok(ExitKind::Internal)
    }
}

impl Vcpu for VmxVcpu {
    fn name(&self) -> &'static str {
        "VT-x"
    }

    fn regs(&mut self) -> &mut GuestRegs {
        &mut self.regs
    }

    fn run(&mut self) -> Result<Exit, String> {
        // SAFETY: the VMCS built in `new` is current.
        if unsafe { entry::run(&mut self.regs, self.launched) }.is_err() {
            let err = r(VM_INSTRUCTION_ERROR)?;
            return Err(alloc::format!(
                "{} failed: {}",
                if self.launched {
                    "vmresume"
                } else {
                    "vmlaunch"
                },
                vmcs::VmxError::Valid(err as u32).describe()
            ));
        }
        self.launched = true;
        let reason = r(EXIT_REASON)?;
        self.exit_reason = reason as u32;
        self.exit_qualification = r(EXIT_QUALIFICATION)?;
        self.exit_instruction_len = r(EXIT_INSTRUCTION_LEN)?;
        let basic = (reason & 0xffff) as u16;
        let name = decode::vmx_exit_name(basic);
        if reason & (1 << 31) != 0 {
            return Ok(Exit {
                code: reason,
                name: "VM-entry failure",
                kind: ExitKind::Unhandled(alloc::format!(
                    "VM-entry failure: {name} (qualification {:#x})",
                    self.exit_qualification
                )),
            });
        }
        let kind = match basic {
            0 => {
                let info = r(EXIT_INTERRUPTION_INFO)?;
                // NMI (type 2) is just taken note of; an exception would be
                // one the bitmap asked for, and it asks for none.
                if (info >> 8) & 7 == 2 {
                    ExitKind::Interrupt
                } else {
                    ExitKind::Unhandled(alloc::format!(
                        "guest exception, interruption info {info:#x}"
                    ))
                }
            }
            1 => ExitKind::Interrupt,
            2 => ExitKind::TripleFault,
            10 => ExitKind::Cpuid,
            12 => ExitKind::Hlt,
            28 => self.cr_access(CrAccess::from_vmx(self.exit_qualification))?,
            30 => ExitKind::Io(IoAccess::from_vmx(self.exit_qualification)),
            31 => ExitKind::Msr { write: false },
            32 => ExitKind::Msr { write: true },
            48 => ExitKind::Unhandled(alloc::format!(
                "EPT violation at guest-physical {:#x} (qualification {:#x})",
                r(GUEST_PHYSICAL_ADDRESS)?,
                self.exit_qualification
            )),
            _ => ExitKind::Unhandled(alloc::format!(
                "{name} (reason {basic}, qualification {:#x})",
                self.exit_qualification
            )),
        };
        Ok(Exit {
            code: u64::from(basic),
            name,
            kind,
        })
    }

    fn skip_instruction(&mut self) -> Result<(), String> {
        let rip = r(GUEST_RIP)?;
        w(GUEST_RIP, rip + self.exit_instruction_len)
    }

    fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let field = |f: u64| r(f).unwrap_or(u64::MAX);
        lines.push(alloc::format!(
            "cs:rip={:#x}:{:#x} ss:rsp={:#x}:{:#x} rflags={:#x}",
            field(GUEST_CS_SEL),
            field(GUEST_RIP),
            field(GUEST_SS_SEL),
            field(GUEST_RSP),
            field(GUEST_RFLAGS)
        ));
        lines.push(alloc::format!(
            "cr0={:#x} cr3={:#x} cr4={:#x} efer={:#x}",
            field(GUEST_CR0),
            field(GUEST_CR3),
            field(GUEST_CR4),
            field(GUEST_EFER)
        ));
        lines.push(alloc::format!(
            "rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x}",
            self.regs.rax,
            self.regs.rbx,
            self.regs.rcx,
            self.regs.rdx,
            self.regs.rsi,
            self.regs.rdi
        ));
        lines.push(alloc::format!(
            "last exit: reason {:#x}, qualification {:#x}, instruction length {}",
            self.exit_reason,
            self.exit_qualification,
            self.exit_instruction_len
        ));
        lines
    }
}
