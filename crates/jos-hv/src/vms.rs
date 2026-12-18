// SPDX-License-Identifier: BSD-3-Clause
//! The virtual machines and the processors that run them.
//!
//! Each [`Job`] is a guest of its own (its memory, its frames for the
//! virtual CPU's structures, its PC). The boot processor builds every
//! VM, puts them in the run queues of [`jos_hv::sched`] (spread over the
//! processors), wakes the other processors, and joins them: each one
//! asks the scheduler what to run, loads that VM (its VMCS or VMCB, its
//! floating-point and other registers the hardware does not switch),
//! runs it until its slice ends (the host timer forces an exit), it
//! waits for an interrupt (`hlt`) or it ends, tells the scheduler, and
//! asks again. A processor with nothing to run sleeps until the next
//! blocked VM's interrupt is due, or until another processor kicks it
//! (an inter-processor interrupt) because a VM waits that it can take.
//! When every VM has ended, the boot processor collects their
//! [`Report`]s ([`run_all`]).
//!
//! Every VM is behind a lock that the processor running it holds, and a
//! processor holds at most one at a time: when a VM moves (another
//! processor stole it), the new processor waits until the old one has
//! unloaded it.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use jos_hv::msr::VirtualMsrs;
use jos_hv::platform::{Clock, Platform};
use jos_hv::rtc::DateTime;
use jos_hv::sched::{Config, Pick, Scheduler, VmStats, Yield};
use jos_hv::seg::StartState;
use jos_hv::stats::ExitStats;
use jos_hv::virtio::Devices;
use jos_hv::Vendor;
use uefi::CStr16;

use crate::arch::smp::Trampoline;
use crate::arch::timer::Timer;
use crate::arch::{gdt, idt, pic, timer};
use crate::cpu;
use crate::mem::PhysMemory;
use crate::println;
use crate::sync::{Guard, SpinLock};
use crate::vm::fpu::Fpu;
use crate::vm::host::{self, HostCpu, HostPages, Unswitched};
use crate::vm::{self, GuestMemory, Outcome, Slice, Stop, Vcpu};

/// Frames for one virtual CPU's control structures and second-level
/// tables (4 KiB EPT pages over 256 MiB take about 520 KiB).
pub const VM_FRAMES: u64 = 4 << 20;
const AP_STACK_BYTES: usize = 256 << 10;
/// CR4.VMXE: each processor turns it on for itself.
const CR4_VMXE: u64 = 1 << 13;
const CONFIG_FILE: &CStr16 = uefi::cstr16!("\\EFI\\JUANITOS\\VMS");
/// ICR: fixed delivery, physical destination, assert.
const ICR_FIXED: u32 = 1 << 14;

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
    /// From its first entry to its end.
    pub cycles: u64,
    /// What the scheduler gave it.
    pub sched: VmStats,
}

fn failed(label: String, why: String) -> Report {
    Report {
        label,
        outcome: Outcome::Stopped(why),
        stats: ExitStats::new(),
        cpu: Vec::new(),
        cycles: 0,
        sched: VmStats::default(),
    }
}

/// The boot volume's `\EFI\JUANITOS\VMS` (defaults without one). Call
/// while the firmware's boot services last.
pub fn read_config() -> Config {
    let Ok(fs) = uefi::boot::get_image_file_system(uefi::boot::image_handle()) else {
        return Config::default();
    };
    let Ok(bytes) = uefi::fs::FileSystem::new(fs).read(CONFIG_FILE) else {
        return Config::default();
    };
    let (config, problems) = Config::parse(&String::from_utf8_lossy(&bytes));
    for p in problems {
        println!("{CONFIG_FILE}: {p}, ignored");
    }
    config
}

/// How a VM ended, while its virtual CPU could still say.
struct Ended {
    outcome: Outcome,
    cpu: Vec<String>,
    at: u64,
}

/// A VM between its runs (or in one, behind its lock).
struct Vm {
    /// Its number for the scheduler and the configuration.
    index: usize,
    label: String,
    vcpu: Box<dyn Vcpu + Send>,
    fpu: Fpu,
    unswitched: Unswitched,
    memory: GuestMemory,
    platform: Platform,
    msrs: VirtualMsrs,
    stats: ExitStats,
    /// When it first ran.
    started: Option<u64>,
    ended: Option<Ended>,
}

