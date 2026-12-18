// SPDX-License-Identifier: BSD-3-Clause
//! The guest's real-time clock: the MC146818 CMOS of every PC, an index
//! port (0x70, whose bit 7 masks NMIs) and a data port (0x71).
//!
//! The clock is the firmware's time when the kernel started, plus the
//! seconds since, counted by the caller. Its registers read in BCD or
//! binary, 24- or 12-hour, as register B asks; writing a time register
//! sets the clock. Never in an update cycle, no alarm and no periodic
//! interrupt (register C reads 0); the other 114 bytes are plain RAM.

/// A calendar date and time of day, as the firmware reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard
/// Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number from [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

impl DateTime {
    /// Seconds since the Unix epoch.
    pub fn to_unix(&self) -> i64 {
        let days = days_from_civil(
            i64::from(self.year),
            i64::from(self.month),
            i64::from(self.day),
        );
        days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// The date and time `seconds` after the Unix epoch (years 0-65535).
    pub fn from_unix(seconds: i64) -> Self {
        let (y, m, d) = civil_from_days(seconds.div_euclid(86_400));
        let s = seconds.rem_euclid(86_400);
        DateTime {
            year: y.clamp(0, 65535) as u16,
            month: m as u8,
            day: d as u8,
            hour: (s / 3600) as u8,
            minute: (s / 60 % 60) as u8,
            second: (s % 60) as u8,
        }
    }
}

/// Day of the week, 1 = Sunday, as the RTC counts.
fn weekday(unix: i64) -> u8 {
    // 1970-01-01 was a Thursday.
    ((unix.div_euclid(86_400) + 4).rem_euclid(7) + 1) as u8
}

fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

fn from_bcd(v: u8) -> u8 {
    (v >> 4) * 10 + (v & 0xf)
}

const SECONDS: u8 = 0x00;
const MINUTES: u8 = 0x02;
const HOURS: u8 = 0x04;
const WEEKDAY: u8 = 0x06;
const DAY: u8 = 0x07;
const MONTH: u8 = 0x08;
const YEAR: u8 = 0x09;
const REG_A: u8 = 0x0a;
const REG_B: u8 = 0x0b;
const REG_C: u8 = 0x0c;
const REG_D: u8 = 0x0d;
const CENTURY: u8 = 0x32;

/// Register B: data mode binary (else BCD); 24-hour (else 12).
const B_BINARY: u8 = 1 << 2;
const B_24H: u8 = 1 << 1;
/// 12-hour mode: the hour's PM flag.
const PM: u8 = 0x80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rtc {
    index: u8,
    ram: [u8; 128],
    /// Unix time when the caller's clock read zero.
    epoch: i64,
}

impl Rtc {
    /// A clock that reads `now` when the caller's elapsed seconds are 0.
    pub fn new(now: DateTime) -> Self {
        let mut rtc = Rtc {
            index: 0,
            ram: [0; 128],
            epoch: now.to_unix(),
        };
        // 32.768 kHz time base, 1024 Hz rate; 24-hour BCD; battery good.
        rtc.set_ram(REG_A, 0x26);
        rtc.set_ram(REG_B, B_24H);
        rtc.set_ram(REG_D, 0x80);
        rtc
    }

    fn set_ram(&mut self, reg: u8, value: u8) {
        if let Some(byte) = self.ram.get_mut(usize::from(reg)) {
            *byte = value;
        }
    }

    fn ram(&self, reg: u8) -> u8 {
        self.ram.get(usize::from(reg)).copied().unwrap_or(0xff)
    }

    fn mode(&self) -> u8 {
        self.ram(REG_B)
    }

    fn encode(&self, v: u8) -> u8 {
        if self.mode() & B_BINARY != 0 {
            v
        } else {
            to_bcd(v)
        }
    }

    fn decode(&self, v: u8) -> u8 {
        if self.mode() & B_BINARY != 0 {
            v
        } else {
            from_bcd(v)
        }
    }

