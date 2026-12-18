// SPDX-License-Identifier: BSD-3-Clause
//! The other processors. The firmware's ACPI tables name them
//! ([`processors`], read while the firmware is still there); each is
//! woken the way the boot processor once was, with an INIT and two
//! STARTUP IPIs, into a page below 1 MiB that holds a trampoline: 16-bit
//! real mode, 32-bit protected mode, paging on with the kernel's page
//! tables, 64-bit long mode, then a call into the kernel on its own
//! stack.
//!
//! The trampoline is `jos_hv_ap_start..jos_hv_ap_end`, copied to the page
//! afresh for every processor (it patches itself with its own address).
//! Its first 96 bytes are a header the boot processor fills in:
//!
//! | offset | what |
//! |---|---|
//! | 0 | a jump over the header |
//! | 8 | CR3 (a copy of the kernel's top-level table, below 1 MiB) |
//! | 16 | EFER (LME and NXE as on the boot processor) |
//! | 24 | the stack top |
//! | 32 | the entry point, `extern "sysv64" fn(arg) -> !` |
//! | 40 | its argument |
//! | 48 | GDTR: limit, base (made absolute by the trampoline) |
//! | 56 | far pointer to the 32-bit code (made absolute), offset of the 64-bit code |
//! | 64 | the GDT: null, 32-bit code, data, 64-bit code |

use alloc::string::String;
use alloc::vec::Vec;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, Ordering};

use jos_hv::acpi;
use jos_hv::layout::PAGE;
use uefi::boot::{self, AllocateType, MemoryType};
use uefi::table::cfg::ConfigTableEntry;

use super::pic;
use crate::cpu;

global_asm!(
    ".balign 16",
    ".globl jos_hv_ap_start",
    "jos_hv_ap_start:",
    ".code16",
    "  jmp jos_hv_ap_16",
    "  .balign 8",
    "  .quad 0, 0, 0, 0, 0",
    "  .word 31",
    "  .long jos_hv_ap_gdt - jos_hv_ap_start",
    "  .word 0",
    "  .long jos_hv_ap_32 - jos_hv_ap_start",
    "  .word 0x08",
    "  .word jos_hv_ap_64 - jos_hv_ap_start",
    "jos_hv_ap_gdt:",
    "  .quad 0",
    "  .quad 0x00cf9a000000ffff",
    "  .quad 0x00cf92000000ffff",
    "  .quad 0x00af9a000000ffff",
    // Real mode at <page>:0000. ebx = the page's address; it makes the
    // GDT base and the far pointer absolute.
    "jos_hv_ap_16:",
    "  cli",
    "  cld",
    "  mov ax, cs",
    "  mov ds, ax",
    "  xor ebx, ebx",
    "  mov bx, ax",
    "  shl ebx, 4",
    "  add dword ptr [50], ebx",
    "  add dword ptr [56], ebx",
    "  lgdt [48]",
    "  mov eax, cr0",
    "  or eax, 1",
    "  mov cr0, eax",
    // jmp far dword [56], with a 32-bit offset.
    "  .byte 0x66, 0xff, 0x2e",
    "  .word 56",
    ".code32",
    "jos_hv_ap_32:",
    "  mov ax, 0x10",
    "  mov ds, ax",
    "  mov es, ax",
    "  mov ss, ax",
    "  mov fs, ax",
    "  mov gs, ax",
    // A stack for the far return below: the top of this page (INIT
    // left esp at 0).
    "  lea esp, [ebx + 0x1000]",
    // PAE, the page tables, EFER.LME, then paging (with caching on:
    // INIT leaves CR0.CD and NW set).
    "  mov eax, cr4",
    "  or eax, 0x20",
    "  mov cr4, eax",
    "  mov eax, [ebx + 8]",
    "  mov cr3, eax",
    "  mov ecx, 0xc0000080",
    "  mov eax, [ebx + 16]",
    "  xor edx, edx",
    "  wrmsr",
    "  mov eax, cr0",
    "  and eax, 0x9fffffff",
    "  or eax, 0x80000001",
    "  mov cr0, eax",
    "  movzx eax, word ptr [ebx + 62]",
    "  add eax, ebx",
    "  push 0x18",
    "  push eax",
    "  retf",
    ".code64",
    "jos_hv_ap_64:",
    "  mov ebx, ebx",
    "  mov ax, 0x10",
    "  mov ds, ax",
    "  mov es, ax",
    "  mov ss, ax",
    "  mov fs, ax",
    "  mov gs, ax",
    "  mov rsp, [rbx + 24]",
    "  mov rdi, [rbx + 40]",
    "  call qword ptr [rbx + 32]",
    "2:",
    "  cli",
    "  hlt",
    "  jmp 2b",
    ".globl jos_hv_ap_end",
    "jos_hv_ap_end:",
);

extern "sysv64" {
    fn jos_hv_ap_start();
    fn jos_hv_ap_end();
}

const HDR_CR3: u64 = 8;
const HDR_EFER: u64 = 16;
const HDR_STACK: u64 = 24;
const HDR_ENTRY: u64 = 32;
const HDR_ARG: u64 = 40;
const HDR_GDT_LIMIT: u64 = 48;
const HDR_FAR_SELECTOR: u64 = 60;

