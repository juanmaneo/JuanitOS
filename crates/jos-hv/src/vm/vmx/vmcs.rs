// SPDX-License-Identifier: BSD-3-Clause
//! VMCS field encodings (Intel SDM vol. 3, appendix B) and the VMX
//! instructions that read and write them. Every instruction reports
//! failure in RFLAGS: CF for "no current VMCS", ZF for an error whose
//! number is in the VM-instruction error field.

use alloc::string::String;
use core::arch::asm;

// 16-bit fields.
pub const GUEST_ES_SEL: u64 = 0x0800;
pub const GUEST_CS_SEL: u64 = 0x0802;
pub const GUEST_SS_SEL: u64 = 0x0804;
pub const GUEST_DS_SEL: u64 = 0x0806;
pub const GUEST_FS_SEL: u64 = 0x0808;
pub const GUEST_GS_SEL: u64 = 0x080a;
pub const GUEST_LDTR_SEL: u64 = 0x080c;
pub const GUEST_TR_SEL: u64 = 0x080e;
pub const HOST_ES_SEL: u64 = 0x0c00;
pub const HOST_CS_SEL: u64 = 0x0c02;
pub const HOST_SS_SEL: u64 = 0x0c04;
pub const HOST_DS_SEL: u64 = 0x0c06;
pub const HOST_FS_SEL: u64 = 0x0c08;
pub const HOST_GS_SEL: u64 = 0x0c0a;
pub const HOST_TR_SEL: u64 = 0x0c0c;

// 64-bit fields.
pub const MSR_BITMAP: u64 = 0x2004;
pub const EXIT_MSR_STORE_ADDR: u64 = 0x2006;
pub const EXIT_MSR_LOAD_ADDR: u64 = 0x2008;
pub const ENTRY_MSR_LOAD_ADDR: u64 = 0x200a;
pub const TSC_OFFSET: u64 = 0x2010;
pub const EPT_POINTER: u64 = 0x201a;
pub const VMCS_LINK_POINTER: u64 = 0x2800;
pub const GUEST_DEBUGCTL: u64 = 0x2802;
pub const GUEST_PAT: u64 = 0x2804;
pub const GUEST_EFER: u64 = 0x2806;
/// The four PDPTEs of PAE paging, 0x280a, 0x280c, 0x280e, 0x2810.
pub const GUEST_PDPTE: [u64; 4] = [0x280a, 0x280c, 0x280e, 0x2810];
pub const HOST_PAT: u64 = 0x2c00;
pub const HOST_EFER: u64 = 0x2c02;

// 32-bit control fields.
pub const PIN_BASED_CONTROLS: u64 = 0x4000;
pub const PROC_BASED_CONTROLS: u64 = 0x4002;
pub const EXCEPTION_BITMAP: u64 = 0x4004;
pub const PF_ERROR_MASK: u64 = 0x4006;
pub const PF_ERROR_MATCH: u64 = 0x4008;
pub const CR3_TARGET_COUNT: u64 = 0x400a;
pub const EXIT_CONTROLS: u64 = 0x400c;
pub const EXIT_MSR_STORE_COUNT: u64 = 0x400e;
pub const EXIT_MSR_LOAD_COUNT: u64 = 0x4010;
pub const ENTRY_CONTROLS: u64 = 0x4012;
pub const ENTRY_MSR_LOAD_COUNT: u64 = 0x4014;
pub const ENTRY_INTERRUPTION_INFO: u64 = 0x4016;
pub const ENTRY_EXCEPTION_ERROR_CODE: u64 = 0x4018;
pub const ENTRY_INSTRUCTION_LEN: u64 = 0x401a;
pub const PROC_BASED_CONTROLS2: u64 = 0x401e;

// 32-bit read-only fields.
pub const VM_INSTRUCTION_ERROR: u64 = 0x4400;
pub const EXIT_REASON: u64 = 0x4402;
pub const EXIT_INTERRUPTION_INFO: u64 = 0x4404;
pub const EXIT_INTERRUPTION_ERROR_CODE: u64 = 0x4406;
pub const IDT_VECTORING_INFO: u64 = 0x4408;
pub const IDT_VECTORING_ERROR_CODE: u64 = 0x440a;
pub const EXIT_INSTRUCTION_LEN: u64 = 0x440c;

