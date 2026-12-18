// SPDX-License-Identifier: BSD-3-Clause
//! The VMCB (AMD APM vol. 2, appendix B): a 4 KiB page whose first
//! kilobyte is the control area (intercepts, exit codes, nested paging)
//! and whose second kilobyte, at offset 0x400, is the guest state-save
//! area. It is read and written in place through its physical address.

// Control area.
pub const INTERCEPT_MISC1: u64 = 0x00c;
pub const INTERCEPT_MISC2: u64 = 0x010;
pub const IOPM_BASE_PA: u64 = 0x040;
pub const MSRPM_BASE_PA: u64 = 0x048;
pub const GUEST_ASID: u64 = 0x058;
/// A byte: what to flush from the TLB at the next VMRUN.
pub const TLB_CONTROL: u64 = 0x05c;
pub const V_INTR: u64 = 0x060;
pub const INTERRUPT_SHADOW: u64 = 0x068;
pub const EXITCODE: u64 = 0x070;
pub const EXITINFO1: u64 = 0x078;
pub const EXITINFO2: u64 = 0x080;
pub const EXITINTINFO: u64 = 0x088;
pub const NP_ENABLE: u64 = 0x090;
pub const EVENTINJ: u64 = 0x0a8;
pub const N_CR3: u64 = 0x0b0;
pub const NRIP: u64 = 0x0c8;

// V_INTR: a virtual interrupt request (V_IRQ) at the highest priority,
// whatever the guest's TPR; V_INTR_MASKING makes the guest's RFLAGS.IF
// mask only virtual interrupts, the host's the physical ones.
pub const V_IRQ: u64 = 1 << 8;
pub const V_INTR_PRIO_MAX: u64 = 0xf << 16;
pub const V_IGN_TPR: u64 = 1 << 20;
pub const V_INTR_MASKING: u64 = 1 << 24;

// EVENTINJ and EXITINTINFO: vector, type (bits 10:8), error code valid,
// valid, error code.
pub const EVENT_TYPE_INTR: u64 = 0;
pub const EVENT_TYPE_EXCEPTION: u64 = 3 << 8;
pub const EVENT_ERROR_VALID: u64 = 1 << 11;
pub const EVENT_VALID: u64 = 1 << 31;

// TLB_CONTROL: flush everything; flush this guest's ASID only (with
// FlushByAsid, CPUID 8000_000A EDX bit 6).
pub const TLB_FLUSH_ALL: u8 = 1;
pub const TLB_FLUSH_ASID: u8 = 3;

// INTERCEPT_MISC1 bits.
pub const INTERCEPT_INTR: u32 = 1 << 0;
pub const INTERCEPT_NMI: u32 = 1 << 1;
pub const INTERCEPT_SMI: u32 = 1 << 2;
pub const INTERCEPT_INIT: u32 = 1 << 3;
pub const INTERCEPT_VINTR: u32 = 1 << 4;
pub const INTERCEPT_CPUID: u32 = 1 << 18;
pub const INTERCEPT_INVD: u32 = 1 << 22;
pub const INTERCEPT_HLT: u32 = 1 << 24;
pub const INTERCEPT_IOIO: u32 = 1 << 27;
pub const INTERCEPT_MSR: u32 = 1 << 28;
pub const INTERCEPT_SHUTDOWN: u32 = 1 << 31;

// INTERCEPT_MISC2 bits: every SVM instruction, so a guest cannot nest.
pub const INTERCEPT_VMRUN: u32 = 1 << 0;
pub const INTERCEPT_VMMCALL: u32 = 1 << 1;
pub const INTERCEPT_VMLOAD: u32 = 1 << 2;
pub const INTERCEPT_VMSAVE: u32 = 1 << 3;
pub const INTERCEPT_STGI: u32 = 1 << 4;
pub const INTERCEPT_CLGI: u32 = 1 << 5;
pub const INTERCEPT_SKINIT: u32 = 1 << 6;

// Exit codes.
pub const EXIT_INTR: u64 = 0x60;
pub const EXIT_NMI: u64 = 0x61;
pub const EXIT_VINTR: u64 = 0x64;
pub const EXIT_CPUID: u64 = 0x72;
pub const EXIT_HLT: u64 = 0x78;
pub const EXIT_IOIO: u64 = 0x7b;
pub const EXIT_MSR: u64 = 0x7c;
pub const EXIT_SHUTDOWN: u64 = 0x7f;
pub const EXIT_NPF: u64 = 0x400;
pub const EXIT_INVALID: u64 = u64::MAX;

// State-save area: segments are 16 bytes (selector, attrib, limit, base).
pub const SEG_ES: u64 = 0x400;
pub const SEG_CS: u64 = 0x410;
pub const SEG_SS: u64 = 0x420;
pub const SEG_DS: u64 = 0x430;
pub const SEG_FS: u64 = 0x440;
pub const SEG_GS: u64 = 0x450;
pub const SEG_GDTR: u64 = 0x460;
pub const SEG_LDTR: u64 = 0x470;
pub const SEG_IDTR: u64 = 0x480;
pub const SEG_TR: u64 = 0x490;
pub const SEG_SELECTOR: u64 = 0;
pub const SEG_ATTRIB: u64 = 2;
pub const SEG_LIMIT: u64 = 4;
pub const SEG_BASE: u64 = 8;
pub const CPL: u64 = 0x4cb;
pub const EFER: u64 = 0x4d0;
pub const CR4: u64 = 0x548;
pub const CR3: u64 = 0x550;
pub const CR0: u64 = 0x558;
pub const DR7: u64 = 0x560;
pub const DR6: u64 = 0x568;
pub const RFLAGS: u64 = 0x570;
pub const RIP: u64 = 0x578;
pub const RSP: u64 = 0x5d8;
pub const RAX: u64 = 0x5f8;
pub const G_PAT: u64 = 0x668;

// MSRs.
pub const MSR_EFER: u32 = 0xc000_0080;
pub const MSR_VM_CR: u32 = 0xc001_0114;
pub const MSR_VM_HSAVE_PA: u32 = 0xc001_0117;
pub const EFER_SVME: u64 = 1 << 12;
pub const VM_CR_SVMDIS: u64 = 1 << 4;

/// Read a field of the VMCB at `vmcb` (physical = virtual address).
///
/// # Safety
/// `vmcb` is the VMCB page and `offset + size_of::<T>()` lies in it.
pub unsafe fn read<T: Copy>(vmcb: u64, offset: u64) -> T {
    core::ptr::read_volatile((vmcb + offset) as *const T)
}

/// Write a field of the VMCB.
///
/// # Safety
/// As [`read`].
pub unsafe fn write<T: Copy>(vmcb: u64, offset: u64, value: T) {
    core::ptr::write_volatile((vmcb + offset) as *mut T, value)
}
