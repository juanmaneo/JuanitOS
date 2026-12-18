// SPDX-License-Identifier: BSD-3-Clause
//! What a guest asks of the processor: CPUID leaves, MSR reads and writes
//! (and where their intercept bits sit in the vendors' bitmaps), EFER,
//! CR0, PAT and XCR0 loads. The guest never sees the virtualisation
//! extensions nor x2APIC, always sees the emulated xAPIC and its
//! TSC-deadline timer, never sets an EFER bit it may not, and every
//! MSR's intercept bit is inside its bitmap.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::cpuid::{self, Regs};
use jos_hv::msr::{self, VirtualMsrs, CR0_PE, CR0_PG, CR4_PAE, EFER_LMA, EFER_LME};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
enum Op {
    Cpuid {
        leaf: u32,
        subleaf: u32,
        host: [u32; 4],
        osxsave: bool,
    },
    Rdmsr(u32, u64),
    Wrmsr(u32, u64),
    Efer {
        current: u64,
        value: u64,
        paging: bool,
    },
    Cr0 {
        efer: u64,
        cr4: u64,
        cr0: u64,
    },
    Pat(u64),
    Xcr0(u64, u64),
}

fuzz_target!(|ops: Vec<Op>| {
    let mut msrs = VirtualMsrs::new();
    for op in ops {
        match op {
            Op::Cpuid {
                leaf,
                subleaf,
                host: [eax, ebx, ecx, edx],
                osxsave,
            } => {
                let host = Regs { eax, ebx, ecx, edx };
                let g = cpuid::guest_view(leaf, subleaf, host, osxsave);
                match leaf {
                    1 => {
                        assert_eq!(g.ecx & (1 << 5), 0, "VMX");
                        assert_ne!(g.ecx & (1 << 31), 0, "hypervisor");
                        assert_ne!(g.edx & (1 << 9), 0, "APIC");
                        assert_ne!(g.ecx & (1 << 24), 0, "TSC deadline");
                        assert_eq!(g.ecx & (1 << 21), 0, "x2APIC");
                        assert_eq!(g.ebx >> 16 & 0xff, 1, "one logical processor");
                    }
                    0x8000_0001 => assert_eq!(g.ecx & (1 << 2), 0, "SVM"),
                    cpuid::HYPERVISOR_LEAF => assert_eq!(g.eax, cpuid::HYPERVISOR_LEAF),
                    _ => {}
                }
            }
            Op::Rdmsr(index, tsc) => {
                let v = msrs.read(index, tsc);
                if index == msr::TSC {
                    assert_eq!(v, tsc);
                }
                bitmaps(index);
            }
            Op::Wrmsr(index, value) => {
                msrs.write(index, value);
                bitmaps(index);
            }
            Op::Efer {
                current,
                value,
                paging,
            } => {
                if let Some(efer) = msr::efer_write(current, value, paging) {
                    assert_eq!(efer & EFER_LMA, current & EFER_LMA, "LMA is the CPU's");
                    assert_eq!(efer & !EFER_LMA, value & !EFER_LMA);
                    assert!(!paging || (efer ^ current) & EFER_LME == 0);
                }
            }
            Op::Cr0 { efer, cr4, cr0 } => {
                if let Some(new) = msr::cr0_write(efer, cr4, cr0) {
                    assert!(cr0 & CR0_PG == 0 || cr0 & CR0_PE != 0);
                    assert_eq!(new & !EFER_LMA, efer & !EFER_LMA);
                    if new & EFER_LMA != 0 {
                        assert!(cr0 & CR0_PG != 0 && cr4 & CR4_PAE != 0);
                    }
                }
            }
            Op::Pat(v) => {
                let _ = msr::pat_valid(v);
            }
            Op::Xcr0(value, supported) => {
                if msr::xcr0_valid(value, supported) {
                    assert!(value & 1 != 0 && value & !supported == 0);
                }
            }
        }
        assert!(msrs.unknown().len() <= 32);
    }
});

/// The intercept bits of any MSR are inside the bitmaps: AMD's is two
/// pages, Intel's one, its write half 2 KiB after the read half.
fn bitmaps(index: u32) {
    if let Some((byte, bit)) = msr::svm_msrpm_position(index) {
        assert!(byte < 0x1800 && bit < 8 && bit % 2 == 0);
    }
    if let Some((read, write, bit)) = msr::vmx_msr_bitmap_position(index) {
        assert!(read < 0x800 && write == read + 0x800 && bit < 8);
    }
}