// 32-bit guest fields.
pub const GUEST_ES_LIMIT: u64 = 0x4800;
pub const GUEST_CS_LIMIT: u64 = 0x4802;
pub const GUEST_SS_LIMIT: u64 = 0x4804;
pub const GUEST_DS_LIMIT: u64 = 0x4806;
pub const GUEST_FS_LIMIT: u64 = 0x4808;
pub const GUEST_GS_LIMIT: u64 = 0x480a;
pub const GUEST_LDTR_LIMIT: u64 = 0x480c;
pub const GUEST_TR_LIMIT: u64 = 0x480e;
pub const GUEST_GDTR_LIMIT: u64 = 0x4810;
pub const GUEST_IDTR_LIMIT: u64 = 0x4812;
pub const GUEST_ES_AR: u64 = 0x4814;
pub const GUEST_CS_AR: u64 = 0x4816;
pub const GUEST_SS_AR: u64 = 0x4818;
pub const GUEST_DS_AR: u64 = 0x481a;
pub const GUEST_FS_AR: u64 = 0x481c;
pub const GUEST_GS_AR: u64 = 0x481e;
pub const GUEST_LDTR_AR: u64 = 0x4820;
pub const GUEST_TR_AR: u64 = 0x4822;
pub const GUEST_INTERRUPTIBILITY: u64 = 0x4824;
pub const GUEST_ACTIVITY_STATE: u64 = 0x4826;
pub const GUEST_SYSENTER_CS: u64 = 0x482a;
pub const HOST_SYSENTER_CS: u64 = 0x4c00;

// Natural-width control fields.
pub const CR0_GUEST_HOST_MASK: u64 = 0x6000;
pub const CR4_GUEST_HOST_MASK: u64 = 0x6002;
pub const CR0_READ_SHADOW: u64 = 0x6004;
pub const CR4_READ_SHADOW: u64 = 0x6006;

// Natural-width read-only fields.
pub const EXIT_QUALIFICATION: u64 = 0x6400;
pub const GUEST_PHYSICAL_ADDRESS: u64 = 0x2400;

// Natural-width guest fields.
pub const GUEST_CR0: u64 = 0x6800;
pub const GUEST_CR3: u64 = 0x6802;
pub const GUEST_CR4: u64 = 0x6804;
pub const GUEST_ES_BASE: u64 = 0x6806;
pub const GUEST_CS_BASE: u64 = 0x6808;
pub const GUEST_SS_BASE: u64 = 0x680a;
pub const GUEST_DS_BASE: u64 = 0x680c;
pub const GUEST_FS_BASE: u64 = 0x680e;
pub const GUEST_GS_BASE: u64 = 0x6810;
pub const GUEST_LDTR_BASE: u64 = 0x6812;
pub const GUEST_TR_BASE: u64 = 0x6814;
pub const GUEST_GDTR_BASE: u64 = 0x6816;
pub const GUEST_IDTR_BASE: u64 = 0x6818;
pub const GUEST_DR7: u64 = 0x681a;
pub const GUEST_RSP: u64 = 0x681c;
pub const GUEST_RIP: u64 = 0x681e;
pub const GUEST_RFLAGS: u64 = 0x6820;
pub const GUEST_PENDING_DEBUG: u64 = 0x6822;
pub const GUEST_SYSENTER_ESP: u64 = 0x6824;
pub const GUEST_SYSENTER_EIP: u64 = 0x6826;

// Natural-width host fields.
pub const HOST_CR0: u64 = 0x6c00;
pub const HOST_CR3: u64 = 0x6c02;
pub const HOST_CR4: u64 = 0x6c04;
pub const HOST_FS_BASE: u64 = 0x6c06;
pub const HOST_GS_BASE: u64 = 0x6c08;
pub const HOST_TR_BASE: u64 = 0x6c0a;
pub const HOST_GDTR_BASE: u64 = 0x6c0c;
pub const HOST_IDTR_BASE: u64 = 0x6c0e;
pub const HOST_SYSENTER_ESP: u64 = 0x6c10;
pub const HOST_SYSENTER_EIP: u64 = 0x6c12;
pub const HOST_RIP: u64 = 0x6c16;

