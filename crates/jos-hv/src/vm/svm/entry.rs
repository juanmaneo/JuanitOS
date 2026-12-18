// SPDX-License-Identifier: BSD-3-Clause
//! Entering and leaving the guest on SVM. VMRUN swaps the state the
//! VMCB covers (segments ES/CS/SS/DS, descriptor tables, control
//! registers, RFLAGS, RIP, RSP, RAX) with the host save area; FS, GS,
//! TR, LDTR and the syscall MSRs are moved by VMLOAD/VMSAVE, and the
//! other general-purpose registers by this stub. GIF is cleared around
//! the run so nothing interrupts the switch; RFLAGS.IF is set for the
//! run itself, because with V_INTR_MASKING the host's IF decides whether
//! a physical interrupt (the host timer) ends the guest's run. Back in
//! the host it is cleared again before GIF is set, so the interrupt
//! waits for the kernel to take it.

use core::arch::global_asm;

use crate::vm::GuestRegs;

global_asm!(
    ".globl jos_hv_svm_run",
    "jos_hv_svm_run:",
    // sysv64 (the UEFI target's `extern "C"` is Microsoft's ABI):
    // rdi = guest VMCB, rsi = guest registers, rdx = host VMCB.
    "  push rbp",
    "  push rbx",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  push rdx",
    "  push rsi",
    "  push rdi",
    "  clgi",
    "  sti",
    "  mov rax, rdi",
    "  vmload rax",
    "  mov rcx, [rsi + 8]",
    "  mov rdx, [rsi + 16]",
    "  mov rbx, [rsi + 24]",
    "  mov rbp, [rsi + 32]",
    "  mov rdi, [rsi + 48]",
    "  mov r8, [rsi + 56]",
    "  mov r9, [rsi + 64]",
    "  mov r10, [rsi + 72]",
    "  mov r11, [rsi + 80]",
    "  mov r12, [rsi + 88]",
    "  mov r13, [rsi + 96]",
    "  mov r14, [rsi + 104]",
    "  mov r15, [rsi + 112]",
    "  mov rsi, [rsi + 40]",
    "  vmrun rax",
    // Back from the guest: rax is the VMCB again (host RAX is restored).
    "  push rsi",
    "  mov rsi, [rsp + 16]",
    "  mov [rsi + 8], rcx",
    "  mov [rsi + 16], rdx",
    "  mov [rsi + 24], rbx",
    "  mov [rsi + 32], rbp",
    "  mov [rsi + 48], rdi",
    "  mov [rsi + 56], r8",
    "  mov [rsi + 64], r9",
    "  mov [rsi + 72], r10",
    "  mov [rsi + 80], r11",
    "  mov [rsi + 88], r12",
    "  mov [rsi + 96], r13",
    "  mov [rsi + 104], r14",
    "  mov [rsi + 112], r15",
    "  pop rax",
    "  mov [rsi + 40], rax",
    "  mov rax, [rsp]",
    "  vmsave rax",
    "  mov rax, [rsp + 16]",
    "  vmload rax",
    "  cli",
    "  stgi",
    "  add rsp, 24",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop rbx",
    "  pop rbp",
    "  ret",
);

extern "sysv64" {
    fn jos_hv_svm_run(vmcb: u64, regs: *mut GuestRegs, host_vmcb: u64);
}

/// Run the guest until its next exit (which the VMCB then describes).
///
/// # Safety
/// `vmcb` is a complete VMCB, `host_vmcb` holds the host's VMSAVE state,
/// EFER.SVME is set and VM_HSAVE_PA points at a host save area.
pub unsafe fn run(vmcb: u64, regs: &mut GuestRegs, host_vmcb: u64) {
    jos_hv_svm_run(vmcb, regs, host_vmcb);
}