const IA32_EFER: u32 = 0xc000_0080;
const EFER_LME: u64 = 1 << 8;
const EFER_NXE: u64 = 1 << 11;

/// ICR low words: INIT (level assert), STARTUP with the page number.
const IPI_INIT: u32 = 0x4500;
const IPI_STARTUP: u32 = 0x4600;

/// What a woken processor runs.
pub type Entry = extern "sysv64" fn(u64) -> !;

/// The local APIC IDs of the enabled processors, boot processor
/// included, from the firmware's MADT. Call before exiting boot
/// services (the RSDP comes from the UEFI configuration table).
pub fn processors() -> Result<Vec<u32>, String> {
    let rsdp = uefi::system::with_config_table(|entries| {
        let find = |guid| entries.iter().find(|e| e.guid == guid);
        find(ConfigTableEntry::ACPI2_GUID)
            .or_else(|| find(ConfigTableEntry::ACPI_GUID))
            .map(|e| e.address as u64)
    })
    .ok_or("the firmware has no ACPI tables")?;
    acpi::cpus(&Identity, rsdp)
}

/// Physical memory through the firmware's identity map.
struct Identity;

impl acpi::Memory for Identity {
    fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        if addr == 0 || addr.checked_add(buf.len() as u64).is_none() {
            return false;
        }
        // SAFETY: the firmware identity-maps memory, and the addresses
        // come from its own ACPI tables, which live in RAM it reserved.
        unsafe { core::ptr::copy_nonoverlapping(addr as *const u8, buf.as_mut_ptr(), buf.len()) };
        true
    }
}

/// The page the processors start in, and a page for their first CR3.
pub struct Trampoline {
    code: u64,
    pml4: u64,
}

impl Trampoline {
    /// Take two pages below 1 MiB from the firmware (a STARTUP IPI can
    /// only name a page there). Call before exiting boot services.
    pub fn reserve() -> Result<Self, String> {
        let pages = boot::allocate_pages(
            AllocateType::MaxAddress(0x9_ffff),
            MemoryType::LOADER_DATA,
            2,
        )
        .map_err(|e| alloc::format!("no memory below 1 MiB: {e:?}"))?;
        let code = pages.as_ptr() as u64;
        Ok(Trampoline {
            code,
            pml4: code + PAGE,
        })
    }

    /// The address of the start-up page.
    pub fn page(&self) -> u64 {
        self.code
    }

    /// Wake processor `apic_id` into `entry(arg)` on the stack ending at
    /// `stack_top`; it is up once it sets `started`, which `entry` must
    /// do first thing (the page is reused for the next processor).
    pub fn start(
        &self,
        apic_id: u32,
        entry: Entry,
        arg: u64,
        stack_top: u64,
        started: &AtomicBool,
        tsc_hz: u64,
    ) -> Result<(), String> {
        let blob_start = jos_hv_ap_start as *const () as usize as u64;
        let blob_len = (jos_hv_ap_end as *const () as usize as u64).wrapping_sub(blob_start);
        if blob_len > PAGE {
            return Err(alloc::format!("the trampoline is {blob_len} bytes"));
        }
        // SAFETY: both pages are ours (reserved from the firmware) and
        // identity-mapped; the blob is code of this image; CR3 points at
        // a page-aligned table of the kernel's.
        unsafe {
            core::ptr::copy_nonoverlapping(
                blob_start as *const u8,
                self.code as *mut u8,
                blob_len as usize,
            );
            core::ptr::copy_nonoverlapping(
                (cpu::read_cr3() & !(PAGE - 1)) as *const u8,
                self.pml4 as *mut u8,
                PAGE as usize,
            );
            let at = |offset: u64| (self.code + offset) as *mut u64;
            if core::ptr::read_volatile((self.code + HDR_GDT_LIMIT) as *const u16) != 31
                || core::ptr::read_volatile((self.code + HDR_FAR_SELECTOR) as *const u16) != 0x08
            {
                return Err(String::from(
                    "the trampoline's header is not where it should be",
                ));
            }
            core::ptr::write_volatile(at(HDR_CR3), self.pml4);
            core::ptr::write_volatile(at(HDR_EFER), cpu::rdmsr(IA32_EFER) & (EFER_LME | EFER_NXE));
            core::ptr::write_volatile(at(HDR_STACK), stack_top);
            core::ptr::write_volatile(at(HDR_ENTRY), entry as usize as u64);
            core::ptr::write_volatile(at(HDR_ARG), arg);
        }

        // The universal start-up algorithm: INIT, 10 ms, STARTUP, 200 µs,
        // STARTUP again if it is not up yet.
        pic::send_ipi(apic_id, IPI_INIT);
        cpu::spin_cycles(tsc_hz / 100);
        let page = (self.code >> 12) as u32;
        for _ in 0..2 {
            pic::send_ipi(apic_id, IPI_STARTUP | page);
            cpu::spin_cycles(tsc_hz / 5000);
            if started.load(Ordering::Acquire) {
                return Ok(());
            }
        }
        let deadline = cpu::rdtsc() + tsc_hz;
        while cpu::rdtsc() < deadline {
            if started.load(Ordering::Acquire) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(String::from("it did not start within a second"))
    }
}
