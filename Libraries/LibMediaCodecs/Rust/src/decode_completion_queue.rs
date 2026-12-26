/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::ready_outputs::ReadyOutputs;
use libmedia_rust::decoder_error::{DecoderError, DecoderErrorCategory, DecoderErrorOr};
use libmedia_rust::video_decoder::{DecodeCompletedCallback, DecodeCompletion};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

// Whether the decodes in progress may be completed as a group, of which the caller hears once. Called with the queue's
// lock held.
pub type MayCompleteInGroups = Box<dyn Fn() -> bool + Send>;

// Runs on the completion thread, without the queue's lock held.
pub type Completer<Pending, Completed> = Box<dyn FnMut(&mut Pending) -> DecoderErrorOr<Completed> + Send>;

enum EntryContents<Pending> {
    Decode(Pending),
    Failure(DecoderError),
    EndOfStream,
}

struct Entry<Pending> {
    contents: EntryContents<Pending>,
    generation: u64,
}

struct State<Pending, Completed> {
    in_progress: VecDeque<Entry<Pending>>,
    completing_count: usize,
    completed: ReadyOutputs<Completed>,
    caller_is_waiting: bool,
    // More of the group whose first frames are completed is still to come.
    group_goes_on: bool,
    should_stop: bool,
    generation: u64,
    decode_completed_callback: Option<DecodeCompletedCallback>,
}

impl<Pending, Completed> State<Pending, Completed> {
    fn decodes_in_progress_while_locked(&self) -> usize {
        self.in_progress
            .iter()
            .filter(|entry| !matches!(entry.contents, EntryContents::Failure(_)))
            .count()
            .wrapping_add(self.completing_count)
    }
}

struct Shared<Pending, Completed> {
    mutex: Mutex<State<Pending, Completed>>,
    condition: Condvar,
}

// Carries the decodes that a device finishes asynchronously from the thread that submits them to a thread that waits
// for each to finish, and back out to the submitting thread in the order they were submitted.
pub struct DecodeCompletionQueue<Pending: Send + 'static, Completed: Send + 'static> {
    shared: Arc<Shared<Pending, Completed>>,
    thread: Option<JoinHandle<()>>,
}

