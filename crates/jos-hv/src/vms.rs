// SPDX-License-Identifier: BSD-3-Clause
//! The virtual machines, one per processor. Each [`Job`] is a guest of
//! its own (its memory, its frames for the virtual CPU's structures, its
//! PC) that one processor builds a virtual CPU for and runs to its end.
//! The boot processor loads every guest, wakes one processor per extra
//! VM ([`start`]), runs the first VM itself, then collects the others'
//! [`Report`]s ([`Ap::wait`]).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use jos_hv::platform::{Clock, Platform};
use jos_hv::rtc::DateTime;
use jos_hv::seg::StartState;
use jos_hv::stats::ExitStats;
use jos_hv::virtio::Devices;
use jos_hv::Vendor;

use crate::arch::smp::Trampoline;
use crate::arch::{gdt, idt, pic, timer};
use crate::cpu;
use crate::mem::PhysMemory;
use crate::println;
use crate::sync::SpinLock;
use crate::vm::{self, GuestMemory, Outcome, Vcpu};

/// Frames for one virtual CPU's control structures and second-level
/// tables (4 KiB EPT pages over 256 MiB take about 520 KiB).
pub const VM_FRAMES: u64 = 4 << 20;
const AP_STACK_BYTES: usize = 256 << 10;
/// CR4.VMXE: each processor turns it on for itself.
const CR4_VMXE: u64 = 1 << 13;

/// A VM, ready to run.
pub struct Job {
    /// What its console lines and reports start with.
    pub label: String,
    pub memory: GuestMemory,
    pub start: StartState,
    pub frames: PhysMemory,
    pub vendor: Vendor,
    pub cr3: u64,
    pub tsc_hz: u64,
    pub now: DateTime,
    pub devices: Devices,
}

/// How a VM ended.
pub struct Report {
    pub label: String,
    pub outcome: Outcome,
    pub stats: ExitStats,
    /// The virtual CPU's last state.
    pub cpu: Vec<String>,
    pub cycles: u64,
}

fn failed(label: String, why: String) -> Report {
    Report {
        label,
        outcome: Outcome::Stopped(why),
        stats: ExitStats::new(),
        cpu: Vec::new(),
        cycles: 0,
    }
}

/// Build the virtual CPU on this processor and run the guest to its end.
pub fn run(job: Job, gdt: gdt::Loaded) -> Report {
    let Job {
        label,
        memory,
        start,
        mut frames,
        vendor,
        cr3,
        tsc_hz,
        now,
        devices,
    } = job;
    let host = vm::vmx::HostState { gdt, cr3 };
    let built: Result<Box<dyn Vcpu>, String> = match vendor {
        Vendor::Intel => {
            vm::vmx::VmxVcpu::new(&mut frames, &memory, &host, &start).map(|v| Box::new(v) as _)
        }
        _ => vm::svm::SvmVcpu::new(&mut frames, &memory, &start).map(|v| Box::new(v) as _),
    };
    let mut vcpu = match built {
        Ok(v) => v,
        Err(e) => return failed(label, alloc::format!("cannot create the virtual CPU: {e}")),
    };
    println!(
        "{label}: virtual CPU on {} (processor {}), entering the guest",
        vcpu.name(),
        pic::apic_id()
    );
    let mut stats = ExitStats::new();
    let started = cpu::rdtsc();
    let mut platform = Platform::new(
        Clock {
            start: started,
            hz: tsc_hz,
        },
        now,
    );
    platform.attach(devices);
    let outcome = vm::run_guest(&label, vcpu.as_mut(), &memory, &mut stats, &mut platform);
    let cycles = cpu::rdtsc().wrapping_sub(started);
    Report {
        label,
        outcome,
        stats,
        cpu: vcpu.describe(),
        cycles,
    }
}

/// What the boot processor and one other share.
struct Slot {
    /// The boot processor's control registers, for this one.
    cr0: u64,
    cr3: u64,
    cr4: u64,
    started: AtomicBool,
    done: AtomicBool,
    job: SpinLock<Option<Job>>,
    report: SpinLock<Option<Report>>,
}

/// A processor running a VM.
pub struct Ap(&'static Slot);

/// Wake processor `apic_id` to run `job`.
pub fn start(trampoline: &Trampoline, apic_id: u32, job: Job, tsc_hz: u64) -> Result<Ap, String> {
    let slot: &'static Slot = Box::leak(Box::new(Slot {
        cr0: cpu::read_cr0(),
        cr3: job.cr3,
        cr4: cpu::read_cr4() & !CR4_VMXE,
        started: AtomicBool::new(false),
        done: AtomicBool::new(false),
        job: SpinLock::new(Some(job)),
        report: SpinLock::new(None),
    }));
    let stack = Box::leak(alloc::vec![0u8; AP_STACK_BYTES].into_boxed_slice());
    let stack_top = (stack.as_ptr() as u64 + AP_STACK_BYTES as u64) & !15;
    trampoline.start(
        apic_id,
        ap_main,
        slot as *const Slot as u64,
        stack_top,
        &slot.started,
        tsc_hz,
    )?;
    Ok(Ap(slot))
}

impl Ap {
    /// Wait for its guest to end.
    pub fn wait(&self) -> Report {
        loop {
            if self.0.done.load(Ordering::Acquire) {
                if let Some(report) = self.0.report.lock().take() {
                    return report;
                }
            }
            core::hint::spin_loop();
        }
    }
}

/// A woken processor, from the trampoline: in long mode on the low copy
/// of the kernel's page tables, on its own stack, interrupts off.
extern "sysv64" fn ap_main(arg: u64) -> ! {
    // SAFETY: `arg` is the slot `start` leaked for this processor.
    let slot = unsafe { &*(arg as *const Slot) };
    // SAFETY: the boot processor's values, which suit this one (the
    // firmware set every processor up alike); the kernel's tables map
    // everything the low copy does.
    unsafe {
        cpu::write_cr3(slot.cr3);
        cpu::write_cr0(slot.cr0);
        cpu::write_cr4(slot.cr4);
    }
    slot.started.store(true, Ordering::Release);
    let gdt = gdt::init();
    idt::load();
    let job = slot.job.lock().take();
    let report = match job {
        None => failed(String::from("?"), String::from("no VM to run")),
        Some(job) => match pic::silence_ap() {
            Err(e) => failed(job.label, String::from(e)),
            Ok(()) => {
                timer::init_cpu();
                match vm::probe(job.vendor) {
                    Err(e) => failed(
                        job.label,
                        alloc::format!("this processor cannot run guests: {e}"),
                    ),
                    Ok(_) => run(job, gdt),
                }
            }
        },
    };
    *slot.report.lock() = Some(report);
    slot.done.store(true, Ordering::Release);
    cpu::halt_forever()
}
