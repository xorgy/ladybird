/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Says in the log which request nobody answers, as `IPC::ConnectionBase` does for the connections of C++.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::transport::lock;

/// A request that waited this long for its response is reported.
#[cfg(not(test))]
pub(crate) const REPORT_DELAY: Duration = Duration::from_secs(5);
#[cfg(test)]
pub(crate) const REPORT_DELAY: Duration = Duration::from_millis(100);

/// What a request waits for the response with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// A blocked thread.
    Sync,
    /// A callback.
    Async,
}

/// Counts what goes unanswered by its message, as a request that may rightly wait for long, as one that asks the user,
/// would otherwise hide another. There are only so many messages.
static COUNTS: Mutex<Option<HashMap<&'static str, u64>>> = Mutex::new(None);

/// Reports a request at each power of two of its message's count.
pub(crate) fn report(wait: Wait, response_name: &'static str, request_id: u64, waited: Duration) {
    #[cfg(test)]
    testing::REPORTS.with_borrow_mut(|reports| reports.push((wait, response_name, request_id)));

    let count = {
        let mut counts = lock(&COUNTS);
        let count = counts.get_or_insert_default().entry(response_name).or_default();
        *count += 1;
        *count
    };
    if !count.is_power_of_two() {
        return;
    }
    eprintln!(
        "LBIPC UNANSWERED C={count} PID={} WAIT={} FOR={response_name} ID={request_id} MS={}",
        std::process::id(),
        match wait {
            Wait::Sync => "sync",
            Wait::Async => "async",
        },
        waited.as_millis(),
    );
}

/// What looks after each arrival whether the thread it is for still turns its event loop.
static ARRIVAL_PROBE: OnceLock<extern "C" fn()> = OnceLock::new();

#[cfg_attr(
    not(any(test, feature = "cpp_transport")),
    expect(dead_code, reason = "only C++ has a probe")
)]
pub(crate) fn set_arrival_probe(probe: extern "C" fn()) {
    let _ = ARRIVAL_PROBE.set(probe);
}

/// Called by the thread that took in what arrived, with no lock held.
pub(crate) fn note_arrival() {
    if let Some(probe) = ARRIVAL_PROBE.get() {
        probe();
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::Wait;
    use std::cell::RefCell;

    thread_local! {
        pub(crate) static REPORTS: RefCell<Vec<(Wait, &'static str, u64)>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn take_reports() -> Vec<(Wait, &'static str, u64)> {
        REPORTS.take()
    }
}
