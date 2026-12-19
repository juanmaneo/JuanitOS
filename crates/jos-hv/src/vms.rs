// SPDX-License-Identifier: BSD-3-Clause
//! The virtual machines and the processors that run them.
//!
//! Each [`Job`] is a guest with shared RAM and devices and one or more
//! independent vCPUs. The boot processor builds each vCPU's VMCS or
//! VMCB, floating-point state and scheduler entity, then wakes the other
//! processors. Each host processor asks the scheduler what vCPU to run,
//! restores its non-VM-switched state, executes it until its slice ends
//! (the host timer forces an exit), it waits for an interrupt (`hlt`) or
//! it ends, tells the scheduler, and asks again. Application processors
//! start only after the guest sends INIT/SIPI. A processor with nothing
//! runnable sleeps until an interrupt or another processor kicks it.
//! Once every vCPU has ended, the boot processor collects the [`Report`]s
//! ([`run_all`]).
//!
//! Each vCPU has its own lock; a host processor holds only that vCPU's
//! lock while it runs. Guest RAM is shared, and the shared [`Platform`]
//! lock protects device service only around VM exits, never guest entry,
//! so vCPUs of the same guest can execute concurrently.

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
use jos_hv::virtio::pci::Devices as PciDevices;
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

/// A guest, with its vCPUs scheduled independently.
pub struct Job {
    /// What its console lines and reports start with.
    pub label: String,
    pub memory: GuestMemory,
    pub start: StartState,
    /// A pool containing `VM_FRAMES` for every vCPU.
    pub frames: PhysMemory,
    pub vendor: Vendor,
    pub cr3: u64,
    pub tsc_hz: u64,
    pub now: DateTime,
    pub devices: Devices,
    pub pci_devices: PciDevices,
    pub cpus: usize,
}

/// How a vCPU ended.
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

/// The boot volume's `\\EFI\\JUANITOS\\VMS` (defaults without one). Call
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

/// How one vCPU ended, while its backend state was still loaded.
struct Ended {
    outcome: Outcome,
    cpu: Vec<String>,
    at: u64,
}

/// One independently scheduled virtual processor.
struct VcpuContext {
    order: usize,
    guest: usize,
    local_id: usize,
    cpus: usize,
    label: String,
    vendor: Vendor,
    vcpu: Box<dyn Vcpu + Send>,
    fpu: Fpu,
    unswitched: Unswitched,
    msrs: VirtualMsrs,
    stats: ExitStats,
    started: Option<u64>,
    ended: Option<Ended>,
}

impl VcpuContext {
    fn switch_in(&mut self, host: &HostCpu) -> Result<(), String> {
        self.vcpu.load(host)?;
        self.unswitched.restore();
        self.fpu.load();
        Ok(())
    }

    fn switch_out(&mut self) {
        self.fpu.save();
        self.unswitched.save();
        if let Err(e) = self.vcpu.unload() {
            println!("{}: {e}", self.label);
        }
    }

    fn apply_events(
        &mut self,
        events: &SpinLock<Vec<jos_hv::interrupts::CpuEvent>>,
    ) -> Result<(), String> {
        let pending = core::mem::take(&mut *events.lock());
        for event in pending {
            match event {
                jos_hv::interrupts::CpuEvent::Init => {
                    self.vcpu.reset(&StartState::real_mode(0, 0))?;
                    self.fpu.reset();
                    self.unswitched = Unswitched::new(self.vendor);
                    self.unswitched.restore();
                    self.msrs = VirtualMsrs::new();
                }
                jos_hv::interrupts::CpuEvent::Startup(vector) => {
                    self.vcpu.reset(&StartState::sipi(vector))?;
                }
                jos_hv::interrupts::CpuEvent::Nmi => self.vcpu.inject_nmi()?,
                jos_hv::interrupts::CpuEvent::Interrupt => {}
            }
        }
        Ok(())
    }

    fn run(&mut self, shared: &vm::GuestShared, timer: &mut Timer, until: u64) -> Stop {
        if self.started.is_none() {
            self.started = Some(cpu::rdtsc());
            println!(
                "{}: virtual CPU {} on {} (processor {}), entering the guest",
                self.label,
                self.local_id,
                self.vcpu.name(),
                pic::apic_id()
            );
        }
        vm::run_guest(
            &self.label,
            self.vcpu.as_mut(),
            &mut self.stats,
            shared,
            &mut self.msrs,
            vm::GuestTopology {
                index: self.local_id,
                cpus: self.cpus,
            },
            Slice { timer, until },
        )
    }

