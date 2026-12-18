// SPDX-License-Identifier: BSD-3-Clause
//! VMX controls. Every control field of the VMCS (pin-based, processor-
//! based, VM-exit, VM-entry) has a capability MSR whose low half says
//! which bits must be 1 and whose high half says which bits may be 1
//! (Intel SDM vol. 3, appendix A.3). A wanted value becomes a legal one
//! by setting the must-be-1 bits and checking that no wanted bit is
//! outside the may-be-1 set.

/// Fit `wanted` to the capability MSR `cap`. The error carries the bits
/// that were wanted but the CPU refuses.
pub fn adjust(wanted: u32, cap: u64) -> Result<u32, u32> {
    let allowed0 = cap as u32;
    let allowed1 = (cap >> 32) as u32;
    let refused = wanted & !allowed1;
    if refused != 0 {
        return Err(refused);
    }
    Ok((wanted | allowed0) & allowed1)
}

/// Does `cap` allow setting `bit`?
pub fn allows(cap: u64, bit: u32) -> bool {
    (cap >> 32) as u32 & bit == bit
}

/// Does IA32_VMX_BASIC (bit 55) say the `TRUE_*` capability MSRs exist?
/// They let the default-1 bits (like CR3-load exiting) be cleared.
pub fn has_true_controls(vmx_basic: u64) -> bool {
    vmx_basic & (1 << 55) != 0
}

/// The VMCS revision identifier from IA32_VMX_BASIC (bits 30:0), written
/// at the start of the VMXON region and every VMCS.
pub fn vmcs_revision(vmx_basic: u64) -> u32 {
    (vmx_basic as u32) & 0x7fff_ffff
}

/// The CR0 or CR4 value the host must have in VMX operation: the FIXED0
/// MSR gives the bits that must be 1, FIXED1 the bits that may be 1.
pub fn fixed_cr(current: u64, fixed0: u64, fixed1: u64) -> u64 {
    (current | fixed0) & fixed1
}

/// The guest's CR0 for a real-mode start with the unrestricted-guest
/// control: the fixed bits apply except PE and PG, which it may clear.
pub fn guest_real_mode_cr0(fixed0: u64, fixed1: u64) -> u64 {
    const PE: u64 = 1;
    const PG: u64 = 1 << 31;
    const ET: u64 = 1 << 4;
    const NE: u64 = 1 << 5;
    // Reset value is 0x6000_0010 (CD, NW, ET); NE must be 1 in VMX.
    let reset = 0x6000_0000 | ET | NE;
    fixed_cr(reset, fixed0 & !(PE | PG), fixed1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjust_sets_required_and_keeps_wanted() {
        // Required: bits 1 and 2. Allowed: bits 0..=4 (plus required).
        let cap = (0b1_1111u64 << 32) | 0b110;
        assert_eq!(adjust(0b1, cap), Ok(0b111));
        assert_eq!(adjust(0, cap), Ok(0b110));
        assert_eq!(adjust(0b1_0000, cap), Ok(0b1_0110));
    }

    #[test]
    fn adjust_refuses_unsupported_bits() {
        let cap = (0b1111u64 << 32) | 0b11;
        assert_eq!(adjust(0b11_0000, cap), Err(0b11_0000));
        assert_eq!(adjust(0b10_0001, cap), Err(0b10_0000));
        assert!(allows(cap, 0b1000));
        assert!(!allows(cap, 0b1_0000));
    }

    #[test]
    fn basic_msr_fields() {
        let basic = (1u64 << 55) | 0x8000_0001;
        assert!(has_true_controls(basic));
        assert!(!has_true_controls(0x1));
        assert_eq!(vmcs_revision(basic), 1);
        assert_eq!(vmcs_revision(0x0000_0004_0000_0011), 0x11);
    }

    #[test]
    fn fixed_cr_bits() {
        // fixed0 = NE|PE|PG, fixed1 = everything.
        let fixed0 = 0x8000_0021;
        let fixed1 = 0xffff_ffff;
        assert_eq!(fixed_cr(0x10, fixed0, fixed1), 0x8000_0031);
        // Real-mode guest: PE and PG stay clear, NE set, CD/NW/ET kept.
        let cr0 = guest_real_mode_cr0(fixed0, fixed1);
        assert_eq!(cr0 & 1, 0);
        assert_eq!(cr0 & (1 << 31), 0);
        assert_eq!(cr0, 0x6000_0030);
    }
}
