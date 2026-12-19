// SPDX-License-Identifier: BSD-3-Clause
//! Intel VT-x: VMX root operation on every processor ([`enable`]), a
//! VMCS per virtual CPU, an EPT over the guest's memory (2 MiB pages
//! where the CPU has them), and the guest started with the
//! unrestricted-guest control (so no virtual-8086 trickery: the CPU runs
//! real-mode code itself, as every Intel core since Westmere can).
//!
//! The host side of the VMCS is this kernel on the processor the VMCS is
//! loaded on: its GDT/TSS, its IDT, its identity page tables and the exit
//! stub of [`entry`], written whenever the virtual CPU moves to another
//! processor. The guest side is a [`StartState`]. A VMCS is cleared
//! (VMCLEAR) whenever its virtual CPU leaves a processor, so that
//! another can load it, and launched again there.
//!
//! Interrupts reach the guest through the VM-entry interruption field.
//! When the guest cannot take one yet, interrupt-window exiting brings
//! it back the moment it can; an event whose delivery an exit cut short
//! (the IDT-vectoring information) is injected again.
//!
//! The guest switches modes itself; the VMCS follows it. CR0.PG is
//! intercepted so that turning paging on with EFER.LME set enters long
//! mode (EFER.LMA and the "IA-32e mode guest" entry control), PAE
//! paging gets its PDPTEs loaded from guest memory, EFER and PAT are
//! switched by the VMCS, and XSETBV (which always exits) is checked and
//! executed for the guest.
//!
//! A CPU without EPT or unrestricted guest (the Core 2 of the first
//! MacBook Airs), or any CPU when `\EFI\JUANITOS\PAGING` says `shadow`,
//! runs its guests on shadow page tables, real mode in virtual-8086 mode
//! ([`shadow`]).

mod entry;
mod shadow;
mod vmcs;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::ctrl;
use jos_hv::decode::{self, CrAccess, CrAccessKind, IoAccess};
use jos_hv::layout;
use jos_hv::mmio::Mode;
use jos_hv::msr;
use jos_hv::seg::{Segment, StartState};
use jos_hv::walk::Paging;

use self::shadow::{Caps, VmxShadow};
use self::vmcs::*;
use crate::arch::gdt;
use crate::cpu;
use crate::mem::PhysMemory;
use crate::vm::host::HostCpu;
use crate::vm::{self, Exit, ExitKind, GuestMemory, GuestRegs, Leaf, MsrAccess, Vcpu, GP};

/// CR0.NE: VMX needs it set, so the guest only sees it in the shadow.
const CR0_NE: u64 = 1 << 5;
/// RFLAGS.IF.
const RFLAGS_IF: u64 = 1 << 9;
/// Interruptibility state: blocking by `sti`, blocking by `mov ss`.
const BLOCKING_STI_MOV_SS: u64 = 0b11;
/// The power-on PAT: WB, WT, UC-, UC, twice.
const RESET_PAT: u64 = 0x0007_0406_0007_0406;
/// EPT violation qualification: an instruction fetch; the guest linear
/// address is valid; the access was to it (not to the guest's paging
/// structures on the way).
const EPT_FETCH: u64 = 1 << 2;
const EPT_LINEAR_VALID: u64 = 1 << 7;
const EPT_TRANSLATED: u64 = 1 << 8;
/// CS access rights: long-mode code, 32-bit default size.
const AR_L: u64 = 1 << 13;
const AR_DB: u64 = 1 << 14;

/// Enter VMX operation on this processor: the fixed CR0/CR4 bits, VMXE,
/// VMXON on the processor's region; then forget any EPT translations
/// left from before.
pub fn enable(host: &HostCpu) -> Result<(), String> {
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
    // SAFETY: the fixed-bit MSRs say exactly what the CPU wants; the
    // region is this processor's zeroed page, its revision goes first.
    unsafe {
        cpu::write_cr0(ctrl::fixed_cr(cpu::read_cr0(), cr0_fixed0, cr0_fixed1));
        cpu::write_cr4(ctrl::fixed_cr(
            cpu::read_cr4() | CR4_VMXE,
            cr4_fixed0,
            cr4_fixed1,
        ));
        core::ptr::write_volatile(host.area as *mut u32, ctrl::vmcs_revision(basic));
        vmxon(host.area).map_err(|e| alloc::format!("vmxon: {}", e.describe()))?;
    }
    if ept_caps & EPT_CAP_INVEPT != 0 && ept_caps & EPT_CAP_INVEPT_ALL != 0 {
        // SAFETY: in VMX operation with all-context INVEPT supported.
        unsafe { invept_all() }.map_err(|e| alloc::format!("invept: {}", e.describe()))?;
    }
    Ok(())
}

