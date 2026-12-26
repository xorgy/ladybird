/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The threads style and layout passes run on besides the calling thread. The owner of every document's render state
//! holds one pool for the process and hands it to each document's style engine, so the documents of a process share
//! these threads, and the heaps those threads warm.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The most threads a pass runs on, however many are asked for.
pub(crate) const MAX_THREAD_COUNT: usize = 16;

/// The most threads a pass runs on where none are asked for. Beyond this many, passes over
/// a thousand elements take no less time, while each thread more faults in pages of its own and
/// keeps a stack and an allocator heap.
const DEFAULT_MAX_THREAD_COUNT: usize = 8;

/// How many threads a pass runs on where none are asked for: three of every four logical
/// processors, leaving the others to the main thread and the rest of the process, and at least one.
pub(crate) fn default_thread_count() -> usize {
    // NB: Each pass asks, and the answer takes system calls and reading files of the control groups.
    static THREAD_COUNT: OnceLock<usize> = OnceLock::new();
    *THREAD_COUNT.get_or_init(|| {
        std::thread::available_parallelism().map_or(1, |count| (count.get() * 3 / 4).clamp(1, DEFAULT_MAX_THREAD_COUNT))
    })
}

/// The pool of threads style and layout passes run on besides the calling thread.
pub(crate) enum StyleLayoutPool {
    /// The threads of the process, started once a pass first asks for them, so that small processes (such as hidden
    /// iframes) do not pay for worker stacks and per-thread allocator heaps. How many there are never changes after
    /// that. There are none where a pass runs on the calling thread alone.
    OfProcess(OnceLock<Option<Arc<rayon::ThreadPool>>>),
    /// The threads of an engine no render state holds, such as a test's, started once a pass first asks for them.
    OfEngine(Mutex<Option<Arc<rayon::ThreadPool>>>),
}

impl StyleLayoutPool {
    /// The threads of the process, which the first pass to ask for them starts: as many as `LIBWEB_STYLE_THREADS` asks
    /// for, or the default number for the machine where it names no number of them.
    pub(crate) fn of_process() -> Self {
        Self::OfProcess(OnceLock::new())
    }

    /// The threads of an engine, which the first pass to ask for them starts.
    pub(crate) fn of_engine() -> Self {
        Self::OfEngine(Mutex::new(None))
    }

    /// The pool a pass on `threads` threads runs on besides the calling thread, or none for a pass on one thread. The
    /// threads of the process stay as they are, however many a pass asks for.
    pub(crate) fn for_threads(&self, threads: u32) -> Option<Arc<rayon::ThreadPool>> {
        let workers = workers_for_threads(threads);
        if workers == 0 {
            return None;
        }
        match self {
            Self::OfProcess(pool) => pool
                .get_or_init(|| {
                    let workers = workers_for_threads(threads_from_environment());
                    let pool = (workers > 0).then(|| Arc::new(start_threads(workers)));
                    if let Some(pool) = &pool {
                        let _ = POOL_OF_PROCESS.set(Arc::downgrade(pool));
                    }
                    pool
                })
                .clone(),
            Self::OfEngine(pool) => {
                let mut pool = pool.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(pool) = pool.as_ref().filter(|pool| pool.current_num_threads() == workers) {
                    return Some(pool.clone());
                }
                let started = Arc::new(start_threads(workers));
                *pool = Some(started.clone());
                Some(started)
            }
        }
    }

    /// The threads of the pool, whatever their number, where they have started.
    pub(crate) fn started(&self) -> Option<Arc<rayon::ThreadPool>> {
        match self {
            Self::OfProcess(pool) => pool.get().cloned().flatten(),
            Self::OfEngine(pool) => pool.lock().unwrap_or_else(PoisonError::into_inner).clone(),
        }
    }
}

/// Whether a pass wakes helpers only for work that pays for them, as LIBWEB_HELPERS_ARE_PAID=1 asks. Otherwise any pass of
/// more than a few elements or boxes wakes every thread of the pool.
///
/// NB: Waking a thread and handing it work costs tens of microseconds on both threads, and the energy of a core that
///     was asleep. The numbers here are measured: styling 1000 elements takes a millisecond on one thread, and a third
///     less on eight for twice the CPU time; from about 3000 on, what the helpers save is worth what they cost, and all
///     of them cost little more than a few. Layout is worth sharing from about 1800 boxes on.
pub(crate) fn helpers_are_paid() -> bool {
    static PAID: OnceLock<bool> = OnceLock::new();
    *PAID.get_or_init(|| std::env::var_os("LIBWEB_HELPERS_ARE_PAID").is_some_and(|value| value == "1"))
}