// Capability MSRs.
pub const IA32_FEATURE_CONTROL: u32 = 0x3a;
pub const IA32_VMX_BASIC: u32 = 0x480;
pub const IA32_VMX_PINBASED_CTLS: u32 = 0x481;
pub const IA32_VMX_PROCBASED_CTLS: u32 = 0x482;
pub const IA32_VMX_EXIT_CTLS: u32 = 0x483;
pub const IA32_VMX_ENTRY_CTLS: u32 = 0x484;
pub const IA32_VMX_CR0_FIXED0: u32 = 0x486;
pub const IA32_VMX_CR0_FIXED1: u32 = 0x487;
pub const IA32_VMX_CR4_FIXED0: u32 = 0x488;
pub const IA32_VMX_CR4_FIXED1: u32 = 0x489;
pub const IA32_VMX_PROCBASED_CTLS2: u32 = 0x48b;
pub const IA32_VMX_EPT_VPID_CAP: u32 = 0x48c;
pub const IA32_VMX_TRUE_PINBASED_CTLS: u32 = 0x48d;
pub const IA32_VMX_TRUE_PROCBASED_CTLS: u32 = 0x48e;
pub const IA32_VMX_TRUE_EXIT_CTLS: u32 = 0x48f;
pub const IA32_VMX_TRUE_ENTRY_CTLS: u32 = 0x490;
pub const IA32_PAT: u32 = 0x277;
pub const IA32_EFER: u32 = 0xc000_0080;
pub const IA32_FS_BASE: u32 = 0xc000_0100;
pub const IA32_GS_BASE: u32 = 0xc000_0101;
pub const IA32_SYSENTER_CS: u32 = 0x174;
pub const IA32_SYSENTER_ESP: u32 = 0x175;
pub const IA32_SYSENTER_EIP: u32 = 0x176;

// Control bits.
pub const PIN_EXTERNAL_INTERRUPT_EXITING: u32 = 1 << 0;
pub const PIN_NMI_EXITING: u32 = 1 << 3;
pub const PROC_INTERRUPT_WINDOW_EXITING: u32 = 1 << 2;
pub const PROC_HLT_EXITING: u32 = 1 << 7;
pub const PROC_INVLPG_EXITING: u32 = 1 << 9;
pub const PROC_CR3_LOAD_EXITING: u32 = 1 << 15;
pub const PROC_CR3_STORE_EXITING: u32 = 1 << 16;
pub const PROC_UNCONDITIONAL_IO_EXITING: u32 = 1 << 24;
pub const PROC_USE_MSR_BITMAPS: u32 = 1 << 28;
pub const PROC_ACTIVATE_SECONDARY: u32 = 1 << 31;
pub const PROC2_ENABLE_EPT: u32 = 1 << 1;
pub const PROC2_ENABLE_RDTSCP: u32 = 1 << 3;
pub const PROC2_ENABLE_VPID: u32 = 1 << 5;
pub const PROC2_UNRESTRICTED_GUEST: u32 = 1 << 7;
pub const EXIT_HOST_ADDRESS_SPACE_SIZE: u32 = 1 << 9;
pub const EXIT_SAVE_PAT: u32 = 1 << 18;
pub const EXIT_LOAD_HOST_PAT: u32 = 1 << 19;
pub const EXIT_SAVE_EFER: u32 = 1 << 20;
pub const EXIT_LOAD_HOST_EFER: u32 = 1 << 21;
pub const ENTRY_IA32E_MODE: u32 = 1 << 9;
pub const ENTRY_LOAD_PAT: u32 = 1 << 14;
pub const ENTRY_LOAD_EFER: u32 = 1 << 15;

/// VM-entry interruption information: external interrupt or hardware
/// exception, error code valid, valid. The IDT-vectoring information
/// of an exit has the same layout plus bit 12, which entry refuses.
pub const INTR_TYPE_EXTERNAL: u64 = 0;
pub const INTR_TYPE_HW_EXCEPTION: u64 = 3 << 8;
pub const INTR_VECTORING_RESERVED: u64 = 1 << 12;
pub const INTR_ERROR_VALID: u64 = 1 << 11;
pub const INTR_VALID: u64 = 1 << 31;

/// IA32_FEATURE_CONTROL: lock, VMXON allowed outside SMX.
pub const FEATURE_CONTROL_LOCK: u64 = 1 << 0;
pub const FEATURE_CONTROL_VMXON_OUTSIDE_SMX: u64 = 1 << 2;
/// CR4.VMXE.
pub const CR4_VMXE: u64 = 1 << 13;
/// IA32_VMX_EPT_VPID_CAP: 4-level walk, write-back, INVEPT, all-context INVEPT.
pub const EPT_CAP_WALK_4: u64 = 1 << 6;
pub const EPT_CAP_WB: u64 = 1 << 14;
/// EPT page-directory entries may map 2 MiB pages.
pub const EPT_CAP_2M: u64 = 1 << 16;
pub const EPT_CAP_INVEPT: u64 = 1 << 20;
pub const EPT_CAP_INVEPT_ALL: u64 = 1 << 26;

