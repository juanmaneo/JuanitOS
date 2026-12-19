// SPDX-License-Identifier: BSD-3-Clause
//! A guest's floating-point and vector registers (x87, SSE, AVX and
//! whatever else XSAVE manages) and its XCR0. Neither VMRUN nor a VM
//! entry or exit switches them: the guest uses the processor's own, and
//! the kernel (built soft-float) never touches them. Each vCPU owns its
//! state; when a processor switches between vCPUs, the outgoing one's
//! registers are saved ([`Fpu::save`]) and the incoming one's
//! restored ([`Fpu::load`]).
//!
//! With XSAVE, every component the processor has is saved and restored
//! (XCR0 is set to all of them around the instruction), so nothing of a
//! VM's state is left behind for the next, even in a component it has
//! not enabled. Without XSAVE (Core 2), FXSAVE covers x87 and SSE.

use alloc::string::String;
use core::arch::asm;

use jos_hv::layout::PAGE;

use crate::cpu;
use crate::mem::PhysMemory;

const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXSAVE: u64 = 1 << 18;
/// The reset values of the x87 control word and of MXCSR, at their
/// offsets in the FXSAVE (and XSAVE legacy) area.
const FCW_RESET: u16 = 0x037f;
const MXCSR_OFFSET: u64 = 24;
const MXCSR_RESET: u32 = 0x1f80;
/// XCR0 at reset: x87 only.
const XCR0_RESET: u64 = 1;

fn has_xsave() -> bool {
    cpu::cpuid(1, 0).ecx & (1 << 26) != 0
}

/// Every state component this processor has, as XCR0 bits.
fn all_components() -> u64 {
    let leaf = cpu::cpuid(0xd, 0);
    (u64::from(leaf.edx) << 32) | u64::from(leaf.eax)
}

/// Turn on, on this processor, what saving and restoring the guests'
/// registers needs: CR4.OSFXSR, and CR4.OSXSAVE where there is XSAVE
/// (which also lets the VMX backend run XSETBV for its guest).
pub fn enable_host() {
    let xsave = if has_xsave() { CR4_OSXSAVE } else { 0 };
    // SAFETY: both bits only enable instructions; the kernel uses none
    // of the state they cover.
    unsafe { cpu::write_cr4(cpu::read_cr4() | CR4_OSFXSR | xsave) };
}

fn xgetbv() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: CR4.OSXSAVE is set (`enable_host`) whenever XSAVE is used.
    unsafe {
        asm!("xgetbv", in("ecx") 0, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    };
    (u64::from(hi) << 32) | u64::from(lo)
}

/// One vCPU's registers, while another vCPU (or none) has the processor.
pub struct Fpu {
    /// The XSAVE or FXSAVE area: page-aligned, in this vCPU's frames.
    area: u64,
    xsave: bool,
    /// The guest's XCR0.
    xcr0: u64,
}

impl Fpu {
    /// The registers as at reset, in pages from `pm`.
    pub fn new(pm: &mut PhysMemory) -> Result<Self, String> {
        let xsave = has_xsave();
        let bytes = if xsave {
            u64::from(cpu::cpuid(0xd, 0).ecx)
        } else {
            512
        };
        let area = pm.alloc_zeroed(bytes.div_ceil(PAGE).max(1), PAGE)?;
        // With XSAVE the x87 registers come out of an all-zero header in
        // their initial state anyway, but MXCSR is loaded from the area
        // whenever SSE or AVX is restored.
        // SAFETY: the area is ours, zeroed and at least 512 bytes long.
        unsafe {
            core::ptr::write_volatile(area as *mut u16, FCW_RESET);
            core::ptr::write_volatile((area + MXCSR_OFFSET) as *mut u32, MXCSR_RESET);
        }
        Ok(Fpu {
            area,
            xsave,
            xcr0: XCR0_RESET,
        })
    }

    /// Return the saved state and the current processor to x87 reset.
    pub fn reset(&mut self) {
        let bytes = if self.xsave {
            u64::from(cpu::cpuid(0xd, 0).ecx)
        } else {
            512
        };
        // SAFETY: the area is owned, aligned, and at least 512 bytes.
        unsafe {
            core::ptr::write_bytes(self.area as *mut u8, 0, bytes as usize);
            core::ptr::write_volatile(self.area as *mut u16, FCW_RESET);
            core::ptr::write_volatile((self.area + MXCSR_OFFSET) as *mut u32, MXCSR_RESET);
        }
        self.xcr0 = XCR0_RESET;
        self.load();
    }

    /// Put the VM's registers on this processor, before it runs here.
    pub fn load(&self) {
        if self.xsave {
            let all = all_components();
            // SAFETY: `all` is what the processor supports, the guest's
            // XCR0 passed the checks when it was set (by the guest
            // itself or by the VMX backend), and the area is a valid
            // standard-form XSAVE area, 64-byte aligned.
            unsafe {
                cpu::xsetbv(0, all);
                asm!(
                    "xrstor64 [{}]",
                    in(reg) self.area,
                    in("eax") all as u32,
                    in("edx") (all >> 32) as u32,
                    options(nostack, preserves_flags)
                );
                cpu::xsetbv(0, self.xcr0);
            }
        } else {
            // SAFETY: a 16-byte aligned FXSAVE area of ours, with a
            // valid MXCSR.
            unsafe { asm!("fxrstor64 [{}]", in(reg) self.area, options(nostack, preserves_flags)) };
        }
    }

    /// Take the VM's registers off this processor, after it ran here.
    pub fn save(&mut self) {
        if self.xsave {
            self.xcr0 = xgetbv();
            let all = all_components();
            // SAFETY: as in `load`.
            unsafe {
                cpu::xsetbv(0, all);
                asm!(
                    "xsave64 [{}]",
                    in(reg) self.area,
                    in("eax") all as u32,
                    in("edx") (all >> 32) as u32,
                    options(nostack, preserves_flags)
                );
            }
        } else {
            // SAFETY: as in `load`.
            unsafe { asm!("fxsave64 [{}]", in(reg) self.area, options(nostack, preserves_flags)) };
        }
    }
}
