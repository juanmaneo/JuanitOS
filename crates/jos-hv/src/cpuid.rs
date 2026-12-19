// SPDX-License-Identifier: BSD-3-Clause
//! The CPUID a guest sees: the host's, minus what this kernel does not
//! virtualise. Hidden are the virtualisation extensions (a guest must not
//! try to become a hypervisor itself), x2APIC, machine checks, MTRRs,
//! thermal and power management, performance counters, the
//! speculation-control MSRs (writes to them would be dropped, so claiming
//! them would be a lie), and the supervisor state of XSAVES.
//!
//! Added are what [`crate::lapic`] emulates whatever the host has: an
//! xAPIC (memory-mapped only), its TSC-deadline timer mode, and an
//! always-running APIC timer (ARAT, so the guest needs no broadcast
//! timer when idle). The guest sees one logical processor, APIC ID 0,
//! and the hypervisor leaf that tells it who runs it.

/// The four CPUID result registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Regs {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// First hypervisor leaf: eax holds the highest hypervisor leaf, the
/// other registers the vendor signature.
pub const HYPERVISOR_LEAF: u32 = 0x4000_0000;

/// What the guest reads at [`HYPERVISOR_LEAF`] (bhyve's is "bhyve bhyve ").
pub const SIGNATURE: &[u8; 12] = b"JuanitOS hv ";

const fn bits(mut list: &[u32]) -> u32 {
    let mut mask = 0;
    while let [bit, rest @ ..] = list {
        mask |= 1 << *bit;
        list = rest;
    }
    mask
}

/// Leaf 1 ecx: DTES64, MONITOR, DS-CPL, VMX, SMX, EST, TM2, PDCM,
/// x2APIC, OSXSAVE (set from the guest's CR4 instead).
const LEAF1_ECX_HIDE: u32 = bits(&[2, 3, 4, 5, 6, 7, 8, 15, 21, 27]);
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
const LEAF1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const LEAF1_ECX_OSXSAVE: u32 = 1 << 27;
/// Leaf 1 edx: MCE, MTRR, MCA, DS, ACPI, TM, PBE.
const LEAF1_EDX_HIDE: u32 = bits(&[7, 12, 14, 21, 22, 29, 31]);
const LEAF1_EDX_APIC: u32 = 1 << 9;
/// Leaf 6 eax: the APIC timer always runs.
const LEAF6_EAX_ARAT: u32 = 1 << 2;
/// Leaf 7 ebx: SGX, INVPCID (needs a VMX control), RDT-M, RDT-A, PT.
const LEAF7_EBX_HIDE: u32 = bits(&[2, 10, 12, 15, 25]);
/// Leaf 7 ecx: PKU, OSPKE, WAITPKG, CET shadow stacks.
const LEAF7_ECX_HIDE: u32 = bits(&[3, 4, 5, 7]);
/// Leaf 7 edx: CET IBT, IBRS/IBPB, STIBP, ARCH_CAPABILITIES, SSBD.
const LEAF7_EDX_HIDE: u32 = bits(&[20, 26, 27, 29, 31]);
/// Leaf 0xD sub-leaf 1 eax: XSAVES/XRSTORS.
const XSAVE1_EAX_HIDE: u32 = 1 << 3;
/// Extended leaf 1 ecx: SVM, the extended APIC space, IBS, SKINIT, WDT,
/// LWP, the core, northbridge and L2 performance counters.
const EXT1_ECX_HIDE: u32 = bits(&[2, 3, 10, 12, 13, 15, 23, 24, 28]);
/// Extended leaf 1 edx: MTRR, MCE, MCA (AMD mirrors leaf 1, APIC too).
const EXT1_EDX_HIDE: u32 = bits(&[7, 12, 14]);
/// Extended leaf 7 edx: only the invariant TSC stays.
const EXT7_EDX_KEEP: u32 = 1 << 8;
/// Extended leaf 8 ebx: IBPB, IBRS, STIBP, SSBD, VIRT_SSBD.
const EXT8_EBX_HIDE: u32 = bits(&[12, 14, 15, 24, 25]);

fn word(bytes: &[u8]) -> u32 {
    let mut w = [0u8; 4];
    w.copy_from_slice(bytes.get(..4).unwrap_or(&[0; 4]));
    u32::from_le_bytes(w)
}

/// The guest's view of `leaf`/`subleaf`, given what the host CPU returns
/// and whether the guest has set CR4.OSXSAVE. The compatibility form
/// describes a single-processor guest with APIC ID zero.
pub fn guest_view(leaf: u32, subleaf: u32, host: Regs, osxsave: bool) -> Regs {
    guest_view_smp(leaf, subleaf, host, osxsave, 0, 1)
}