    fn time_register(&self, reg: u8, unix: i64) -> u8 {
        let t = DateTime::from_unix(unix);
        match reg {
            SECONDS => self.encode(t.second),
            MINUTES => self.encode(t.minute),
            HOURS if self.mode() & B_24H != 0 => self.encode(t.hour),
            HOURS => {
                let h12 = match t.hour % 12 {
                    0 => 12,
                    h => h,
                };
                self.encode(h12) | if t.hour >= 12 { PM } else { 0 }
            }
            WEEKDAY => self.encode(weekday(unix)),
            DAY => self.encode(t.day),
            MONTH => self.encode(t.month),
            YEAR => self.encode((t.year % 100) as u8),
            _ => self.encode((t.year / 100) as u8),
        }
    }

    /// `in` from port 0x70 (nothing there) or 0x71 at `elapsed` seconds.
    pub fn read(&self, port: u16, elapsed: u64) -> u8 {
        if port != 0x71 {
            return 0xff;
        }
        let unix = self.epoch + i64::try_from(elapsed).unwrap_or(i64::MAX / 2);
        match self.index {
            SECONDS | MINUTES | HOURS | WEEKDAY | DAY | MONTH | YEAR | CENTURY => {
                self.time_register(self.index, unix)
            }
            REG_C => 0,
            reg => self.ram(reg),
        }
    }

    /// `out` to port 0x70 (select) or 0x71 (write) at `elapsed` seconds.
    pub fn write(&mut self, port: u16, value: u8, elapsed: u64) {
        if port == 0x70 {
            self.index = value & 0x7f;
            return;
        }
        let unix = self.epoch + i64::try_from(elapsed).unwrap_or(i64::MAX / 2);
        let mut t = DateTime::from_unix(unix);
        // Bit 7 is the PM flag of the hour, and a digit of anything else.
        let v = self.decode(if self.index == HOURS {
            value & !PM
        } else {
            value
        });
        match self.index {
            SECONDS => t.second = v,
            MINUTES => t.minute = v,
            HOURS if self.mode() & B_24H != 0 => t.hour = v,
            HOURS => t.hour = v % 12 + if value & PM != 0 { 12 } else { 0 },
            DAY => t.day = v,
            MONTH => t.month = v,
            // The calendar ends with year 65535 (see `from_unix`).
            YEAR => t.year = (t.year / 100 * 100).saturating_add(u16::from(v)),
            CENTURY => t.year = u16::from(v) * 100 + t.year % 100,
            // The weekday follows from the date; C and D are read-only.
            WEEKDAY | REG_C | REG_D => return,
            reg => {
                self.set_ram(reg, value);
                return;
            }
        }
        self.epoch += t.to_unix() - unix;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rtc: &Rtc, reg: u8, elapsed: u64) -> u8 {
        let mut r = rtc.clone();
        r.write(0x70, reg | 0x80, 0);
        r.read(0x71, elapsed)
    }

    const XMAS: DateTime = DateTime {
        year: 2026,
        month: 12,
        day: 25,
        hour: 23,
        minute: 59,
        second: 58,
    };

    #[test]
    fn calendar() {
        assert_eq!(DateTime::from_unix(0).year, 1970);
        assert_eq!(XMAS.to_unix(), 1_798_243_198);
        assert_eq!(DateTime::from_unix(XMAS.to_unix()), XMAS);
        // Leap days, before and after the epoch.
        for (y, m, d) in [(2000, 2, 29), (1900, 3, 1), (1969, 12, 31), (2400, 2, 29)] {
            let t = DateTime {
                year: y,
                month: m,
                day: d,
                ..DateTime::default()
            };
            assert_eq!(DateTime::from_unix(t.to_unix()), t);
        }
        assert_eq!(weekday(0), 5, "Thursday");
        assert_eq!(weekday(XMAS.to_unix()), 6, "Friday");
        assert_eq!(DateTime::from_unix(i64::MIN / 2).year, 0);
    }

