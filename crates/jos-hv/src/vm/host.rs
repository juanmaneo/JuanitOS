// SPDX-License-Identifier: BSD-3-Clause
//! A processor as a host of virtual CPUs, and the guest state that no
//! vendor switch covers.
//!
//! Every processor that runs guests turns the extensions on for itself
//! once ([`enable`]): SVM wants a host save area per processor and keeps
//! the host's FS/GS/TR and syscall MSRs in a page of its own (VMSAVE);
//! VMX wants one VMXON region per processor. Any virtual CPU can then be
//! loaded on it ([`crate::vm::Vcpu::load`]), run, and unloaded again for
//! another processor to take.
//!
//! [`Unswitched`] is what stays on the processor across a VM entry and
//! exit and so must be moved by hand when a processor changes VMs: the
//! debug address registers on both vendors, and on VMX also DR6, CR2 and
//! the syscall MSRs the guest owns (the VMCS has no fields for them).
//! TSC_AUX (RDTSCP's value) is the guest's on both.

use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;

use jos_hv::msr;
use jos_hv::Vendor;

use crate::arch::gdt;
use crate::cpu;
use crate::mem::PhysMemory;
use crate::vm::{fpu, svm, vmx};

/// DR6 at reset.
const DR6_RESET: u64 = 0xffff_0ff0;

/// What a processor needs to host guests, once it is [`enable`]d.
pub struct HostCpu {
    /// The processor's number for the scheduler.
    pub index: usize,
    pub gdt: gdt::Loaded,
    pub cr3: u64,
    /// SVM: the host save area (VM_HSAVE_PA). VMX: the VMXON region.
    pub area: u64,
    /// SVM: the host state VMSAVE took (restored by VMLOAD after every
    /// run). Unused on VMX.
    pub save: u64,
}

/// A processor's pages, taken from the kernel's memory before the
/// processor starts.
#[derive(Debug, Clone, Copy)]
pub struct HostPages {
    area: u64,
    save: u64,
}

impl HostPages {
    pub fn alloc(pm: &mut PhysMemory) -> Result<Self, &'static str> {
        Ok(HostPages {
            area: pm.alloc_page()?,
            save: pm.alloc_page()?,
        })
    }
}

/// Make this processor, number `index`, with `gdt` loaded and the
/// kernel's `cr3`, a host for `vendor`'s virtual CPUs. Run once on every
/// processor, after [`crate::vm::probe`].
pub fn enable(
    vendor: Vendor,
    pages: HostPages,
    index: usize,
    gdt: gdt::Loaded,
    cr3: u64,
) -> Result<HostCpu, String> {
    let host = HostCpu {
        index,
        gdt,
        cr3,
        area: pages.area,
        save: pages.save,
    };
    fpu::enable_host();
    match vendor {
        Vendor::Intel => vmx::enable(&host)?,
        _ => svm::enable(&host),
    }
    Ok(host)
}

/// Does the processor have TSC_AUX (it has RDTSCP)?
fn has_tsc_aux() -> bool {
    cpu::cpuid(0x8000_0000, 0).eax >= 0x8000_0001 && cpu::cpuid(0x8000_0001, 0).edx & (1 << 27) != 0
}

/// A guest's share of the processor that VM entries and exits leave in
/// place: saved when its VM leaves a processor, restored when it comes
/// back.
pub struct Unswitched {
    msrs: Vec<(u32, u64)>,
    dr: [u64; 4],
    /// VMX only: DR6 and CR2 (SVM's VMCB holds them).
    dr6_cr2: Option<(u64, u64)>,
}

impl Unswitched {
    /// The reset values for `vendor`'s guests.
    pub fn new(vendor: Vendor) -> Self {
        let mut list = Vec::new();
        if vendor == Vendor::Intel {
            // No CSTAR: Intel has no compatibility-mode SYSCALL.
            list.extend([msr::STAR, msr::LSTAR, msr::SFMASK, msr::KERNEL_GS_BASE]);
        }
        if has_tsc_aux() {
            list.push(msr::TSC_AUX);
        }
        Unswitched {
            msrs: list.into_iter().map(|m| (m, 0)).collect(),
            dr: [0; 4],
            dr6_cr2: (vendor == Vendor::Intel).then_some((DR6_RESET, 0)),
        }
    }

    /// Put the guest's values on this processor.
    pub fn restore(&self) {
        let [dr0, dr1, dr2, dr3] = self.dr;
        // SAFETY: the MSRs exist (listed in `new` for this processor
        // family) and hold values the guest itself wrote, which the CPU
        // accepted; the host's DR7 disables every breakpoint, so the
        // addresses are inert while the host runs; the kernel never
        // takes a page fault, so CR2 is nobody else's.
        unsafe {
            for (m, v) in &self.msrs {
                cpu::wrmsr(*m, *v);
            }
            asm!(
                "mov dr0, {}",
                "mov dr1, {}",
                "mov dr2, {}",
                "mov dr3, {}",
                in(reg) dr0, in(reg) dr1, in(reg) dr2, in(reg) dr3,
                options(nomem, nostack, preserves_flags)
            );
            if let Some((dr6, cr2)) = self.dr6_cr2 {
                asm!(
                    "mov dr6, {}",
                    "mov cr2, {}",
                    in(reg) dr6, in(reg) cr2,
                    options(nomem, nostack, preserves_flags)
                );
            }
        }
    }

    /// Take the guest's values off this processor.
    pub fn save(&mut self) {
        // SAFETY: as in `restore`; reading has no side effects.
        unsafe {
            for (m, v) in &mut self.msrs {
                *v = cpu::rdmsr(*m);
            }
            let (dr0, dr1, dr2, dr3): (u64, u64, u64, u64);
            asm!(
                "mov {}, dr0",
                "mov {}, dr1",
                "mov {}, dr2",
                "mov {}, dr3",
                out(reg) dr0, out(reg) dr1, out(reg) dr2, out(reg) dr3,
                options(nomem, nostack, preserves_flags)
            );
            self.dr = [dr0, dr1, dr2, dr3];
            if self.dr6_cr2.is_some() {
                let (dr6, cr2): (u64, u64);
                asm!(
                    "mov {}, dr6",
                    "mov {}, cr2",
                    out(reg) dr6, out(reg) cr2,
                    options(nomem, nostack, preserves_flags)
                );
                self.dr6_cr2 = Some((dr6, cr2));
            }
        }
    }
}
