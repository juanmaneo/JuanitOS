// SPDX-License-Identifier: BSD-3-Clause
//! Counting VM exits, for the summary printed when a guest stops.

use alloc::string::String;
use alloc::vec::Vec;

/// Exit counts by (vendor-specific) exit code, with a name for each.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExitStats {
    counts: Vec<(u64, &'static str, u64)>,
    total: u64,
}

impl ExitStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, code: u64, name: &'static str) {
        self.total += 1;
        match self.counts.iter_mut().find(|(c, _, _)| *c == code) {
            Some(entry) => entry.2 += 1,
            None => self.counts.push((code, name, 1)),
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// One line per exit code, most frequent first.
    pub fn lines(&self) -> Vec<String> {
        let mut sorted = self.counts.clone();
        sorted.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        sorted
            .iter()
            .map(|(code, name, n)| alloc::format!("{n:>8}  {name} (0x{code:x})"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_sorts() {
        let mut s = ExitStats::new();
        s.record(30, "I/O instruction");
        s.record(10, "CPUID");
        s.record(30, "I/O instruction");
        s.record(12, "HLT");
        assert_eq!(s.total(), 4);
        let lines = s.lines();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "       2  I/O instruction (0x1e)");
        assert_eq!(lines[1], "       1  CPUID (0xa)");
        assert_eq!(lines[2], "       1  HLT (0xc)");
        assert!(ExitStats::new().lines().is_empty());
    }
}
