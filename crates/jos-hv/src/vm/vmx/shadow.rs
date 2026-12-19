// SPDX-License-Identifier: BSD-3-Clause
//! VT-x without EPT, or without unrestricted guest: the Core 2 of the
//! first MacBook Airs. The guest runs on shadow tables
//! ([`crate::vm::shadow`]) and, since such a CPU only enters guests with
//! CR0.PE and CR0.PG set, real mode runs in virtual-8086 mode
//! ([`jos_hv::shadow::vm86`]).
//!
//! - **Control registers**: the CR0 and CR4 guest/host masks are all
//!   ones, so the guest reads its own values from the read shadows and
//!   every write that changes one exits; CR3 loads and stores, `invlpg`
//!   and page faults (the exception bitmap's bit 14, with a zero
//!   PFEC mask and match) exit too. The VMCS holds what the CPU runs
//!   with: PE, PG and WP forced on, CD and NW off, the shadow root in CR3,
//!   PAE (whose four PDPTEs VM entry loads from the shadow root, which
//!   sits below 4 GiB).
//! - **CR2** is not switched by VMX: a page-fault exit leaves it alone,
//!   so it is the guest's except when a fault is reflected; it is saved
//!   after every exit and put back before entry.
//! - **TLB**: without VPID every VM entry and exit flushes it, so the
//!   flushes the shadow tables ask for are already done.
//! - **EFER and PAT**: CPUs without the VMCS controls that switch them
//!   get the VM-entry MSR-load, VM-exit MSR-store and VM-exit MSR-load
//!   lists instead (one page: the guest's two entries, then the host's).
//! - **Real mode**: the guest's segments become vm86 segments (base
//!   `selector << 4`), TR points at a TSS in the last pages of guest
//!   RAM whose bitmaps let `int n` go through the real-mode interrupt
//!   table and every port reach I/O exiting, RFLAGS gets VM and IOPL 3.
//!   Every exception exits: #GP is a privileged instruction to emulate
//!   (`hlt`, `mov cr`, `lgdt`...), the others and every interrupt the
//!   hypervisor injects are delivered as real mode does, in software.
//!   Setting CR0.PE leaves vm86 mode; clearing it enters it again.

use alloc::string::String;

use jos_hv::ctrl;
use jos_hv::decode::{CrAccess, CrAccessKind};
use jos_hv::mmio::Mode;
use jos_hv::msr;
use jos_hv::seg::{Segment, StartState, TableRegister, AR_TSS_BUSY};
use jos_hv::shadow::insn::{Op, Seg};
use jos_hv::shadow::vm86::{self, Kind, RealCpu};
use jos_hv::shadow::{reflect, regs, Reflect, VECTOR_DF, VECTOR_PF};
use jos_hv::walk;

use super::vmcs::*;
use super::{r, w, write_segment, VmxVcpu, BLOCKING_STI_MOV_SS, RESET_PAT};
use crate::cpu;
use crate::mem::{self, PhysMemory};
use crate::vm::shadow::{CpuView, Emulated, Mmu, PageFault};
use crate::vm::{self, ExitKind, GuestMemory, Vcpu, GP};

const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
const RFLAGS_AC: u64 = 1 << 18;

/// Interruption types: hardware exception, software exception (`int3`,
/// `into`), NMI.
const TYPE_NMI: u64 = 2;
const TYPE_HW_EXCEPTION: u64 = 3;
const TYPE_SW_EXCEPTION: u64 = 6;

/// Where the vm86 TSS goes: this far below the end of guest RAM.
const TSS_AREA: u64 = 0x3000;
/// The host's half of the MSR-list page.
const HOST_LIST: usize = 0x100 / 8;

/// What VT-x offers for second-level translation, for the probe and
/// for building a VMCS. The MSRs read are only those the CPU has:
/// PROCBASED_CTLS2 if the secondary controls can be activated,
/// EPT_VPID_CAP if those allow EPT or VPID.
pub struct Caps {
    pub secondary: bool,
    pub proc2: u64,
    pub ept_vpid: u64,
    /// The VM-exit and VM-entry controls that switch EFER and PAT.
    pub switch_controls: bool,
}