    #[test]
    fn bcd_24_hour() {
        let r = Rtc::new(XMAS);
        assert_eq!(at(&r, SECONDS, 0), 0x58);
        assert_eq!(at(&r, MINUTES, 0), 0x59);
        assert_eq!(at(&r, HOURS, 0), 0x23);
        assert_eq!(at(&r, DAY, 0), 0x25);
        assert_eq!(at(&r, MONTH, 0), 0x12);
        assert_eq!(at(&r, YEAR, 0), 0x26);
        assert_eq!(at(&r, CENTURY, 0), 0x20);
        assert_eq!(at(&r, WEEKDAY, 0), 0x06);
        // Three seconds later it is Boxing Day.
        assert_eq!(at(&r, SECONDS, 3), 0x01);
        assert_eq!(at(&r, DAY, 3), 0x26);
        assert_eq!(at(&r, HOURS, 3), 0x00);
        assert_eq!(at(&r, REG_A, 0), 0x26);
        assert_eq!(at(&r, REG_B, 0), 0x02);
        assert_eq!(at(&r, REG_C, 0), 0);
        assert_eq!(at(&r, REG_D, 0), 0x80);
        assert_eq!(at(&r, 0x10, 0), 0);
        assert_eq!(r.read(0x70, 0), 0xff);
        assert_eq!(at(&r, SECONDS, u64::MAX), at(&r, SECONDS, u64::MAX));
    }

    #[test]
    fn binary_12_hour() {
        let mut r = Rtc::new(XMAS);
        r.write(0x70, REG_B, 0);
        r.write(0x71, B_BINARY, 0);
        assert_eq!(at(&r, HOURS, 0), 11 | PM);
        assert_eq!(at(&r, MINUTES, 0), 59);
        assert_eq!(at(&r, HOURS, 3), 12);
        // Set 3 PM in 12-hour binary.
        r.write(0x70, HOURS, 0);
        r.write(0x71, 3 | PM, 0);
        assert_eq!(at(&r, HOURS, 0), 3 | PM);
        r.write(0x71, 3, 0);
        assert_eq!(at(&r, HOURS, 0), 3);
    }

    #[test]
    fn setting_the_clock() {
        let mut r = Rtc::new(XMAS);
        for (reg, value) in [
            (YEAR, 0x30),
            (CENTURY, 0x21),
            (MONTH, 0x06),
            (DAY, 0x15),
            (HOURS, 0x12),
            (MINUTES, 0x34),
            (SECONDS, 0x56),
        ] {
            r.write(0x70, reg, 0);
            r.write(0x71, value, 10);
        }
        let want = DateTime {
            year: 2130,
            month: 6,
            day: 15,
            hour: 12,
            minute: 34,
            second: 56,
        };
        assert_eq!(r.epoch + 10, want.to_unix());
        // Read-only and derived registers ignore writes; RAM keeps them.
        for reg in [WEEKDAY, REG_C, REG_D] {
            r.write(0x70, reg, 0);
            r.write(0x71, 0x55, 0);
        }
        assert_eq!(at(&r, REG_D, 0), 0x80);
        r.write(0x70, 0x40, 0);
        r.write(0x71, 0xab, 0);
        assert_eq!(at(&r, 0x40, 0), 0xab);
        // Past the 128 bytes of CMOS RAM: dropped, and reads float high.
        r.set_ram(0x80, 1);
        assert_eq!(r.ram(0x80), 0xff);
    }

    /// Found by fuzzing (`devices`): setting the year in the last century
    /// of the calendar overflowed. A guest gets there by writing the day
    /// register over and over, each write a few months on.
    #[test]
    fn the_last_century() {
        let mut r = Rtc::new(DateTime {
            year: 65535,
            ..XMAS
        });
        r.write(0x70, YEAR, 0);
        r.write(0x71, 0x99, 0);
        assert_eq!(DateTime::from_unix(r.epoch).year, 65535);
        r.write(0x71, 0x01, 0);
        assert_eq!(DateTime::from_unix(r.epoch).year, 65501);
    }

    /// Found with the test above: bit 7 of every value written was taken
    /// for the hour's PM flag, so the years 80 to 99 could not be set.
    #[test]
    fn years_80_to_99() {
        let mut r = Rtc::new(XMAS);
        r.write(0x70, YEAR, 0);
        r.write(0x71, 0x85, 0);
        assert_eq!(DateTime::from_unix(r.epoch).year, 2085);
        assert_eq!(at(&r, YEAR, 0), 0x85);
    }
}
