// SPDX-License-Identifier: BSD-3-Clause
//! Which VM runs where and for how long: the scheduler's policy, apart
//! from the processors that carry it out (`vms.rs` in the kernel).
//!
//! There can be more vCPUs than processors. Each VM or vCPU scheduling
//! entity has a home processor, whose run queue it is in; entities are
//! spread evenly over the processors as they are added
//! ([`Scheduler::add`]). An entity is
//!
//! - [`State::Runnable`]: waiting in its queue for the processor;
//! - [`State::Running`]: on a processor now;
//! - [`State::Blocked`]: halted with interrupts on, waiting for its next
//!   device event (a TSC deadline); it costs no processor time until
//!   then;
//! - [`State::Finished`]: done for good (halted with interrupts off,
//!   reset, crashed).
//!
//! The policy is a weighted fair share, the idea behind Xen's credit
//! scheduler and Linux's CFS: each entity has a weight (256 by default)
//! and a virtual time that grows with the processor time it uses, divided
//! by its weight; a processor runs the runnable entity of its queue with
//! the least virtual time, for at most a time slice when others wait, so
//! under contention each entity gets processor time in proportion to its
//! weight. A vCPU that wakes up is placed half a slice ahead of the
//! queue's least virtual time (a sleeper's credit, like Xen's BOOST): it
//! preempts a busy entity and takes its interrupt promptly, but cannot hoard
//! the time it spent asleep. Equal virtual times go round-robin.
//!
//! A processor whose queue has nothing runnable steals the next entity of
//! the busiest queue that has one waiting (work stealing); with nothing
//! to steal either, it sleeps until its first blocked entity's deadline (and
//! looks again a slice later while other processors have runnable entities). When a vCPU
//! waits in a queue that an idle processor could take it from,
//! [`Scheduler::kick`] names that processor, for the kernel to wake it
//! with an inter-processor interrupt.
//!
//! A processor reports how its entity came back ([`Scheduler::put`]) and asks
//! what to do next ([`Scheduler::pick`]); both happen under one lock in
//! the kernel. Times are TSC values; nothing here reads a clock.
//!
//! [`Config`] is the boot volume's `\EFI\JUANITOS\VMS` file, which says
//! how many VMs to run, the slice and the weights.

use alloc::string::String;
use alloc::vec::Vec;

use crate::policy::{parse_mac, PortConfig, PortRole, Segment, MAX_PORTS};

/// The weight of a VM nobody gave one.
pub const DEFAULT_WEIGHT: u32 = 256;
/// The largest weight (Xen's range: 1 to 65535).
pub const MAX_WEIGHT: u32 = 65_535;
/// The time slice when the configuration names none.
pub const DEFAULT_SLICE_MS: u64 = 10;
/// The longest slice a configuration may ask for.
pub const MAX_SLICE_MS: u64 = 1_000;
/// The most VMs a configuration may ask for.
pub const MAX_VMS: usize = 64;
/// The most virtual processors configured for one guest.
pub const MAX_VCPUS: usize = 64;

/// Where a VM or vCPU is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Runnable,
    /// On processor `.0`.
    Running(usize),
    /// Waiting for TSC value `.0`, its next device event.
    Blocked(u64),
    /// Application processor waiting for its first INIT/SIPI startup.
    Starting,
    Finished,
}

/// How a VM came back from a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Yield {
    /// It could go on: its time was up, or another VM's event was due.
    Preempted,
    /// It waits for an interrupt that comes at TSC value `.0`.
    Blocked(u64),
    /// It will not run again.
    Finished,
}

/// What a processor does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Run VM `vm` until TSC value `until` (`u64::MAX`: until it stops
    /// by itself, nothing else waits for the processor).
    Run { vm: usize, until: u64 },
    /// Nothing to run: sleep until TSC value `until`, then ask again.
    Idle { until: u64 },
    /// Every VM has finished.
    Done,
}

/// What the scheduler did with a VM, for the summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmStats {
    /// Times it was given a processor.
    pub slices: u64,
    /// TSC cycles it had a processor for.
    pub cycles: u64,
    /// Times it waited for an interrupt.
    pub blocks: u64,
    /// Times it was taken off a processor for another VM.
    pub preemptions: u64,
    /// Times a processor other than its home took it.
    pub migrations: u64,
}

impl VmStats {
    /// One line for the summary: "12 ms on CPU in 5 slices, 3 waits,
    /// 2 preemptions, 1 migration".
    pub fn summary(&self, tsc_hz: u64) -> String {
        let ms = (u128::from(self.cycles) * 1000)
            .checked_div(u128::from(tsc_hz))
            .unwrap_or(0);
        let plural =
            |n: u64, what: &str| alloc::format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        alloc::format!(
            "{ms} ms on CPU in {}, {}, {}, {}",
            plural(self.slices, "slice"),
            plural(self.blocks, "wait"),
            plural(self.preemptions, "preemption"),
            plural(self.migrations, "migration")
        )
    }
}

#[derive(Debug, Clone)]
struct Entry {
    weight: u32,
    home: usize,
    state: State,
    /// Processor time used, scaled by [`DEFAULT_WEIGHT`] / weight.
    vtime: u64,
    /// When it last went to the back of its queue (round-robin order).
    queued: u64,
    stats: VmStats,
}

#[derive(Debug, Clone, Default)]
struct Cpu {
    offline: bool,
    /// The VM it ran last, if that VM may come back to it at once.
    last: Option<usize>,
    /// The queue's virtual clock: the virtual time of the VMs it ran,
    /// never going back. Wake-ups and migrations are placed against it.
    vclock: u64,
    /// It was told to sleep and has not asked again (nor been kicked).
    idle: bool,
}

/// The run queues of every processor.
#[derive(Debug, Clone)]
pub struct Scheduler {
    vms: Vec<Entry>,
    cpus: Vec<Cpu>,
    slice: u64,
    /// The round-robin clock: bumped every time a VM is queued.
    clock: u64,
}