impl Caps {
    pub fn read() -> Caps {
        // SAFETY: capability MSRs every VMX-capable CPU has. Their
        // allowed-1 halves are those of the TRUE MSRs.
        let (procs, exits, entries) = unsafe {
            (
                cpu::rdmsr(IA32_VMX_PROCBASED_CTLS),
                cpu::rdmsr(IA32_VMX_EXIT_CTLS),
                cpu::rdmsr(IA32_VMX_ENTRY_CTLS),
            )
        };
        let secondary = ctrl::allows(procs, PROC_ACTIVATE_SECONDARY);
        let proc2 = if secondary {
            // SAFETY: it exists when the secondary controls do.
            unsafe { cpu::rdmsr(IA32_VMX_PROCBASED_CTLS2) }
        } else {
            0
        };
        let ept_vpid =
            if ctrl::allows(proc2, PROC2_ENABLE_EPT) || ctrl::allows(proc2, PROC2_ENABLE_VPID) {
                // SAFETY: it exists when EPT or VPID can be enabled.
                unsafe { cpu::rdmsr(IA32_VMX_EPT_VPID_CAP) }
            } else {
                0
            };
        Caps {
            secondary,
            proc2,
            ept_vpid,
            switch_controls: ctrl::allows(
                exits,
                EXIT_SAVE_PAT | EXIT_LOAD_HOST_PAT | EXIT_SAVE_EFER | EXIT_LOAD_HOST_EFER,
            ) && ctrl::allows(entries, ENTRY_LOAD_PAT | ENTRY_LOAD_EFER),
        }
    }

    /// What is missing for EPT with unrestricted guest.
    fn missing(&self) -> Option<&'static str> {
        if !self.secondary {
            Some("secondary controls")
        } else if !ctrl::allows(self.proc2, PROC2_ENABLE_EPT) {
            Some("EPT")
        } else if !ctrl::allows(self.proc2, PROC2_UNRESTRICTED_GUEST) {
            Some("unrestricted guest")
        } else if self.ept_vpid & EPT_CAP_WALK_4 == 0 || self.ept_vpid & EPT_CAP_WB == 0 {
            Some("4-level write-back EPT")
        } else {
            None
        }
    }

    /// EPT with unrestricted guest, everything a guest needs.
    pub fn second_level(&self) -> bool {
        self.missing().is_none()
    }

    /// How guests will run, for the probe's line.
    pub fn describe(&self) -> String {
        let second = self.second_level();
        if !vm::shadow::wanted(second) {
            return String::from("EPT with unrestricted guest");
        }
        let mut text = String::from(vm::shadow::reason(second));
        if let Some(what) = self.missing() {
            text.push_str(&alloc::format!(" (no {what})"));
        }
        text.push_str(", real mode in virtual-8086 mode");
        if !self.switch_controls {
            text.push_str(", EFER and PAT through MSR lists");
        }
        text
    }
}

/// The VMCS fields of a segment register.
#[derive(Clone, Copy)]
struct Fields {
    sel: u64,
    base: u64,
    limit: u64,
    ar: u64,
}

const CS: Fields = Fields {
    sel: GUEST_CS_SEL,
    base: GUEST_CS_BASE,
    limit: GUEST_CS_LIMIT,
    ar: GUEST_CS_AR,
};
const SS: Fields = Fields {
    sel: GUEST_SS_SEL,
    base: GUEST_SS_BASE,
    limit: GUEST_SS_LIMIT,
    ar: GUEST_SS_AR,
};
const DS: Fields = Fields {
    sel: GUEST_DS_SEL,
    base: GUEST_DS_BASE,
    limit: GUEST_DS_LIMIT,
    ar: GUEST_DS_AR,
};
const ES: Fields = Fields {
    sel: GUEST_ES_SEL,
    base: GUEST_ES_BASE,
    limit: GUEST_ES_LIMIT,
    ar: GUEST_ES_AR,
};
const FS: Fields = Fields {
    sel: GUEST_FS_SEL,
    base: GUEST_FS_BASE,
    limit: GUEST_FS_LIMIT,
    ar: GUEST_FS_AR,
};
const GS: Fields = Fields {
    sel: GUEST_GS_SEL,
    base: GUEST_GS_BASE,
    limit: GUEST_GS_LIMIT,
    ar: GUEST_GS_AR,
};
const TR: Fields = Fields {
    sel: GUEST_TR_SEL,
    base: GUEST_TR_BASE,
    limit: GUEST_TR_LIMIT,
    ar: GUEST_TR_AR,
};
/// The segment registers vm86 mode changes, and what they are in
/// protected mode.
const SEGMENTS: [(Fields, Kind); 6] = [
    (CS, Kind::Code),
    (SS, Kind::Stack),
    (DS, Kind::Data),
    (ES, Kind::Data),
    (FS, Kind::Data),
    (GS, Kind::Data),
];