/// The host-state fields: this kernel on `host`, the current processor;
/// its EFER and PAT too when the VMCS switches them (`vmcs_switch`).
fn write_host_state(host: &HostCpu, vmcs_switch: bool) -> Result<(), String> {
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
        if vmcs_switch {
            w(HOST_EFER, cpu::rdmsr(IA32_EFER))?;
            w(HOST_PAT, cpu::rdmsr(IA32_PAT))?;
        }
    }
    w(HOST_TR_BASE, host.gdt.tss_base)?;
    w(HOST_GDTR_BASE, host.gdt.gdt_base)?;
    w(HOST_IDTR_BASE, cpu::sidt().base)?;
    w(HOST_RIP, entry::exit_handler_address())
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
    // SAFETY: a capability MSR of a VMX-capable CPU.
    let basic = unsafe { cpu::rdmsr(IA32_VMX_BASIC) };
    found.push(alloc::format!(
        "VMCS revision {:#x}, {}, {}",
        ctrl::vmcs_revision(basic),
        if ctrl::has_true_controls(basic) {
            "TRUE capability MSRs"
        } else {
            "default capability MSRs"
        },
        Caps::read().describe()
    ));
    Ok(found)
}

pub struct VmxVcpu {
    regs: GuestRegs,
    memory: GuestMemory,
    /// The VMCS region.
    vmcs: u64,
    /// The processor whose host state the VMCS holds.
    cpu: Option<usize>,
    /// Launched since it was last loaded (VMRESUME, not VMLAUNCH).
    launched: bool,
    entry_ctls: u32,
    /// The primary processor-based controls, for the interrupt window.
    proc_ctls: u32,
    /// CR8 (the task priority), which nothing else holds: the guest has
    /// no local APIC.
    cr8: u64,
    cr0_fixed0: u64,
    cr0_fixed1: u64,
    cr4_fixed0: u64,
    cr4_fixed1: u64,
    exit_reason: u32,
    exit_qualification: u64,
    exit_instruction_len: u64,
    nmi_pending: bool,
    /// EFER and PAT are switched by VMCS controls (not MSR lists), so the
    /// host's go in the host-state fields.
    vmcs_switch: bool,
    shadow: Option<VmxShadow>,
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

fn write_segment(seg: &Segment, sel: u64, base: u64, limit: u64, ar: u64) -> Result<(), String> {
    w(sel, u64::from(seg.selector))?;
    w(base, seg.base)?;
    w(limit, u64::from(seg.limit))?;
    w(ar, u64::from(seg.ar))
}

impl VmxVcpu {
    fn reset(&mut self, start: &StartState) -> Result<(), String> {
        if let Some(shadow) = &mut self.shadow {
            shadow.reset(start.cr0)?;
        }
        let s = &start.segments;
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
        w(GUEST_GDTR_BASE, start.gdtr.base)?;
        w(GUEST_GDTR_LIMIT, u64::from(start.gdtr.limit))?;
        w(GUEST_IDTR_BASE, start.idtr.base)?;
        w(GUEST_IDTR_LIMIT, u64::from(start.idtr.limit))?;
        w(
            GUEST_CR0,
            ctrl::guest_cr0(start.cr0, self.cr0_fixed0, self.cr0_fixed1),
        )?;
        w(CR0_READ_SHADOW, start.cr0)?;
        w(GUEST_CR3, 0)?;
        w(
            GUEST_CR4,
            ctrl::fixed_cr(CR4_VMXE, self.cr4_fixed0, self.cr4_fixed1),
        )?;
        w(CR4_READ_SHADOW, 0)?;
        w(GUEST_DR7, 0x400)?;
        w(GUEST_RSP, start.rsp)?;
        w(GUEST_RIP, start.rip)?;
        w(GUEST_RFLAGS, 0x2)?;
        w(GUEST_PENDING_DEBUG, 0)?;
        w(GUEST_SYSENTER_CS, 0)?;
        w(GUEST_SYSENTER_ESP, 0)?;
        w(GUEST_SYSENTER_EIP, 0)?;
        w(GUEST_INTERRUPTIBILITY, 0)?;
        w(GUEST_ACTIVITY_STATE, 0)?;
        w(ENTRY_INTERRUPTION_INFO, 0)?;
        w(ENTRY_EXCEPTION_ERROR_CODE, 0)?;
        w(ENTRY_INSTRUCTION_LEN, 0)?;
        if self.vmcs_switch {
            w(GUEST_EFER, 0)?;
            w(GUEST_PAT, RESET_PAT)?;
        }
        self.regs = GuestRegs {
            rsi: start.rsi,
            ..GuestRegs::default()
        };
        self.cr8 = 0;
        self.nmi_pending = false;
        self.exit_reason = 0;
        self.exit_qualification = 0;
        self.exit_instruction_len = 0;
        if self.shadow.is_some() {
            self.sync_shadow()?;
        }
        Ok(())
    }

