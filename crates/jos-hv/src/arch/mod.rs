// SPDX-License-Identifier: BSD-3-Clause
//! Taking the CPUs over from the firmware: our own descriptor tables, an
//! interrupt table that reports faults, silenced interrupt controllers,
//! the one interrupt the kernel does use, its local APIC timer, and the
//! other processors woken into the kernel ([`smp`]). Everything here is
//! set up after boot services have ended, with interrupts disabled.

pub mod gdt;
pub mod idt;
pub mod pic;
pub mod smp;
pub mod timer;
