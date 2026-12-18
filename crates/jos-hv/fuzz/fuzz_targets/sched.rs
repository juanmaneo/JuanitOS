// SPDX-License-Identifier: BSD-3-Clause
//! The VM scheduler: `\EFI\JUANITOS\VMS` as any text, then the run queues
//! driven the way the kernel's processors drive them (add the VMs, take
//! the processors that did not start offline, then put back what ran and
//! pick what runs next, kick idle ones), with fuzzed times and outcomes.
//!
//! The configuration must stay in its documented ranges whatever the
//! text says, and no line may be both taken and complained about. The
//! scheduler must never hand a VM to two processors at once, never run a
//! VM that is not runnable, always ask to be back after now, and say
//! `Done` only when every VM has finished; its counts must add up.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::sched::{
    Config, Pick, Scheduler, State, Yield, DEFAULT_SLICE_MS, DEFAULT_WEIGHT, MAX_SLICE_MS, MAX_VMS,
    MAX_WEIGHT,
};
use libfuzzer_sys::fuzz_target;

/// A line of the configuration file: the settings (with numbers in and
/// out of range), or anything at all.
#[derive(Arbitrary, Debug)]
enum Line {
    Vms(u8),
    Slice(u16),
    Weight(u8, u32),
    /// A setting, then a comment.
    Commented(Box<Line>, String),
    Raw(String),
}

impl Line {
    fn render(&self) -> String {
        match self {
            Line::Vms(n) => format!("vms {n}"),
            Line::Slice(ms) => format!("  slice\t{ms} "),
            Line::Weight(vm, w) => format!("weight {vm} {w}"),
            Line::Commented(line, note) => format!("{} # {note}", line.render()),
            Line::Raw(text) => text.clone(),
        }
    }
}

#[derive(Arbitrary, Debug)]
struct Input {
    config: Vec<Line>,
    /// Processors, 1 to 8.
    cpus: u8,
    /// VMs at the start (1 to 16), each with a weight.
    weights: Vec<u32>,
    /// Processors that did not start.
    offline: Vec<u8>,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug)]
enum How {
    Preempted,
    /// Blocked until this far after now (0: already due).
    Blocked(u16),
    Finished,
}

#[derive(Arbitrary, Debug)]
enum Op {
    /// Processor `cpu`, `after` cycles on: put back what it ran (for
    /// `ran` cycles, back as `how`), then ask what to do.
    Step {
        cpu: u8,
        after: u16,
        ran: u16,
        how: How,
    },
    Kick,
    /// Calls the kernel never makes: they must be harmless.
    Stray {
        cpu: u8,
        vm: u8,
    },
}

fn check_config(text: &str) {
    let (config, problems) = Config::parse(text);
    let settings = text
        .lines()
        .filter(|l| !l.split('#').next().unwrap_or("").trim().is_empty())
        .count();
    assert!(problems.len() <= settings);
    if let Some(n) = config.vms {
        assert!((1..=MAX_VMS).contains(&n));
    }
    assert!((1..=MAX_SLICE_MS).contains(&config.slice_ms));
    if !text.contains("slice") {
        assert_eq!(config.slice_ms, DEFAULT_SLICE_MS);
    }
    for vm in 0..=MAX_VMS {
        assert!((1..=MAX_WEIGHT).contains(&config.weight(vm)));
    }
    assert!(config.slice_cycles(0) >= 1);
    assert!(config.slice_cycles(u64::MAX) >= config.slice_ms);
    // What was taken is taken again from the settings alone.
    if problems.is_empty() {
        let (again, more) = Config::parse(&settings_only(text));
        assert_eq!(again, config);
        assert!(more.is_empty());
    }
}

/// When every line is a plain setting, what each says is what counts:
/// the last in range wins, every one out of range is a problem.
fn check_model(lines: &[Line], config: &Config, problems: usize) {
    let mut vms = None;
    let mut slice = DEFAULT_SLICE_MS;
    let mut weights = vec![None; MAX_VMS + 1];
    let mut bad = 0;
    for line in lines {
        match line {
            Line::Vms(n) if (1..=MAX_VMS).contains(&usize::from(*n)) => vms = Some(usize::from(*n)),
            Line::Slice(ms) if (1..=MAX_SLICE_MS).contains(&u64::from(*ms)) => {
                slice = u64::from(*ms)
            }
            Line::Weight(vm, w) if usize::from(*vm) < MAX_VMS && (1..=MAX_WEIGHT).contains(w) => {
                if let Some(slot) = weights.get_mut(usize::from(*vm)) {
                    *slot = Some(*w);
                }
            }
            Line::Vms(_) | Line::Slice(_) | Line::Weight(..) => bad += 1,
            Line::Commented(..) | Line::Raw(_) => return,
        }
    }
    assert_eq!(config.vms, vms);
    assert_eq!(config.slice_ms, slice);
    for (vm, w) in weights.iter().enumerate() {
        assert_eq!(config.weight(vm), w.unwrap_or(DEFAULT_WEIGHT), "VM {vm}");
    }
    assert_eq!(problems, bad);
}

/// The text's settings without comments, blank lines or indentation.
fn settings_only(text: &str) -> String {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(|l| format!("{l}\n"))
        .collect()
}