impl Vm {
    /// Build the virtual CPU of VM `index` (on the boot processor, which
    /// is a host already). The error is the VM's label and what failed.
    fn build(job: Job, index: usize) -> Result<Self, (String, String)> {
        let Job {
            label,
            memory,
            start,
            mut frames,
            vendor,
            tsc_hz,
            now,
            devices,
            ..
        } = job;
        // Before the virtual CPU: shadow paging takes what is left.
        let fpu = Fpu::new(&mut frames);
        let vcpu: Result<Box<dyn Vcpu + Send>, String> = match vendor {
            Vendor::Intel => {
                vm::vmx::VmxVcpu::new(&mut frames, &memory, &start).map(|v| Box::new(v) as _)
            }
            _ => vm::svm::SvmVcpu::new(&mut frames, &memory, &start, vm::svm::asid(index))
                .map(|v| Box::new(v) as _),
        };
        let (vcpu, fpu) = match (vcpu, fpu) {
            (Ok(vcpu), Ok(fpu)) => (vcpu, fpu),
            (Err(e), _) | (_, Err(e)) => {
                return Err((label, alloc::format!("cannot create the virtual CPU: {e}")))
            }
        };
        let clock = Clock {
            start: cpu::rdtsc(),
            hz: tsc_hz,
        };
        let mut platform = Platform::new(clock, now);
        platform.attach(devices);
        Ok(Vm {
            index,
            label,
            vcpu,
            fpu,
            unswitched: Unswitched::new(vendor),
            memory,
            platform,
            msrs: VirtualMsrs::new(),
            stats: ExitStats::new(),
            started: None,
            ended: None,
        })
    }

    /// Put it on this processor.
    fn switch_in(&mut self, host: &HostCpu) -> Result<(), String> {
        self.vcpu.load(host)?;
        self.unswitched.restore();
        self.fpu.load();
        Ok(())
    }

    /// Take it off this processor.
    fn switch_out(&mut self) {
        self.fpu.save();
        self.unswitched.save();
        if let Err(e) = self.vcpu.unload() {
            println!("{}: {e}", self.label);
        }
    }

    /// Run it until TSC value `until` at the latest.
    fn run(&mut self, timer: &mut Timer, until: u64) -> Yield {
        if self.started.is_none() {
            self.started = Some(cpu::rdtsc());
            println!(
                "{}: virtual CPU on {} (processor {}), entering the guest",
                self.label,
                self.vcpu.name(),
                pic::apic_id()
            );
        }
        let stop = vm::run_guest(
            &self.label,
            self.vcpu.as_mut(),
            &self.memory,
            &mut self.stats,
            &mut self.platform,
            &mut self.msrs,
            Slice { timer, until },
        );
        match stop {
            Stop::Preempted => Yield::Preempted,
            Stop::Blocked(deadline) => Yield::Blocked(deadline),
            Stop::Ended(outcome) => {
                self.end(outcome);
                Yield::Finished
            }
        }
    }

    /// Record its end (while it is still loaded: a VMCS can only be read
    /// on the processor it is current on).
    fn end(&mut self, outcome: Outcome) {
        vm::finish_guest(&self.label, &mut self.platform, &self.msrs);
        self.ended = Some(Ended {
            outcome,
            cpu: self.vcpu.describe(),
            at: cpu::rdtsc(),
        });
    }

    fn report(&mut self, sched: VmStats) -> Report {
        let (outcome, cpu, at) = match self.ended.take() {
            Some(e) => (e.outcome, e.cpu, e.at),
            None => (
                Outcome::Stopped(String::from("it never ran")),
                Vec::new(),
                0,
            ),
        };
        Report {
            label: core::mem::take(&mut self.label),
            outcome,
            stats: core::mem::take(&mut self.stats),
            cpu,
            cycles: self.started.map_or(0, |s| at.saturating_sub(s)),
            sched,
        }
    }
}

/// What every processor shares.
struct Machine {
    sched: SpinLock<Scheduler>,
    vms: Vec<SpinLock<Vm>>,
    /// The local APIC ID of each processor the scheduler numbers.
    ids: Vec<u32>,
}