fn read_segment(f: Fields) -> Result<Segment, String> {
    Ok(Segment {
        selector: r(f.sel)? as u16,
        base: r(f.base)?,
        limit: r(f.limit)? as u32,
        ar: r(f.ar)? as u32,
    })
}

fn put_segment(f: Fields, seg: &Segment) -> Result<(), String> {
    write_segment(seg, f.sel, f.base, f.limit, f.ar)
}

fn seg_field(seg: Seg) -> u64 {
    match seg {
        Seg::Es => GUEST_ES_BASE,
        Seg::Cs => GUEST_CS_BASE,
        Seg::Ss => GUEST_SS_BASE,
        Seg::Ds => GUEST_DS_BASE,
        Seg::Fs => GUEST_FS_BASE,
        Seg::Gs => GUEST_GS_BASE,
    }
}

/// Entry `i` of the MSR list at `area`: the MSR, then its value.
fn list_entry(area: u64, i: usize, msr: u32, value: u64) {
    // SAFETY: the list page is ours, identity-mapped; entries are 16
    // bytes, the index (with 32 reserved zero bits) then the value.
    unsafe {
        *mem::slot(area, 2 * i) = u64::from(msr);
        *mem::slot(area, 2 * i + 1) = value;
    }
}

/// What vm86 mode hides of the guest's real-mode state.
#[derive(Clone, Copy)]
struct Hidden {
    /// The guest's IOPL (the CPU runs with 3).
    iopl: u64,
    /// The guest's TR (the CPU runs with the vm86 TSS).
    tr: Segment,
}

/// A virtual CPU's shadow paging and vm86 state.
pub struct VmxShadow {
    mmu: Mmu,
    memory: GuestMemory,
    /// The guest's CR2, while the CPU is not running it.
    cr2: u64,
    vm86: Option<Hidden>,
    /// Guest-physical address of the vm86 TSS.
    tss: u64,
    /// The MSR-list page, on CPUs without the EFER and PAT controls.
    lists: Option<u64>,
}

impl VmxShadow {
    pub fn mmu(&self) -> &Mmu {
        &self.mmu
    }

    pub fn reset(&mut self, cr0: u64) -> Result<(), String> {
        self.mmu.reset(cr0)?;
        self.cr2 = 0;
        self.vm86 = None;
        Ok(())
    }
}

impl VmxVcpu {
    /// Turn shadow paging on for a VMCS built for it, with the guest in
    /// `start`; `lists` switches EFER and PAT through MSR lists.
    pub(super) fn enable_shadow(
        &mut self,
        pm: &mut PhysMemory,
        gm: &GuestMemory,
        start: &StartState,
        lists: bool,
    ) -> Result<(), String> {
        w(CR0_GUEST_HOST_MASK, u64::MAX)?;
        w(CR4_GUEST_HOST_MASK, u64::MAX)?;
        // Every page fault exits: (error & 0) == 0.
        w(PF_ERROR_MASK, 0)?;
        w(PF_ERROR_MATCH, 0)?;
        w(CR3_TARGET_COUNT, 0)?;
        // Before the shadow pool takes what is left.
        let lists = if lists {
            let page = pm.alloc_page()?;
            let host = page + 8 * HOST_LIST as u64;
            list_entry(page, 0, IA32_EFER, 0);
            list_entry(page, 1, IA32_PAT, RESET_PAT);
            // SAFETY: architectural MSRs.
            unsafe {
                list_entry(host, 0, IA32_EFER, cpu::rdmsr(IA32_EFER));
                list_entry(host, 1, IA32_PAT, cpu::rdmsr(IA32_PAT));
            }
            w(ENTRY_MSR_LOAD_ADDR, page)?;
            w(EXIT_MSR_STORE_ADDR, page)?;
            w(EXIT_MSR_LOAD_ADDR, host)?;
            w(ENTRY_MSR_LOAD_COUNT, 2)?;
            w(EXIT_MSR_STORE_COUNT, 2)?;
            w(EXIT_MSR_LOAD_COUNT, 2)?;
            Some(page)
        } else {
            None
        };
        let tss = gm
            .size
            .checked_sub(TSS_AREA)
            .ok_or("guest memory too small for the vm86 TSS")?;
        self.shadow = Some(VmxShadow {
            mmu: Mmu::new(pm, gm, start.cr0)?,
            memory: *gm,
            cr2: cpu::read_cr2(),
            vm86: None,
            tss,
            lists,
        });
        self.sync_shadow()
    }

