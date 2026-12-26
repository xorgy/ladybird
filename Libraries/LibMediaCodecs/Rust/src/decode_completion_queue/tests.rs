/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use std::sync::mpsc;

fn category_of<T>(result: DecoderErrorOr<T>) -> DecoderErrorCategory {
    result.err().unwrap().category()
}

#[test]
fn decodes_come_out_completed_in_the_order_they_were_submitted_in() {
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue.start("Completion", Box::new(|pending| Ok(*pending * 2))).unwrap();
    assert_eq!(
        category_of(queue.take_completed(false)),
        DecoderErrorCategory::NeedsMoreInput
    );

    for pending in 1..=3 {
        queue.enqueue(pending);
    }
    queue.enqueue_end_of_stream();
    for pending in 1..=3 {
        assert_eq!(queue.take_completed(true).unwrap(), pending * 2);
    }
    assert_eq!(
        category_of(queue.take_completed(true)),
        DecoderErrorCategory::EndOfStream
    );
    assert!(!queue.has_any_decode_in_progress());
    queue.stop();
}

#[test]
fn a_failure_is_reported_once_in_its_place_among_the_decodes() {
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start(
            "Completion",
            Box::new(|pending| {
                if *pending == 2 {
                    return Err(DecoderError::with_description(DecoderErrorCategory::Corrupted, "Bad"));
                }
                Ok(*pending)
            }),
        )
        .unwrap();
    for pending in 1..=3 {
        queue.enqueue(pending);
    }
    queue.wait_until_decodes_in_progress_are_fewer_than(1);
    assert_eq!(queue.take_completed(true).unwrap(), 1);
    assert_eq!(category_of(queue.take_completed(true)), DecoderErrorCategory::Corrupted);
    assert_eq!(queue.take_completed(true).unwrap(), 3);
    assert_eq!(
        category_of(queue.take_completed(false)),
        DecoderErrorCategory::NeedsMoreInput
    );
    queue.stop();
}

