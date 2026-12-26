/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The threads that help the thread that owns a heap mark it. They live as long as the process, and wait for the next
//! collection in between, so a collection does not pay for creating them.
//!
//! A collection invites helpers as it finds work for them, and is over when its work is, whether or not those it
//! invited came: a helper that still waits for a processor holds nobody up. Only helpers at work are waited for.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use ak::long_wait::{LongWait, Site};

/// The most threads that mark a heap, the thread that owns it included, unless LIBGC_MARKER_THREADS asks for another
/// number. Marking is bound by memory accesses, so more threads than this take more processor time but no less time.
const DEFAULT_MAX_THREADS: usize = 4;

/// Where the thread that collects waits for the helpers to be done.
static HELPERS_SITE: Site = Site::new("gc-helpers");

/// The threads that mark a heap, the thread that owns it included.
pub(crate) fn thread_count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        if let Some(count) = std::env::var("LIBGC_MARKER_THREADS")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
        {
            return count.clamp(1, 64);
        }
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(DEFAULT_MAX_THREADS)
    })
}

/// What a collection hands the helpers: a function that those it invites call with the data and their index, from 1 up.
#[derive(Clone, Copy)]
struct Task {
    run: unsafe fn(data: *const (), index: usize),
    data: *const (),
}

// SAFETY: The thread that hands out a task keeps its data alive until it took the task back and no helper runs it.
unsafe impl Send for Task {}

struct State {
    /// What helpers are invited to, while a collection uses them.
    task: Option<Task>,
    /// How many invitations to the task no helper has followed yet.
    invited: usize,
    /// The helpers that run the task now.
    active: usize,
    /// Goes up by one each time the helpers should give back memory, see Pool::release_unused_memory().
    releases: u64,
}

pub(crate) struct Pool {
    /// The helpers that started, which is set once before the pool is used.
    helper_count: AtomicUsize,
    state: Mutex<State>,
    task_available: Condvar,
    helpers_done: Condvar,
    /// The helpers that neither run the task nor have an invitation to it. This only changes under the lock.
    uninvited: AtomicUsize,
    /// Held while a collection uses the helpers. Heaps of other threads collect on their own meanwhile.
    in_use: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pool {
    /// The pool of the process, which is created on first use. There is none if only one thread marks.
    pub(crate) fn the() -> Option<&'static Pool> {
        static POOL: OnceLock<Option<&'static Pool>> = OnceLock::new();
        *POOL.get_or_init(|| Self::start(thread_count() - 1))
    }