    /// The VMCS from the guest's paging registers and mode: vm86 mode
    /// in and out, CR0, CR3, CR4, EFER, the exception bitmap.
    pub(super) fn sync_shadow(&mut self) -> Result<(), String> {
        let Some(s) = &self.shadow else {
            return Ok(());
        };
        let real = s.mmu.guest().cr0 & msr::CR0_PE == 0;
        match (real, s.vm86) {
            (true, None) => self.enter_vm86()?,
            (false, Some(hidden)) => self.leave_vm86(hidden)?,
            _ => {}
        }
        let Some(s) = &mut self.shadow else {
            return Ok(());
        };
        // No VPID: entries and exits flush the TLB already.
        s.mmu.take_flush();
        let guest = s.mmu.guest();
        let in_vm86 = s.vm86.is_some();
        let (cr0, cr4) = if in_vm86 {
            (vm86::hw_cr0(s.mmu.hw_cr0()), vm86::hw_cr4(s.mmu.hw_cr4()))
        } else {
            (s.mmu.hw_cr0(), s.mmu.hw_cr4())
        };
        let efer = s.mmu.hw_efer();
        let root = s.mmu.hw_cr3();
        if let Some(page) = s.lists {
            list_entry(page, 0, IA32_EFER, efer);
        } else {
            w(GUEST_EFER, efer)?;
        }
        w(
            GUEST_CR0,
            ctrl::fixed_cr(
                (cr0 | msr::CR0_PE) & !(CR0_CD | CR0_NW),
                self.cr0_fixed0,
                self.cr0_fixed1,
            ),
        )?;
        w(CR0_READ_SHADOW, guest.cr0)?;
        w(
            GUEST_CR4,
            ctrl::fixed_cr(cr4 | CR4_VMXE, self.cr4_fixed0, self.cr4_fixed1),
        )?;
        w(CR4_READ_SHADOW, guest.cr4)?;
        w(GUEST_CR3, root)?;
        w(
            EXCEPTION_BITMAP,
            if in_vm86 {
                u64::from(u32::MAX)
            } else {
                1 << VECTOR_PF
            },
        )?;
        self.entry_ctls = if efer & msr::EFER_LMA != 0 {
            self.entry_ctls | ENTRY_IA32E_MODE
        } else {
            self.entry_ctls & !ENTRY_IA32E_MODE
        };
        w(ENTRY_CONTROLS, u64::from(self.entry_ctls))
    }

    /// The guest cleared CR0.PE (or starts in real mode): run it in vm86
    /// mode.
    fn enter_vm86(&mut self) -> Result<(), String> {
        let Some(s) = &mut self.shadow else {
            return Ok(());
        };
        for (f, _) in SEGMENTS {
            let seg = read_segment(f)?;
            let v = vm86::vm86_segment(&seg).ok_or_else(|| {
                alloc::format!(
                    "real mode with segment base {:#x} (unreal mode) needs unrestricted guest",
                    seg.base
                )
            })?;
            put_segment(f, &v)?;
        }
        let tr = read_segment(TR)?;
        if !vm86::install_tss(&mut s.memory, s.tss) {
            return Err(alloc::format!("no room for the vm86 TSS at {:#x}", s.tss));
        }
        put_segment(
            TR,
            &Segment {
                selector: 0,
                base: s.tss,
                limit: (vm86::TSS_SIZE - 1) as u32,
                ar: AR_TSS_BUSY,
            },
        )?;
        let (rflags, iopl) = vm86::enter_flags(r(GUEST_RFLAGS)?);
        w(GUEST_RFLAGS, rflags)?;
        s.vm86 = Some(Hidden { iopl, tr });
        Ok(())
    }