#[test]
fn a_recorded_failure_comes_out_after_the_decodes_enqueued_before_it() {
    let (started_sender, started) = mpsc::channel();
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start(
            "Completion",
            Box::new(move |pending| {
                started_sender.send(*pending).unwrap();
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
        )
        .unwrap();

    queue.enqueue(1);
    assert_eq!(started.recv().unwrap(), 1);
    queue.record_failure(DecoderError::with_description(DecoderErrorCategory::Corrupted, "First"));
    queue.enqueue(2);
    queue.enqueue(3);
    queue.record_failure(DecoderError::with_description(DecoderErrorCategory::Invalid, "Second"));
    for _ in 1..=3 {
        finish.send(()).unwrap();
    }

    assert_eq!(queue.take_completed(true).unwrap(), 1);
    assert_eq!(category_of(queue.take_completed(true)), DecoderErrorCategory::Corrupted);
    assert_eq!(queue.take_completed(true).unwrap(), 2);
    assert_eq!(queue.take_completed(true).unwrap(), 3);
    assert_eq!(category_of(queue.take_completed(true)), DecoderErrorCategory::Invalid);
    assert_eq!(
        category_of(queue.take_completed(false)),
        DecoderErrorCategory::NeedsMoreInput
    );
    queue.stop();
}

#[test]
fn recorded_failures_are_not_counted_as_decodes() {
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start(
            "Completion",
            Box::new(move |pending| {
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
        )
        .unwrap();

    queue.enqueue(1);
    queue.record_failure(DecoderError::with_description(
        DecoderErrorCategory::Corrupted,
        "Failure",
    ));
    assert_eq!(queue.uncollected_count(), 1);
    queue.wait_until_decodes_in_progress_are_fewer_than(2);
    finish.send(()).unwrap();
    queue.wait_until_decodes_in_progress_are_fewer_than(1);
    assert_eq!(queue.uncollected_count(), 1);

    assert_eq!(queue.take_completed(true).unwrap(), 1);
    assert_eq!(category_of(queue.take_completed(true)), DecoderErrorCategory::Corrupted);
    assert!(!queue.has_any_decode_in_progress());
    queue.stop();
}

#[test]
fn discarding_forgets_the_decode_being_completed() {
    let (started_sender, started) = mpsc::channel();
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let (completion_sender, completions) = mpsc::channel();

    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    let completion_sender = Mutex::new(completion_sender);
    queue.set_decode_completed_callback(Some(Box::new(move |completion| {
        let _ = completion_sender.lock().unwrap().send(completion);
    })));
    queue
        .start(
            "Completion",
            Box::new(move |pending| {
                started_sender.send(*pending).unwrap();
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
        )
        .unwrap();

    queue.enqueue(1);
    queue.enqueue(2);
    assert_eq!(started.recv().unwrap(), 1);
    assert_eq!(queue.uncollected_count(), 2);
    assert_eq!(queue.discard_all(), [2]);
    finish.send(()).unwrap();
    assert_eq!(completions.recv().unwrap(), DecodeCompletion::ProducedNothing);
    assert_eq!(
        category_of(queue.take_completed(false)),
        DecoderErrorCategory::NeedsMoreInput
    );
    assert!(!queue.has_any_decode_in_progress());

    queue.enqueue(3);
    assert_eq!(started.recv().unwrap(), 3);
    finish.send(()).unwrap();
    assert_eq!(completions.recv().unwrap(), DecodeCompletion::ProducedOutput);
    assert_eq!(queue.take_completed(false).unwrap(), 3);
    queue.stop();
}

// A caller that has enough to show hears once of all the decodes that are in progress together, the last of which is
// waited for first. The order they come out in stays.
#[test]
fn a_group_is_announced_once_and_waited_for_by_its_last_decode() {
    let (started_sender, started) = mpsc::channel();
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let (announcement_sender, announcements) = mpsc::channel();
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start_with_groups(
            "Completion",
            Box::new(move |pending| {
                started_sender.send(*pending).unwrap();
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
            Box::new(|| true),
        )
        .unwrap();
    queue.set_decode_completed_callback(Some(Box::new(move |completion| {
        announcement_sender.send(completion).unwrap();
    })));

    queue.enqueue(1);
    assert_eq!(started.recv().unwrap(), 1);
    for pending in 2..=5 {
        queue.enqueue(pending);
    }
    for _ in 1..=5 {
        finish.send(()).unwrap();
    }
    assert_eq!(started.iter().take(4).collect::<Vec<_>>(), [5, 2, 3, 4]);
    assert_eq!(announcements.recv().unwrap(), DecodeCompletion::ProducedOutput);
    for pending in 1..=5 {
        assert_eq!(queue.take_completed(false).unwrap(), pending);
    }
    assert!(!queue.has_any_decode_in_progress());
    queue.stop();
    assert!(announcements.try_recv().is_err());
}

// Whoever runs short while a group is decoded gets what there is.
#[test]
fn a_caller_that_runs_short_hears_of_each_decode() {
    let is_well_supplied = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (started_sender, started) = mpsc::channel();
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let (announcement_sender, announcements) = mpsc::channel();
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start_with_groups(
            "Completion",
            Box::new(move |pending| {
                started_sender.send(*pending).unwrap();
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
            {
                let is_well_supplied = is_well_supplied.clone();
                Box::new(move || is_well_supplied.load(std::sync::atomic::Ordering::SeqCst))
            },
        )
        .unwrap();
    queue.set_decode_completed_callback(Some(Box::new(move |completion| {
        announcement_sender.send(completion).unwrap();
    })));

    queue.enqueue(1);
    assert_eq!(started.recv().unwrap(), 1);
    queue.enqueue(2);
    queue.enqueue(3);
    is_well_supplied.store(false, std::sync::atomic::Ordering::SeqCst);
    for pending in 1..=3 {
        finish.send(()).unwrap();
        assert_eq!(announcements.recv().unwrap(), DecodeCompletion::ProducedOutput);
        assert_eq!(queue.take_completed(false).unwrap(), pending);
    }
    queue.stop();
}

// A caller that wants nothing decoded beyond what is in progress sleeps until the whole group is there.
#[test]
fn a_caller_waits_once_for_a_group() {
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start_with_groups(
            "Completion",
            Box::new(move |pending| {
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
            Box::new(|| true),
        )
        .unwrap();
    queue.set_decode_completed_callback(Some(Box::new(|_| {})));
    queue.wait_for_a_group();
    (1..=8).for_each(|pending| queue.enqueue(pending));
    let finisher = std::thread::spawn(move || {
        for _ in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(2));
            finish.send(()).unwrap();
        }
    });
    queue.wait_for_a_group();
    for pending in 1..=8 {
        assert_eq!(queue.take_completed(false).unwrap(), pending);
    }
    finisher.join().unwrap();
    queue.stop();
}

#[test]
fn a_discarded_group_is_neither_announced_nor_handed_out() {
    let (started_sender, started) = mpsc::channel();
    let (finish, finish_receiver) = mpsc::channel::<()>();
    let (announcement_sender, announcements) = mpsc::channel();
    let mut queue = DecodeCompletionQueue::<u32, u32>::new();
    queue
        .start_with_groups(
            "Completion",
            Box::new(move |pending| {
                started_sender.send(*pending).unwrap();
                finish_receiver.recv().unwrap();
                Ok(*pending)
            }),
            Box::new(|| true),
        )
        .unwrap();
    queue.set_decode_completed_callback(Some(Box::new(move |completion| {
        announcement_sender.send(completion).unwrap();
    })));

    queue.enqueue(1);
    assert_eq!(started.recv().unwrap(), 1);
    queue.enqueue(2);
    queue.enqueue(3);
    finish.send(()).unwrap();
    assert_eq!(started.recv().unwrap(), 3);
    assert!(queue.discard_all().is_empty());
    queue.enqueue(4);
    for _ in 0..2 {
        finish.send(()).unwrap();
    }
    assert_eq!(started.iter().take(2).collect::<Vec<_>>(), [2, 4]);
    assert!(announcements.try_recv().is_err());
    finish.send(()).unwrap();
    assert_eq!(announcements.recv().unwrap(), DecodeCompletion::ProducedOutput);
    assert_eq!(queue.take_completed(false).unwrap(), 4);
    assert_eq!(
        category_of(queue.take_completed(false)),
        DecoderErrorCategory::NeedsMoreInput
    );
    queue.stop();
}