/// How many elements a pass that styles or matches them is known to have before helpers join it.
pub(crate) const ELEMENTS_WORTH_HELPERS: usize = 2048;

/// How many boxes each thread lays out at least, where several share a layout.
pub(crate) const BOXES_PER_LAYOUT_THREAD: usize = 900;

/// How long what is left of some work takes the calling thread at least, as measured on its first tasks, before
/// helpers join it.
const LEFT_WORTH_HELPERS: std::time::Duration = std::time::Duration::from_micros(500);
/// How much of that each helper is woken for.
const LEFT_PER_HELPER: std::time::Duration = std::time::Duration::from_micros(250);

/// How many helpers to wake for `tasks` tasks that are left and weigh `left` together, where those done weighed `done`
/// and took `elapsed`.
fn helpers_worth_waking(elapsed: std::time::Duration, done: usize, left: usize, tasks: usize) -> usize {
    if done == 0 || tasks < 2 {
        return 0;
    }
    let left = elapsed.mul_f64(left as f64 / done as f64);
    if left < LEFT_WORTH_HELPERS {
        return 0;
    }
    ((left.as_nanos() / LEFT_PER_HELPER.as_nanos()) as usize).min(tasks - 1)
}

/// Runs the tasks 0 to `count` and answers their results in order: on the calling thread, until the time they take shows
/// that the rest is worth helpers.
pub(crate) fn run_tasks_until_helpers_pay<R: Send>(
    pool: Option<&rayon::ThreadPool>,
    count: usize,
    run: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    run_weighed_tasks_until_helpers_pay(pool, usize::MAX, count, |_| 1, run)
}

/// As [`run_tasks_until_helpers_pay`], for tasks that are not alike: `weight` tells how much of the work each is about.
/// At most `most` helpers join.
pub(crate) fn run_weighed_tasks_until_helpers_pay<R: Send>(
    pool: Option<&rayon::ThreadPool>,
    most: usize,
    count: usize,
    weight: impl Fn(usize) -> usize,
    run: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    let mut results = Vec::with_capacity(count);
    let has_helpers = most > 0 && (pool.is_some() || rayon::current_thread_index().is_some());
    let (mut done, mut left) = (0, if has_helpers { (0..count).map(&weight).sum() } else { 0 });
    let started = std::time::Instant::now();
    while results.len() < count {
        let helpers = if has_helpers {
            helpers_worth_waking(started.elapsed(), done, left, count - results.len()).min(most)
        } else {
            0
        };
        if helpers > 0 {
            let first = results.len();
            results.extend(run_tasks_with_helpers(pool, helpers, count - first, |index| {
                run(first + index)
            }));
            break;
        }
        if has_helpers {
            let weight = weight(results.len());
            done += weight;
            left -= weight;
        }
        results.push(run(results.len()));
    }
    results
}

/// Runs the tasks 0 to `count` on the calling thread and up to `helpers` threads of `pool`, or of the pool the calling
/// thread is one of, and answers their results in order. Each thread takes the next task as it is done with one.
pub(crate) fn run_tasks_with_helpers<R: Send>(
    pool: Option<&rayon::ThreadPool>,
    helpers: usize,
    count: usize,
    run: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<Mutex<Option<R>>> = std::iter::repeat_with(|| Mutex::new(None)).take(count).collect();
    let work = || {
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(result) = results.get(index) else {
                return;
            };
            let answer = run(index);
            *result.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
        }
    };
    fn share<'scope>(scope: &rayon::Scope<'scope>, helpers: usize, work: &'scope (impl Fn() + Sync)) {
        for _ in 0..helpers {
            scope.spawn(|_| work());
        }
        work();
    }
    let helpers = helpers.min(count.saturating_sub(1));
    if rayon::current_thread_index().is_some() {
        rayon::in_place_scope(|scope| share(scope, helpers.min(rayon::current_num_threads() - 1), &work));
    } else if let Some(pool) = pool {
        pool.in_place_scope(|scope| share(scope, helpers.min(pool.current_num_threads()), &work));
    } else {
        work();
    }
    results
        .into_iter()
        .map(|result| {
            result
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .expect("the scope waited for every task")
        })
        .collect()
}

/// The threads of the process, for a report of what they did.
static POOL_OF_PROCESS: OnceLock<std::sync::Weak<rayon::ThreadPool>> = OnceLock::new();