    fn end(&mut self, outcome: Outcome, shared: &vm::GuestShared) {
        let mut platform = shared.platform.lock();
        vm::finish_guest(&self.label, &mut platform, &self.msrs);
        self.ended = Some(Ended {
            outcome,
            cpu: self.vcpu.describe(),
            at: cpu::rdtsc(),
        });
    }

    fn report(&mut self, sched: VmStats, fallback: Option<Outcome>) -> Report {
        let (outcome, cpu, at) = match self.ended.take() {
            Some(ended) => (ended.outcome, ended.cpu, ended.at),
            None => (
                fallback.unwrap_or_else(|| Outcome::Stopped(String::from("it never ran"))),
                Vec::new(),
                cpu::rdtsc(),
            ),
        };
        Report {
            label: core::mem::take(&mut self.label),
            outcome,
            stats: core::mem::take(&mut self.stats),
            cpu,
            cycles: self.started.map_or(0, |started| at.saturating_sub(started)),
            sched,
        }
    }
}

/// Build the shared guest devices and every independent vCPU state.
fn build_guest(
    job: Job,
    order: usize,
    guest: usize,
    first_scheduler_id: usize,
) -> Result<(vm::GuestShared, Vec<VcpuContext>), (String, String)> {
    let Job {
        label,
        memory,
        start,
        mut frames,
        vendor,
        tsc_hz,
        now,
        devices,
        pci_devices,
        cpus,
        ..
    } = job;
    let mut platform = Platform::new_smp(
        Clock {
            start: cpu::rdtsc(),
            hz: tsc_hz,
        },
        now,
        cpus,
    );
    platform.attach(devices);
    platform.attach_pci(pci_devices);
    let mut contexts = Vec::new();
    for local_id in 0..cpus {
        let scheduler_id = first_scheduler_id + local_id;
        let start = if local_id == 0 {
            start
        } else {
            StartState::real_mode(0, 0)
        };
        let mut cpu_frames = frames
            .carve(VM_FRAMES)
            .map_err(|error| (label.clone(), alloc::format!("vCPU {local_id}: {error}")))?;
        let fpu = Fpu::new(&mut cpu_frames);
        let vcpu: Result<Box<dyn Vcpu + Send>, String> = match vendor {
            Vendor::Intel => vm::vmx::VmxVcpu::new(&mut cpu_frames, &memory, &start)
                .map(|vcpu| Box::new(vcpu) as _),
            _ => vm::svm::SvmVcpu::new(
                &mut cpu_frames,
                &memory,
                &start,
                vm::svm::asid(scheduler_id),
            )
            .map(|vcpu| Box::new(vcpu) as _),
        };
        let (vcpu, fpu) = match (vcpu, fpu) {
            (Ok(vcpu), Ok(fpu)) => (vcpu, fpu),
            (Err(error), _) | (_, Err(error)) => {
                return Err((
                    label,
                    alloc::format!("cannot create vCPU {local_id}: {error}"),
                ))
            }
        };
        contexts.push(VcpuContext {
            order,
            guest,
            local_id,
            cpus,
            label: if cpus == 1 {
                label.clone()
            } else {
                alloc::format!("{label}/cpu{local_id}")
            },
            vendor,
            vcpu,
            fpu,
            unswitched: Unswitched::new(vendor),
            msrs: VirtualMsrs::new(),
            stats: ExitStats::new(),
            started: None,
            ended: None,
        });
    }
    Ok((
        vm::GuestShared {
            label,
            memory,
            platform: SpinLock::new(platform),
            active_vcpus: core::sync::atomic::AtomicUsize::new(0),
            peak_vcpus: core::sync::atomic::AtomicUsize::new(0),
        },
        contexts,
    ))
}

/// What every processor shares.
struct Machine {
    sched: SpinLock<Scheduler>,
    guests: Vec<vm::GuestShared>,
    vcpus: Vec<SpinLock<VcpuContext>>,
    events: Vec<SpinLock<Vec<jos_hv::interrupts::CpuEvent>>>,
    guest_vcpus: Vec<Vec<usize>>,
    outcomes: Vec<SpinLock<Option<Outcome>>>,
    /// The local APIC ID of each processor the scheduler numbers.
    ids: Vec<u32>,
}

