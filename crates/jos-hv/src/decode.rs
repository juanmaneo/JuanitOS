// SPDX-License-Identifier: BSD-3-Clause
//! What a VM exit means. Intel reports the cause in the exit reason and
//! the exit qualification (SDM vol. 3, 28.2.1); AMD in EXITCODE and
//! EXITINFO1/2 of the VMCB (APM vol. 2, appendix C). Both are decoded
//! into the same small structures.

/// An `in`/`out` instruction the guest executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoAccess {
    pub port: u16,
    /// Operand size in bytes: 1, 2 or 4.
    pub size: u8,
    /// `in` (device to guest) rather than `out`.
    pub input: bool,
    /// A string instruction (`ins`/`outs`).
    pub string: bool,
    /// With a `rep` prefix.
    pub rep: bool,
}

impl IoAccess {
    /// Intel: exit qualification of exit reason 30 (I/O instruction).
    pub fn from_vmx(qualification: u64) -> Self {
        IoAccess {
            port: (qualification >> 16) as u16,
            size: ((qualification & 7) as u8).wrapping_add(1),
            input: qualification & (1 << 3) != 0,
            string: qualification & (1 << 4) != 0,
            rep: qualification & (1 << 5) != 0,
        }
    }

    /// AMD: EXITINFO1 of exit code 0x7B (IOIO).
    pub fn from_svm(info1: u64) -> Self {
        let size = if info1 & (1 << 4) != 0 {
            1
        } else if info1 & (1 << 5) != 0 {
            2
        } else {
            4
        };
        IoAccess {
            port: (info1 >> 16) as u16,
            size,
            input: info1 & 1 != 0,
            string: info1 & (1 << 2) != 0,
            rep: info1 & (1 << 3) != 0,
        }
    }

    /// The operand mask for the access size.
    pub fn mask(&self) -> u64 {
        match self.size {
            1 => 0xff,
            2 => 0xffff,
            _ => 0xffff_ffff,
        }
    }
}

/// Which way a control-register access went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrAccessKind {
    /// `mov crN, reg`.
    MovToCr,
    /// `mov reg, crN`.
    MovFromCr,
    Clts,
    /// `lmsw` with the 16-bit source operand.
    Lmsw(u16),
}

/// Intel: exit qualification of exit reason 28 (control-register access).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrAccess {
    pub cr: u8,
    pub kind: CrAccessKind,
    /// The general-purpose register (0 = rax ... 15 = r15) of a mov.
    pub reg: u8,
}

impl CrAccess {
    pub fn from_vmx(qualification: u64) -> Self {
        let kind = match (qualification >> 4) & 3 {
            0 => CrAccessKind::MovToCr,
            1 => CrAccessKind::MovFromCr,
            2 => CrAccessKind::Clts,
            _ => CrAccessKind::Lmsw((qualification >> 16) as u16),
        };
        CrAccess {
            cr: (qualification & 0xf) as u8,
            kind,
            reg: ((qualification >> 8) & 0xf) as u8,
        }
    }
}

/// The name of an Intel basic exit reason (SDM vol. 3, appendix C).
pub fn vmx_exit_name(reason: u16) -> &'static str {
    match reason {
        0 => "exception or NMI",
        1 => "external interrupt",
        2 => "triple fault",
        3 => "INIT signal",
        4 => "start-up IPI",
        7 => "interrupt window",
        8 => "NMI window",
        9 => "task switch",
        10 => "CPUID",
        12 => "HLT",
        13 => "INVD",
        14 => "INVLPG",
        15 => "RDPMC",
        16 => "RDTSC",
        18 => "VMCALL",
        19..=27 => "VMX instruction",
        28 => "control-register access",
        29 => "MOV DR",
        30 => "I/O instruction",
        31 => "RDMSR",
        32 => "WRMSR",
        33 => "VM-entry failure: guest state",
        34 => "VM-entry failure: MSR loading",
        36 => "MWAIT",
        37 => "monitor trap flag",
        39 => "MONITOR",
        40 => "PAUSE",
        41 => "VM-entry failure: machine check",
        43 => "TPR below threshold",
        44 => "APIC access",
        46 => "GDTR/IDTR access",
        47 => "LDTR/TR access",
        48 => "EPT violation",
        49 => "EPT misconfiguration",
        50 => "INVEPT",
        51 => "RDTSCP",
        52 => "preemption timer",
        53 => "INVVPID",
        54 => "WBINVD",
        55 => "XSETBV",
        57 => "RDRAND",
        58 => "INVPCID",
        _ => "other",
    }
}

