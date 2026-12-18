// SPDX-License-Identifier: BSD-3-Clause
//! The guest's interval timer: an 8254 PIT (ports 0x40-0x43). Channel 0
//! drives IRQ 0, channel 2 is gated by port 0x61 and its output read
//! back there (operating systems calibrate their clocks on it), channel 1
//! (DRAM refresh once) counts for nobody.
//!
//! Time is the PIT's own 1.193182 MHz tick, which the caller derives from
//! the TSC; nothing runs between two accesses, every value is computed
//! from when the count was loaded. Modes 0-5 and the read-back command
//! are modelled; BCD counting is not (the bit reads back, the count
//! stays binary). Modes 1 and 5 start on the count load like 0 and 4:
//! channel 0's gate is always high, so they would never start otherwise.

/// The PIT input clock, in Hz.
pub const PIT_HZ: u64 = 1_193_182;

/// How a channel's 16-bit count is read and written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Access {
    Low,
    High,
    #[default]
    LowHigh,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Channel {
    mode: u8,
    bcd: bool,
    access: Access,
    /// The count loaded, 1..=65536 (a written 0 means 65536).
    reload: u64,
    loaded: bool,
    /// LowHigh: the low byte written, waiting for the high one.
    low_written: Option<u8>,
    /// LowHigh reads without a latch: the next one returns the high byte.
    read_high: bool,
    /// A latched count, and whether its low byte has been read.
    latch: Option<(u16, bool)>,
    status: Option<u8>,
    gate: bool,
    /// Ticks counted before the gate last fell.
    carried: u64,
    /// When counting (re)started, if it is counting now.
    since: Option<u64>,
    /// Rising edges of the output already turned into interrupts.
    edges_seen: u64,
}

impl Channel {
    fn new(gate: bool) -> Self {
        Channel {
            reload: 65536,
            gate,
            ..Self::default()
        }
    }

    fn periodic(&self) -> bool {
        matches!(self.mode, 2 | 3)
    }

    fn elapsed(&self, now: u64) -> u64 {
        self.carried + self.since.map_or(0, |s| now.saturating_sub(s))
    }

    fn count(&self, now: u64) -> u16 {
        if !self.loaded {
            return 0;
        }
        let n = self.reload;
        let e = self.elapsed(now);
        let value = match self.mode {
            2 => n - e % n,
            // Mode 3 counts down by two, twice per period.
            3 => {
                let half = (n / 2).max(1);
                n - 2 * (e % half)
            }
            // One-shot: after the terminal count it wraps and goes on.
            _ => (n % 65536 + 65536 - e % 65536) % 65536,
        };
        (value & 0xffff) as u16
    }

    fn out(&self, now: u64) -> bool {
        if !self.loaded {
            return self.mode != 0 && self.mode != 1;
        }
        let n = self.reload;
        let e = self.elapsed(now);
        match self.mode {
            0 | 1 => e >= n,
            2 => e % n != n - 1,
            3 => e % n < n.div_ceil(2),
            _ => e != n,
        }
    }

    /// Rising edges of the output since the count was loaded.
    fn edges(&self, now: u64) -> u64 {
        if !self.loaded {
            return 0;
        }
        let e = self.elapsed(now);
        if self.periodic() {
            e / self.reload
        } else {
            u64::from(e >= self.reload)
        }
    }

    /// When the next rising edge happens, in absolute ticks.
    fn next_edge(&self) -> Option<u64> {
        // Counting (`since`) implies a loaded count.
        let since = self.since?;
        let target = if self.periodic() {
            (self.edges_seen + 1) * self.reload
        } else if self.edges_seen == 0 {
            self.reload
        } else {
            return None;
        };
        Some(since + target.saturating_sub(self.carried))
    }

    fn status_byte(&self, now: u64) -> u8 {
        let access = match self.access {
            Access::Low => 1,
            Access::High => 2,
            Access::LowHigh => 3,
        };
        (u8::from(self.out(now)) << 7)
            | (u8::from(!self.loaded) << 6)
            | (access << 4)
            | (self.mode << 1)
            | u8::from(self.bcd)
    }

    fn control(&mut self, value: u8, now: u64) {
        let access = match (value >> 4) & 3 {
            0 => {
                if self.latch.is_none() {
                    self.latch = Some((self.count(now), false));
                }
                return;
            }
            1 => Access::Low,
            2 => Access::High,
            _ => Access::LowHigh,
        };
        let mode = (value >> 1) & 7;
        *self = Channel {
            mode: if mode >= 6 { mode - 4 } else { mode },
            bcd: value & 1 != 0,
            access,
            gate: self.gate,
            ..Channel::new(self.gate)
        };
    }