    /// The guest set CR0.PE: back to protected mode, segments as real
    /// mode left them.
    fn leave_vm86(&mut self, hidden: Hidden) -> Result<(), String> {
        for (f, kind) in SEGMENTS {
            put_segment(f, &vm86::protected_segment(&read_segment(f)?, kind))?;
        }
        put_segment(TR, &hidden.tr)?;
        w(
            GUEST_RFLAGS,
            vm86::guest_flags(r(GUEST_RFLAGS)?, hidden.iopl),
        )?;
        if let Some(s) = &mut self.shadow {
            s.vm86 = None;
        }
        Ok(())
    }

    /// Is the guest in real mode, run as vm86 mode?
    fn in_vm86(&self) -> bool {
        self.shadow.as_ref().is_some_and(|s| s.vm86.is_some())
    }

    /// Should an event an exit cut short be injected again? Not in vm86
    /// mode: the hypervisor delivers every event there itself, so the only
    /// one the CPU can be delivering is an `int n`, which simply runs
    /// again.
    pub(super) fn reinjects(&self) -> bool {
        !self.in_vm86()
    }

    /// Before VM entry: the guest's CR2 into the CPU.
    pub(super) fn restore_cr2(&self) {
        if let Some(s) = &self.shadow {
            if cpu::read_cr2() != s.cr2 {
                cpu::write_cr2(s.cr2);
            }
        }
    }

    /// After VM exit: the guest's CR2 out of the CPU.
    pub(super) fn save_cr2(&mut self) {
        if let Some(s) = &mut self.shadow {
            s.cr2 = cpu::read_cr2();
        }
    }

    /// The guest's EFER.
    pub(super) fn efer(&self) -> u64 {
        match &self.shadow {
            Some(s) => s.mmu.guest().efer,
            None => r(GUEST_EFER).unwrap_or(0),
        }
    }

    /// `wrmsr EFER` in shadow mode (`None` if not in shadow mode):
    /// `false` for a #GP.
    pub(super) fn shadow_efer_write(&mut self, value: u64) -> Result<Option<bool>, String> {
        let Some(s) = &mut self.shadow else {
            return Ok(None);
        };
        let ok = s.mmu.write_efer(value);
        self.sync_shadow()?;
        Ok(Some(ok))
    }

    /// An exit shadow paging asks for: an exception or NMI (reason 0),
    /// `invlpg` (14), a control-register access (28).
    pub(super) fn shadow_exit(&mut self, reason: u16) -> Result<ExitKind, String> {
        match reason {
            0 => {
                let info = r(EXIT_INTERRUPTION_INFO)?;
                let kind = (info >> 8) & 7;
                let vector = info as u8;
                match (kind, vector) {
                    (TYPE_NMI, _) => Ok(ExitKind::Interrupt),
                    (_, VECTOR_PF) => self.page_fault(),
                    (TYPE_HW_EXCEPTION, GP) if self.in_vm86() => self.vm86_privileged(),
                    _ if self.in_vm86() => {
                        // A trap or fault of real-mode code: `int3` and
                        // `into` return past themselves.
                        let past = if kind == TYPE_SW_EXCEPTION {
                            self.exit_instruction_len
                        } else {
                            0
                        };
                        self.deliver_real(vector, past)
                    }
                    _ => Ok(ExitKind::Unhandled(alloc::format!(
                        "guest exception, interruption info {info:#x}"
                    ))),
                }
            }
            14 => {
                if let Some(s) = &mut self.shadow {
                    s.mmu.invlpg(self.exit_qualification);
                }
                self.skip_instruction()?;
                Ok(ExitKind::Internal)
            }
            _ => self.shadow_cr_access(CrAccess::from_vmx(self.exit_qualification)),
        }
    }