/// Dispatch controller events after the sender has released the shared
/// Platform lock. No target vCPU lock is acquired here.
fn dispatch_notifications(
    machine: &Machine,
    guest: usize,
    notifications: Vec<jos_hv::interrupts::Notification>,
    source_cpu: usize,
) {
    for notification in notifications {
        let Some(target) = machine
            .guest_vcpus
            .get(guest)
            .and_then(|vcpus| vcpus.get(notification.cpu))
            .copied()
        else {
            continue;
        };
        let (kick_cpu, idle) = {
            let mut scheduler = machine.sched.lock();
            let Some(state) = scheduler.state(target) else {
                continue;
            };
            if state == jos_hv::sched::State::Finished {
                continue;
            }
            let prior_running = match state {
                jos_hv::sched::State::Running(cpu) => Some(cpu),
                _ => None,
            };
            if matches!(notification.event, jos_hv::interrupts::CpuEvent::Startup(_))
                && state != jos_hv::sched::State::Starting
            {
                continue;
            }
            let Some(events) = machine.events.get(target) else {
                continue;
            };
            events.lock().push(notification.event);
            match notification.event {
                jos_hv::interrupts::CpuEvent::Init => {
                    scheduler.init_vcpu(target);
                }
                jos_hv::interrupts::CpuEvent::Startup(_) => {
                    scheduler.wake_vcpu(target);
                }
                jos_hv::interrupts::CpuEvent::Nmi | jos_hv::interrupts::CpuEvent::Interrupt => {
                    scheduler.interrupt_vcpu(target);
                }
            }
            let current = scheduler.state(target);
            let running = match current {
                Some(jos_hv::sched::State::Running(cpu)) => Some(cpu),
                _ => prior_running,
            };
            let wake_cpu = (current == Some(jos_hv::sched::State::Runnable)
                && !matches!(
                    state,
                    jos_hv::sched::State::Runnable | jos_hv::sched::State::Running(_)
                ))
            .then(|| scheduler.home(target))
            .flatten();
            let kick_cpu = running
                .filter(|cpu| *cpu != source_cpu)
                .or_else(|| wake_cpu.filter(|cpu| *cpu != source_cpu));
            let idle = if kick_cpu.is_none() {
                scheduler.kick()
            } else {
                None
            };
            (kick_cpu, idle)
        };
        if let Some(cpu) = kick_cpu.or(idle) {
            if let Some(id) = machine.ids.get(cpu) {
                pic::send_ipi(*id, ICR_FIXED | u32::from(timer::KICK));
            }
        }
    }
}

/// Stop every vCPU of one guest after a machine-wide guest outcome.
fn stop_guest(machine: &Machine, guest: usize, outcome: Outcome, source_cpu: usize) {
    let Some(end) = machine.outcomes.get(guest) else {
        return;
    };
    {
        let mut status = end.lock();
        if status.is_some() {
            return;
        }
        *status = Some(outcome);
    }
    if let Some(vcpus) = machine.guest_vcpus.get(guest) {
        let mut scheduler = machine.sched.lock();
        for vcpu in vcpus {
            scheduler.finish_vcpu(*vcpu);
        }
    }
    for (cpu, id) in machine.ids.iter().enumerate() {
        if cpu != source_cpu {
            pic::send_ipi(*id, ICR_FIXED | u32::from(timer::KICK));
        }
    }
}

/// Is this outcome a shutdown of the whole guest rather than one CPU?
fn stops_guest(local_cpu: usize, outcome: &Outcome) -> bool {
    local_cpu == 0
        || matches!(
            outcome,
            Outcome::Reset | Outcome::PoweredOff | Outcome::TripleFault | Outcome::Stopped(_)
        )
}

