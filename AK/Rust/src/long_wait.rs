/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Waits of a thread for other threads of its process that say in the log when they take long.
//!
//! A thread that waits for another one for ever looks the same from outside whatever it waits for. Each wait here
//! wakes up once it took [`REPORT_DELAY`], and again each time it took twice as long, writes one line that names what it
//! waits for, and looks at its condition again. A line at its end says whether the condition was already met when a
//! wait ran out, which means that the wake for it never came.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvError, RecvTimeoutError};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// A wait that took this long is reported.
#[cfg(not(test))]
pub const REPORT_DELAY: Duration = Duration::from_secs(1);
#[cfg(test)]
pub const REPORT_DELAY: Duration = Duration::from_millis(50);

/// The CPU time that the calling thread took so far, or none where the system does not tell.
// NB: This can cost a request to another process, so it is for where a report is due, or now and then.
pub fn cpu_time_of_this_thread() -> Duration {
    #[cfg(unix)]
    {
        // SAFETY: A time of zeroes is one, which the call then writes.
        let mut time: libc::timespec = unsafe { core::mem::zeroed() };
        // SAFETY: The call only writes the time it is given.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) } == 0 {
            return Duration::new(time.tv_sec as u64, time.tv_nsec as u32);
        }
    }
    Duration::ZERO
}

/// How many reports of a site are all written. Past these, only those at powers of two are.
const REPORTS_WRITTEN: u64 = 16;

/// What threads wait for in one place.
pub struct Site {
    name: &'static str,
    reports: AtomicU64,
}

impl Site {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            reports: AtomicU64::new(0),
        }
    }

    /// How many lines the waits at this site had to report.
    pub fn report_count(&self) -> u64 {
        self.reports.load(Ordering::Relaxed)
    }

    fn report(&self, arguments: core::fmt::Arguments<'_>) {
        let count = self.reports.fetch_add(1, Ordering::Relaxed) + 1;
        if count > REPORTS_WRITTEN && !count.is_power_of_two() {
            return;
        }
        // NB: One write, so that lines of other threads do not end up inside this one.
        let line = std::format!(
            "LBIPC UNANSWERED C={count} PID={} WAIT=thread FOR={} THREAD={} {arguments}",
            std::process::id(),
            self.name,
            std::thread::current().name().unwrap_or("-").replace(' ', "_"),
        );
        crate::format::write_debug_line(format_args!("{line}"));
    }
}

/// One wait, over all the times it sleeps.
pub struct LongWait {
    site: &'static Site,
    began: Option<Instant>,
    next_report: Duration,
    was_reported: bool,
    ran_out: bool,
}

impl LongWait {
    pub const fn new(site: &'static Site) -> Self {
        Self {
            site,
            began: None,
            next_report: REPORT_DELAY,
            was_reported: false,
            ran_out: false,
        }
    }

    /// How long the wait may sleep before its next report.
    fn longest_sleep(&mut self) -> Duration {
        let began = *self.began.get_or_insert_with(Instant::now);
        self.next_report.saturating_sub(began.elapsed())
    }

    fn slept(&mut self, state: impl FnOnce() -> String) {
        let waited = self.began.map_or(Duration::ZERO, |began| began.elapsed());
        self.ran_out = waited >= self.next_report;
        if !self.ran_out {
            return;
        }
        self.was_reported = true;
        self.next_report = waited * 2;
        self.site.report(format_args!("MS={} {}", waited.as_millis(), state()));
    }

    /// Sleeps until `condvar` is notified or the next report is due. As with [`Condvar::wait`], the caller then looks at
    /// its condition, and waits again unless it is met. `state` tells what the condition reads.
    pub fn wait<'a, T>(
        &mut self,
        condvar: &Condvar,
        guard: MutexGuard<'a, T>,
        state: impl FnOnce(&T) -> String,
    ) -> MutexGuard<'a, T> {
        let longest_sleep = self.longest_sleep();
        let guard = condvar
            .wait_timeout(guard, longest_sleep)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        self.slept(|| state(&guard));
        guard
    }

    /// Parks the thread until it is unparked or the next report is due, as [`Self::wait`] does.
    pub fn park(&mut self, state: impl FnOnce() -> String) {
        let longest_sleep = self.longest_sleep();
        std::thread::park_timeout(longest_sleep);
        self.slept(state);
    }

    /// Receives as [`Receiver::recv`] does.
    pub fn receive<T>(mut self, receiver: &Receiver<T>) -> Result<T, RecvError> {
        loop {
            let longest_sleep = self.longest_sleep();
            match receiver.recv_timeout(longest_sleep) {
                Ok(value) => {
                    self.ran_out = false;
                    return Ok(value);
                }
                Err(RecvTimeoutError::Disconnected) => return Err(RecvError),
                Err(RecvTimeoutError::Timeout) => self.slept(String::new),
            }
        }
    }
}

