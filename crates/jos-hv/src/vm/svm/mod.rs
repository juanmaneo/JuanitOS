// SPDX-License-Identifier: BSD-3-Clause
//! AMD-V: SVM enabled in EFER, a host save area, one VMCB, nested page
//! tables over the guest's memory, and the guest started in real mode
//! (SVM has always run real-mode guests natively).
//!
//! Every I/O port and every MSR is intercepted through all-ones
//! permission maps, so the guest's view of devices is entirely what
//! [`crate::vm`] emulates.

mod entry;
mod vmcb;

use alloc::string::String;
use alloc::vec::Vec;

use jos_hv::decode::{self, IoAccess};
use jos_hv::layout::{self, GUEST_ENTRY_IP, GUEST_STACK_SP, PAGE};
use jos_hv::seg::{Segment, Segments};

use self::vmcb::*;
use crate::cpu;
use crate::mem::PhysMemory;
use crate::vm::{self, Exit, ExitKind, GuestMemory, GuestRegs, Vcpu};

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
    if features.edx & 1 == 0 {
        return Err(String::from("no nested paging"));
    }
    Ok(alloc::vec![alloc::format!(
        "SVM revision {}, {} ASIDs, nested paging{}",
        features.eax & 0xff,
        features.ebx,
        if features.edx & (1 << 3) != 0 {
            ", next-RIP save"
        } else {
            ""
        }
    )])
}

pub struct SvmVcpu {
    regs: GuestRegs,
    vmcb: u64,
    host_vmcb: u64,
    has_nrip: bool,
    exit_code: u64,
    exit_info1: u64,
    exit_info2: u64,
}

/// Fill `pages` pages at `phys` with ones (an all-intercepting bitmap).
fn fill_ones(phys: u64, pages: u64) {
    let len = usize::try_from(pages * PAGE).unwrap_or(0);
    // SAFETY: the pages were just allocated for this and are identity-mapped.
    unsafe { core::ptr::write_bytes(phys as *mut u8, 0xff, len) };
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
    /// Enable SVM, build the nested page tables and the VMCB.
    pub fn new(pm: &mut PhysMemory, gm: &GuestMemory) -> Result<Self, String> {
        let hsave = pm.alloc_page()?;
        let host_vmcb = pm.alloc_page()?;
        let vmcb = pm.alloc_page()?;
        // I/O permission map: 64 Ki ports = 8 KiB of bits, plus a page the
        // CPU may read past the end. MSR permission map: 8 KiB.
        let iopm = pm.alloc_zeroed(3, PAGE)?;
        let msrpm = pm.alloc_zeroed(2, PAGE)?;
        fill_ones(iopm, 3);
        fill_ones(msrpm, 2);

        // SAFETY: probe() passed, so the MSRs exist; hsave is ours.
        unsafe {
            cpu::wrmsr(MSR_EFER, cpu::rdmsr(MSR_EFER) | EFER_SVME);
            cpu::wrmsr(MSR_VM_HSAVE_PA, hsave);
            // The host's FS/GS/TR/LDTR and syscall MSRs, restored after
            // every run.
            core::arch::asm!("vmsave rax", in("rax") host_vmcb, options(nostack));
        }

        let npt_pml4 = vm::map_guest_memory(pm, gm, layout::npt_table_entry, layout::npt_leaf_4k)?;
        let has_nrip = cpu::cpuid(0x8000_000a, 0).edx & (1 << 3) != 0;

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
            write::<u32>(vmcb, GUEST_ASID, 1);
            write::<u64>(vmcb, NP_ENABLE, 1);
            write::<u64>(vmcb, N_CR3, npt_pml4);

            let s = Segments::real_mode_start();
            write_segment(vmcb, SEG_ES, &s.es);
            write_segment(vmcb, SEG_CS, &s.cs);
            write_segment(vmcb, SEG_SS, &s.ss);
            write_segment(vmcb, SEG_DS, &s.ds);
            write_segment(vmcb, SEG_FS, &s.fs);
            write_segment(vmcb, SEG_GS, &s.gs);
            write_segment(vmcb, SEG_TR, &s.tr);
            write_segment(vmcb, SEG_LDTR, &s.ldtr);
            write::<u32>(vmcb, SEG_GDTR + SEG_LIMIT, 0xffff);
            write::<u32>(vmcb, SEG_IDTR + SEG_LIMIT, 0xffff);
            write::<u8>(vmcb, CPL, 0);
            // VMRUN insists on SVME in the guest's EFER; the guest never
            // sees it since every MSR is intercepted.
            write::<u64>(vmcb, EFER, EFER_SVME);
            // Reset CR0: CD, NW, ET.
            write::<u64>(vmcb, CR0, 0x6000_0010);
            write::<u64>(vmcb, CR3, 0);
            write::<u64>(vmcb, CR4, 0);
            write::<u64>(vmcb, DR7, 0x400);
            write::<u64>(vmcb, DR6, 0xffff_0ff0);
            write::<u64>(vmcb, RFLAGS, 0x2);
            write::<u64>(vmcb, RIP, GUEST_ENTRY_IP);
            write::<u64>(vmcb, RSP, GUEST_STACK_SP);
            write::<u64>(vmcb, RAX, 0);
            // The power-on PAT: WB, WT, UC-, UC, twice.
            write::<u64>(vmcb, G_PAT, 0x0007_0406_0007_0406);
        }

        Ok(SvmVcpu {
            regs: GuestRegs::default(),
            vmcb,
            host_vmcb,
            has_nrip,
            exit_code: 0,
            exit_info1: 0,
            exit_info2: 0,
        })
    }

    fn field(&self, offset: u64) -> u64 {
        // SAFETY: the VMCB is ours and `offset` a documented 64-bit field.
        unsafe { read::<u64>(self.vmcb, offset) }
    }
}

