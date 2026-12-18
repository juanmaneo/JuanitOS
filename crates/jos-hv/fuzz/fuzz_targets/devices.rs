// SPDX-License-Identifier: BSD-3-Clause
//! The guest's PC (PIC, PIT, RTC, UART, port B, PCI, reset, debug
//! console, ACPI PM registers, local and I/O APIC) driven by a sequence
//! of port reads and writes, device-memory accesses (mostly to the two
//! APICs), MSR accesses, interrupt acknowledges and time passing
//! (sometimes a little backwards, as TSCs of two processors may
//! disagree), from a fuzzed firmware clock. Beyond not panicking, the
//! platform must answer with the access size, keep console lines short
//! and printable, acknowledge exactly when it says an interrupt is
//! pending, claim exactly the local APIC's MSRs, and never schedule its
//! next event in the past: the run loop would spin on it.

#![no_main]

use arbitrary::Arbitrary;
use jos_hv::msr::{self, Answer};
use jos_hv::platform::{Clock, Effect, Platform};
use jos_hv::rtc::DateTime;
use jos_hv::{ioapic, lapic};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    /// TSC at power-on, and its frequency above 1 MHz.
    start: u32,
    hz: u32,
    now: Now,
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug)]
struct Now {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
}

#[derive(Arbitrary, Debug)]
enum Port {
    Pic(u8),
    Pit(u8),
    PortB,
    Keyboard,
    Rtc(bool),
    Com1(u8),
    DebugCon,
    Elcr(bool),
    Pci(u8),
    Pm(u8),
    Any(u16),
}

#[derive(Arbitrary, Debug)]
enum Address {
    Lapic(u16),
    IoApic(u8),
    Any(u64),
}

impl Address {
    fn gpa(&self) -> u64 {
        match *self {
            Address::Lapic(offset) => lapic::DEFAULT_BASE + u64::from(offset & 0xfff),
            Address::IoApic(offset) => ioapic::BASE + u64::from(offset & 0x3f),
            Address::Any(gpa) => gpa,
        }
    }
}

#[derive(Arbitrary, Debug)]
enum Msr {
    ApicBase,
    TscDeadline,
    X2Apic(u8),
    Any(u32),
}

impl Msr {
    fn number(&self) -> u32 {
        match *self {
            Msr::ApicBase => msr::APIC_BASE,
            Msr::TscDeadline => msr::TSC_DEADLINE,
            Msr::X2Apic(n) => 0x800 + u32::from(n),
            Msr::Any(n) => n,
        }
    }
}

impl Port {
    fn number(&self) -> u16 {
        match *self {
            Port::Pic(n) => (u16::from(n & 2) << 6) + 0x20 + u16::from(n & 1),
            Port::Pit(n) => 0x40 + u16::from(n % 4),
            Port::PortB => 0x61,
            Port::Keyboard => 0x64,
            Port::Rtc(data) => 0x70 + u16::from(data),
            Port::Com1(n) => 0x3f8 + u16::from(n % 8),
            Port::DebugCon => 0xe9,
            Port::Elcr(high) => 0x4d0 + u16::from(high),
            Port::Pci(n) => 0xcf8 + u16::from(n % 8),
            Port::Pm(n) => 0x600 + u16::from(n % 12),
            Port::Any(p) => p,
        }
    }
}

#[derive(Arbitrary, Debug)]
enum Op {
    In {
        port: Port,
        size: u8,
    },
    Out {
        port: Port,
        size: u8,
        value: u32,
    },
    /// TSC ticks.
    Wait(u32),
    /// About a second per unit at 1 GHz.
    WaitLong(u16),
    Back(u16),
    Update,
    Acknowledge,
    MmioRead {
        at: Address,
        size: u8,
    },
    MmioWrite {
        at: Address,
        size: u8,
        value: u64,
    },
    /// `rdmsr` if `write` is `None`, else `wrmsr`.
    Msr {
        which: Msr,
        write: Option<u64>,
    },
    Flush,
}

/// `in`/`out` sizes as the exit qualifications decode them.
fn size(s: u8) -> u8 {
    1 << (s % 3)
}

fn mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn line(s: &str) {
    assert!(s.len() <= 200, "a console line of {} bytes", s.len());
    assert!(s.bytes().all(|b| (0x20..0x7f).contains(&b)), "{s:?}");
}

fuzz_target!(|input: Input| {
    let clock = Clock {
        start: u64::from(input.start),
        hz: 1_000_000 + u64::from(input.hz),
    };
    let n = &input.now;
    let now = DateTime {
        year: n.year,
        month: n.month,
        day: n.day,
        hour: n.hour,
        minute: n.minute,
        second: n.second,
    };
    let mut pc = Platform::new(clock, now);
    let mut tsc = clock.start;
    for op in &input.ops {
        match op {
            Op::In { port, size: s } => {
                let s = size(*s);
                let v = pc.read(port.number(), s, tsc);
                assert!(u64::from(v) <= mask(s), "{v:#x} from a {s}-byte read");
            }
            Op::Out {
                port,
                size: s,
                value,
            } => {
                if let Effect::Line(l) = pc.write(port.number(), size(*s), *value, tsc) {
                    line(&l);
                }
            }
            Op::Wait(t) => tsc += u64::from(*t),
            Op::WaitLong(t) => tsc += u64::from(*t) << 30,
            Op::Back(t) => tsc = tsc.saturating_sub(u64::from(*t)),
            Op::Update => {
                pc.update(tsc);
                if let Some(next) = pc.next_event() {
                    assert!(next > tsc, "next event at {next}, now {tsc}");
                }
            }
            Op::Acknowledge => {
                let pending = pc.interrupt_pending();
                assert_eq!(pc.acknowledge().is_some(), pending);
            }
            Op::MmioRead { at, size } => {
                assert!(pc.mmio_read(at.gpa(), *size, tsc) <= mask(*size));
            }
            Op::MmioWrite { at, size, value } => pc.mmio_write(at.gpa(), *size, *value, tsc),
            Op::Msr { which, write } => {
                let n = which.number();
                let answer = pc.msr(n, *write, tsc);
                let apic = n == msr::APIC_BASE
                    || n == msr::TSC_DEADLINE
                    || lapic::X2APIC_MSRS.contains(&n);
                assert_eq!(answer != Answer::NotMine, apic, "MSR {n:#x}: {answer:?}");
                if lapic::X2APIC_MSRS.contains(&n) {
                    assert_eq!(answer, Answer::Fault, "no x2APIC");
                }
            }
            Op::Flush => {
                if let Some(l) = pc.flush_console() {
                    line(&l);
                }
            }
        }
    }
});