/// Run what the scheduler says on this processor until every VM has
/// ended.
fn cpu_loop(m: &Machine, host: &HostCpu) {
    let cpu = host.index;
    let mut timer = Timer::default();
    let mut loaded: Option<(usize, Guard<'_, Vm>)> = None;
    let mut back: Option<(usize, u64, Yield)> = None;
    loop {
        let (pick, kick) = {
            let mut sched = m.sched.lock();
            if let Some((vm, ran, how)) = back.take() {
                sched.put(cpu, vm, ran, how);
            }
            let pick = sched.pick(cpu, cpu::rdtsc());
            (pick, sched.kick())
        };
        if let Some(id) = kick.and_then(|k| m.ids.get(k)) {
            pic::send_ipi(*id, ICR_FIXED | u32::from(timer::KICK));
        }
        let next = match pick {
            Pick::Run { vm, .. } => Some(vm),
            _ => None,
        };
        if loaded.as_ref().map(|(i, _)| *i) != next {
            if let Some((_, mut vm)) = loaded.take() {
                vm.switch_out();
            }
        }
        let (index, until) = match pick {
            Pick::Done => break,
            Pick::Idle { until } => {
                timer.nap(until);
                continue;
            }
            Pick::Run { vm, until } => (vm, until),
        };
        let vm = match &mut loaded {
            Some((_, vm)) => vm,
            None => {
                let Some(slot) = m.vms.get(index) else {
                    back = Some((index, 0, Yield::Finished));
                    continue;
                };
                let mut vm = slot.lock();
                if let Err(e) = vm.switch_in(host) {
                    vm.ended = Some(Ended {
                        outcome: Outcome::Stopped(alloc::format!("cannot load it here: {e}")),
                        cpu: Vec::new(),
                        at: cpu::rdtsc(),
                    });
                    back = Some((index, 0, Yield::Finished));
                    continue;
                }
                &mut loaded.insert((index, vm)).1
            }
        };
        let began = cpu::rdtsc();
        let how = vm.run(&mut timer, until);
        back = Some((index, cpu::rdtsc().saturating_sub(began), how));
    }
    timer.arm(None);
}

/// A processor other than the boot one, from its start to its end.
struct Ap {
    /// The boot processor's control registers, for this one.
    cr0: u64,
    cr3: u64,
    cr4: u64,
    started: AtomicBool,
    state: AtomicU8,
    error: SpinLock<Option<String>>,
    index: usize,
    pages: HostPages,
    vendor: Vendor,
    machine: &'static Machine,
}

const STARTING: u8 = 0;
const RUNNING: u8 = 1;
const FAILED: u8 = 2;
const DONE: u8 = 3;
/// The boot processor gave up waiting: it must not run VMs.
const ABANDONED: u8 = 4;

/// Build every VM and run them all on this processor (with `gdt`) and
/// the `others` (local APIC IDs) the `trampoline` can wake. Returns
/// their reports, in order.
pub fn run_all(
    jobs: Vec<Job>,
    config: &Config,
    gdt: gdt::Loaded,
    pm: &mut PhysMemory,
    trampoline: Option<&Trampoline>,
    others: &[u32],
) -> Vec<Report> {
    let Some((vendor, cr3, tsc_hz)) = jobs.first().map(|j| (j.vendor, j.cr3, j.tsc_hz)) else {
        return Vec::new();
    };
    let enabled = HostPages::alloc(pm)
        .map_err(String::from)
        .and_then(|pages| host::enable(vendor, pages, 0, gdt, cr3));
    let bsp = match enabled {
        Ok(host) => host,
        Err(e) => {
            return jobs
                .into_iter()
                .map(|j| failed(j.label, alloc::format!("this processor cannot host: {e}")))
                .collect()
        }
    };

    let cpus = 1 + others.len();
    let mut sched = Scheduler::new(cpus, config.slice_cycles(tsc_hz));
    let mut vms = Vec::new();
    let mut reports: Vec<(usize, Report)> = Vec::new();
    for (i, job) in jobs.into_iter().enumerate() {
        match Vm::build(job, i) {
            Ok(vm) => {
                sched.add(config.weight(i));
                vms.push(SpinLock::new(vm));
            }
            Err((label, why)) => reports.push((i, failed(label, why))),
        }
    }
    let count = vms.len();
    let machine: &'static Machine = Box::leak(Box::new(Machine {
        sched: SpinLock::new(sched),
        vms,
        ids: core::iter::once(pic::apic_id())
            .chain(others.iter().copied())
            .collect(),
    }));

    let env = Env {
        vendor,
        cr3,
        tsc_hz,
    };
    let aps = start_processors(machine, trampoline, others, pm, env);
    println!(
        "Scheduler: {count} VM(s) on {} processor(s), {} ms slices",
        1 + aps.len(),
        config.slice_ms
    );
    cpu_loop(machine, &bsp);
    for ap in &aps {
        while ap.state.load(Ordering::Acquire) != DONE {
            core::hint::spin_loop();
        }
    }

    for (n, slot) in machine.vms.iter().enumerate() {
        let stats = machine.sched.lock().stats(n).unwrap_or_default();
        let mut vm = slot.lock();
        reports.push((vm.index, vm.report(stats)));
    }
    reports.sort_by_key(|(i, _)| *i);
    reports.into_iter().map(|(_, r)| r).collect()
}