impl Drop for LongWait {
    fn drop(&mut self) {
        if !self.was_reported {
            return;
        }
        let waited = self.began.map_or(Duration::ZERO, |began| began.elapsed());
        self.site.report(format_args!(
            "MS={} ENDED=1 LOST_WAKE={}",
            waited.as_millis(),
            u8::from(self.ran_out)
        ));
    }
}

/// A [`std::sync::Barrier`] whose waits are long waits.
pub struct Barrier {
    thread_count: usize,
    site: &'static Site,
    state: Mutex<BarrierState>,
    all_came: Condvar,
}

struct BarrierState {
    waiting: usize,
    generation: u64,
}

impl Barrier {
    pub const fn new(thread_count: usize, site: &'static Site) -> Self {
        Self {
            thread_count,
            site,
            state: Mutex::new(BarrierState {
                waiting: 0,
                generation: 0,
            }),
            all_came: Condvar::new(),
        }
    }

    /// Waits until as many threads wait here as the barrier is for.
    pub fn wait(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = state.generation;
        state.waiting += 1;
        if state.waiting >= self.thread_count {
            state.waiting = 0;
            state.generation = generation.wrapping_add(1);
            self.all_came.notify_all();
            return;
        }
        let mut long_wait = LongWait::new(self.site);
        while state.generation == generation {
            state = long_wait.wait(&self.all_came, state, |state| {
                format!("CAME={} OF={}", state.waiting, self.thread_count)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[test]
    fn a_short_wait_reports_nothing() {
        static SITE: Site = Site::new("test-short");
        let shared = Arc::new((Mutex::new(false), Condvar::new()));
        let waker = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                *shared.0.lock().unwrap() = true;
                shared.1.notify_one();
            })
        };
        let mut ready = shared.0.lock().unwrap();
        let mut long_wait = LongWait::new(&SITE);
        while !*ready {
            ready = long_wait.wait(&shared.1, ready, |_| String::new());
        }
        drop(long_wait);
        waker.join().unwrap();
        assert_eq!(SITE.report_count(), 0);
    }

    // NB: Without the report's wakeup, this never ends.
    #[test]
    fn a_wait_whose_wake_is_lost_ends_and_says_so() {
        static SITE: Site = Site::new("test-lost");
        let ready = Arc::new(AtomicBool::new(false));
        let setter = {
            let ready = Arc::clone(&ready);
            // It wakes nobody.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                ready.store(true, Ordering::Release);
            })
        };
        let mut long_wait = LongWait::new(&SITE);
        while !ready.load(Ordering::Acquire) {
            long_wait.park(String::new);
        }
        assert!(long_wait.ran_out);
        drop(long_wait);
        setter.join().unwrap();
        assert_eq!(SITE.report_count(), 2);
    }

    #[test]
    fn a_long_wait_that_is_woken_is_not_called_lost() {
        static SITE: Site = Site::new("test-long");
        let shared = Arc::new((Mutex::new(false), Condvar::new()));
        let waker = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                while SITE.report_count() == 0 {
                    std::thread::yield_now();
                }
                *shared.0.lock().unwrap() = true;
                shared.1.notify_one();
            })
        };
        let mut ready = shared.0.lock().unwrap();
        let mut long_wait = LongWait::new(&SITE);
        while !*ready {
            ready = long_wait.wait(&shared.1, ready, |_| String::new());
        }
        assert!(long_wait.was_reported && !long_wait.ran_out);
        drop(ready);
        waker.join().unwrap();
    }

    #[test]
    fn a_barrier_lets_every_round_through() {
        static SITE: Site = Site::new("test-barrier");
        const THREADS: usize = 4;
        const ROUNDS: usize = 200;
        let barrier = Barrier::new(THREADS, &SITE);
        let came = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    for round in 1..=ROUNDS {
                        came.fetch_add(1, Ordering::SeqCst);
                        barrier.wait();
                        assert!(came.load(Ordering::SeqCst) >= round * THREADS);
                        barrier.wait();
                    }
                });
            }
        });
        assert_eq!(came.load(Ordering::SeqCst), THREADS * ROUNDS);
    }
}