/// The name of an AMD exit code (APM vol. 2, appendix C).
pub fn svm_exit_name(code: u64) -> &'static str {
    match code {
        0x00 => "CR0 read",
        0x03 => "CR3 read",
        0x04 => "CR4 read",
        0x01..=0x0f => "CR read",
        0x10 => "CR0 write",
        0x13 => "CR3 write",
        0x14 => "CR4 write",
        0x11..=0x1f => "CR write",
        0x20..=0x2f => "DR read",
        0x30..=0x3f => "DR write",
        0x4e => "page fault",
        0x40..=0x5f => "exception",
        0x60 => "physical interrupt",
        0x61 => "NMI",
        0x62 => "SMI",
        0x63 => "INIT",
        0x64 => "virtual interrupt",
        0x65 => "CR0 selective write",
        0x6e => "RDTSC",
        0x6f => "RDPMC",
        0x72 => "CPUID",
        0x75 => "INVD",
        0x76 => "PAUSE",
        0x78 => "HLT",
        0x79 => "INVLPG",
        0x7a => "INVLPGA",
        0x7b => "I/O instruction",
        0x7c => "MSR access",
        0x7d => "task switch",
        0x7f => "shutdown (triple fault)",
        0x80 => "VMRUN",
        0x81 => "VMMCALL",
        0x82 => "VMLOAD",
        0x83 => "VMSAVE",
        0x84 => "STGI",
        0x85 => "CLGI",
        0x86 => "SKINIT",
        0x87 => "RDTSCP",
        0x89 => "WBINVD",
        0x8a => "MONITOR",
        0x8b => "MWAIT",
        0x8d => "XSETBV",
        0x400 => "nested page fault",
        0xffff_ffff_ffff_ffff => "VMRUN failed: invalid VMCB",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn io_from_vmx() {
        // out dx, al with dx = 0x3f8: size 1, output, not string, no rep.
        let q = 0x3f8u64 << 16;
        let io = IoAccess::from_vmx(q);
        assert_eq!(io.port, 0x3f8);
        assert_eq!(io.size, 1);
        assert!(!io.input && !io.string && !io.rep);
        assert_eq!(io.mask(), 0xff);
        // rep insw from port 0x1f0.
        let q = (0x1f0u64 << 16) | 1 | (1 << 3) | (1 << 4) | (1 << 5);
        let io = IoAccess::from_vmx(q);
        assert_eq!(io.size, 2);
        assert!(io.input && io.string && io.rep);
        assert_eq!(io.mask(), 0xffff);
        assert_eq!(IoAccess::from_vmx(3).size, 4);
        assert_eq!(IoAccess::from_vmx(3).mask(), 0xffff_ffff);
    }

    #[test]
    fn io_from_svm() {
        // out dx, al: type 0 (out), SZ8.
        let io = IoAccess::from_svm((0x3f8u64 << 16) | (1 << 4));
        assert_eq!(io.port, 0x3f8);
        assert_eq!(io.size, 1);
        assert!(!io.input);
        // in eax, dx: type 1, SZ32, str, rep.
        let io = IoAccess::from_svm((0xcfcu64 << 16) | 1 | (1 << 2) | (1 << 3) | (1 << 6));
        assert_eq!(io.port, 0xcfc);
        assert_eq!(io.size, 4);
        assert!(io.input && io.string && io.rep);
        assert_eq!(IoAccess::from_svm(1 << 5).size, 2);
    }

    #[test]
    fn cr_access_from_vmx() {
        // mov cr0, rbx: cr 0, type 0, reg 3.
        let cr = CrAccess::from_vmx(3 << 8);
        assert_eq!(cr.cr, 0);
        assert_eq!(cr.kind, CrAccessKind::MovToCr);
        assert_eq!(cr.reg, 3);
        // mov r12, cr4
        let cr = CrAccess::from_vmx(4 | (1 << 4) | (12 << 8));
        assert_eq!(cr.cr, 4);
        assert_eq!(cr.kind, CrAccessKind::MovFromCr);
        assert_eq!(cr.reg, 12);
        assert_eq!(CrAccess::from_vmx(2 << 4).kind, CrAccessKind::Clts);
        let cr = CrAccess::from_vmx((3 << 4) | (0x31u64 << 16));
        assert_eq!(cr.kind, CrAccessKind::Lmsw(0x31));
    }

    #[test]
    fn exit_names() {
        assert_eq!(vmx_exit_name(12), "HLT");
        assert_eq!(vmx_exit_name(30), "I/O instruction");
        assert_eq!(vmx_exit_name(48), "EPT violation");
        assert_eq!(vmx_exit_name(20), "VMX instruction");
        assert_eq!(vmx_exit_name(1000), "other");
        assert_eq!(svm_exit_name(0x78), "HLT");
        assert_eq!(svm_exit_name(0x7b), "I/O instruction");
        assert_eq!(svm_exit_name(0x400), "nested page fault");
        assert_eq!(svm_exit_name(0x00), "CR0 read");
        assert_eq!(svm_exit_name(0x03), "CR3 read");
        assert_eq!(svm_exit_name(0x04), "CR4 read");
        assert_eq!(svm_exit_name(0x08), "CR read");
        assert_eq!(svm_exit_name(0x10), "CR0 write");
        assert_eq!(svm_exit_name(0x13), "CR3 write");
        assert_eq!(svm_exit_name(0x14), "CR4 write");
        assert_eq!(svm_exit_name(0x18), "CR write");
        assert_eq!(svm_exit_name(0x21), "DR read");
        assert_eq!(svm_exit_name(0x37), "DR write");
        assert_eq!(svm_exit_name(0x4e), "page fault");
        assert_eq!(svm_exit_name(0x4d), "exception");
        assert_eq!(svm_exit_name(u64::MAX), "VMRUN failed: invalid VMCB");
        assert_eq!(svm_exit_name(0x1234), "other");
    }

    #[test]
    fn every_exit_has_its_own_name() {
        // The reasons the SDM and APM define (VMX 19-27: one group).
        let vmx: Vec<u16> = (0..=58)
            .filter(|r| ![5, 6, 11, 17, 35, 38, 42, 45, 56].contains(r))
            .filter(|r| !(20..=27).contains(r))
            .collect();
        let names: Vec<&str> = vmx.iter().map(|&r| vmx_exit_name(r)).collect();
        assert!(names.iter().all(|n| *n != "other"), "{names:?}");
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(names.len(), unique.len());
        assert_eq!(vmx_exit_name(5), "other");

        let svm: Vec<u64> = (0x60..=0x8d)
            .filter(|c| ![0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d].contains(c))
            .filter(|c| ![0x70, 0x71, 0x73, 0x74, 0x77, 0x7e, 0x88, 0x8c].contains(c))
            .chain([0x00, 0x20, 0x40, 0x400, u64::MAX])
            .collect();
        let names: Vec<&str> = svm.iter().map(|&c| svm_exit_name(c)).collect();
        assert!(names.iter().all(|n| *n != "other"), "{names:?}");
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(names.len(), unique.len());
        assert_eq!(svm_exit_name(0x66), "other");
    }
}
