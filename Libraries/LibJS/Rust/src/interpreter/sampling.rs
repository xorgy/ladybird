/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Samples of what script runs, for a task that takes far too long.
//!
//! Another thread asks for a sample (`Vm::request_sample()`), and the VM's thread takes it where it next could be stopped
//! for good, by the same means as `Vm::request_interrupt()`: every dispatch table entry becomes the fallback handler, and
//! JIT code leaves for the interpreter at its next call or loop back edge. The fallback handler then notes the stack, puts
//! everything back, and runs the instruction it came to. Script costs nothing to run for this while nobody asks.
//!
//! A native function runs to its end first, so the sample shows the code that called it, late: how late tells that apart
//! from script that computes.

use core::sync::atomic::{AtomicBool, AtomicI64, Ordering, fence};
use std::ops::ControlFlow;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Instant;

use crate::interpreter::vm::Vm;
use crate::script_samples::{Place, told};
use crate::utf16::Utf16View;

/// How many samples a task gets: once there are as many, they are told, whether the task ends or not.
pub const MAX_SAMPLES: usize = 40;
/// The most frames of a sample that count, from the running one down.
const MAX_FRAMES: usize = 64;

/// The request, which any thread may touch.
#[derive(Default)]
pub(crate) struct SampleRequest {
    is_pending: AtomicBool,
    requested_at_ns: AtomicI64,
    /// Held while the tables and the limit are changed, by the thread that asks and by the one that answers, so that
    /// neither undoes half of what the other does.
    changing: Mutex<()>,
}

fn now_ns() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    i64::try_from(START.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

impl Vm {
    /// Has the VM's thread note where script is, at the next place that it could be stopped at, and go on. Any thread may
    /// call this, as with request_interrupt(). A request that was not answered yet stays the one there is.
    pub fn request_sample(&self) {
        if self.sample_request.is_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        self.sample_request.requested_at_ns.store(now_ns(), Ordering::Relaxed);
        let _changing = self
            .sample_request
            .changing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.jit_native_stack_limit.store(usize::MAX, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        self.own_dispatch_tables.stop_dispatching();
    }

    /// Lets script run on after a request to take a sample, unless the VM was interrupted for good meanwhile.
    fn go_on_after_sample(&self) {
        let _changing = self
            .sample_request
            .changing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.sample_request.is_pending.store(false, Ordering::SeqCst);
        self.restore_jit_native_stack_limit();
        // NB: This stops them again if the VM was interrupted.
        self.update_dispatch_tables();
        if self.interrupt_requested() {
            self.jit_native_stack_limit.store(usize::MAX, Ordering::Relaxed);
        }
    }

    /// What the fallback handler does for a VM that is not interrupted: takes the sample asked for.
    #[cold]
    pub(crate) fn take_sample(&self) {
        // NB: The thread that asks changes the tables last, so a request that got here is a whole one. Nobody waits for a
        //     sample here twice: what the tables held for a request that was answered meanwhile is put back too.
        if self.sample_request.is_pending.load(Ordering::SeqCst) {
            let late_ns = now_ns() - self.sample_request.requested_at_ns.load(Ordering::Relaxed);
            let frames = self.frames_for_sample();
            let count = {
                let mut samples = self.samples.borrow_mut();
                samples.add(&frames, late_ns);
                samples.count()
            };
            self.samples_taken.set(self.samples_taken.get() + 1);
            if count >= MAX_SAMPLES {
                self.tell_samples();
            }
        }
        self.go_on_after_sample();
    }

    fn frames_for_sample(&self) -> Vec<Place> {
        let mut frames = Vec::new();
        self.for_each_stack_frame_top_to_bottom(|frame| {
            let name = frame
                .function
                .map(|function| Utf16View::of_string(&function.name_for_call_stack()).to_utf8())
                .unwrap_or_default();
            let range = frame.source_range();
            let (url, line, column) = range.as_ref().map_or_else(
                || ("native".to_string(), 0, 0),
                |range| {
                    let url = Utf16View::of_string(range.filename()).to_utf8();
                    // NB: What follows a ? or a # is of the visit, not of the script.
                    let url = url.split(['?', '#']).next().unwrap_or_default().to_string();
                    // NB: The first instructions of a function are of no place in its source: it begins at the next.
                    let start = match (range.start.line, frame.executable) {
                        (0, Some(executable)) => executable
                            .source_positions()
                            .find(|entry| entry.line != 0)
                            .map_or((0, 0), |entry| (entry.line, entry.column)),
                        (line, _) => (line, range.start.column),
                    };
                    (told(&url), start.0, start.1)
                },
            );
            frames.push(Place {
                function: told(&name),
                url,
                line,
                column,
            });
            if frames.len() == MAX_FRAMES {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        frames
    }

    /// Writes a line for each of the functions that ran in the most of the samples taken since the last report, and
    /// forgets the samples. Only the VM's thread may call this.
    pub fn tell_samples(&self) {
        let samples = core::mem::take(&mut *self.samples.borrow_mut());
        for line in samples.report() {
            ak::warnln!("LBSLOW PID={} {line}", std::process::id());
        }
    }

    /// How many samples were ever taken. Only the VM's thread may call this.
    pub fn samples_taken(&self) -> u64 {
        self.samples_taken.get()
    }

    /// Ends the sampling of a task: what no script answered is not asked any more, and what was not told is.
    pub fn end_sampling(&self) {
        if self.sample_request.is_pending.load(Ordering::SeqCst) {
            self.go_on_after_sample();
        }
        self.tell_samples();
    }
}
