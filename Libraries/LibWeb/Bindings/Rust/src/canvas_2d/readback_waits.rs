/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How long the page waited for the pixels of its 2D canvases, which it does for each `toDataURL()` and
/// `getImageData()`: until the Compositor gets to the message, draws the canvas and reads it back. One line at each power
/// of two of their number says what they took, so that a page that waits for many of them, as Google Maps does for its
/// markers while it zooms, can be told from one that waits for something else.
pub(crate) struct ReadbackWaits {
    count: AtomicU64,
    total_us: AtomicU64,
    longest_us: AtomicU64,
}

impl ReadbackWaits {
    /// Fewer say nothing about how a page spends its time.
    const FEWEST_REPORTED: u64 = 16;

    pub(crate) const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            longest_us: AtomicU64::new(0),
        }
    }

    /// Counts a wait, and answers the line that it is to be reported with, if it is.
    pub(crate) fn count(&self, waited: Duration) -> Option<String> {
        let waited_us = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
        let count = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        let total_us = self.total_us.fetch_add(waited_us, Ordering::Relaxed) + waited_us;
        let longest_us = self.longest_us.fetch_max(waited_us, Ordering::Relaxed).max(waited_us);
        (count >= Self::FEWEST_REPORTED && count.is_power_of_two()).then(|| {
            format!(
                "LBLOAD CANVAS READBACKS PID={} N={count} SUM_US={total_us} MAX_US={longest_us}",
                std::process::id()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_readbacks_are_reported_at_powers_of_two_of_their_number() {
        let waits = ReadbackWaits::new();
        let lines: Vec<String> = (1..=40)
            .filter_map(|milliseconds| waits.count(Duration::from_millis(milliseconds)))
            .collect();
        let pid = std::process::id();
        assert_eq!(
            lines,
            [
                format!("LBLOAD CANVAS READBACKS PID={pid} N=16 SUM_US=136000 MAX_US=16000"),
                format!("LBLOAD CANVAS READBACKS PID={pid} N=32 SUM_US=528000 MAX_US=32000"),
            ]
        );
    }
}