    /// Build the EPT and the VMCS, with the guest in `start`, on a
    /// processor in VMX operation. The VMCS is left cleared, ready to be
    /// loaded on any processor.
    pub fn new(pm: &mut PhysMemory, gm: &GuestMemory, start: &StartState) -> Result<Self, String> {
        // SAFETY: capability MSRs of a VMX-capable CPU (probe() passed).
        let (basic, cr0_fixed0, cr0_fixed1, cr4_fixed0, cr4_fixed1) = unsafe {
            (
                cpu::rdmsr(IA32_VMX_BASIC),
                cpu::rdmsr(IA32_VMX_CR0_FIXED0),
                cpu::rdmsr(IA32_VMX_CR0_FIXED1),
                cpu::rdmsr(IA32_VMX_CR4_FIXED0),
                cpu::rdmsr(IA32_VMX_CR4_FIXED1),
            )
        };
        let caps = Caps::read();
        let ept_caps = caps.ept_vpid;
        let shadow = vm::shadow::wanted(caps.second_level());
        let revision = u64::from(ctrl::vmcs_revision(basic));
        let has_true = ctrl::has_true_controls(basic);

        let vmcs_region = pm.alloc_page()?;
        // SAFETY: a fresh, zeroed, page-aligned page; the revision goes
        // first; this processor is in VMX operation (`enable`).
        unsafe {
            core::ptr::write_volatile(vmcs_region as *mut u32, revision as u32);
            vmclear(vmcs_region).map_err(|e| alloc::format!("vmclear: {}", e.describe()))?;
            vmptrld(vmcs_region).map_err(|e| alloc::format!("vmptrld: {}", e.describe()))?;
        }

        // Second-level translation.
        if !shadow {
            let leaf = if ept_caps & EPT_CAP_2M != 0 {
                Leaf::Huge(layout::ept_leaf_2m)
            } else {
                Leaf::Small(layout::ept_leaf_4k)
            };
            let ept_pml4 = vm::map_guest_memory(pm, gm, layout::ept_table_entry, leaf)?;
            if ept_caps & EPT_CAP_INVEPT != 0 && ept_caps & EPT_CAP_INVEPT_ALL != 0 {
                // SAFETY: in VMX operation with all-context INVEPT supported.
                unsafe { invept_all() }.map_err(|e| alloc::format!("invept: {}", e.describe()))?;
            }
            w(EPT_POINTER, layout::eptp(ept_pml4))?;
        }

        // Controls.
        let pin = fit(
            PIN_EXTERNAL_INTERRUPT_EXITING | PIN_NMI_EXITING,
            IA32_VMX_PINBASED_CTLS,
            IA32_VMX_TRUE_PINBASED_CTLS,
            has_true,
            "pin-based",
        )?;
        // SAFETY: capability MSR of a VMX-capable CPU.
        let proc_caps = unsafe {
            cpu::rdmsr(if has_true {
                IA32_VMX_TRUE_PROCBASED_CTLS
            } else {
                IA32_VMX_PROCBASED_CTLS
            })
        };
        if !ctrl::allows(proc_caps, PROC_INTERRUPT_WINDOW_EXITING) {
            return Err(String::from("no interrupt-window exiting"));
        }
        // The secondary controls exist only on some CPUs without EPT.
        let mut proc2_wanted = if shadow {
            0
        } else {
            PROC2_ENABLE_EPT | PROC2_UNRESTRICTED_GUEST
        };
        if ctrl::allows(caps.proc2, PROC2_ENABLE_RDTSCP) {
            proc2_wanted |= PROC2_ENABLE_RDTSCP;
        }
        let secondary = caps.secondary && proc2_wanted != 0;
        let mut proc_wanted =
            PROC_HLT_EXITING | PROC_UNCONDITIONAL_IO_EXITING | PROC_USE_MSR_BITMAPS;
        if secondary {
            proc_wanted |= PROC_ACTIVATE_SECONDARY;
        }
        if shadow {
            proc_wanted |= PROC_INVLPG_EXITING | PROC_CR3_LOAD_EXITING | PROC_CR3_STORE_EXITING;
        }
        let proc = fit(
            proc_wanted,
            IA32_VMX_PROCBASED_CTLS,
            IA32_VMX_TRUE_PROCBASED_CTLS,
            has_true,
            "processor-based",
        )?;
        let proc2 = ctrl::adjust(proc2_wanted, caps.proc2).map_err(|refused| {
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
        // EFER and PAT are switched by the CPU on every entry and exit
        // (every EPT-capable CPU can; others use MSR lists).
        let vmcs_switch = !shadow || caps.switch_controls;
        let (exit_switch, entry_switch) = if vmcs_switch {
            (
                EXIT_SAVE_PAT | EXIT_LOAD_HOST_PAT | EXIT_SAVE_EFER | EXIT_LOAD_HOST_EFER,
                ENTRY_LOAD_PAT | ENTRY_LOAD_EFER,
            )
        } else {
            (0, 0)
        };
        let exit_ctls = ctrl::adjust(EXIT_HOST_ADDRESS_SPACE_SIZE | exit_switch, exit_caps)
            .map_err(|refused| {
                alloc::format!("exit controls: the CPU refuses bits {refused:#x}")
            })?;
        let entry_ctls = ctrl::adjust(entry_switch, entry_caps).map_err(|refused| {
            alloc::format!("entry controls: the CPU refuses bits {refused:#x}")
        })?;

        // MSRs: all exit but the guest's own (syscall, segment bases,
        // PAT, which the VMCS switches).
        let msr_bitmap = pm.alloc_page()?;
        vm::fill_ones(msr_bitmap, 1);
        for m in msr::PASS_THROUGH.iter().chain(&[IA32_PAT]) {
            if let Some((read, write, bit)) = msr::vmx_msr_bitmap_position(*m) {
                vm::clear_bit(msr_bitmap, read, bit);
                vm::clear_bit(msr_bitmap, write, bit);
            }
        }
        w(MSR_BITMAP, msr_bitmap)?;

        w(PIN_BASED_CONTROLS, u64::from(pin))?;
        w(PROC_BASED_CONTROLS, u64::from(proc))?;
        if secondary {
            w(PROC_BASED_CONTROLS2, u64::from(proc2))?;
        }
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
        // CR0: NE is VMX's, PG switches long mode on and off; CR4: VMXE
        // is ours. Writes to those bits exit and are shadowed.
        w(CR0_GUEST_HOST_MASK, CR0_NE | msr::CR0_PG)?;
        w(CR0_READ_SHADOW, start.cr0)?;
        w(CR4_GUEST_HOST_MASK, CR4_VMXE)?;
        w(CR4_READ_SHADOW, 0)?;

        // Guest state (the host state is written where it is loaded).
        let s = &start.segments;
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
        w(GUEST_GDTR_BASE, start.gdtr.base)?;
        w(GUEST_GDTR_LIMIT, u64::from(start.gdtr.limit))?;
        w(GUEST_IDTR_BASE, start.idtr.base)?;
        w(GUEST_IDTR_LIMIT, u64::from(start.idtr.limit))?;
        w(
            GUEST_CR0,
            ctrl::guest_cr0(start.cr0, cr0_fixed0, cr0_fixed1),
        )?;
        w(GUEST_CR3, 0)?;
        w(GUEST_CR4, ctrl::fixed_cr(0, cr4_fixed0, cr4_fixed1))?;
        w(GUEST_DR7, 0x400)?;
        w(GUEST_RSP, start.rsp)?;
        w(GUEST_RIP, start.rip)?;
        w(GUEST_RFLAGS, 0x2)?;
        w(GUEST_PENDING_DEBUG, 0)?;
        w(GUEST_SYSENTER_CS, 0)?;
        w(GUEST_SYSENTER_ESP, 0)?;
        w(GUEST_SYSENTER_EIP, 0)?;
        w(GUEST_INTERRUPTIBILITY, 0)?;
        w(GUEST_ACTIVITY_STATE, 0)?;
        w(GUEST_DEBUGCTL, 0)?;
        if vmcs_switch {
            w(GUEST_EFER, 0)?;
            w(GUEST_PAT, RESET_PAT)?;
        }
        w(VMCS_LINK_POINTER, u64::MAX)?;

        let mut vcpu = VmxVcpu {
            regs: GuestRegs {
                rsi: start.rsi,
                ..GuestRegs::default()
            },
            memory: *gm,
            vmcs: vmcs_region,
            cpu: None,
            launched: false,
            entry_ctls,
            proc_ctls: proc,
            cr8: 0,
            cr0_fixed0,
            cr0_fixed1,
            cr4_fixed0,
            cr4_fixed1,
            exit_reason: 0,
            exit_qualification: 0,
            exit_instruction_len: 0,
            nmi_pending: false,
            vmcs_switch,
            shadow: None,
        };
        if shadow {
            vcpu.enable_shadow(pm, gm, start, !vmcs_switch)?;
        }
        // SAFETY: the VMCS just built, current on this processor.
        unsafe { vmclear(vmcs_region) }.map_err(|e| alloc::format!("vmclear: {}", e.describe()))?;
        Ok(vcpu)
    }

    /// Guest register `n` of a `mov` to or from a control register
    /// (register 4 is rsp, which lives in the VMCS).
    fn read_gpr(&mut self, n: u8) -> Result<u64, String> {
        match self.regs.slot(n) {
            Some(v) => Ok(*v),
            None => r(GUEST_RSP),
        }
    }

    fn write_gpr(&mut self, n: u8, value: u64) -> Result<(), String> {
        match self.regs.slot(n) {
            Some(v) => {
                *v = value;
                Ok(())
            }
            None => w(GUEST_RSP, value),
        }
    }

    /// A control-register access the CPU trapped: a `mov` to CR0 or CR4
    /// that touched a masked bit, `clts`/`lmsw`, or a CR3/CR8 access
    /// (CPUs without the TRUE controls cannot stop those exiting).
    fn cr_access(&mut self, access: CrAccess) -> Result<ExitKind, String> {
        let long_mode = self.efer() & msr::EFER_LMA != 0;
        let value = match access.kind {
            CrAccessKind::MovToCr if long_mode => self.read_gpr(access.reg)?,
            // Outside long mode the operand is 32 bits.
            CrAccessKind::MovToCr => self.read_gpr(access.reg)? & 0xffff_ffff,
            // LMSW loads PE, MP, EM and TS, but cannot clear PE.
            CrAccessKind::Lmsw(bits) => {
                let shadow = r(CR0_READ_SHADOW)?;
                (shadow & !0xe) | u64::from(bits & 0xf)
            }
            CrAccessKind::Clts => r(CR0_READ_SHADOW)? & !(1 << 3),
            CrAccessKind::MovFromCr => {
                let value = match access.cr {
                    3 => r(GUEST_CR3)?,
                    8 => self.cr8,
                    other => return Ok(ExitKind::Unhandled(alloc::format!("mov from cr{other}"))),
                };
                self.write_gpr(access.reg, value)?;
                self.skip_instruction()?;
                return Ok(ExitKind::Internal);
            }
        };
        match (access.cr, access.kind) {
            (0, _) => {
                let efer = r(GUEST_EFER)?;
                let cr4 = r(GUEST_CR4)?;
                let Some(new_efer) = msr::cr0_write(efer, cr4, value) else {
                    self.inject_exception(GP, Some(0))?;
                    return Ok(ExitKind::Internal);
                };
                w(GUEST_EFER, new_efer)?;
                self.entry_ctls = if new_efer & msr::EFER_LMA != 0 {
                    self.entry_ctls | ENTRY_IA32E_MODE
                } else {
                    self.entry_ctls & !ENTRY_IA32E_MODE
                };
                w(ENTRY_CONTROLS, u64::from(self.entry_ctls))?;
                w(CR0_READ_SHADOW, value)?;
                w(
                    GUEST_CR0,
                    ctrl::guest_cr0(value, self.cr0_fixed0, self.cr0_fixed1),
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
            (8, CrAccessKind::MovToCr) if value <= 0xf => self.cr8 = value,
            (8, CrAccessKind::MovToCr) => {
                self.inject_exception(GP, Some(0))?;
                return Ok(ExitKind::Internal);
            }
            _ => {
                return Ok(ExitKind::Unhandled(alloc::format!(
                    "access to cr{}",
                    access.cr
                )))
            }
        }
        self.load_pdptes()?;
        self.skip_instruction()?;
        Ok(ExitKind::Internal)
    }

    /// After a control register write we emulated: if the guest is now in
    /// PAE paging outside long mode, the CPU takes its four PDPTEs from
    /// the VMCS, so load them from the table CR3 points at.
    fn load_pdptes(&mut self) -> Result<(), String> {
        let pae_paging = r(GUEST_CR0)? & msr::CR0_PG != 0
            && r(GUEST_CR4)? & msr::CR4_PAE != 0
            && r(GUEST_EFER)? & msr::EFER_LMA == 0;
        if !pae_paging {
            return Ok(());
        }
        let table = r(GUEST_CR3)? & 0xffff_ffe0;
        for (i, field) in GUEST_PDPTE.iter().enumerate() {
            let gpa = table + 8 * i as u64;
            let entry = self.memory.read_u64(gpa).ok_or_else(|| {
                alloc::format!("PAE page directory pointer at {gpa:#x} is outside guest memory")
            })?;
            w(*field, entry)?;
        }
        Ok(())
    }

    /// XSETBV, which always exits: check the value as the CPU would and
    /// load it, so XCR0 is the guest's while it runs (the kernel uses no
    /// extended state itself).
    fn xsetbv(&mut self) -> Result<ExitKind, String> {
        let xcr = self.regs.rcx as u32;
        let value = (self.regs.rdx << 32) | (self.regs.rax & 0xffff_ffff);
        let leaf = cpu::cpuid(0xd, 0);
        let supported = (u64::from(leaf.edx) << 32) | u64::from(leaf.eax);
        if xcr != 0 || !msr::xcr0_valid(value, supported) {
            self.inject_exception(GP, Some(0))?;
            return Ok(ExitKind::Internal);
        }
        // SAFETY: host CR4.OSXSAVE was set by `fpu::enable_host` (the
        // guest could not execute XSETBV without XSAVE), and the value
        // passed the checks.
        unsafe { cpu::xsetbv(0, value) };
        self.skip_instruction()?;
        Ok(ExitKind::Internal)
    }
}

impl Vcpu for VmxVcpu {
    fn name(&self) -> &'static str {
        match self.shadow {
            Some(_) => "VT-x with shadow paging",
            None => "VT-x with EPT",
        }
    }

    fn regs(&mut self) -> &mut GuestRegs {
        &mut self.regs
    }

    fn load(&mut self, host: &HostCpu) -> Result<(), String> {
        // SAFETY: the VMCS was cleared when it left its last processor
        // (or at the end of `new`); this one is in VMX operation.
        unsafe { vmptrld(self.vmcs) }.map_err(|e| alloc::format!("vmptrld: {}", e.describe()))?;
        if self.cpu != Some(host.index) {
            write_host_state(host, self.vmcs_switch)?;
            self.cpu = Some(host.index);
        }
        self.launched = false;
        Ok(())
    }

    fn unload(&mut self) -> Result<(), String> {
        self.launched = false;
        // SAFETY: the VMCS is current on this processor (`load`).
        unsafe { vmclear(self.vmcs) }.map_err(|e| alloc::format!("vmclear: {}", e.describe()))
    }

    fn run(&mut self) -> Result<Exit, String> {
        self.restore_cr2();
        if self.nmi_pending && r(ENTRY_INTERRUPTION_INFO)? & INTR_VALID == 0 {
            w(ENTRY_INTERRUPTION_INFO, (2 << 8) | INTR_VALID)?;
            self.nmi_pending = false;
        }
        // SAFETY: the VMCS built in `new` is current.
        let entered = unsafe { entry::run(&mut self.regs, self.launched) };
        self.save_cr2();
        if entered.is_err() {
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
        // An event the exit cut short is delivered at the next entry
        // (the exit itself cleared the entry field).
        let vectoring = r(IDT_VECTORING_INFO)?;
        if vectoring & INTR_VALID != 0 && self.reinjects() {
            if vectoring & INTR_ERROR_VALID != 0 {
                w(ENTRY_EXCEPTION_ERROR_CODE, r(IDT_VECTORING_ERROR_CODE)?)?;
            }
            w(ENTRY_INSTRUCTION_LEN, self.exit_instruction_len)?;
            w(
                ENTRY_INTERRUPTION_INFO,
                vectoring & !INTR_VECTORING_RESERVED,
            )?;
        }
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
            0 | 14 | 28 if self.shadow.is_some() => self.shadow_exit(basic)?,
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
            7 => {
                // The guest can take an interrupt: the run loop injects it.
                self.set_interrupt_window_exit(false)?;
                ExitKind::Internal
            }
            10 => ExitKind::Cpuid,
            12 => ExitKind::Hlt,
            28 => self.cr_access(CrAccess::from_vmx(self.exit_qualification))?,
            30 => ExitKind::Io(IoAccess::from_vmx(self.exit_qualification)),
            31 => ExitKind::Msr { write: false },
            32 => ExitKind::Msr { write: true },
            55 => self.xsetbv()?,
            48 if self.exit_qualification & EPT_FETCH == 0
                && (self.exit_qualification & EPT_LINEAR_VALID == 0
                    || self.exit_qualification & EPT_TRANSLATED != 0) =>
            {
                ExitKind::Mmio {
                    gpa: r(GUEST_PHYSICAL_ADDRESS)?,
                }
            }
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
        w(GUEST_RIP, rip + self.exit_instruction_len)?;
        // The shadow of an `sti` or `mov ss` covered only the skipped
        // instruction.
        let blocking = r(GUEST_INTERRUPTIBILITY)?;
        if blocking & BLOCKING_STI_MOV_SS != 0 {
            w(GUEST_INTERRUPTIBILITY, blocking & !BLOCKING_STI_MOV_SS)?;
        }
        Ok(())
    }

    fn advance(&mut self, len: u64) -> Result<(), String> {
        self.exit_instruction_len = len;
        self.skip_instruction()
    }

    fn rsp(&self) -> u64 {
        r(GUEST_RSP).unwrap_or(0)
    }

    fn set_rsp(&mut self, value: u64) -> Result<(), String> {
        w(GUEST_RSP, value)
    }

    fn rflags(&self) -> u64 {
        r(GUEST_RFLAGS).unwrap_or(0x2)
    }

    fn set_rflags(&mut self, value: u64) -> Result<(), String> {
        w(GUEST_RFLAGS, value)
    }

    fn paging(&self) -> Paging {
        if let Some(s) = &self.shadow {
            return s.mmu().guest();
        }
        let field = |f: u64| r(f).unwrap_or(0);
        // The values the CPU translates with (the fixed bits VMX adds
        // do not change how).
        Paging {
            cr0: field(GUEST_CR0),
            cr3: field(GUEST_CR3),
            cr4: field(GUEST_CR4),
            efer: field(GUEST_EFER),
        }
    }

    fn code_location(&self) -> (u64, Mode) {
        let field = |f: u64| r(f).unwrap_or(0);
        let ar = field(GUEST_CS_AR);
        let rip = field(GUEST_RIP);
        if self.efer() & msr::EFER_LMA != 0 && ar & AR_L != 0 {
            return (rip, Mode::Bits64);
        }
        let mode = if field(GUEST_CR0) & msr::CR0_PE != 0 && ar & AR_DB != 0 {
            Mode::Bits32
        } else {
            Mode::Bits16
        };
        (field(GUEST_CS_BASE).wrapping_add(rip) & 0xffff_ffff, mode)
    }

    fn msr(&mut self, which: u32, write: Option<u64>) -> Result<MsrAccess, String> {
        if which != IA32_EFER {
            // PAT never exits: the bitmap passes it through.
            return Ok(MsrAccess::NotMine);
        }
        if self.shadow.is_some() {
            return Ok(match write {
                None => MsrAccess::Read(self.efer()),
                Some(value) => match self.shadow_efer_write(value)? {
                    Some(true) => MsrAccess::Written,
                    _ => MsrAccess::Fault,
                },
            });
        }
        let current = r(GUEST_EFER)?;
        let Some(value) = write else {
            return Ok(MsrAccess::Read(current));
        };
        let paging = r(GUEST_CR0)? & msr::CR0_PG != 0;
        Ok(match msr::efer_write(current, value, paging) {
            Some(efer) => {
                w(GUEST_EFER, efer)?;
                MsrAccess::Written
            }
            None => MsrAccess::Fault,
        })
    }

    fn reset(&mut self, start: &StartState) -> Result<(), String> {
        VmxVcpu::reset(self, start)
    }

    fn inject_exception(&mut self, vector: u8, error: Option<u32>) -> Result<(), String> {
        if let Some(done) = self.inject_real(vector) {
            return done;
        }
        let mut info = u64::from(vector) | INTR_TYPE_HW_EXCEPTION | INTR_VALID;
        // Real mode pushes no error code (and VM entry refuses one).
        if let Some(code) = error.filter(|_| r(GUEST_CR0).is_ok_and(|cr0| cr0 & msr::CR0_PE != 0)) {
            info |= INTR_ERROR_VALID;
            w(ENTRY_EXCEPTION_ERROR_CODE, u64::from(code))?;
        }
        w(ENTRY_INTERRUPTION_INFO, info)
    }

    fn inject_nmi(&mut self) -> Result<(), String> {
        self.nmi_pending = true;
        Ok(())
    }

    fn interrupts_enabled(&self) -> bool {
        r(GUEST_RFLAGS).is_ok_and(|rflags| rflags & RFLAGS_IF != 0)
    }

    fn ready_for_interrupt(&self) -> bool {
        self.interrupts_enabled()
            && r(GUEST_INTERRUPTIBILITY).is_ok_and(|b| b & BLOCKING_STI_MOV_SS == 0)
            && r(ENTRY_INTERRUPTION_INFO).is_ok_and(|info| info & INTR_VALID == 0)
    }

    fn inject_interrupt(&mut self, vector: u8) -> Result<(), String> {
        if let Some(done) = self.inject_real(vector) {
            return done;
        }
        w(
            ENTRY_INTERRUPTION_INFO,
            u64::from(vector) | INTR_TYPE_EXTERNAL | INTR_VALID,
        )
    }

    fn set_interrupt_window_exit(&mut self, on: bool) -> Result<(), String> {
        let proc = if on {
            self.proc_ctls | PROC_INTERRUPT_WINDOW_EXITING
        } else {
            self.proc_ctls & !PROC_INTERRUPT_WINDOW_EXITING
        };
        if proc != self.proc_ctls {
            self.proc_ctls = proc;
            w(PROC_BASED_CONTROLS, u64::from(proc))?;
        }
        Ok(())
    }

    fn osxsave(&self) -> bool {
        r(GUEST_CR4).is_ok_and(|cr4| cr4 & msr::CR4_OSXSAVE != 0)
    }

    fn shadow_paging(&self) -> bool {
        self.shadow.is_some()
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
            self.efer()
        ));
        if let Some(s) = &self.shadow {
            lines.push(s.mmu().describe());
        }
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