/// A processor, as the kernel's loop on it knows itself.
#[derive(Clone, Default)]
struct Proc {
    offline: bool,
    /// The VM it runs.
    running: Option<usize>,
    /// Told to sleep, not yet asked again or kicked.
    idle: bool,
    /// Told that every VM has finished.
    done: bool,
}

/// Processor `cpu`, `now`: put back what it ran (for `ran` cycles, back
/// as `how`), then ask what to do.
fn step(s: &mut Scheduler, procs: &mut [Proc], cpu: usize, now: u64, ran: u64, how: &How) {
    let count = (0..).take_while(|vm| s.state(*vm).is_some()).count();
    let Some(p) = procs.get_mut(cpu).filter(|p| !p.offline && !p.done) else {
        return;
    };
    if let Some(vm) = p.running.take() {
        let how = match how {
            How::Preempted => Yield::Preempted,
            How::Blocked(d) => Yield::Blocked(now + u64::from(*d)),
            How::Finished => Yield::Finished,
        };
        let before = s.stats(vm).unwrap_or_default();
        s.put(cpu, vm, ran, how);
        let after = s.stats(vm).unwrap_or_default();
        assert_eq!(after.cycles, before.cycles + ran);
        let state = match how {
            Yield::Preempted => State::Runnable,
            Yield::Blocked(t) => {
                assert_eq!(after.blocks, before.blocks + 1);
                State::Blocked(t)
            }
            Yield::Finished => State::Finished,
        };
        assert_eq!(s.state(vm), Some(state));
    }
    p.idle = false;
    match s.pick(cpu, now) {
        Pick::Run { vm, until } => {
            assert!(vm < count);
            assert!(until > now, "run {vm} until {until}, now {now}");
            assert_eq!(s.state(vm), Some(State::Running(cpu)));
            assert_eq!(s.home(vm), Some(cpu));
            assert!(
                procs.iter().all(|p| p.running != Some(vm)),
                "VM {vm} on two processors"
            );
            if let Some(p) = procs.get_mut(cpu) {
                p.running = Some(vm);
            }
        }
        Pick::Idle { until } => {
            assert!(until > now, "idle until {until}, now {now}");
            p.idle = true;
        }
        Pick::Done => {
            for vm in 0..count {
                assert_eq!(s.state(vm), Some(State::Finished), "VM {vm}");
            }
            p.done = true;
        }
    }
}

fuzz_target!(|input: Input| {
    let text: String = input.config.iter().map(|l| l.render() + "\n").collect();
    check_config(&text);
    let (config, problems) = Config::parse(&text);
    check_model(&input.config, &config, problems.len());

    let cpus = usize::from(input.cpus % 8) + 1;
    let slice = config.slice_cycles(1_000_000).min(50_000);
    let mut s = Scheduler::new(cpus, slice);
    let count = input.weights.len().clamp(1, 16);
    for vm in 0..count {
        let weight = input.weights.get(vm).copied().unwrap_or(config.weight(vm));
        assert_eq!(s.add(weight), vm);
        assert_eq!(s.state(vm), Some(State::Runnable));
    }
    let mut procs = vec![Proc::default(); cpus];
    for cpu in &input.offline {
        let cpu = usize::from(*cpu) % (cpus + 1);
        s.offline(cpu);
        if let Some(p) = procs.get_mut(cpu) {
            p.offline = true;
        }
    }
    let all_offline = procs.iter().all(|p| p.offline);
    for vm in 0..count {
        let home = s.home(vm);
        assert!(home.is_some_and(|h| h < cpus), "VM {vm} at {home:?}");
        // VMs leave processors that will not run them, while there is
        // one that will.
        let stranded = home.and_then(|h| procs.get(h)).is_some_and(|p| p.offline);
        assert!(
            all_offline || !stranded,
            "VM {vm} stays on offline {home:?}"
        );
    }

    let mut now: u64 = 0;
    for op in input.ops.iter().take(2000) {
        match op {
            Op::Step {
                cpu,
                after,
                ran,
                how,
            } => {
                now += u64::from(*after);
                step(
                    &mut s,
                    &mut procs,
                    usize::from(*cpu) % cpus,
                    now,
                    u64::from(*ran),
                    how,
                );
            }
            Op::Kick => {
                if let Some(cpu) = s.kick() {
                    let p = procs.get_mut(cpu);
                    assert!(
                        p.as_ref().is_some_and(|p| p.idle),
                        "kicked {cpu}, which was not idle"
                    );
                    p.into_iter().for_each(|p| p.idle = false);
                }
            }
            Op::Stray { cpu, vm } => {
                let (cpu, vm) = (cpus + usize::from(*cpu), count + usize::from(*vm));
                s.put(cpu, vm, 1, Yield::Finished);
                assert_eq!(s.pick(cpu, now), Pick::Done);
                assert_eq!(s.state(vm), None);
                assert_eq!(s.stats(vm), None);
                assert_eq!(s.home(vm), None);
            }
        }
        for vm in 0..count {
            let stats = s.stats(vm).unwrap_or_default();
            assert!(stats.migrations <= stats.slices);
            if let Some(State::Running(cpu)) = s.state(vm) {
                assert!(procs.get(cpu).is_some_and(|p| p.running == Some(vm)));
            }
        }
    }
});