impl Scheduler {
    /// Queues for `cpus` processors (at least one), slices of `slice`
    /// TSC cycles (at least one).
    pub fn new(cpus: usize, slice: u64) -> Self {
        Scheduler {
            vms: Vec::new(),
            cpus: alloc::vec![Cpu::default(); cpus.max(1)],
            slice: slice.max(1),
            clock: 0,
        }
    }

    /// A new runnable VM or vCPU, in the queue with the fewest entries.
    /// Returns its scheduler index.
    pub fn add(&mut self, weight: u32) -> usize {
        self.add_in_state(weight, State::Runnable)
    }

    /// A new startup-blocked vCPU. Only an explicit INIT/SIPI transition
    /// can make it runnable; it will not wake on a timer deadline.
    pub fn add_blocked(&mut self, weight: u32) -> usize {
        self.add_in_state(weight, State::Starting)
    }

    fn add_in_state(&mut self, weight: u32, state: State) -> usize {
        let home = self.least_loaded();
        let vtime = self.vclock(home);
        self.clock += 1;
        self.vms.push(Entry {
            weight: weight.clamp(1, MAX_WEIGHT),
            home,
            state,
            vtime,
            queued: self.clock,
            stats: VmStats::default(),
        });
        self.vms.len() - 1
    }

    /// Put a vCPU into the INIT wait state. Returns whether it changed.
    pub fn init_vcpu(&mut self, vcpu: usize) -> bool {
        let Some(entry) = self.vms.get_mut(vcpu) else {
            return false;
        };
        if entry.state == State::Finished || entry.state == State::Starting {
            return false;
        }
        entry.state = State::Starting;
        true
    }

    /// Make a startup-blocked vCPU runnable after its SIPI. Returns
    /// whether its state changed.
    pub fn wake_vcpu(&mut self, vcpu: usize) -> bool {
        let Some(entry) = self.vms.get_mut(vcpu) else {
            return false;
        };
        if entry.state != State::Starting {
            return false;
        }
        entry.state = State::Runnable;
        true
    }

    /// Wake a vCPU blocked by HLT after an interrupt. Returns whether
    /// its state changed.
    pub fn interrupt_vcpu(&mut self, vcpu: usize) -> bool {
        let Some(entry) = self.vms.get_mut(vcpu) else {
            return false;
        };
        if !matches!(entry.state, State::Blocked(_)) {
            return false;
        }
        entry.state = State::Runnable;
        true
    }

    /// Stop a vCPU because its VM has shut down or reset. Returns whether
    /// its state changed.
    pub fn finish_vcpu(&mut self, vcpu: usize) -> bool {
        let Some(entry) = self.vms.get_mut(vcpu) else {
            return false;
        };
        if entry.state == State::Finished {
            return false;
        }
        entry.state = State::Finished;
        true
    }

    /// Processor `cpu` will not run VMs (it did not start): its queue is
    /// spread over the others.
    pub fn offline(&mut self, cpu: usize) {
        let Some(c) = self.cpus.get_mut(cpu) else {
            return;
        };
        c.offline = true;
        if self.cpus.iter().all(|c| c.offline) {
            return;
        }
        for vm in 0..self.vms.len() {
            let to = self.least_loaded();
            if let Some(e) = self.vms.get_mut(vm).filter(|e| e.home == cpu) {
                e.home = to;
            }
        }
    }

    /// The processor VM `vm` is queued on.
    pub fn home(&self, vm: usize) -> Option<usize> {
        self.vms.get(vm).map(|e| e.home)
    }

    pub fn state(&self, vm: usize) -> Option<State> {
        self.vms.get(vm).map(|e| e.state)
    }

    pub fn stats(&self, vm: usize) -> Option<VmStats> {
        self.vms.get(vm).map(|e| e.stats)
    }

    /// Processor `cpu` is back from running VM `vm` for `ran` cycles.
    pub fn put(&mut self, cpu: usize, vm: usize, ran: u64, how: Yield) {
        self.clock += 1;
        let clock = self.clock;
        let Some(e) = self.vms.get_mut(vm) else {
            return;
        };
        e.stats.cycles = e.stats.cycles.saturating_add(ran);
        let scaled = u128::from(ran) * u128::from(DEFAULT_WEIGHT) / u128::from(e.weight);
        e.vtime = e
            .vtime
            .saturating_add(u64::try_from(scaled).unwrap_or(u64::MAX));
        e.queued = clock;
        let running = e.state == State::Running(cpu);
        if running {
            e.state = match how {
                Yield::Preempted => State::Runnable,
                Yield::Blocked(until) => {
                    e.stats.blocks += 1;
                    State::Blocked(until)
                }
                Yield::Finished => State::Finished,
            };
        }
        if let Some(c) = self.cpus.get_mut(cpu) {
            c.last = (how == Yield::Preempted && running).then_some(vm);
        }
    }

    /// What processor `cpu` does at TSC value `now` (a processor the
    /// scheduler was not made for has nothing to do).
    pub fn pick(&mut self, cpu: usize, now: u64) -> Pick {
        if cpu >= self.cpus.len() {
            return Pick::Done;
        }
        if let Some(first) = self.next_in(cpu).and_then(|vm| self.vms.get(vm)) {
            self.raise_vclock(cpu, first.vtime);
        }
        self.wake(cpu, now);
        let last = self.cpus.get_mut(cpu).and_then(|c| {
            c.idle = false;
            c.last.take()
        });
        let chosen = self.next_in(cpu).or_else(|| self.steal(cpu));
        let Some(vm) = chosen else {
            return self.idle(cpu, now);
        };
        if let Some(e) = last.filter(|l| *l != vm).and_then(|l| self.vms.get_mut(l)) {
            e.stats.preemptions += 1;
        }
        let others_wait = self
            .vms
            .iter()
            .enumerate()
            .any(|(i, e)| i != vm && e.home == cpu && e.state == State::Runnable);
        let slice_end = if others_wait {
            now.saturating_add(self.slice)
        } else {
            u64::MAX
        };
        let until = self
            .first_deadline(cpu)
            .map_or(slice_end, |d| d.min(slice_end));
        let vtime = self.vms.get_mut(vm).map_or(0, |e| {
            e.state = State::Running(cpu);
            if last != Some(vm) {
                e.stats.slices += 1;
            }
            e.vtime
        });
        self.raise_vclock(cpu, vtime);
        Pick::Run { vm, until }
    }

