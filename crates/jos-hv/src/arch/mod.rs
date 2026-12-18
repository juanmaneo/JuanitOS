// SPDX-License-Identifier: BSD-3-Clause
//! Taking the CPU over from the firmware: our own descriptor tables, an
//! interrupt table that reports faults, silenced interrupt controllers,
//! and the one interrupt the kernel does use, its local APIC timer.
//! Everything here is set up once, after boot services have ended, with
//! interrupts disabled.

pub mod gdt;
pub mod idt;
pub mod pic;
pub mod timer;