impl<Pending: Send + 'static, Completed: Send + 'static> Default for DecodeCompletionQueue<Pending, Completed> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Pending: Send + 'static, Completed: Send + 'static> DecodeCompletionQueue<Pending, Completed> {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                mutex: Mutex::new(State {
                    in_progress: VecDeque::new(),
                    completing_count: 0,
                    completed: ReadyOutputs::new(),
                    caller_is_waiting: false,
                    group_goes_on: false,
                    should_stop: false,
                    generation: 0,
                    decode_completed_callback: None,
                }),
                condition: Condvar::new(),
            }),
            thread: None,
        }
    }

    pub fn start(&mut self, thread_name: &str, completer: Completer<Pending, Completed>) -> DecoderErrorOr<()> {
        self.start_with_groups(thread_name, completer, Box::new(|| false))
    }

    pub fn start_with_groups(
        &mut self,
        thread_name: &str,
        completer: Completer<Pending, Completed>,
        may_complete_in_groups: MayCompleteInGroups,
    ) -> DecoderErrorOr<()> {
        let shared = self.shared.clone();
        self.thread = Some(libmedia_rust::decoder_try_alloc!(
            std::thread::Builder::new()
                .name(thread_name.to_string())
                .spawn(move || shared.complete_until_stopped(completer, &may_complete_in_groups))
        ));
        Ok(())
    }

    // Waits for the decodes being completed, if any, and leaves the rest to be discarded.
    pub fn stop(&mut self) {
        {
            let mut state = self.shared.mutex.lock().unwrap();
            state.should_stop = true;
            self.shared.condition.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub fn set_decode_completed_callback(&self, callback: Option<DecodeCompletedCallback>) {
        let mut state = self.shared.mutex.lock().unwrap();
        state.decode_completed_callback = callback;
    }

    pub fn has_any_decode_in_progress(&self) -> bool {
        let state = self.shared.mutex.lock().unwrap();
        !state.in_progress.is_empty() || state.completing_count > 0 || !state.completed.is_empty()
    }

    // The decodes still being completed, and those completed but not yet taken.
    pub fn uncollected_count(&self) -> usize {
        let state = self.shared.mutex.lock().unwrap();
        let completed_count = state.completed.iter().filter(|completed| completed.is_ok()).count();
        state.decodes_in_progress_while_locked().wrapping_add(completed_count)
    }

    pub fn wait_until_decodes_in_progress_are_fewer_than(&self, count: usize) {
        let state = self.shared.mutex.lock().unwrap();
        drop(
            self.shared
                .condition
                .wait_while(state, |state| {
                    state.decodes_in_progress_while_locked() >= count && !state.should_stop
                })
                .unwrap(),
        );
    }

    // For a caller that wants nothing decoded beyond what is in progress. Returns once something is completed, and the
    // rest of its group with it, or at once if nothing is in progress.
    pub fn wait_for_a_group(&self) {
        let mut state = self.shared.mutex.lock().unwrap();
        while state.decodes_in_progress_while_locked() > 0
            && (state.completed.is_empty() || state.group_goes_on)
            && !state.should_stop
        {
            state.caller_is_waiting = true;
            state = self.shared.condition.wait(state).unwrap();
            state.caller_is_waiting = false;
        }
    }

    pub fn enqueue(&self, pending: Pending) {
        self.enqueue_entry(EntryContents::Decode(pending));
    }

    // Marks the end of the stream, after the decodes enqueued before it.
    pub fn enqueue_end_of_stream(&self) {
        self.enqueue_entry(EntryContents::EndOfStream);
    }

    // Waits for a decode still being completed only when told to, since only then would nothing else wake the caller.
    pub fn take_completed(&self, wait_for_completion: bool) -> DecoderErrorOr<Completed> {
        let mut state = self.shared.mutex.lock().unwrap();
        loop {
            if let Some(completed) = state.completed.pop_front() {
                return completed;
            }
            if state.completed.reached_end_of_stream() {
                return Err(DecoderError::with_description(
                    DecoderErrorCategory::EndOfStream,
                    "The decoder has been drained",
                ));
            }
            if !wait_for_completion {
                return Err(DecoderError::with_description(
                    DecoderErrorCategory::NeedsMoreInput,
                    "The decoder has no finished frame to hand out",
                ));
            }
            state.caller_is_waiting = true;
            state = self.shared.condition.wait(state).unwrap();
            state.caller_is_waiting = false;
        }
    }

    // Puts back a completed decode that could not be handed out yet, to be taken first next time.
    pub fn return_to_front(&self, completed: Completed) {
        let mut state = self.shared.mutex.lock().unwrap();
        state.completed.return_to_front(completed);
    }

    // The failure comes out after every decode enqueued so far, including those still being completed.
    pub fn record_failure(&self, error: DecoderError) {
        let mut state = self.shared.mutex.lock().unwrap();
        if state.in_progress.is_empty() && state.completing_count == 0 {
            state.completed.push_failure(error);
            return;
        }
        let generation = state.generation;
        state.in_progress.push_back(Entry {
            contents: EntryContents::Failure(error),
            generation,
        });
    }

    pub fn record_failure_if_corrupted(&self, error: DecoderError) -> DecoderErrorOr<()> {
        if error.category() != DecoderErrorCategory::Corrupted {
            return Err(error);
        }
        self.record_failure(error);
        Ok(())
    }

    // Forgets every decode, including those being completed. Everything discarded is released after the queue's lock,
    // which the completion thread waits on, and the decodes not yet completed are given back for the caller to release.
    pub fn discard_all(&self) -> Vec<Pending> {
        let mut discarded = Vec::new();
        let discarded_completed;
        {
            let mut state = self.shared.mutex.lock().unwrap();
            state.generation = state.generation.wrapping_add(1);
            while let Some(entry) = state.in_progress.pop_front() {
                if let EntryContents::Decode(pending) = entry.contents {
                    discarded.push(pending);
                }
            }
            discarded_completed = std::mem::take(&mut state.completed);
        }
        drop(discarded_completed);
        discarded
    }

    fn enqueue_entry(&self, contents: EntryContents<Pending>) {
        let mut state = self.shared.mutex.lock().unwrap();
        let generation = state.generation;
        state.in_progress.push_back(Entry { contents, generation });
        self.shared.condition.notify_all();
    }
}

impl<Pending: Send + 'static, Completed: Send + 'static> Drop for DecodeCompletionQueue<Pending, Completed> {
    fn drop(&mut self) {
        assert!(self.thread.is_none());
    }
}

impl<Pending, Completed> Shared<Pending, Completed> {
    // The device works through the decodes in their order, so once the last one of a group is waited for, nothing is
    // left to wait for in the others: this thread wakes once for all of them.
    fn complete_group(
        completer: &mut Completer<Pending, Completed>,
        group: &mut [Pending],
    ) -> Vec<DecoderErrorOr<Completed>> {
        let Some((last, others)) = group.split_last_mut() else {
            return Vec::new();
        };
        let completed_last = completer(last);
        let mut completed: Vec<_> = others.iter_mut().map(completer).collect();
        completed.push(completed_last);
        completed
    }

    fn complete_until_stopped(
        &self,
        mut completer: Completer<Pending, Completed>,
        may_complete_in_groups: &dyn Fn() -> bool,
    ) {
        loop {
            let state = self.mutex.lock().unwrap();
            let mut state = self
                .condition
                .wait_while(state, |state| state.in_progress.is_empty() && !state.should_stop)
                .unwrap();
            if state.should_stop {
                return;
            }

            // The entries in progress are all of the newest generation, as discarding takes them out.
            let Entry { contents, generation } = state.in_progress.pop_front().unwrap();
            let mut group_to_release_after_unlocking = Vec::new();
            let completed_group = match contents {
                EntryContents::Decode(pending) => {
                    let group = &mut group_to_release_after_unlocking;
                    group.push(pending);
                    if may_complete_in_groups() {
                        while let Some(Entry {
                            contents: EntryContents::Decode(_),
                            ..
                        }) = state.in_progress.front()
                        {
                            if let Some(Entry {
                                contents: EntryContents::Decode(pending),
                                ..
                            }) = state.in_progress.pop_front()
                            {
                                group.push(pending);
                            }
                        }
                    }
                    state.completing_count = group.len();
                    drop(state);
                    let completed_group = Self::complete_group(&mut completer, group);
                    state = self.mutex.lock().unwrap();
                    state.completing_count = 0;
                    Some(completed_group)
                }
                EntryContents::Failure(error) => Some(vec![Err(error)]),
                EntryContents::EndOfStream => None,
            };

            let mut unwanted_output = None;
            let mut completion = DecodeCompletion::ProducedNothing;
            if generation == state.generation {
                match completed_group {
                    None => state.completed.mark_end_of_stream(),
                    Some(completed_group) => {
                        for completed in completed_group {
                            match completed {
                                Ok(completed) => state.completed.push(completed),
                                Err(error) => state.completed.push_failure(error),
                            }
                        }
                    }
                }
                completion = DecodeCompletion::ProducedOutput;
            } else {
                unwanted_output = completed_group;
            }

            // A caller that has enough hears of this once the rest of its group is completed. A flush in between takes this
            // back too.
            let group_goes_on = !state.in_progress.is_empty() && may_complete_in_groups();
            state.group_goes_on = group_goes_on;
            if !group_goes_on {
                let caller_needs_waking =
                    completion == DecodeCompletion::ProducedOutput || state.in_progress.is_empty();
                if caller_needs_waking
                    && !state.caller_is_waiting
                    && let Some(decode_completed_callback) = &state.decode_completed_callback
                {
                    decode_completed_callback(completion);
                }
            }
            self.condition.notify_all();
            drop(state);
            drop(unwanted_output);
        }
    }
}

#[cfg(test)]
mod tests;