    fn vclock(&self, cpu: usize) -> u64 {
        self.cpus.get(cpu).map_or(0, |c| c.vclock)
    }

    fn raise_vclock(&mut self, cpu: usize, vtime: u64) {
        self.cpus
            .get_mut(cpu)
            .into_iter()
            .for_each(|c| c.vclock = c.vclock.max(vtime));
    }

    /// The VMs of `cpu` whose deadline has come are runnable again, half
    /// a slice ahead of the queue.
    fn wake(&mut self, cpu: usize, now: u64) {
        let floor = self.vclock(cpu).saturating_sub(self.slice / 2);
        for e in self.vms.iter_mut().filter(|e| e.home == cpu) {
            if let State::Blocked(until) = e.state {
                if until <= now {
                    e.state = State::Runnable;
                    e.vtime = e.vtime.max(floor);
                }
            }
        }
    }

    /// The runnable VM of `cpu`'s queue that is owed the most.
    fn next_in(&self, cpu: usize) -> Option<usize> {
        self.vms
            .iter()
            .enumerate()
            .filter(|(_, e)| e.home == cpu && e.state == State::Runnable)
            .min_by_key(|(_, e)| (e.vtime, e.queued))
            .map(|(i, _)| i)
    }

    /// An idle processor that could take a VM waiting in another queue,
    /// if any: wake it up. It counts as busy from now on, until it asks
    /// what to do again, so it is named once.
    pub fn kick(&mut self) -> Option<usize> {
        let cpu = (0..self.cpus.len()).find(|cpu| {
            self.cpus.get(*cpu).is_some_and(|c| c.idle) && self.victim(*cpu).is_some()
        })?;
        self.cpus.get_mut(cpu).map(|c| {
            c.idle = false;
            cpu
        })
    }

    /// Take the next VM of the busiest queue that has one waiting.
    fn steal(&mut self, cpu: usize) -> Option<usize> {
        let (from, vm) = self.victim(cpu)?;
        let (src, dst) = (self.vclock(from), self.vclock(cpu));
        self.vms.get_mut(vm).map(|e| {
            e.vtime = e.vtime.saturating_sub(src).saturating_add(dst);
            e.home = cpu;
            e.stats.migrations += 1;
            vm
        })
    }

    /// The queue `cpu` would steal from and the VM it would take: the
    /// next of the busiest queue with one waiting (any queue of an
    /// offline processor counts as waiting).
    fn victim(&self, cpu: usize) -> Option<(usize, usize)> {
        // (queue, its active VMs, the VM to take)
        let mut best: Option<(usize, usize, usize)> = None;
        for (from, c) in self.cpus.iter().enumerate() {
            let Some(vm) = self.next_in(from).filter(|_| from != cpu) else {
                continue;
            };
            let active = self
                .vms
                .iter()
                .filter(|e| {
                    e.home == from && matches!(e.state, State::Runnable | State::Running(_))
                })
                .count();
            if (active >= 2 || c.offline) && best.is_none_or(|(_, n, _)| active > n) {
                best = Some((from, active, vm));
            }
        }
        best.map(|(from, _, vm)| (from, vm))
    }

    fn idle(&mut self, cpu: usize, now: u64) -> Pick {
        if self.vms.iter().all(|e| e.state == State::Finished) {
            return Pick::Done;
        }
        self.cpus
            .get_mut(cpu)
            .into_iter()
            .for_each(|c| c.idle = true);
        // Others may get more than they can run: look again in a slice.
        let poll = self
            .vms
            .iter()
            .any(|e| e.home != cpu && e.state != State::Finished)
            .then(|| now.saturating_add(self.slice));
        let until = [self.first_deadline(cpu), poll]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(now.saturating_add(self.slice));
        Pick::Idle { until }
    }

    /// The earliest deadline of `cpu`'s blocked VMs.
    fn first_deadline(&self, cpu: usize) -> Option<u64> {
        self.vms
            .iter()
            .filter(|e| e.home == cpu)
            .filter_map(|e| match e.state {
                State::Blocked(until) => Some(until),
                _ => None,
            })
            .min()
    }

    /// The online processor with the fewest unfinished VMs (the first of
    /// them on a tie).
    fn least_loaded(&self) -> usize {
        self.cpus
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.offline)
            .min_by_key(|(cpu, _)| {
                self.vms
                    .iter()
                    .filter(|e| e.home == *cpu && e.state != State::Finished)
                    .count()
            })
            .map_or(0, |(cpu, _)| cpu)
    }
}

/// A configured network switch port. `vm: None` means the port is an
/// upstream endpoint managed by a host-side network backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkPort {
    pub vm: Option<usize>,
    pub switch_port: usize,
    pub device: usize,
    pub config: PortConfig,
}

