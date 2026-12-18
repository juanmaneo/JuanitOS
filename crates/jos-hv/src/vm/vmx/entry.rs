// SPDX-License-Identifier: BSD-3-Clause
//! Entering and leaving the guest on VMX. `vmx_run` saves the callee-
//! saved registers, records the stack pointer as the host RSP, loads the
//! guest's general-purpose registers (the VMCS carries the rest) and
//! executes VMLAUNCH or VMRESUME. The host RIP in the VMCS is `vmx_exit`:
//! it runs on the recorded stack when the guest exits, stores the
//! guest's registers and returns from `vmx_run` with 0. A failed
//! launch falls through and returns 1 (the error is in the VMCS).

use core::arch::global_asm;

use crate::vm::GuestRegs;

global_asm!(
    ".globl jos_hv_vmx_run",
    "jos_hv_vmx_run:",
    // sysv64 (the UEFI target's `extern "C"` is Microsoft's ABI):
    // rdi = guest registers, rsi = launch or resume.
    "  push rbp",
    "  push rbx",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  push rdi",        // guest registers
    "  push rsi",        // 0 = launch, else resume
    "  mov rax, 0x6c14", // the HOST_RSP field
    "  vmwrite rax, rsp",
    "  mov rax, [rdi + 0]",
    "  mov rcx, [rdi + 8]",
    "  mov rdx, [rdi + 16]",
    "  mov rbx, [rdi + 24]",
    "  mov rbp, [rdi + 32]",
    "  mov rsi, [rdi + 40]",
    "  mov r8, [rdi + 56]",
    "  mov r9, [rdi + 64]",
    "  mov r10, [rdi + 72]",
    "  mov r11, [rdi + 80]",
    "  mov r12, [rdi + 88]",
    "  mov r13, [rdi + 96]",
    "  mov r14, [rdi + 104]",
    "  mov r15, [rdi + 112]",
    "  cmp qword ptr [rsp], 0",
    "  mov rdi, [rdi + 48]",
    "  jne 2f",
    "  vmlaunch",
    "  jmp 3f",
    "2:",
    "  vmresume",
    "3:",
    // Only reached when the entry itself failed.
    "  add rsp, 16",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop rbx",
    "  pop rbp",
    "  mov eax, 1",
    "  ret",
    ".globl jos_hv_vmx_exit",
    "jos_hv_vmx_exit:",
    // rsp is the host RSP: [rsp] = launch flag, [rsp + 8] = guest registers.
    "  push rdi",
    "  mov rdi, [rsp + 16]",
    "  mov [rdi + 0], rax",
    "  mov [rdi + 8], rcx",
    "  mov [rdi + 16], rdx",
    "  mov [rdi + 24], rbx",
    "  mov [rdi + 32], rbp",
    "  mov [rdi + 40], rsi",
    "  mov [rdi + 56], r8",
    "  mov [rdi + 64], r9",
    "  mov [rdi + 72], r10",
    "  mov [rdi + 80], r11",
    "  mov [rdi + 88], r12",
    "  mov [rdi + 96], r13",
    "  mov [rdi + 104], r14",
    "  mov [rdi + 112], r15",
    "  pop rax",
    "  mov [rdi + 48], rax",
    "  add rsp, 16",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop rbx",
    "  pop rbp",
    "  xor eax, eax",
    "  ret",
);

extern "sysv64" {
    fn jos_hv_vmx_run(regs: *mut GuestRegs, resume: u64) -> u64;
    fn jos_hv_vmx_exit();
}

/// The address to put in HOST_RIP.
pub fn exit_handler_address() -> u64 {
    jos_hv_vmx_exit as *const () as usize as u64
}

/// Run the guest until its next exit. `Err` means the VMLAUNCH/VMRESUME
/// itself failed.
///
/// # Safety
/// A fully configured VMCS is current and `regs` is the guest's state.
pub unsafe fn run(regs: &mut GuestRegs, launched: bool) -> Result<(), ()> {
    if jos_hv_vmx_run(regs, u64::from(launched)) == 0 {
        Ok(())
    } else {
        Err(())
    }
}