    /// A control-register access: CR0 and CR4 writes, CR3 loads and
    /// stores, `clts`, `lmsw`; CR8 is the usual business.
    fn shadow_cr_access(&mut self, access: CrAccess) -> Result<ExitKind, String> {
        if access.cr == 8 {
            return self.cr_access(access);
        }
        let long_mode = self.efer() & msr::EFER_LMA != 0;
        let write = match access.kind {
            CrAccessKind::MovToCr if long_mode => Some(self.read_gpr(access.reg)?),
            CrAccessKind::MovToCr => Some(self.read_gpr(access.reg)? & 0xffff_ffff),
            _ => None,
        };
        let Some(s) = &mut self.shadow else {
            return Err(String::from("control-register exit without shadow paging"));
        };
        let guest = s.mmu.guest();
        let ok = match (access.kind, write) {
            (CrAccessKind::MovToCr, Some(value)) => s.mmu.write_cr(access.cr, value)?,
            (CrAccessKind::MovFromCr, _) if access.cr == 3 => {
                self.write_gpr(access.reg, guest.cr3)?;
                self.skip_instruction()?;
                return Ok(ExitKind::Internal);
            }
            (CrAccessKind::Clts, _) => s.mmu.write_cr(0, regs::clts(guest.cr0))?,
            (CrAccessKind::Lmsw(bits), _) => s.mmu.write_cr(0, regs::lmsw(guest.cr0, bits))?,
            _ => {
                return Ok(ExitKind::Unhandled(alloc::format!(
                    "{:?} of cr{} with shadow paging",
                    access.kind,
                    access.cr
                )))
            }
        };
        if !ok {
            self.inject_exception(GP, Some(0))?;
            return Ok(ExitKind::Internal);
        }
        self.sync_shadow()?;
        self.skip_instruction()?;
        Ok(ExitKind::Internal)
    }

    /// A page fault: fill the shadow tables, emulate device memory, or
    /// hand the fault to the guest.
    fn page_fault(&mut self) -> Result<ExitKind, String> {
        let va = self.exit_qualification;
        let error = r(EXIT_INTERRUPTION_ERROR_CODE)? as u32;
        let cpl = (r(GUEST_SS_AR)? >> 5) & 3;
        let smap_override = cpl < 3 && r(GUEST_RFLAGS)? & RFLAGS_AC != 0;
        let vectoring = r(IDT_VECTORING_INFO)?;
        let delivering = vectoring & INTR_VALID != 0;
        let in_vm86 = self.in_vm86();
        let Some(s) = &mut self.shadow else {
            return Err(String::from("page fault exit without shadow paging"));
        };
        let error = match s.mmu.page_fault(va, error, smap_override)? {
            PageFault::Retry => return Ok(ExitKind::Internal),
            PageFault::Mmio { gpa } if !delivering => return Ok(ExitKind::Mmio { gpa }),
            PageFault::Mmio { gpa } => {
                return Err(alloc::format!(
                    "device memory at {gpa:#x} touched while delivering event {vectoring:#x}"
                ))
            }
            PageFault::Reflect { .. } if in_vm86 => {
                return Err(alloc::format!("page fault at {va:#x} in real mode"))
            }
            PageFault::Reflect { error } => error,
        };
        let exception =
            (delivering && (vectoring >> 8) & 7 == TYPE_HW_EXCEPTION).then_some(vectoring as u8);
        let (vector, error) = match reflect(VECTOR_PF, exception) {
            Reflect::Deliver => (VECTOR_PF, error),
            Reflect::DoubleFault => (VECTOR_DF, 0),
            Reflect::Shutdown => return Ok(ExitKind::TripleFault),
        };
        s.cr2 = va;
        w(ENTRY_EXCEPTION_ERROR_CODE, u64::from(error))?;
        w(
            ENTRY_INTERRUPTION_INFO,
            u64::from(vector) | INTR_TYPE_HW_EXCEPTION | INTR_ERROR_VALID | INTR_VALID,
        )?;
        Ok(ExitKind::Internal)
    }