/// Why a VMX instruction failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmxError {
    /// CF: no current VMCS, or an invalid operand.
    Invalid,
    /// ZF: the error number from the VM-instruction error field.
    Valid(u32),
}

impl VmxError {
    pub fn describe(self) -> String {
        match self {
            VmxError::Invalid => String::from("VMfailInvalid"),
            VmxError::Valid(n) => alloc::format!("VMfailValid({n}: {})", instruction_error_name(n)),
        }
    }
}

fn instruction_error_name(n: u32) -> &'static str {
    match n {
        1 => "VMCALL in VMX root",
        2 => "VMCLEAR with invalid address",
        3 => "VMCLEAR with VMXON pointer",
        4 => "VMLAUNCH with non-clear VMCS",
        5 => "VMRESUME with non-launched VMCS",
        6 => "VMRESUME after VMXOFF",
        7 => "VM entry with invalid control fields",
        8 => "VM entry with invalid host-state fields",
        9 => "VMPTRLD with invalid address",
        10 => "VMPTRLD with VMXON pointer",
        11 => "VMPTRLD with incorrect VMCS revision",
        12 => "VMREAD/VMWRITE of unsupported field",
        13 => "VMWRITE to read-only field",
        15 => "VMXON in VMX root",
        _ => "other",
    }
}

fn check(flags: u64) -> Result<(), VmxError> {
    const CF: u64 = 1;
    const ZF: u64 = 1 << 6;
    if flags & CF != 0 {
        return Err(VmxError::Invalid);
    }
    if flags & ZF != 0 {
        let n: u64;
        // SAFETY: there is a current VMCS (ZF says the error is in it).
        unsafe {
            asm!("vmread {v}, {f}", f = in(reg) VM_INSTRUCTION_ERROR, v = out(reg) n, options(nomem, nostack));
        }
        return Err(VmxError::Valid(n as u32));
    }
    Ok(())
}

/// # Safety
/// `region` is a VMXON region with the revision identifier written;
/// CR4.VMXE is set and the fixed CR0/CR4 bits are right.
pub unsafe fn vmxon(region: u64) -> Result<(), VmxError> {
    let flags: u64;
    asm!("vmxon [{r}]", "pushfq", "pop {f}", r = in(reg) &region, f = out(reg) flags, options(nostack));
    check(flags)
}

/// # Safety
/// In VMX operation; `vmcs` is a VMCS region.
pub unsafe fn vmclear(vmcs: u64) -> Result<(), VmxError> {
    let flags: u64;
    asm!("vmclear [{r}]", "pushfq", "pop {f}", r = in(reg) &vmcs, f = out(reg) flags, options(nostack));
    check(flags)
}

/// # Safety
/// In VMX operation; `vmcs` is a cleared VMCS region.
pub unsafe fn vmptrld(vmcs: u64) -> Result<(), VmxError> {
    let flags: u64;
    asm!("vmptrld [{r}]", "pushfq", "pop {f}", r = in(reg) &vmcs, f = out(reg) flags, options(nostack));
    check(flags)
}

/// # Safety
/// A VMCS is current.
pub unsafe fn vmread(field: u64) -> Result<u64, VmxError> {
    let value: u64;
    let flags: u64;
    asm!("vmread {v}, {f}", "pushfq", "pop {fl}", f = in(reg) field, v = out(reg) value, fl = out(reg) flags, options(nostack));
    check(flags).map(|()| value)
}

/// # Safety
/// A VMCS is current.
pub unsafe fn vmwrite(field: u64, value: u64) -> Result<(), VmxError> {
    let flags: u64;
    asm!("vmwrite {f}, {v}", "pushfq", "pop {fl}", f = in(reg) field, v = in(reg) value, fl = out(reg) flags, options(nostack));
    check(flags)
}

/// Invalidate all EPT-derived translations (INVEPT type 2).
///
/// # Safety
/// In VMX operation, with all-context INVEPT supported.
pub unsafe fn invept_all() -> Result<(), VmxError> {
    let descriptor: [u64; 2] = [0, 0];
    let flags: u64;
    asm!("invept {t}, [{d}]", "pushfq", "pop {f}", t = in(reg) 2u64, d = in(reg) descriptor.as_ptr(), f = out(reg) flags, options(nostack));
    check(flags)
}