/// Run what the scheduler says on this processor until every vCPU has
/// ended.
fn cpu_loop(machine: &Machine, host: &HostCpu) {
    let cpu = host.index;
    let mut timer = Timer::default();
    let mut loaded: Option<(usize, Guard<'_, VcpuContext>)> = None;
    let mut back: Option<(usize, u64, Yield)> = None;
    loop {
        let (pick, kick) = {
            let mut sched = machine.sched.lock();
            if let Some((vcpu, ran, how)) = back.take() {
                sched.put(cpu, vcpu, ran, how);
            }
            let pick = sched.pick(cpu, cpu::rdtsc());
            (pick, sched.kick())
        };
        if let Some(id) = kick.and_then(|k| machine.ids.get(k)) {
            pic::send_ipi(*id, ICR_FIXED | u32::from(timer::KICK));
        }
        let next = match pick {
            Pick::Run { vm, .. } => Some(vm),
            _ => None,
        };
        if loaded.as_ref().map(|(i, _)| *i) != next {
            if let Some((_, mut vcpu)) = loaded.take() {
                vcpu.switch_out();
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
        let vcpu = match &mut loaded {
            Some((_, vcpu)) => vcpu,
            None => {
                let Some(slot) = machine.vcpus.get(index) else {
                    back = Some((index, 0, Yield::Finished));
                    continue;
                };
                let mut vcpu = slot.lock();
                if let Err(error) = vcpu.switch_in(host) {
                    let outcome = Outcome::Stopped(alloc::format!("cannot load it here: {error}"));
                    vcpu.ended = Some(Ended {
                        outcome: outcome.clone(),
                        cpu: Vec::new(),
                        at: cpu::rdtsc(),
                    });
                    if stops_guest(vcpu.local_id, &outcome) {
                        stop_guest(machine, vcpu.guest, outcome, cpu);
                    }
                    back = Some((index, 0, Yield::Finished));
                    continue;
                }
                &mut loaded.insert((index, vcpu)).1
            }
        };
        let Some(shared) = machine.guests.get(vcpu.guest) else {
            back = Some((index, 0, Yield::Finished));
            continue;
        };
        let Some(events) = machine.events.get(index) else {
            back = Some((index, 0, Yield::Finished));
            continue;
        };
        if let Err(error) = vcpu.apply_events(events) {
            let outcome = Outcome::Stopped(error);
            vcpu.end(outcome.clone(), shared);
            if stops_guest(vcpu.local_id, &outcome) {
                stop_guest(machine, vcpu.guest, outcome, cpu);
            }
            back = Some((index, 0, Yield::Finished));
            continue;
        }
        let began = cpu::rdtsc();
        let stop = vcpu.run(shared, &mut timer, until);
        let how = match stop {
            Stop::Preempted => Yield::Preempted,
            Stop::Blocked(deadline) => Yield::Blocked(deadline),
            Stop::Notifications(notifications) => {
                dispatch_notifications(machine, vcpu.guest, notifications, cpu);
                Yield::Preempted
            }
            Stop::Ended(outcome) => {
                vcpu.end(outcome.clone(), shared);
                if stops_guest(vcpu.local_id, &outcome) {
                    stop_guest(machine, vcpu.guest, outcome, cpu);
                }
                Yield::Finished
            }
        };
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
    let mut guests = Vec::new();
    let mut vcpus = Vec::new();
    let mut events = Vec::new();
    let mut guest_vcpus = Vec::new();
    let mut outcomes = Vec::new();
    let mut reports: Vec<(usize, usize, Report)> = Vec::new();
    for (order, job) in jobs.into_iter().enumerate() {
        let guest = guests.len();
        let first = vcpus.len();
        match build_guest(job, order, guest, first) {
            Ok((shared, contexts)) => {
                let guest_ids: Vec<usize> = (first..first + contexts.len()).collect();
                for context in contexts {
                    if context.local_id == 0 {
                        sched.add(config.weight(order));
                    } else {
                        sched.add_blocked(config.weight(order));
                    }
                    vcpus.push(SpinLock::new(context));
                    events.push(SpinLock::new(Vec::new()));
                }
                guest_vcpus.push(guest_ids);
                guests.push(shared);
                outcomes.push(SpinLock::new(None));
            }
            Err((label, why)) => reports.push((order, 0, failed(label, why))),
        }
    }
    let count = vcpus.len();
    let machine: &'static Machine = Box::leak(Box::new(Machine {
        sched: SpinLock::new(sched),
        guests,
        vcpus,
        events,
        guest_vcpus,
        outcomes,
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
    let unit = if count == machine.guests.len() {
        "VM"
    } else {
        "vCPU"
    };
    println!(
        "Scheduler: {count} {unit}(s) on {} processor(s), {} ms slices",
        1 + aps.len(),
        config.slice_ms
    );
    cpu_loop(machine, &bsp);
    for ap in &aps {
        while ap.state.load(Ordering::Acquire) != DONE {
            core::hint::spin_loop();
        }
    }

    for guest in &machine.guests {
        println!(
            "Guest {}: peak concurrent vCPU execution: {}",
            guest.label,
            guest.peak_concurrent_vcpus()
        );
    }
    for (n, slot) in machine.vcpus.iter().enumerate() {
        let stats = machine.sched.lock().stats(n).unwrap_or_default();
        let mut vcpu = slot.lock();
        let fallback = machine
            .outcomes
            .get(vcpu.guest)
            .and_then(|outcome| outcome.lock().clone());
        reports.push((vcpu.order, vcpu.local_id, vcpu.report(stats, fallback)));
    }
    reports.sort_by_key(|(order, local, _)| (*order, *local));
    reports.into_iter().map(|(_, _, report)| report).collect()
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
