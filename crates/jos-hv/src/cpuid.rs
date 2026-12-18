// SPDX-License-Identifier: BSD-3-Clause
//! The CPUID a guest sees: the host's, with the virtualisation extensions
//! hidden (a guest must not try to become a hypervisor itself), the
//! performance counters hidden, a single logical processor, and the
//! hypervisor leaf that tells the guest who runs it.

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

/// Leaf 1 ecx: MONITOR/MWAIT, VMX, SMX, PDCM (perf/debug capability).
const LEAF1_ECX_HIDE: u32 = (1 << 3) | (1 << 5) | (1 << 6) | (1 << 15);
/// Leaf 1 ecx bit 31: a hypervisor is present.
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
/// Leaf 7 ebx bit 2: SGX.
const LEAF7_EBX_HIDE: u32 = 1 << 2;
/// Extended leaf 1 ecx bit 2: SVM.
const EXT1_ECX_HIDE: u32 = 1 << 2;

fn word(bytes: &[u8]) -> u32 {
    let mut w = [0u8; 4];
    w.copy_from_slice(bytes.get(..4).unwrap_or(&[0; 4]));
    u32::from_le_bytes(w)
}

/// The guest's view of `leaf`/`subleaf`, given what the host CPU returns.
pub fn guest_view(leaf: u32, subleaf: u32, host: Regs) -> Regs {
    match leaf {
        1 => Regs {
            // One logical processor per package, APIC id 0.
            ebx: (host.ebx & 0x0000_ffff) | (1 << 16),
            ecx: (host.ecx & !LEAF1_ECX_HIDE) | LEAF1_ECX_HYPERVISOR,
            ..host
        },
        7 if subleaf == 0 => Regs {
            ebx: host.ebx & !LEAF7_EBX_HIDE,
            ..host
        },
        // Architectural performance monitoring: none.
        0xa => Regs::default(),
        HYPERVISOR_LEAF => Regs {
            eax: HYPERVISOR_LEAF,
            ebx: word(&SIGNATURE[0..4]),
            ecx: word(&SIGNATURE[4..8]),
            edx: word(&SIGNATURE[8..12]),
        },
        0x4000_0001..=0x4000_00ff => Regs::default(),
        0x8000_0001 => Regs {
            ecx: host.ecx & !EXT1_ECX_HIDE,
            ..host
        },
        // SVM features: none.
        0x8000_000a => Regs::default(),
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
        let g = guest_view(1, 0, all());
        assert_eq!(g.ecx & (1 << 5), 0, "VMX hidden");
        assert_eq!(g.ecx & (1 << 3), 0, "MONITOR hidden");
        assert_ne!(g.ecx & (1 << 31), 0, "hypervisor bit set");
        assert_eq!(g.ebx >> 16, 1, "one logical CPU, APIC id 0");
        assert_eq!(g.ebx & 0xffff, 0xffff);
        assert_eq!(g.edx, 0xffff_ffff);
        let g = guest_view(1, 0, Regs::default());
        assert_eq!(g.ecx, 1 << 31);
    }

    #[test]
    fn hypervisor_leaf_signature() {
        let g = guest_view(HYPERVISOR_LEAF, 0, Regs::default());
        assert_eq!(g.eax, HYPERVISOR_LEAF);
        let mut s = [0u8; 12];
        s[..4].copy_from_slice(&g.ebx.to_le_bytes());
        s[4..8].copy_from_slice(&g.ecx.to_le_bytes());
        s[8..].copy_from_slice(&g.edx.to_le_bytes());
        assert_eq!(&s, SIGNATURE);
        assert_eq!(guest_view(0x4000_0001, 0, all()), Regs::default());
    }

    #[test]
    fn other_leaves() {
        assert_eq!(guest_view(0xa, 0, all()), Regs::default());
        assert_eq!(guest_view(0x8000_000a, 0, all()), Regs::default());
        assert_eq!(guest_view(7, 0, all()).ebx & (1 << 2), 0);
        assert_eq!(guest_view(7, 1, all()), all());
        assert_eq!(guest_view(0x8000_0001, 0, all()).ecx & (1 << 2), 0);
        assert_eq!(guest_view(0, 0, all()), all());
        assert_eq!(guest_view(0x8000_0002, 0, all()), all());
        assert_eq!(word(&[1]), 0);
    }
}