/// The boot volume's VM configuration, `\EFI\JUANITOS\VMS`: one setting
/// per line, `#` starts a comment.
///
/// ```text
/// vms 4
/// net 0 0 0 app 1 02:00:00:00:00:10
/// net 1 0 0 firewall-app 1 02:00:00:00:00:11
/// net 2 0 0 firewall-net 2 02:00:00:00:00:12
/// net 3 0 0 net-firewall 2 02:00:00:00:00:13
/// net 3 1 0 net-upstream 3 02:00:00:00:00:14
/// net external 2 3
/// ```
///
/// Guest `net` lines name the VM, switch-port ID, guest NIC number, role,
/// segment and pinned MAC. External lines name the switch port and segment.
/// Networking is disabled unless at least one `net` line is present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub vms: Option<usize>,
    /// vCPUs in each guest; absent keeps the one-vCPU default.
    pub vcpus: Option<usize>,
    pub slice_ms: u64,
    weights: Vec<(usize, u32)>,
    network: Vec<NetworkPort>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            vms: None,
            vcpus: None,
            slice_ms: DEFAULT_SLICE_MS,
            weights: Vec::new(),
            network: Vec::new(),
        }
    }
}

impl Config {
    /// The settings of `text`, and a message for every line that was
    /// ignored.
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut config = Config::default();
        let mut problems = Vec::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Err(why) = config.apply(line) {
                problems.push(alloc::format!("line {}: {why}: {line}", n + 1));
            }
        }
        (config, problems)
    }

    fn apply(&mut self, line: &str) -> Result<(), &'static str> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["vms", n] => {
                let n: usize = n.parse().map_err(|_| "not a number")?;
                if !(1..=MAX_VMS).contains(&n) {
                    return Err("VMs must be 1 to 64");
                }
                self.vms = Some(n);
            }
            ["vcpus", n] => {
                let n: usize = n.parse().map_err(|_| "not a number")?;
                if !(1..=MAX_VCPUS).contains(&n) {
                    return Err("vCPUs must be 1 to 64");
                }
                self.vcpus = Some(n);
            }
            ["slice", ms] => {
                let ms: u64 = ms.parse().map_err(|_| "not a number")?;
                if !(1..=MAX_SLICE_MS).contains(&ms) {
                    return Err("the slice must be 1 to 1000 ms");
                }
                self.slice_ms = ms;
            }
            ["weight", vm, w] => {
                let vm: usize = vm.parse().map_err(|_| "not a number")?;
                let w: u32 = w.parse().map_err(|_| "not a number")?;
                if vm >= MAX_VMS {
                    return Err("VM numbers are 0 to 63");
                }
                if !(1..=MAX_WEIGHT).contains(&w) {
                    return Err("weights must be 1 to 65535");
                }
                self.weights.retain(|(v, _)| *v != vm);
                self.weights.push((vm, w));
            }
            ["net", "external", switch_port, segment] => {
                let switch_port = Self::switch_port(switch_port)?;
                let segment = Self::network_segment(segment)?;
                self.replace_network(NetworkPort {
                    vm: None,
                    switch_port,
                    device: 0,
                    config: PortConfig::external(segment),
                });
            }
            ["net", vm, switch_port, device, role, segment, mac] => {
                let vm: usize = vm.parse().map_err(|_| "not a number")?;
                if vm >= MAX_VMS {
                    return Err("VM numbers are 0 to 63");
                }
                let switch_port = Self::switch_port(switch_port)?;
                let device: usize = device.parse().map_err(|_| "not a number")?;
                if device >= MAX_PORTS {
                    return Err("guest NIC numbers are 0 to 63");
                }
                let role = PortRole::parse(role).ok_or("unknown network role")?;
                let segment = Self::network_segment(segment)?;
                let mac = parse_mac(mac).ok_or("invalid MAC address")?;
                self.set_network(NetworkPort {
                    vm: Some(vm),
                    switch_port,
                    device,
                    config: PortConfig::guest(role, segment, mac),
                })?;
            }
            _ => return Err("not a setting"),
        }
        Ok(())
    }

    fn switch_port(text: &str) -> Result<usize, &'static str> {
        let port: usize = text.parse().map_err(|_| "not a number")?;
        if port >= MAX_PORTS {
            return Err("switch ports are 0 to 63");
        }
        Ok(port)
    }

    fn network_segment(text: &str) -> Result<Segment, &'static str> {
        let segment: u8 = text.parse().map_err(|_| "not a number")?;
        Ok(Segment::new(segment))
    }

    fn set_network(&mut self, network: NetworkPort) -> Result<(), &'static str> {
        if network.vm.is_some()
            && self.network.iter().any(|current| {
                current.switch_port != network.switch_port
                    && current.vm == network.vm
                    && current.device == network.device
            })
        {
            return Err("guest NIC is already assigned to a switch port");
        }
        self.replace_network(network);
        Ok(())
    }

    fn replace_network(&mut self, network: NetworkPort) {
        self.network
            .retain(|current| current.switch_port != network.switch_port);
        self.network.push(network);
    }

    /// Explicit network switch ports, in configuration order.
    pub fn network(&self) -> &[NetworkPort] {
        &self.network
    }

    /// VM `vm`'s weight.
    pub fn weight(&self, vm: usize) -> u32 {
        self.weights
            .iter()
            .find(|(v, _)| *v == vm)
            .map_or(DEFAULT_WEIGHT, |(_, w)| *w)
    }

    /// The slice in TSC cycles of a `tsc_hz` clock (at least one).
    pub fn slice_cycles(&self, tsc_hz: u64) -> u64 {
        (tsc_hz / 1000).saturating_mul(self.slice_ms).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE: u64 = 1000;

    fn run(s: &mut Scheduler, cpu: usize, now: u64) -> (usize, u64) {
        match s.pick(cpu, now) {
            Pick::Run { vm, until } => (vm, until),
            other => panic!("cpu {cpu} at {now}: {other:?}"),
        }
    }

    #[test]
    #[should_panic(expected = "Done")]
    fn nothing_to_run_is_not_a_run() {
        run(&mut Scheduler::new(1, SLICE), 0, 0);
    }

    #[test]
    fn one_vm_per_cpu_runs_unbounded() {
        let mut s = Scheduler::new(2, SLICE);
        assert_eq!(s.add(DEFAULT_WEIGHT), 0);
        assert_eq!(s.add(DEFAULT_WEIGHT), 1);
        assert_eq!(s.home(0), Some(0));
        assert_eq!(s.home(1), Some(1));
        assert_eq!(s.home(2), None);
        assert_eq!(run(&mut s, 0, 0), (0, u64::MAX));
        assert_eq!(s.state(0), Some(State::Running(0)));
        assert_eq!(s.state(9), None);
        assert_eq!(run(&mut s, 1, 0), (1, u64::MAX));
        // Nothing for cpu 1 to steal: vm 0 runs and nobody waits for it.
        s.put(1, 1, 50, Yield::Finished);
        assert_eq!(s.pick(1, 60), Pick::Idle { until: 60 + SLICE });
        s.put(0, 0, 70, Yield::Finished);
        assert_eq!(s.pick(0, 80), Pick::Done);
        assert_eq!(s.pick(1, 80), Pick::Done);
        let st = s.stats(0).unwrap();
        assert_eq!((st.slices, st.cycles), (1, 70));
        assert_eq!(s.stats(5), None);
    }

    #[test]
    fn round_robin_with_slices() {
        let mut s = Scheduler::new(1, SLICE);
        for _ in 0..3 {
            s.add(DEFAULT_WEIGHT);
        }
        let mut order = Vec::new();
        let mut now = 0;
        for _ in 0..6 {
            let (vm, until) = run(&mut s, 0, now);
            assert_eq!(until, now + SLICE);
            order.push(vm);
            now += SLICE;
            s.put(0, vm, SLICE, Yield::Preempted);
        }
        assert_eq!(order, [0, 1, 2, 0, 1, 2]);
        let st = s.stats(1).unwrap();
        assert_eq!((st.slices, st.preemptions, st.cycles), (2, 2, 2 * SLICE));
    }

    #[test]
    fn the_same_vm_again_is_not_a_new_slice() {
        let mut s = Scheduler::new(1, SLICE);
        s.add(DEFAULT_WEIGHT);
        s.add(DEFAULT_WEIGHT);
        assert_eq!(run(&mut s, 0, 0).0, 0);
        // vm 0 used less than vm 1 (which has not run either): vm 1 is
        // first only once vm 0 has used more.
        s.put(0, 0, 0, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 10).0, 1);
        s.put(0, 1, 5, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 20).0, 0);
        s.put(0, 0, 1, Yield::Preempted);
        // vm 0 (1) still trails vm 1 (5): it goes on, same slice.
        assert_eq!(run(&mut s, 0, 30).0, 0);
        let st = s.stats(0).unwrap();
        assert_eq!((st.slices, st.preemptions), (2, 1));
    }

    #[test]
    fn weights_share_the_processor() {
        let mut s = Scheduler::new(1, SLICE);
        s.add(2 * DEFAULT_WEIGHT);
        s.add(DEFAULT_WEIGHT);
        let mut now = 0;
        let mut ran = [0u64; 2];
        for _ in 0..300 {
            let (vm, _) = run(&mut s, 0, now);
            ran[vm] += SLICE;
            now += SLICE;
            s.put(0, vm, SLICE, Yield::Preempted);
        }
        assert_eq!(ran[0], 2 * ran[1]);
        // Out-of-range weights are clamped.
        let mut t = Scheduler::new(1, SLICE);
        t.add(0);
        t.add(u32::MAX);
        assert_eq!(t.vms[0].weight, 1);
        assert_eq!(t.vms[1].weight, MAX_WEIGHT);
    }

    #[test]
    fn blocked_vms_wake_ahead_and_bound_the_slice() {
        let mut s = Scheduler::new(1, SLICE);
        s.add(DEFAULT_WEIGHT);
        s.add(DEFAULT_WEIGHT);
        // vm 0 busy for a long time; vm 1 halts until 5000.
        assert_eq!(run(&mut s, 0, 0).0, 0);
        s.put(0, 0, 0, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 0).0, 1);
        s.put(0, 1, 100, Yield::Blocked(5000));
        assert_eq!(s.state(1), Some(State::Blocked(5000)));
        // Alone but for a sleeper: runs until the sleeper's deadline.
        assert_eq!(run(&mut s, 0, 100), (0, 5000));
        s.put(0, 0, 4900, Yield::Preempted);
        // The sleeper wakes half a slice ahead of vm 0 and goes first.
        assert_eq!(run(&mut s, 0, 5000), (1, 5000 + SLICE));
        assert_eq!(s.vms[1].vtime, 4900 - SLICE / 2);
        let st = s.stats(1).unwrap();
        assert_eq!((st.blocks, st.slices), (1, 2));
        assert_eq!(s.stats(0).unwrap().preemptions, 2);
    }

    #[test]
    fn a_long_sleeper_keeps_its_time_when_alone() {
        let mut s = Scheduler::new(1, SLICE);
        s.add(DEFAULT_WEIGHT);
        run(&mut s, 0, 0);
        s.put(0, 0, 10, Yield::Blocked(500));
        assert_eq!(s.pick(0, 100), Pick::Idle { until: 500 });
        assert_eq!(run(&mut s, 0, 500), (0, u64::MAX));
        assert_eq!(s.vms[0].vtime, 10);
    }

    #[test]
    fn idle_cpus_steal_waiting_vms() {
        let mut s = Scheduler::new(2, SLICE);
        for _ in 0..4 {
            s.add(DEFAULT_WEIGHT);
        }
        // Spread: 0, 2 on cpu 0; 1, 3 on cpu 1.
        let homes: Vec<_> = (0..4).map(|vm| s.home(vm)).collect();
        assert_eq!(homes, [Some(0), Some(1), Some(0), Some(1)]);
        assert_eq!(run(&mut s, 1, 0).0, 1);
        s.put(1, 1, 10, Yield::Finished);
        assert_eq!(run(&mut s, 1, 10).0, 3);
        s.put(1, 3, 10, Yield::Finished);
        // cpu 0 runs vm 0 while vm 2 waits: cpu 1 takes vm 2.
        assert_eq!(run(&mut s, 0, 0), (0, SLICE));
        s.put(0, 0, 500, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 500).0, 2);
        s.put(0, 2, 500, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 1000).0, 0);
        assert_eq!(run(&mut s, 1, 1000), (2, u64::MAX));
        assert_eq!(s.home(2), Some(1));
        assert_eq!(s.stats(2).unwrap().migrations, 1);
        // Back on cpu 0 vm 0 is alone: no slice.
        s.put(0, 0, 10, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 1010), (0, u64::MAX));
    }

    #[test]
    fn idle_processors_are_kicked_when_a_vm_waits() {
        let mut s = Scheduler::new(2, SLICE);
        s.add(DEFAULT_WEIGHT);
        s.add(DEFAULT_WEIGHT);
        assert_eq!(s.kick(), None);
        // cpu 1's VM blocks: cpu 1 idles, cpu 0 has nothing waiting.
        assert_eq!(run(&mut s, 1, 0).0, 1);
        s.put(1, 1, 0, Yield::Blocked(5000));
        assert_eq!(s.pick(1, 0), Pick::Idle { until: SLICE });
        assert_eq!(s.kick(), None);
        // A second VM queues on cpu 0 (cpu 1's sleeper still counts):
        // cpu 1 is kicked, once, and takes the one that waits longest.
        s.add(DEFAULT_WEIGHT);
        assert_eq!(s.home(2), Some(0));
        assert_eq!(run(&mut s, 0, 0).0, 0);
        assert_eq!(s.kick(), Some(1));
        assert_eq!(s.kick(), None);
        assert_eq!(run(&mut s, 1, 10), (2, 5000));
        assert_eq!(s.kick(), None);
    }

    #[test]
    fn the_busiest_queue_is_stolen_from() {
        let mut s = Scheduler::new(3, SLICE);
        for _ in 0..8 {
            s.add(DEFAULT_WEIGHT);
        }
        // cpu 0: vms 0, 3 and 6; cpu 1: 1, 4 and 7; cpu 2: 2 and 5.
        let homes: Vec<_> = (0..8).filter_map(|vm| s.home(vm)).collect();
        assert_eq!(homes, [0, 1, 2, 0, 1, 2, 0, 1]);
        // cpu 2's VMs and vm 6 finish: cpu 0 has two left, cpu 1 three.
        for vm in [2, 5, 6] {
            s.finish_vcpu(vm);
        }
        assert_eq!(run(&mut s, 2, 0).0, 1);
        assert_eq!(s.home(1), Some(2));
        // Two each now: the first found (cpu 0) is taken from.
        s.put(2, 1, 0, Yield::Blocked(SLICE));
        assert_eq!(run(&mut s, 2, 0).0, 0);
        assert_eq!(s.home(0), Some(2));
    }

    #[test]
    fn stolen_vms_move_to_the_new_queues_clock() {
        let mut s = Scheduler::new(2, SLICE);
        for _ in 0..4 {
            s.add(DEFAULT_WEIGHT);
        }
        // cpu 1: vm 1 runs long, vm 3 a little; both end up blocked,
        // with cpu 1's clock at 9000.
        assert_eq!(run(&mut s, 1, 0).0, 1);
        s.put(1, 1, 9000, Yield::Preempted);
        assert_eq!(run(&mut s, 1, 0).0, 3);
        s.put(1, 3, 1000, Yield::Preempted);
        assert_eq!(run(&mut s, 1, 0).0, 3);
        s.put(1, 3, 0, Yield::Blocked(1_000_000));
        assert_eq!(run(&mut s, 1, 0).0, 1);
        s.put(1, 1, 0, Yield::Blocked(2_000_000));
        assert_eq!(s.vclock(1), 9000);
        // cpu 0: vm 2 runs (200), vm 0 waits (300).
        assert_eq!(run(&mut s, 0, 0).0, 0);
        s.put(0, 0, 300, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 0).0, 2);
        s.put(0, 2, 200, Yield::Preempted);
        assert_eq!(run(&mut s, 0, 0).0, 2);
        assert_eq!(s.vclock(0), 200);
        // cpu 1 has nothing runnable: it takes vm 0, 100 behind cpu 0's
        // clock, so 100 behind its own; it runs until vm 3's deadline.
        assert_eq!(run(&mut s, 1, 9200), (0, 1_000_000));
        assert_eq!(s.vms[0].vtime, 9100);
        // vm 3 wakes half a slice behind cpu 1's clock, ahead of vm 0.
        s.put(1, 0, 0, Yield::Preempted);
        assert_eq!(run(&mut s, 1, 1_000_000).0, 3);
        assert_eq!(s.vms[3].vtime, 9100 - SLICE / 2);
    }

    #[test]
    fn idle_sleeps_until_the_first_deadline_or_a_slice() {
        let mut s = Scheduler::new(2, SLICE);
        s.add(DEFAULT_WEIGHT);
        s.add(DEFAULT_WEIGHT);
        run(&mut s, 0, 0);
        s.put(0, 0, 0, Yield::Blocked(300));
        // vm 1 lives on cpu 1, alone: nothing to steal.
        assert_eq!(s.pick(0, 0), Pick::Idle { until: 300 });
        // A later deadline: look again in a slice, cpu 1 may have more.
        s.vms[0].state = State::Blocked(5000);
        assert_eq!(s.pick(0, 0), Pick::Idle { until: SLICE });
        // Only cpu 0's own sleeper is left.
        s.vms[1].state = State::Finished;
        assert_eq!(s.pick(0, 0), Pick::Idle { until: 5000 });
        // A queue with nothing at all while another has a sleeper.
        s.vms[0].home = 1;
        assert_eq!(s.pick(0, 7), Pick::Idle { until: 7 + SLICE });
        // No deadline and nobody elsewhere (only the asking processor's
        // own VM, running): a slice.
        s.vms[0].home = 0;
        s.vms[0].state = State::Running(0);
        assert_eq!(s.pick(0, 7), Pick::Idle { until: 7 + SLICE });
    }

    #[test]
    fn offline_processors_hand_their_vms_over() {
        let mut s = Scheduler::new(3, SLICE);
        for _ in 0..6 {
            s.add(DEFAULT_WEIGHT);
        }
        s.offline(2);
        assert!((0..6).all(|vm| s.home(vm) != Some(2)));
        assert_eq!((0..6).filter(|vm| s.home(*vm) == Some(0)).count(), 3);
        // New VMs avoid it.
        s.add(DEFAULT_WEIGHT);
        assert_ne!(s.home(6), Some(2));
        s.offline(9);
        // A VM left on an offline queue is taken even alone.
        s.vms[6].home = 2;
        for vm in 0..6 {
            s.vms[vm].state = State::Finished;
        }
        assert_eq!(run(&mut s, 1, 0).0, 6);
        assert_eq!(s.home(6), Some(1));
        // With every processor offline, the queues stay as they are.
        let mut t = Scheduler::new(1, SLICE);
        t.add(DEFAULT_WEIGHT);
        t.offline(0);
        assert_eq!(t.home(0), Some(0));
    }

    #[test]
    fn put_and_pick_tolerate_unknown_numbers() {
        let mut s = Scheduler::new(0, 0);
        assert_eq!(s.cpus.len(), 1);
        assert_eq!(s.slice, 1);
        s.put(0, 3, 10, Yield::Finished);
        assert_eq!(s.pick(0, 0), Pick::Done);
        s.add(DEFAULT_WEIGHT);
        assert_eq!(s.pick(5, 0), Pick::Done);
        assert_eq!(s.vclock(5), 0);
        s.raise_vclock(5, 9);
        assert_eq!(s.vclock(5), 0);
        s.put(5, 0, 1, Yield::Preempted);
        // A huge run at the smallest weight saturates the virtual time.
        s.vms[0].weight = 1;
        s.put(0, 0, u64::MAX, Yield::Preempted);
        assert_eq!(s.vms[0].vtime, u64::MAX);
    }

    #[test]
    fn stats_summary() {
        let st = VmStats {
            slices: 5,
            cycles: 12_000_000,
            blocks: 1,
            preemptions: 2,
            migrations: 0,
        };
        assert_eq!(
            st.summary(1_000_000_000),
            "12 ms on CPU in 5 slices, 1 wait, 2 preemptions, 0 migrations"
        );
        assert_eq!(
            VmStats::default().summary(0),
            "0 ms on CPU in 0 slices, 0 waits, 0 preemptions, 0 migrations"
        );
    }

    #[test]
    fn startup_blocked_vcpu_wakes_once_and_can_finish() {
        let mut s = Scheduler::new(2, SLICE);
        let ap = s.add_blocked(DEFAULT_WEIGHT);
        assert_eq!(s.state(ap), Some(State::Starting));
        assert!(!s.wake_vcpu(usize::MAX));
        assert!(s.wake_vcpu(ap));
        assert!(!s.wake_vcpu(ap));
        assert_eq!(s.state(ap), Some(State::Runnable));
        assert!(s.finish_vcpu(ap));
        assert!(!s.finish_vcpu(ap));
        assert!(!s.finish_vcpu(usize::MAX));
        assert_eq!(s.state(ap), Some(State::Finished));
    }

    #[test]
    fn init_sipi_and_interrupt_transitions_are_distinct() {
        let mut s = Scheduler::new(1, SLICE);
        let vcpu = s.add(DEFAULT_WEIGHT);
        assert!(s.init_vcpu(vcpu));
        assert_eq!(s.state(vcpu), Some(State::Starting));
        assert!(!s.init_vcpu(vcpu));
        assert!(!s.interrupt_vcpu(vcpu));
        assert!(!s.interrupt_vcpu(usize::MAX));
        assert!(s.wake_vcpu(vcpu));
        assert_eq!(s.state(vcpu), Some(State::Runnable));
        assert_eq!(
            s.pick(0, 0),
            Pick::Run {
                vm: vcpu,
                until: u64::MAX
            }
        );
        s.put(0, vcpu, 0, Yield::Blocked(100));
        assert!(s.interrupt_vcpu(vcpu));
        assert_eq!(s.state(vcpu), Some(State::Runnable));
        assert!(!s.interrupt_vcpu(vcpu));
        assert!(!s.init_vcpu(usize::MAX));
    }

    #[test]
    fn init_applied_while_running_is_not_overwritten_by_yield() {
        let mut s = Scheduler::new(1, SLICE);
        let vcpu = s.add(DEFAULT_WEIGHT);
        assert_eq!(
            s.pick(0, 0),
            Pick::Run {
                vm: vcpu,
                until: u64::MAX
            }
        );
        assert!(s.init_vcpu(vcpu));
        s.put(0, vcpu, 10, Yield::Preempted);
        assert_eq!(s.state(vcpu), Some(State::Starting));
    }

    #[test]
    fn a_concurrently_finished_vcpu_is_not_requeued_when_it_yields() {
        let mut s = Scheduler::new(1, SLICE);
        let vcpu = s.add(DEFAULT_WEIGHT);
        assert_eq!(
            s.pick(0, 0),
            Pick::Run {
                vm: vcpu,
                until: u64::MAX
            }
        );
        assert!(s.finish_vcpu(vcpu));
        s.put(0, vcpu, 10, Yield::Preempted);
        assert_eq!(s.state(vcpu), Some(State::Finished));
        assert_eq!(s.pick(0, 10), Pick::Done);
    }

    #[test]
    fn config_files() {
        let (c, problems) = Config::parse("");
        assert_eq!(c, Config::default());
        assert!(problems.is_empty());
        assert_eq!(c.vms, None);
        assert_eq!(c.vcpus, None);
        assert_eq!(c.slice_ms, DEFAULT_SLICE_MS);
        assert_eq!(c.weight(3), DEFAULT_WEIGHT);

        let text = "# eight VMs, short slices\n\
                    vms 8\n\
                    vcpus 4\n\
                    slice 5   # ms\n\
                    \n\
                    weight 0 512\n\
                    weight 2 100\n\
                    weight 0 1024\n";
        let (c, problems) = Config::parse(text);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(c.vms, Some(8));
        assert_eq!(c.vcpus, Some(4));
        assert_eq!(c.slice_ms, 5);
        assert_eq!(c.weight(0), 1024);
        assert_eq!(c.weight(2), 100);
        assert_eq!(c.weight(1), DEFAULT_WEIGHT);
        assert_eq!(c.slice_cycles(2_000_000_000), 10_000_000);
        assert_eq!(c.slice_cycles(0), 1);
        let (_, invalid_vcpus) = Config::parse("vcpus invalid");
        assert_eq!(invalid_vcpus.len(), 1);
        assert_eq!(invalid_vcpus[0], "line 1: not a number: vcpus invalid");

        let bad = "vms x\nvms 0\nvms 65\nvcpus 0\nvcpus 65\nslice 0\nslice 1001\nslice y\nweight 1 0\nweight a 5\nweight 1 b\nweight 1 70000\nfrobnicate\nvms 3 4\nweight 64 5\n";
        let (c, problems) = Config::parse(bad);
        assert_eq!(c, Config::default());
        assert_eq!(problems.len(), 15);
        assert_eq!(problems[0], "line 1: not a number: vms x");
        assert_eq!(problems[1], "line 2: VMs must be 1 to 64: vms 0");
        assert_eq!(problems[3], "line 4: vCPUs must be 1 to 64: vcpus 0");
        assert_eq!(problems[4], "line 5: vCPUs must be 1 to 64: vcpus 65");
        assert_eq!(
            problems[6],
            "line 7: the slice must be 1 to 1000 ms: slice 1001"
        );
        assert_eq!(problems[12], "line 13: not a setting: frobnicate");
        assert_eq!(problems[14], "line 15: VM numbers are 0 to 63: weight 64 5");
    }

    #[test]
    fn network_ports_parse_replace_and_validate() {
        let text = "net 0 0 0 app 1 02:00:00:00:00:10\n\
                    net external 2 3\n\
                    net 1 1 0 firewall-app 1 02:00:00:00:00:11\n\
                    net 0 0 0 app 4 02:00:00:00:00:20\n";
        let (config, problems) = Config::parse(text);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config.network().len(), 3);
        assert_eq!(
            config.network().get(2),
            Some(&NetworkPort {
                vm: Some(0),
                switch_port: 0,
                device: 0,
                config: PortConfig::guest(PortRole::App, Segment::new(4), [2, 0, 0, 0, 0, 0x20],),
            })
        );
        assert_eq!(
            config.network().get(1),
            Some(&NetworkPort {
                vm: Some(1),
                switch_port: 1,
                device: 0,
                config: PortConfig::guest(
                    PortRole::FirewallApp,
                    Segment::new(1),
                    [2, 0, 0, 0, 0, 0x11],
                ),
            })
        );
        assert_eq!(
            config.network().first(),
            Some(&NetworkPort {
                vm: None,
                switch_port: 2,
                device: 0,
                config: PortConfig::external(Segment::new(3)),
            })
        );

        let invalid = "net x 0 0 app 1 02:00:00:00:00:10\n\
                        net 64 0 0 app 1 02:00:00:00:00:10\n\
                        net 0 x 0 app 1 02:00:00:00:00:10\n\
                        net 0 64 0 app 1 02:00:00:00:00:10\n\
                        net 0 0 x app 1 02:00:00:00:00:10\n\
                        net 0 0 64 app 1 02:00:00:00:00:10\n\
                        net 0 0 0 unknown 1 02:00:00:00:00:10\n\
                        net 0 0 0 app x 02:00:00:00:00:10\n\
                        net 0 0 0 app 256 02:00:00:00:00:10\n\
                        net 0 0 0 app 1 invalid\n\
                        net 0 0 0 app 1 02:00:00:00:00:10\n\
                        net 0 1 0 app 1 02:00:00:00:00:11\n\
                        net external x 1\n\
                        net external 64 1\n\
                        net external 0 x\n\
                        net 0 0 0 app\n";
        let (config, problems) = Config::parse(invalid);
        assert_eq!(config.network().len(), 1);
        assert_eq!(problems.len(), 15, "{problems:?}");
        assert_eq!(
            problems[0],
            "line 1: not a number: net x 0 0 app 1 02:00:00:00:00:10"
        );
        assert_eq!(
            problems[1],
            "line 2: VM numbers are 0 to 63: net 64 0 0 app 1 02:00:00:00:00:10"
        );
        assert_eq!(
            problems[3],
            "line 4: switch ports are 0 to 63: net 0 64 0 app 1 02:00:00:00:00:10"
        );
        assert_eq!(
            problems[5],
            "line 6: guest NIC numbers are 0 to 63: net 0 0 64 app 1 02:00:00:00:00:10"
        );
        assert_eq!(
            problems[6],
            "line 7: unknown network role: net 0 0 0 unknown 1 02:00:00:00:00:10"
        );
        assert_eq!(
            problems[9],
            "line 10: invalid MAC address: net 0 0 0 app 1 invalid"
        );
        assert_eq!(problems[10], "line 12: guest NIC is already assigned to a switch port: net 0 1 0 app 1 02:00:00:00:00:11");
        assert_eq!(
            problems[12],
            "line 14: switch ports are 0 to 63: net external 64 1"
        );
        assert_eq!(problems[14], "line 16: not a setting: net 0 0 0 app");
    }
}