    fn start(helper_count: usize) -> Option<&'static Pool> {
        if helper_count == 0 {
            return None;
        }
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            helper_count: AtomicUsize::new(0),
            state: Mutex::new(State {
                task: None,
                invited: 0,
                active: 0,
                releases: 0,
            }),
            task_available: Condvar::new(),
            helpers_done: Condvar::new(),
            uninvited: AtomicUsize::new(0),
            in_use: Mutex::new(()),
        }));
        // NB: A helper that cannot start, as when the process has as many threads as it may, leaves marking to the
        //     ones that did, or to the thread that owns the heap alone.
        let started = (1..=helper_count)
            .take_while(|&index| {
                std::thread::Builder::new()
                    .name("GC marker".into())
                    .spawn(move || pool.run_helper(index))
                    .is_ok()
            })
            .count();
        if started == 0 {
            return None;
        }
        pool.helper_count.store(started, Ordering::Relaxed);
        pool.uninvited.store(started, Ordering::Relaxed);
        Some(pool)
    }

    pub(crate) fn helper_count(&self) -> usize {
        self.helper_count.load(Ordering::Relaxed)
    }

    /// Takes the helpers for one collection, unless another thread uses them.
    pub(crate) fn try_acquire(&'static self) -> Option<PoolGuard> {
        let guard = self.in_use.try_lock().ok()?;
        Some(PoolGuard {
            pool: self,
            _in_use: guard,
        })
    }

    /// Has the helpers give back the memory they freed. What a helper allocates while it marks, such as room in its
    /// queue, is freed by the thread that collects once the collection is over, and the allocator keeps it for the
    /// helper until the helper allocates again, which an idle helper never does.
    pub(crate) fn release_unused_memory(&self) {
        lock(&self.state).releases += 1;
        self.task_available.notify_all();
    }

    /// Whether invite() could get another helper.
    #[inline(always)]
    pub(crate) fn has_uninvited_helpers(&self) -> bool {
        self.uninvited.load(Ordering::Relaxed) != 0
    }

    /// Has up to `count` more helpers run the task that is handed out, as soon as they get to run. Those that get there
    /// once the task is over do nothing.
    pub(crate) fn invite(&self, count: usize) {
        let count = {
            let mut state = lock(&self.state);
            if state.task.is_none() {
                return;
            }
            let uninvited = self.uninvited.load(Ordering::Relaxed);
            let count = count.min(uninvited);
            state.invited += count;
            self.uninvited.store(uninvited - count, Ordering::Relaxed);
            count
        };
        for _ in 0..count {
            self.task_available.notify_one();
        }
    }

    fn run_helper(&self, index: usize) {
        let mut releases_done = 0;
        let mut has_run_since_release = false;
        let mut state = lock(&self.state);
        loop {
            if state.invited != 0
                && let Some(task) = state.task
            {
                state.invited -= 1;
                state.active += 1;
                drop(state);
                has_run_since_release = true;
                // SAFETY: The thread that handed out the task keeps its data alive while a helper is active.
                unsafe { (task.run)(task.data, index) };
                state = lock(&self.state);
                state.active -= 1;
                self.uninvited.fetch_add(1, Ordering::Relaxed);
                if state.active == 0 && state.task.is_none() {
                    self.helpers_done.notify_one();
                }
            } else if state.releases != releases_done {
                releases_done = state.releases;
                if core::mem::take(&mut has_run_since_release) {
                    drop(state);
                    // NB: The allocator is part of the C++ build, which the unit tests are not linked with.
                    #[cfg(not(test))]
                    ak::release_unused_allocator_memory();
                    state = lock(&self.state);
                }
            } else {
                state = self.task_available.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

/// The helpers, taken for one collection.
pub(crate) struct PoolGuard {
    pool: &'static Pool,
    _in_use: MutexGuard<'static, ()>,
}

impl PoolGuard {
    /// Calls `owner` with `invited` helpers invited to call `run` with `data` and their index meanwhile, and returns
    /// once `owner` did and no helper runs it any more. A helper may call `run` any number of times, one after another.
    ///
    /// # Safety
    ///
    /// `run` must be safe to call with `data` and each index from 1 to helper_count(), on any thread, at the same time
    /// as `owner` runs, and once `owner` has returned.
    pub(crate) unsafe fn run(
        &self,
        run: unsafe fn(data: *const (), index: usize),
        data: *const (),
        invited: usize,
        owner: impl FnOnce(),
    ) {
        let pool = self.pool;
        lock(&pool.state).task = Some(Task { run, data });
        pool.invite(invited);
        owner();
        let mut state = lock(&pool.state);
        state.task = None;
        let never_came = core::mem::take(&mut state.invited);
        pool.uninvited.fetch_add(never_came, Ordering::Relaxed);
        let mut long_wait = LongWait::new(&HELPERS_SITE);
        while state.active > 0 {
            state = long_wait.wait(&pool.helpers_done, state, |state| {
                format!("LEFT={} OF={}", state.active, pool.helper_count())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    struct Work {
        runs: AtomicUsize,
        may_end: AtomicBool,
    }

    unsafe fn work(data: *const (), _: usize) {
        // SAFETY: The tests pass a live Work.
        let work = unsafe { &*data.cast::<Work>() };
        work.runs.fetch_add(1, Ordering::SeqCst);
        while !work.may_end.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
    }

    fn wait_until(condition: impl Fn() -> bool) {
        let began = Instant::now();
        while !condition() {
            assert!(began.elapsed() < Duration::from_secs(60));
            std::thread::yield_now();
        }
    }

    #[test]
    fn helpers_that_never_come_are_not_waited_for() {
        // NB: A pool whose helpers never run at all stands for helpers that get no processor.
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            helper_count: AtomicUsize::new(3),
            state: Mutex::new(State {
                task: None,
                invited: 0,
                active: 0,
                releases: 0,
            }),
            task_available: Condvar::new(),
            helpers_done: Condvar::new(),
            uninvited: AtomicUsize::new(3),
            in_use: Mutex::new(()),
        }));
        let task = Work {
            runs: AtomicUsize::new(0),
            may_end: AtomicBool::new(true),
        };
        let helpers = pool.try_acquire().unwrap();
        for _ in 0..2 {
            // SAFETY: work() takes a Work, which outlives the run.
            unsafe {
                helpers.run(work, (&raw const task).cast(), 2, || {
                    pool.invite(5);
                    assert!(!pool.has_uninvited_helpers());
                });
            }
            assert_eq!(pool.uninvited.load(Ordering::Relaxed), 3);
        }
        assert_eq!(task.runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn helpers_come_as_they_are_invited_and_are_waited_for_once_they_came() {
        let pool = Pool::start(3).unwrap();
        let helpers = pool.try_acquire().unwrap();
        for _ in 0..200 {
            let task = Work {
                runs: AtomicUsize::new(0),
                may_end: AtomicBool::new(false),
            };
            // SAFETY: As above.
            unsafe {
                helpers.run(work, (&raw const task).cast(), 1, || {
                    wait_until(|| task.runs.load(Ordering::SeqCst) == 1);
                    assert!(pool.has_uninvited_helpers());
                    pool.invite(1);
                    wait_until(|| task.runs.load(Ordering::SeqCst) == 2);
                    task.may_end.store(true, Ordering::SeqCst);
                });
            }
            let state = lock(&pool.state);
            assert_eq!((state.active, state.invited), (0, 0));
            assert_eq!(pool.uninvited.load(Ordering::Relaxed), 3);
        }
        pool.release_unused_memory();
    }
}