    fn load(&mut self, count: u16, now: u64) {
        self.reload = if count == 0 { 65536 } else { u64::from(count) };
        self.loaded = true;
        self.carried = 0;
        self.edges_seen = 0;
        self.since = self.gate.then_some(now);
    }

    fn write(&mut self, value: u8, now: u64) {
        match self.access {
            Access::Low => self.load(u16::from(value), now),
            Access::High => self.load(u16::from(value) << 8, now),
            Access::LowHigh => match self.low_written.take() {
                Some(low) => self.load(u16::from_le_bytes([low, value]), now),
                None => {
                    // Mode 0 stops counting (its output falls) until the
                    // full count is in.
                    if self.mode == 0 {
                        self.loaded = false;
                        self.since = None;
                    }
                    self.low_written = Some(value);
                }
            },
        }
    }

    fn read(&mut self, now: u64) -> u8 {
        if let Some(status) = self.status.take() {
            return status;
        }
        if let Some((value, low_read)) = self.latch {
            let [low, high] = value.to_le_bytes();
            return match self.access {
                Access::Low => {
                    self.latch = None;
                    low
                }
                Access::High => {
                    self.latch = None;
                    high
                }
                Access::LowHigh if low_read => {
                    self.latch = None;
                    high
                }
                Access::LowHigh => {
                    self.latch = Some((value, true));
                    low
                }
            };
        }
        let [low, high] = self.count(now).to_le_bytes();
        match self.access {
            Access::Low => low,
            Access::High => high,
            Access::LowHigh => {
                self.read_high = !self.read_high;
                if self.read_high {
                    low
                } else {
                    high
                }
            }
        }
    }

    fn set_gate(&mut self, level: bool, now: u64) {
        if level == self.gate {
            return;
        }
        self.gate = level;
        if !self.loaded {
            return;
        }
        if level {
            // Modes 1, 2, 3 and 5 restart on a rising gate; 0 and 4 resume.
            if matches!(self.mode, 1 | 2 | 3 | 5) {
                self.carried = 0;
                self.edges_seen = 0;
            }
            self.since = Some(now);
        } else {
            self.carried = self.elapsed(now);
            self.since = None;
        }
    }
}

/// The three channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pit {
    channels: [Channel; 3],
}

impl Default for Pit {
    fn default() -> Self {
        Self::new()
    }
}

impl Pit {
    /// After reset: channels 0 and 1 gated on, channel 2 off (port 0x61).
    pub fn new() -> Self {
        Pit {
            channels: [Channel::new(true), Channel::new(true), Channel::new(false)],
        }
    }

    fn channel(&mut self, port: u16) -> Option<&mut Channel> {
        self.channels.get_mut(usize::from(port.wrapping_sub(0x40)))
    }

    pub fn read(&mut self, port: u16, now: u64) -> u8 {
        match self.channel(port) {
            Some(c) => c.read(now),
            None => 0xff,
        }
    }

    pub fn write(&mut self, port: u16, value: u8, now: u64) {
        if port == 0x43 {
            self.command(value, now);
        } else if let Some(c) = self.channel(port) {
            c.write(value, now);
        }
    }

    fn command(&mut self, value: u8, now: u64) {
        // Channel 3 is not one: that is the read-back command.
        if let Some(c) = self.channels.get_mut(usize::from(value >> 6)) {
            c.control(value, now);
            return;
        }
        // Read-back: bit 5 clear latches the counts, bit 4 clear the
        // status, of the channels in bits 1-3.
        for (i, c) in self.channels.iter_mut().enumerate() {
            if value & (2 << i) == 0 {
                continue;
            }
            if value & 0x20 == 0 && c.latch.is_none() {
                c.latch = Some((c.count(now), false));
            }
            if value & 0x10 == 0 && c.status.is_none() {
                c.status = Some(c.status_byte(now));
            }
        }
    }

    /// Channel 2's gate (port 0x61 bit 0).
    pub fn set_gate2(&mut self, level: bool, now: u64) {
        let [_, _, c2] = &mut self.channels;
        c2.set_gate(level, now);
    }

    /// Channel 2's output (port 0x61 bit 5).
    pub fn out2(&self, now: u64) -> bool {
        let [_, _, c2] = &self.channels;
        c2.out(now)
    }

    /// Did channel 0's output rise since the last call? Several rises
    /// the caller was too late for are one interrupt, as on a PIC.
    pub fn take_irq0(&mut self, now: u64) -> bool {
        let [c0, _, _] = &mut self.channels;
        let edges = c0.edges(now);
        let new = edges > c0.edges_seen;
        c0.edges_seen = edges;
        new
    }

