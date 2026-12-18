// SPDX-License-Identifier: BSD-3-Clause
//! Taking the CPU over from the firmware: our own descriptor tables, an
//! interrupt table that reports faults, and silenced interrupt
//! controllers. Everything here runs once, after boot services have
//! ended, with interrupts disabled.

pub mod gdt;
pub mod idt;
pub mod pic;