impl Vcpu for SvmVcpu {
    fn name(&self) -> &'static str {
        "AMD-V"
    }

    fn regs(&mut self) -> &mut GuestRegs {
        &mut self.regs
    }

    fn run(&mut self) -> Result<Exit, String> {
        // SAFETY: the VMCB built in `new`, with the host state saved there.
        unsafe {
            write::<u64>(self.vmcb, RAX, self.regs.rax);
            entry::run(self.vmcb, &mut self.regs, self.host_vmcb);
            self.regs.rax = read::<u64>(self.vmcb, RAX);
        }
        let code = self.field(EXITCODE);
        self.exit_code = code;
        self.exit_info1 = self.field(EXITINFO1);
        self.exit_info2 = self.field(EXITINFO2);
        let name = decode::svm_exit_name(code);
        let kind = match code {
            EXIT_INTR | EXIT_NMI => ExitKind::Interrupt,
            EXIT_CPUID => ExitKind::Cpuid,
            EXIT_HLT => ExitKind::Hlt,
            EXIT_IOIO => ExitKind::Io(IoAccess::from_svm(self.exit_info1)),
            EXIT_MSR => ExitKind::Msr {
                write: self.exit_info1 & 1 != 0,
            },
            EXIT_SHUTDOWN => ExitKind::TripleFault,
            EXIT_NPF => ExitKind::Unhandled(alloc::format!(
                "nested page fault at guest-physical {:#x} (error {:#x})",
                self.exit_info2,
                self.exit_info1
            )),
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
        // SAFETY: the VMCB is ours.
        unsafe { write::<u64>(self.vmcb, RIP, next) };
        Ok(())
    }

    fn describe(&self) -> Vec<String> {
        // SAFETY: the VMCB is ours.
        let sel = |at: u64| unsafe { read::<u16>(self.vmcb, at + SEG_SELECTOR) };
        alloc::vec![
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
        ]
    }
}