    /// When channel 0's output rises next, if it will.
    pub fn next_irq0(&self) -> Option<u64> {
        let [c0, _, _] = &self.channels;
        c0.next_edge()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_periodic_tick() {
        // Channel 0, low/high, mode 2, LATCH for HZ=300.
        let mut p = Pit::new();
        p.write(0x43, 0x34, 100);
        assert_eq!(p.next_irq0(), None);
        p.write(0x40, 0x89, 100);
        p.write(0x40, 0x0f, 100);
        assert_eq!(p.next_irq0(), Some(100 + 3977));
        assert!(!p.take_irq0(100 + 3976));
        assert!(p.take_irq0(100 + 3977));
        assert!(!p.take_irq0(100 + 3978));
        assert_eq!(p.next_irq0(), Some(100 + 2 * 3977));
        // Late by three periods: one interrupt.
        assert!(p.take_irq0(100 + 5 * 3977));
        assert_eq!(p.next_irq0(), Some(100 + 6 * 3977));
        // Counting down: 3977 at the start of a period, 1 at its end.
        assert_eq!(p.read(0x40, 100 + 6 * 3977), 3977u16.to_le_bytes()[0]);
        assert_eq!(p.read(0x40, 100 + 7 * 3977 - 1), 0);
    }

    #[test]
    fn linux_oneshot() {
        // Mode 4 one-shot, re-armed by every count.
        let mut p = Pit::new();
        p.write(0x43, 0x38, 0);
        p.write(0x40, 100, 0);
        p.write(0x40, 0, 0);
        assert_eq!(p.next_irq0(), Some(100));
        assert!(p.take_irq0(150));
        assert_eq!(p.next_irq0(), None);
        assert!(!p.take_irq0(1000));
        p.write(0x40, 50, 1000);
        p.write(0x40, 0, 1000);
        assert_eq!(p.next_irq0(), Some(1050));
    }

    #[test]
    fn latch_and_lohi_reads() {
        let mut p = Pit::new();
        p.write(0x43, 0x30, 0); // mode 0
        p.write(0x40, 0x00, 0);
        p.write(0x40, 0x10, 0); // 0x1000
        p.write(0x43, 0x00, 0x10); // latch channel 0
        p.write(0x43, 0x00, 0x20); // a second latch is ignored
        assert_eq!(p.read(0x40, 0x500), 0xf0);
        assert_eq!(p.read(0x40, 0x500), 0x0f);
        // Unlatched: low and high of the live count, alternately.
        assert_eq!(p.read(0x40, 0x100), 0x00);
        assert_eq!(p.read(0x40, 0x100), 0x0f);
        // After the terminal count it wraps.
        assert_eq!(p.read(0x40, 0x1001), 0xff);
        assert_eq!(p.read(0x40, 0x1001), 0xff);
    }

    #[test]
    fn low_and_high_only_access() {
        let mut p = Pit::new();
        p.write(0x43, 0x14, 0); // channel 0, low byte only, mode 2
        p.write(0x40, 10, 0);
        assert_eq!(p.read(0x40, 3), 7);
        p.write(0x43, 0x00, 3);
        assert_eq!(p.read(0x40, 5), 7);
        p.write(0x43, 0x24, 0); // high byte only
        p.write(0x40, 0x01, 0); // 0x100
        assert_eq!(p.read(0x40, 0x10), 0x00);
        p.write(0x43, 0x00, 0x10);
        assert_eq!(p.read(0x40, 0x20), 0x00);
    }

    #[test]
    fn square_wave_and_modes_6_7() {
        let mut p = Pit::new();
        p.write(0x43, 0x3e, 0); // mode 7 = mode 3
        p.write(0x40, 10, 0);
        p.write(0x40, 0, 0);
        assert_eq!(p.read(0x40, 2), 6);
        assert_eq!(p.read(0x40, 2), 0);
        assert_eq!(p.next_irq0(), Some(10));
        assert!(p.take_irq0(25));
        assert_eq!(p.next_irq0(), Some(30));
        // Status through read-back: OUT, access 3, mode 3.
        p.write(0x43, 0xe2, 4); // status only, channel 0
        assert_eq!(p.read(0x40, 4), 0x80 | 0x30 | 0x06);
        p.write(0x43, 0xe2, 6);
        assert_eq!(p.read(0x40, 6), 0x30 | 0x06);
        // Mode 6 = mode 2: output low only on the last tick.
        p.write(0x43, 0x3c, 0);
        p.write(0x40, 4, 0);
        p.write(0x40, 0, 0);
        p.write(0x43, 0xe2, 3);
        assert_eq!(p.read(0x40, 3), 0x30 | 0x04);
    }

    #[test]
    fn readback_count_and_bcd_bit() {
        let mut p = Pit::new();
        p.write(0x43, 0x31, 0); // mode 0, BCD
        p.write(0x43, 0xc2, 0); // status and count, channel 0
                                // Not loaded: null count, OUT low.
        assert_eq!(p.read(0x40, 0), 0x40 | 0x30 | 0x01);
        assert_eq!(p.read(0x40, 0), 0);
        assert_eq!(p.read(0x40, 0), 0);
        // Unloaded modes other than 0 and 1 have their output high.
        p.write(0x43, 0x34, 0);
        p.write(0x43, 0xe2, 0);
        assert_eq!(p.read(0x40, 0) & 0x80, 0x80);
        // A read-back of no channel does nothing.
        p.write(0x43, 0xc0, 0);
        assert_eq!(p.read(0x43, 0), 0xff);
        assert_eq!(p.read(0x40, 0), 0);
        p.write(0x44, 0, 0);
        // Count only, channel 1, low-byte access: then its status, mode 2.
        p.write(0x43, 0x54, 0);
        p.write(0x41, 10, 0);
        p.write(0x43, 0xd4, 3);
        assert_eq!(p.read(0x41, 5), 7);
        p.write(0x43, 0xe4, 5);
        assert_eq!(p.read(0x41, 5), 0x80 | 0x10 | 0x04);
        // High-byte access in the status.
        p.write(0x43, 0x64, 0);
        p.write(0x43, 0xe4, 0);
        assert_eq!(p.read(0x41, 0), 0x80 | 0x40 | 0x20 | 0x04);
        // Nothing loaded on channel 0: no edges, no interrupt.
        let mut p = Pit::new();
        assert!(!p.take_irq0(1 << 20));
        assert_eq!(p.next_irq0(), None);
    }

    #[test]
    fn channel_2_calibration() {
        // Linux's pit_calibrate_tsc: gate on, mode 0, wait for OUT2.
        let mut p = Pit::new();
        p.write(0x43, 0xb0, 0);
        p.write(0x42, 0x9c, 0);
        p.write(0x42, 0x2e, 0); // 11932
        assert!(!p.out2(20_000), "gate off: not counting");
        p.set_gate2(true, 1000);
        assert!(!p.out2(1000 + 11931));
        assert!(p.out2(1000 + 11932));
        // Gate off pauses mode 0; back on resumes.
        p.write(0x43, 0xb0, 0);
        p.write(0x42, 100, 0);
        assert!(!p.out2(0), "mode 0 waits for the high byte");
        p.write(0x42, 0, 0);
        p.set_gate2(false, 60);
        p.set_gate2(false, 70);
        assert!(!p.out2(10_000));
        p.set_gate2(true, 10_000);
        assert!(!p.out2(10_039));
        assert!(p.out2(10_040));
    }

    #[test]
    fn gate_restarts_periodic_modes() {
        let mut p = Pit::new();
        p.write(0x43, 0xb4, 0); // channel 2, mode 2
        p.set_gate2(true, 0);
        p.write(0x42, 10, 0);
        p.write(0x42, 0, 0);
        assert!(p.out2(5));
        assert!(!p.out2(9));
        p.set_gate2(false, 12);
        p.set_gate2(true, 100);
        assert_eq!(p.read(0x42, 103), 7);
        // Unloaded channel: the gate does not start anything.
        p.write(0x43, 0xb6, 0);
        p.set_gate2(false, 0);
        p.set_gate2(true, 0);
        assert!(p.out2(0));
    }

    #[test]
    fn mode_4_and_5_pulse() {
        let mut p = Pit::new();
        p.write(0x43, 0xba, 0); // channel 2, mode 5
        p.set_gate2(true, 0);
        p.write(0x42, 5, 0);
        p.write(0x42, 0, 0);
        assert!(p.out2(4));
        assert!(!p.out2(5));
        assert!(p.out2(6));
        // Mode 1 behaves as mode 0 here.
        p.write(0x43, 0xb2, 0);
        p.write(0x42, 5, 0);
        p.write(0x42, 0, 0);
        assert!(!p.out2(4));
        assert!(p.out2(5));
        // 0 is 65536.
        p.write(0x43, 0x30, 0);
        p.write(0x40, 0, 0);
        p.write(0x40, 0, 0);
        assert_eq!(p.next_irq0(), Some(65536));
        assert!(Pit::default() == Pit::new());
    }
}