/// The guest's CPUID view for one processor in an SMP guest.
///
/// `apic_id` is the local APIC ID reported by the virtual platform, and
/// `cpus` is the number of logical processors in the guest. The virtual
/// topology is deliberately one thread per core in one package.
pub fn guest_view_smp(
    leaf: u32,
    subleaf: u32,
    host: Regs,
    osxsave: bool,
    apic_id: u32,
    cpus: usize,
) -> Regs {
    let cpus = cpus.clamp(1, 255) as u32;
    let shift = u32::BITS - (cpus - 1).leading_zeros();
    let topology = |level: u32, shift: u32, count: u32, kind: u32| Regs {
        eax: shift,
        ebx: count,
        ecx: (kind << 8) | level,
        edx: apic_id,
    };
    match leaf {
        0 => Regs {
            eax: host.eax.max(0x1f),
            ..host
        },
        1 => Regs {
            // A package contains every logical processor; one thread per core.
            ebx: (host.ebx & 0x0000_ffff) | (cpus << 16) | ((apic_id & 0xff) << 24),
            ecx: (host.ecx & !LEAF1_ECX_HIDE)
                | LEAF1_ECX_HYPERVISOR
                | LEAF1_ECX_TSC_DEADLINE
                | if osxsave && host.ecx & (1 << 26) != 0 {
                    LEAF1_ECX_OSXSAVE
                } else {
                    0
                },
            edx: (host.edx & !LEAF1_EDX_HIDE) | LEAF1_EDX_APIC,
            ..host
        },
        6 => Regs {
            eax: LEAF6_EAX_ARAT,
            ..Regs::default()
        },
        0xa => Regs::default(),
        0xb | 0x1f => match subleaf {
            0 => topology(0, 0, 1, 1),
            1 => topology(1, shift, cpus, 2),
            _ => Regs::default(),
        },
        7 if subleaf == 0 => Regs {
            ebx: host.ebx & !LEAF7_EBX_HIDE,
            ecx: host.ecx & !LEAF7_ECX_HIDE,
            edx: host.edx & !LEAF7_EDX_HIDE,
            ..host
        },
        0xd if subleaf == 1 => Regs {
            eax: host.eax & !XSAVE1_EAX_HIDE,
            ecx: 0,
            edx: 0,
            ..host
        },
        HYPERVISOR_LEAF => Regs {
            eax: HYPERVISOR_LEAF,
            ebx: word(&SIGNATURE[0..4]),
            ecx: word(&SIGNATURE[4..8]),
            edx: word(&SIGNATURE[8..12]),
        },
        0x4000_0001..=0x4000_00ff => Regs::default(),
        0x8000_0001 => Regs {
            ecx: host.ecx & !EXT1_ECX_HIDE,
            edx: host.edx & !EXT1_EDX_HIDE,
            ..host
        },
        0x8000_0007 => Regs {
            edx: host.edx & EXT7_EDX_KEEP,
            ..Regs::default()
        },
        0x8000_0008 => Regs {
            ebx: host.ebx & !EXT8_EBX_HIDE,
            // One core per logical processor; advertise the APIC ID width.
            ecx: (cpus - 1) | (shift << 12),
            ..host
        },
        // SVM features; encrypted memory.
        0x8000_000a | 0x8000_001f => Regs::default(),
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Regs {
        Regs {
            eax: 0xffff_ffff,
            ebx: 0xffff_ffff,
            ecx: 0xffff_ffff,
            edx: 0xffff_ffff,
        }
    }

    #[test]
    fn leaf_1_hides_vmx_and_announces_hypervisor() {
        let g = guest_view(1, 0, all(), false);
        assert_eq!(g.ecx & (1 << 5), 0, "VMX hidden");
        assert_eq!(g.ecx & (1 << 3), 0, "MONITOR hidden");
        assert_eq!(g.ecx & (1 << 21), 0, "x2APIC hidden");
        assert_ne!(g.ecx & (1 << 24), 0, "TSC deadline emulated");
        assert_eq!(g.ecx & (1 << 27), 0, "OSXSAVE follows the guest");
        assert_ne!(g.ecx & (1 << 26), 0, "XSAVE kept");
        assert_ne!(g.ecx & (1 << 31), 0, "hypervisor bit set");
        assert_eq!(g.ebx >> 16, 1, "one logical CPU, APIC id 0");
        assert_eq!(g.ebx & 0xffff, 0xffff);
        assert_ne!(g.edx & (1 << 9), 0, "APIC emulated");
        assert_eq!(g.edx & (1 << 12), 0, "MTRR hidden");
        assert_eq!(g.edx & (1 << 7), 0, "MCE hidden");
        assert_ne!(g.edx & (1 << 4), 0, "TSC kept");
        assert_ne!(g.edx & (1 << 16), 0, "PAT kept");
        let g = guest_view(1, 0, Regs::default(), true);
        assert_eq!(g.ecx, (1 << 31) | (1 << 24), "no OSXSAVE without XSAVE");
        assert_eq!(g.edx, 1 << 9, "an APIC whatever the host has");
        let g = guest_view(1, 0, all(), true);
        assert_ne!(g.ecx & (1 << 27), 0);
    }

    #[test]
    fn smp_topology_identifies_each_processor_and_package_size() {
        let two = guest_view_smp(1, 0, all(), false, 1, 4);
        assert_eq!(two.ebx >> 16 & 0xff, 4);
        assert_eq!(two.ebx >> 24, 1);
        let core = guest_view_smp(0xb, 1, all(), false, 3, 4);
        assert_eq!(core.eax, 2);
        assert_eq!(core.ebx, 4);
        assert_eq!(core.ecx >> 8, 2);
        assert_eq!(core.edx, 3);
        let thread = guest_view_smp(0x1f, 0, all(), false, 2, 4);
        assert_eq!(thread.eax, 0);
        assert_eq!(thread.ebx, 1);
        assert_eq!(thread.ecx >> 8, 1);
        assert_eq!(guest_view_smp(0xb, 2, all(), false, 0, 4), Regs::default());
        let ext = guest_view_smp(0x8000_0008, 0, all(), false, 0, 4);
        assert_eq!(ext.ecx & 0xff, 3);
        assert_eq!(ext.ecx >> 12 & 0xf, 2);
    }

    #[test]
    fn topology_leaf_is_advertised_when_host_omits_it() {
        assert_eq!(guest_view_smp(0, 0, Regs::default(), false, 0, 2).eax, 0x1f);
    }

    #[test]
    fn hypervisor_leaf_signature() {
        let g = guest_view(HYPERVISOR_LEAF, 0, Regs::default(), false);
        assert_eq!(g.eax, HYPERVISOR_LEAF);
        let mut s = [0u8; 12];
        s[..4].copy_from_slice(&g.ebx.to_le_bytes());
        s[4..8].copy_from_slice(&g.ecx.to_le_bytes());
        s[8..].copy_from_slice(&g.edx.to_le_bytes());
        assert_eq!(&s, SIGNATURE);
        assert_eq!(guest_view(0x4000_0001, 0, all(), false), Regs::default());
    }

    #[test]
    fn leaf_7() {
        let g = guest_view(7, 0, all(), false);
        for bit in [2, 10, 12, 15, 25] {
            assert_eq!(g.ebx & (1 << bit), 0, "ebx bit {bit}");
        }
        for bit in [3, 4, 5, 7] {
            assert_eq!(g.ecx & (1 << bit), 0, "ecx bit {bit}");
        }
        for bit in [20, 26, 27, 29, 31] {
            assert_eq!(g.edx & (1 << bit), 0, "edx bit {bit}");
        }
        assert_ne!(g.ebx & (1 << 5), 0, "AVX2 kept");
        assert_eq!(guest_view(7, 1, all(), false), all());
    }

    #[test]
    fn xsave_leaf() {
        let g = guest_view(0xd, 1, all(), false);
        assert_eq!(g.eax, !(1 << 3));
        assert_eq!((g.ecx, g.edx), (0, 0));
        assert_eq!(g.ebx, 0xffff_ffff);
        assert_eq!(guest_view(0xd, 0, all(), false), all());
    }

    #[test]
    fn extended_leaves() {
        let g = guest_view(0x8000_0001, 0, all(), false);
        for bit in [2, 3, 10, 12, 13, 15, 23, 24, 28] {
            assert_eq!(g.ecx & (1 << bit), 0, "ecx bit {bit}");
        }
        assert_ne!(g.edx & (1 << 9), 0, "APIC mirrored");
        for bit in [7, 12, 14] {
            assert_eq!(g.edx & (1 << bit), 0, "edx bit {bit}");
        }
        assert_ne!(g.edx & (1 << 29), 0, "long mode kept");
        let g = guest_view(0x8000_0007, 0, all(), false);
        assert_eq!(
            g,
            Regs {
                edx: 1 << 8,
                ..Regs::default()
            }
        );
        let g = guest_view(0x8000_0008, 0, all(), false);
        assert_eq!(g.eax, 0xffff_ffff, "address sizes kept");
        assert_eq!(g.ecx, 0, "one core");
        assert_eq!(g.ebx & (1 << 12), 0, "IBPB hidden");
    }

    #[test]
    fn zeroed_leaves() {
        for leaf in [0xa, 0x8000_000a, 0x8000_001f] {
            assert_eq!(guest_view(leaf, 0, all(), false), Regs::default());
        }
        for leaf in [0xb, 0x1f] {
            assert_eq!(guest_view(leaf, 2, all(), false), Regs::default());
        }
        assert_eq!(guest_view(6, 0, all(), false).eax, 1 << 2, "ARAT only");
        assert_eq!(guest_view(0, 0, all(), false), all());
        assert_eq!(guest_view(0x8000_0002, 0, all(), false), all());
        assert_eq!(word(&[1]), 0);
    }

    #[test]
    fn bit_lists() {
        // The masks are built at compile time; check the builder at run time.
        assert_eq!(bits(&[]), 0);
        assert_eq!(bits(&[0, 31, 0]), 0x8000_0001);
        assert_eq!(bits(&[7, 12, 14]), EXT1_EDX_HIDE);
    }
}