    /// #GP in vm86 mode: a privileged instruction real mode may run, or
    /// a real #GP (a segment limit, say), which real mode delivers.
    fn vm86_privileged(&mut self) -> Result<ExitKind, String> {
        let code = self.code_location();
        let (linear, _) = code;
        let Some(s) = &self.shadow else {
            return Err(String::from("vm86 exit without shadow paging"));
        };
        let Ok(insn) = s.mmu.fetch((linear, Mode::Bits16)) else {
            return self.deliver_real(GP, 0);
        };
        let len = u64::from(insn.len);
        match insn.op {
            Op::Hlt => {
                self.exit_instruction_len = len;
                return Ok(ExitKind::Hlt);
            }
            Op::Rdmsr | Op::Wrmsr => {
                self.exit_instruction_len = len;
                return Ok(ExitKind::Msr {
                    write: insn.op == Op::Wrmsr,
                });
            }
            Op::CacheFlush => {}
            Op::Lgdt(m) | Op::Lidt(m) => {
                let regs = self.regs;
                let rsp = r(GUEST_RSP)?;
                let get = |n: u8| {
                    let mut regs = regs;
                    regs.slot(n).map_or(rsp, |v| *v)
                };
                let seg_base = |seg: Seg| r(seg_field(seg)).unwrap_or(0);
                let at = m.linear(Mode::Bits16, &get, linear.wrapping_add(len), &seg_base);
                let mut bytes = [0u8; 6];
                if walk::read_virtual(&s.memory, &s.mmu.guest(), at, &mut bytes) != bytes.len() {
                    return Err(alloc::format!("lgdt/lidt operand at {at:#x} is not RAM"));
                }
                let table: TableRegister = vm86::table_register(bytes, insn.size);
                let (base, limit) = if matches!(insn.op, Op::Lgdt(_)) {
                    (GUEST_GDTR_BASE, GUEST_GDTR_LIMIT)
                } else {
                    (GUEST_IDTR_BASE, GUEST_IDTR_LIMIT)
                };
                w(base, table.base)?;
                w(limit, u64::from(table.limit))?;
            }
            _ => {
                let mut rsp = r(GUEST_RSP)?;
                let seg_base = |seg: Seg| r(seg_field(seg)).unwrap_or(0);
                let Some(s) = &mut self.shadow else {
                    return Err(String::from("vm86 exit without shadow paging"));
                };
                let done = s.mmu.execute(
                    &insn,
                    &mut CpuView {
                        regs: &mut self.regs,
                        rsp: &mut rsp,
                        code: (linear, Mode::Bits16),
                        seg_base: &seg_base,
                    },
                )?;
                w(GUEST_RSP, rsp)?;
                if done == Emulated::GeneralProtection {
                    return self.deliver_real(GP, 0);
                }
                self.sync_shadow()?;
            }
        }
        self.advance(len)?;
        Ok(ExitKind::Internal)
    }

    /// Deliver interrupt or exception `vector` to real-mode code, as the
    /// CPU would in real mode, returning `past` bytes beyond the
    /// current instruction.
    fn deliver_real(&mut self, vector: u8, past: u64) -> Result<ExitKind, String> {
        let Some(s) = &self.shadow else {
            return Err(String::from("vm86 delivery without shadow paging"));
        };
        let Some(hidden) = s.vm86 else {
            return Err(String::from("vm86 delivery outside vm86 mode"));
        };
        let rflags = r(GUEST_RFLAGS)?;
        let rsp = r(GUEST_RSP)?;
        let cpu = RealCpu {
            cs: r(GUEST_CS_SEL)? as u16,
            ip: r(GUEST_RIP)?.wrapping_add(past) as u16,
            ss_base: r(GUEST_SS_BASE)?,
            sp: rsp as u16,
            flags: vm86::guest_flags(rflags, hidden.iopl) as u16,
            ivt: TableRegister {
                base: r(GUEST_IDTR_BASE)?,
                limit: r(GUEST_IDTR_LIMIT)? as u32,
            },
        };
        let mut memory = s.memory;
        let Some(to) = vm86::deliver(&mut memory, &cpu, vector) else {
            return Ok(ExitKind::TripleFault);
        };
        w(GUEST_CS_SEL, u64::from(to.cs))?;
        w(GUEST_CS_BASE, u64::from(to.cs) << 4)?;
        w(GUEST_RIP, u64::from(to.ip))?;
        w(GUEST_RSP, (rsp & !0xffff) | u64::from(to.sp))?;
        w(GUEST_RFLAGS, vm86::delivered_flags(rflags))?;
        let blocking = r(GUEST_INTERRUPTIBILITY)?;
        if blocking & BLOCKING_STI_MOV_SS != 0 {
            w(GUEST_INTERRUPTIBILITY, blocking & !BLOCKING_STI_MOV_SS)?;
        }
        Ok(ExitKind::Internal)
    }

    /// Inject `vector` into a vm86 guest (`None` outside vm86 mode).
    pub(super) fn inject_real(&mut self, vector: u8) -> Option<Result<(), String>> {
        if !self.in_vm86() {
            return None;
        }
        Some(match self.deliver_real(vector, 0) {
            Ok(ExitKind::TripleFault) => Err(alloc::format!(
                "real-mode delivery of vector {vector} failed (the guest would shut down)"
            )),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        })
    }
}