/// How much CPU time each thread of the process's pool took since it started, in milliseconds, for a line in the log.
pub(crate) fn cpu_times_of_process_workers() -> String {
    let Some(pool) = POOL_OF_PROCESS.get().and_then(std::sync::Weak::upgrade) else {
        return "-".into();
    };
    let times = pool.broadcast(|_| ak::long_wait::cpu_time_of_this_thread().as_millis().to_string());
    times.join("/")
}

/// How many threads `LIBWEB_STYLE_THREADS` asks passes to run on, or 0 where it names no number of them.
pub(crate) fn threads_from_environment() -> u32 {
    std::env::var("LIBWEB_STYLE_THREADS")
        .ok()
        .and_then(|threads| threads.parse().ok())
        .unwrap_or(0)
}

/// How many threads passes run on in this process, for a line in the log.
pub(crate) fn threads_of_process_for_report() -> usize {
    workers_for_threads(threads_from_environment()) + 1
}

/// How many threads a pass on `threads` threads runs on besides the calling thread, which is one of them: on the default
/// number for the machine for none.
fn workers_for_threads(threads: u32) -> usize {
    let threads = match threads {
        0 => default_thread_count(),
        threads => (threads as usize).min(MAX_THREAD_COUNT),
    };
    threads.max(1) - 1
}

fn start_threads(workers: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .stack_size(crate::stage_thread::STAGE_THREAD_STACK_SIZE)
        .thread_name(|index| format!("StyleLayout {index}"))
        .start_handler(|_| crate::stage_thread::run_thread_setup())
        .build()
        .expect("the style and layout thread pool starts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn helpers_are_woken_for_what_is_left_and_not_for_a_short_rest() {
        let worth = |elapsed_us, done, count| {
            helpers_worth_waking(Duration::from_micros(elapsed_us), done, count - done, count - done)
        };
        assert_eq!(worth(10_000, 0, 8), 0, "nothing is known before the first task");
        assert_eq!(worth(10, 1, 40), 0, "390 us are left");
        assert_eq!(worth(10, 1, 101), 4, "1000 us are left");
        assert_eq!(
            worth(10_000, 1, 4),
            2,
            "one of the three tasks left is the calling thread's"
        );
        assert_eq!(worth(10_000, 3, 4), 0, "the last task is the calling thread's");
        assert_eq!(worth(10_000, 4, 4), 0);
        // Two small tasks of three are done, and the large one and another are left.
        assert_eq!(helpers_worth_waking(Duration::from_micros(20), 2, 101, 2), 1);
        assert_eq!(helpers_worth_waking(Duration::from_micros(20), 101, 2, 2), 0);
    }

    #[test]
    fn tasks_answer_in_order_on_any_number_of_threads() {
        let pool = start_threads(3);
        let expected: Vec<usize> = (0..200).map(|index| index * 3).collect();
        let run = |index: usize| {
            if index.is_multiple_of(7) {
                std::thread::sleep(Duration::from_micros(200));
            }
            index * 3
        };
        for helpers in [0, 1, 3, 50] {
            assert_eq!(run_tasks_with_helpers(Some(&pool), helpers, 200, run), expected);
        }
        assert_eq!(run_tasks_with_helpers(None, 3, 200, run), expected);
        assert_eq!(run_tasks_until_helpers_pay(Some(&pool), 200, run), expected);
        assert_eq!(run_tasks_until_helpers_pay(None, 200, run), expected);
        assert!(run_tasks_with_helpers(Some(&pool), 3, 0, run).is_empty());
        assert!(run_tasks_until_helpers_pay(Some(&pool), 0, run).is_empty());
        // Tasks that hand out tasks of their own, on the threads of the pool and on the calling thread.
        let nested = run_tasks_with_helpers(Some(&pool), 3, 20, |outer| {
            run_tasks_with_helpers(Some(&pool), 3, 20, |inner| outer * inner)
                .iter()
                .sum::<usize>()
        });
        assert_eq!(nested, (0..20).map(|outer| outer * 190).collect::<Vec<_>>());
    }

    #[test]
    fn a_few_short_tasks_run_on_the_calling_thread_alone() {
        let pool = start_threads(3);
        let caller = std::thread::current().id();
        // NB: Another program can take the processor between two tasks, which looks like a long task.
        assert!((0..20).any(|_| {
            run_tasks_until_helpers_pay(Some(&pool), 8, |_| std::thread::current().id())
                .iter()
                .all(|&thread| thread == caller)
        }));
        let threads = run_tasks_until_helpers_pay(Some(&pool), 8, |_| {
            std::thread::sleep(Duration::from_millis(2));
            std::thread::current().id()
        });
        assert_eq!(threads[0], caller);
        assert!(
            threads.iter().any(|&thread| thread != caller),
            "14 ms are left after the first task"
        );
    }
}