/// What every processor is set up with.
#[derive(Clone, Copy)]
struct Env {
    vendor: Vendor,
    /// The kernel's page tables.
    cr3: u64,
    tsc_hz: u64,
}

/// Wake the other processors into [`cpu_loop`]; those that do not come
/// up are taken out of the scheduler. Returns those that run.
fn start_processors(
    machine: &'static Machine,
    trampoline: Option<&Trampoline>,
    others: &[u32],
    pm: &mut PhysMemory,
    env: Env,
) -> Vec<&'static Ap> {
    let mut running = Vec::new();
    let mut usable = trampoline;
    for (n, id) in others.iter().enumerate() {
        let index = n + 1;
        match usable.map(|t| start(t, machine, (*id, index), pm, env)) {
            Some(Ok(ap)) => running.push(ap),
            Some(Err((e, page_free))) => {
                println!("Processor {id}: {e}");
                if !page_free {
                    // The start-up page may still be in use: no more.
                    usable = None;
                }
                machine.sched.lock().offline(index);
            }
            None => machine.sched.lock().offline(index),
        }
    }
    running
}

/// Wake processor `id` (a local APIC ID) as number `index` and wait
/// until it runs VMs. The error says whether the start-up page is free
/// again.
fn start(
    trampoline: &Trampoline,
    machine: &'static Machine,
    (id, index): (u32, usize),
    pm: &mut PhysMemory,
    env: Env,
) -> Result<&'static Ap, (String, bool)> {
    let Env {
        vendor,
        cr3,
        tsc_hz,
    } = env;
    let pages = HostPages::alloc(pm).map_err(|e| (String::from(e), true))?;
    let ap: &'static Ap = Box::leak(Box::new(Ap {
        cr0: cpu::read_cr0(),
        cr3,
        cr4: cpu::read_cr4() & !CR4_VMXE,
        started: AtomicBool::new(false),
        state: AtomicU8::new(STARTING),
        error: SpinLock::new(None),
        index,
        pages,
        vendor,
        machine,
    }));
    let stack = Box::leak(alloc::vec![0u8; AP_STACK_BYTES].into_boxed_slice());
    let stack_top = (stack.as_ptr() as u64 + AP_STACK_BYTES as u64) & !15;
    trampoline
        .start(
            id,
            ap_main,
            ap as *const Ap as u64,
            stack_top,
            &ap.started,
            tsc_hz,
        )
        .map_err(|e| (alloc::format!("did not start: {e}"), false))?;
    let deadline = cpu::rdtsc().saturating_add(tsc_hz);
    loop {
        match ap.state.load(Ordering::Acquire) {
            RUNNING | DONE => return Ok(ap),
            FAILED => {
                let why = ap.error.lock().take().unwrap_or_default();
                return Err((alloc::format!("cannot run guests: {why}"), true));
            }
            _ if cpu::rdtsc() >= deadline => {
                if ap
                    .state
                    .compare_exchange(STARTING, ABANDONED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Err((String::from("not ready within a second"), true));
                }
            }
            _ => core::hint::spin_loop(),
        }
    }
}

/// A woken processor, from the trampoline: in long mode on the low copy
/// of the kernel's page tables, on its own stack, interrupts off.
extern "sysv64" fn ap_main(arg: u64) -> ! {
    // SAFETY: `arg` is the `Ap` that `start` leaked for this processor.
    let ap = unsafe { &*(arg as *const Ap) };
    // SAFETY: the boot processor's values, which suit this one (the
    // firmware set every processor up alike); the kernel's tables map
    // everything the low copy does.
    unsafe {
        cpu::write_cr3(ap.cr3);
        cpu::write_cr0(ap.cr0);
        cpu::write_cr4(ap.cr4);
    }
    ap.started.store(true, Ordering::Release);
    let gdt = gdt::init();
    idt::load();
    match ap_init(ap, gdt) {
        Err(e) => {
            *ap.error.lock() = Some(e);
            ap.state.store(FAILED, Ordering::Release);
        }
        Ok(host) => {
            if ap
                .state
                .compare_exchange(STARTING, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                cpu_loop(ap.machine, &host);
                ap.state.store(DONE, Ordering::Release);
            }
        }
    }
    cpu::halt_forever()
}

fn ap_init(ap: &Ap, gdt: gdt::Loaded) -> Result<HostCpu, String> {
    pic::silence_ap().map_err(String::from)?;
    timer::init_cpu();
    vm::probe(ap.vendor)?;
    host::enable(ap.vendor, ap.pages, ap.index, gdt, ap.cr3)
}
