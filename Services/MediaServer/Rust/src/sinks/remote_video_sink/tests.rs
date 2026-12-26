/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::tests::*;

fn spin_until_with_default_timeout(event_loop: &ManuallyPumpedEventLoop, condition: impl FnMut() -> bool) -> bool {
    event_loop.pump_until(condition, Duration::from_seconds(2))
}

fn create_pooled_frame(timestamp: Duration) -> Arc<VideoFrame> {
    create_test_frame(timestamp, Duration::from_milliseconds(33))
}

// Records what a sink lends.
#[derive(Default)]
struct LentFrameRecorder {
    lent_frames: Mutex<Vec<LentFrame>>,
    last_status: Mutex<Option<PipelineStatus>>,
    transmitted_ticking: Mutex<Vec<bool>>,
    invalidating_seek_count: Mutex<usize>,
}

impl LentFrameRecorder {
    fn count(&self) -> usize {
        self.lent_frames.lock().unwrap().len()
    }

    fn last_status(&self) -> Option<PipelineStatus> {
        *self.last_status.lock().unwrap()
    }

    fn lend_id_at(&self, index: usize) -> u64 {
        self.lent_frames.lock().unwrap()[index].lend_id
    }

    fn seek_id_at(&self, index: usize) -> u32 {
        self.lent_frames.lock().unwrap()[index].seek_id
    }

    fn timestamp_at(&self, index: usize) -> Duration {
        self.lent_frames.lock().unwrap()[index].metadata.timestamp
    }
}

fn make_recording_delegates(recorder: &Arc<LentFrameRecorder>) -> Delegates {
    Delegates {
        send_frame: {
            let recorder = recorder.clone();
            Box::new(move |lent_frame| recorder.lent_frames.lock().unwrap().push(lent_frame))
        },
        send_status: {
            let recorder = recorder.clone();
            Box::new(move |status, _, _| *recorder.last_status.lock().unwrap() = Some(status))
        },
        notify_clock_resumed: Box::new(|| {}),
        transmit_seek: {
            let recorder = recorder.clone();
            Box::new(move |invalidate_held_data| {
                if invalidate_held_data == InvalidateHeldData::Yes {
                    *recorder.invalidating_seek_count.lock().unwrap() += 1;
                }
            })
        },
        transmit_time_reader: Box::new(|_| {}),
        transmit_ticking: {
            let recorder = recorder.clone();
            Box::new(move |ticking| recorder.transmitted_ticking.lock().unwrap().push(ticking))
        },
    }
}

fn make_recorded_sink(
    event_loop: &Arc<ManuallyPumpedEventLoop>,
    recorder: &Arc<LentFrameRecorder>,
) -> Arc<RemoteVideoSink> {
    let sink = RemoteVideoSink::create(event_loop.handle(), make_recording_delegates(recorder));
    // The consumer these sinks stand in for ticks.
    sink.set_ticking(true);
    sink
}

fn as_input(producer: &Arc<ScriptedVideoProducer>) -> Arc<dyn VideoProducer> {
    producer.clone()
}

// The sink's input has moved past the frames on their way to the consumer when the consumer asks for a seek. If those
// frames hold the target, they are lent again under the seek's stamp instead of seeking the input back.
#[test]
fn sink_lends_frames_on_their_way_again_for_a_seek_into_them() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    for i in 0..4 {
        producer.append_frame(create_pooled_frame(Duration::from_milliseconds(i * 33)));
    }
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() == 4));

    // The consumer had received only the first frame.
    let newest_received_lend_id = recorder.lend_id_at(0);
    sink.seek_upstream(
        Duration::from_milliseconds(70),
        InvalidateHeldData::No,
        newest_received_lend_id,
    );
    assert_eq!(producer.seek_count(), 0);

    assert!(
        spin_until_with_default_timeout(&event_loop, || recorder.count() == 6),
        "The frames on their way were not lent again"
    );
    assert_eq!(recorder.seek_id_at(4), 1);
    assert_eq!(recorder.timestamp_at(4), Duration::from_milliseconds(66));
    assert_eq!(recorder.timestamp_at(5), Duration::from_milliseconds(99));
    assert!(recorder.lend_id_at(5) > recorder.lend_id_at(3));
}

// A seek outside the frames on their way to the consumer goes to the input, whether those frames end before the target
// or the consumer had received them all.
#[test]
fn sink_seeks_its_input_for_seeks_outside_the_frames_on_their_way() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    for i in 0..4 {
        producer.append_frame(create_pooled_frame(Duration::from_milliseconds(i * 33)));
    }
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() == 4));

    sink.seek_upstream(
        Duration::from_seconds(5),
        InvalidateHeldData::No,
        recorder.lend_id_at(0),
    );
    assert_eq!(producer.seek_count(), 1);

    sink.seek_upstream(
        Duration::from_milliseconds(70),
        InvalidateHeldData::No,
        recorder.lend_id_at(3),
    );
    assert_eq!(producer.seek_count(), 2);

    sink.seek_upstream(
        Duration::from_milliseconds(70),
        InvalidateHeldData::Yes,
        recorder.lend_id_at(0),
    );
    assert_eq!(producer.seek_count(), 3);
}

// A film whose frames the consumer cannot draw starts again at its time, with none of the frames decoded that way, if its
// input knows another way.
#[test]
fn sink_starts_over_once_its_input_gives_up_a_decoder_whose_frames_cannot_be_drawn() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);
    let producer = ScriptedVideoProducer::create();
    producer.append_frame(create_pooled_frame(Duration::zero()));
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() == 1));

    producer.set_decoders_left(1);
    sink.report_undrawable_frame(recorder.lend_id_at(0) + 1);
    assert_eq!(*recorder.invalidating_seek_count.lock().unwrap(), 0);
    sink.report_undrawable_frame(recorder.lend_id_at(0));
    assert_eq!(*recorder.invalidating_seek_count.lock().unwrap(), 1);
    sink.report_undrawable_frame(recorder.lend_id_at(0));
    assert_eq!(*recorder.invalidating_seek_count.lock().unwrap(), 1);
}

// A seek the consumer holds nothing for goes to the input right away, and the consumer's request for it, which
// follows, is already answered; a request for anywhere else is a new seek.
#[test]
fn sink_seeks_its_input_directly_when_the_consumer_holds_nothing_for_the_seek() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let sink = make_recorded_sink(&event_loop, &Arc::new(LentFrameRecorder::default()));
    let producer = ScriptedVideoProducer::create();
    sink.connect_input(&as_input(&producer)).unwrap();

    sink.seek(Duration::from_seconds(1), InvalidateHeldData::No);
    assert_eq!(producer.seek_count(), 1);
    sink.seek_upstream(Duration::from_seconds(1), InvalidateHeldData::No, 0);
    assert_eq!(producer.seek_count(), 1);

    sink.seek_upstream(Duration::from_seconds(2), InvalidateHeldData::No, 0);
    assert_eq!(producer.seek_count(), 2);
}

// A consumer that doesn't tick may leave its suspended input be for a seek, so the seek waits for its request. The sink
// passes the ticking on to the consumer.
#[test]
fn sink_leaves_seeks_to_a_consumer_that_does_not_tick() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);
    sink.set_ticking(false);
    assert_eq!(*recorder.transmitted_ticking.lock().unwrap(), [true, false]);
    let producer = ScriptedVideoProducer::create();
    sink.connect_input(&as_input(&producer)).unwrap();

    sink.seek(Duration::from_seconds(1), InvalidateHeldData::No);
    assert_eq!(producer.seek_count(), 0);
    sink.seek_upstream(Duration::from_seconds(1), InvalidateHeldData::No, 0);
    assert_eq!(producer.seek_count(), 1);
}

// The consumer may seek on its own while a direct seek awaits its request, as when it starts ticking again. Its
// request supersedes the direct seek, so the input follows the consumer, pumping resumes under the request's stamp,
// and the request for the direct seek, which arrives after, is a seek of its own again.
#[test]
fn a_request_for_another_seek_supersedes_the_direct_seek() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();

    sink.seek(Duration::from_seconds(1), InvalidateHeldData::No);
    assert_eq!(producer.seek_count(), 1);

    producer.append_frame(create_pooled_frame(Duration::from_seconds(2)));
    sink.seek_upstream(Duration::from_seconds(2), InvalidateHeldData::No, 0);
    assert_eq!(producer.seek_count(), 2);
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() == 1));
    assert_eq!(recorder.seek_id_at(0), 1);

    sink.seek_upstream(
        Duration::from_seconds(1),
        InvalidateHeldData::No,
        recorder.lend_id_at(0),
    );
    assert_eq!(producer.seek_count(), 3);
}

// The frames lent across the edge may satisfy a seek on the consumer's side, so such a seek waits for the consumer's
// decision.
#[test]
fn sink_leaves_seeks_within_the_lent_frames_to_the_consumer() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    producer.append_frame(create_pooled_frame(Duration::zero()));
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(33)));
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() == 2));

    sink.seek(Duration::from_milliseconds(20), InvalidateHeldData::No);
    assert_eq!(producer.seek_count(), 0);
    sink.seek_upstream(
        Duration::from_milliseconds(20),
        InvalidateHeldData::No,
        recorder.lend_id_at(1),
    );
    assert_eq!(producer.seek_count(), 1);

    sink.seek(Duration::from_milliseconds(500), InvalidateHeldData::No);
    assert_eq!(producer.seek_count(), 2);
}

// Between the direct seek and the consumer's request for it, a frame of the new position would be stamped with the
// seek before it, so pumping waits for the request.
#[test]
fn pump_holds_off_after_a_direct_seek_until_the_consumer_requests_it() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.seek(Duration::from_seconds(1), InvalidateHeldData::No);
    assert_eq!(producer.seek_count(), 1);
    sink.start_input();
    producer.append_frame(create_pooled_frame(Duration::zero()));
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(33)));
    producer.wake();

    let hold_off_time_limit = TimeLimit::start_with_limit(Duration::from_milliseconds(100));
    while !hold_off_time_limit.has_passed() {
        assert_eq!(recorder.count(), 0);
        event_loop.pump();
    }

    sink.seek_upstream(Duration::from_seconds(1), InvalidateHeldData::No, 0);
    assert_eq!(producer.seek_count(), 1);
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() > 0));
    assert_eq!(recorder.seek_id_at(0), 1);
}

// The pump stops taking frames from its input once the limit of frames lent at once is reached, until one comes back.
#[test]
fn pump_waits_for_a_release_once_it_has_lent_its_limit() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    let frame = create_pooled_frame(Duration::zero());
    for _ in 0..RemoteVideoSink::MAX_LENT_FRAME_COUNT + 1 {
        producer.append_frame(frame.clone());
    }
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();

    assert!(spin_until_with_default_timeout(&event_loop, || {
        recorder.count() == RemoteVideoSink::MAX_LENT_FRAME_COUNT
    }));
    let hold_off_time_limit = TimeLimit::start_with_limit(Duration::from_milliseconds(100));
    while !hold_off_time_limit.has_passed() {
        assert_eq!(recorder.count(), RemoteVideoSink::MAX_LENT_FRAME_COUNT);
        event_loop.pump();
    }

    sink.release_frames(&[recorder.lend_id_at(0)]);
    assert!(spin_until_with_default_timeout(&event_loop, || {
        recorder.count() == RemoteVideoSink::MAX_LENT_FRAME_COUNT + 1
    }));
}

// Videos share the memory of what they lend. Past its limit each goes on with a few frames at a time, and none stops.
#[test]
fn pumps_past_the_shared_budget_lend_a_few_frames_at_a_time() {
    const ALWAYS: usize = RemoteVideoSink::ALWAYS_LENT_FRAME_COUNT;
    static BUDGET: LendingBudget = LendingBudget::new(1);
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorders = [(); 3].map(|()| Arc::new(LentFrameRecorder::default()));
    let sinks = recorders.each_ref().map(|recorder| {
        RemoteVideoSink::create_within(event_loop.handle(), make_recording_delegates(recorder), &BUDGET)
    });
    let producers = [(); 3].map(|()| ScriptedVideoProducer::create());
    let frame = create_pooled_frame(Duration::zero());
    for (sink, producer) in sinks.iter().zip(&producers) {
        for _ in 0..RemoteVideoSink::MAX_LENT_FRAME_COUNT {
            producer.append_frame(frame.clone());
        }
        sink.connect_input(&as_input(producer)).unwrap();
        sink.start_input();
    }

    let each_has_lent = |count: usize| recorders.iter().all(|recorder| recorder.count() == count);
    assert!(spin_until_with_default_timeout(&event_loop, || each_has_lent(ALWAYS)));
    let hold_off_time_limit = TimeLimit::start_with_limit(Duration::from_milliseconds(100));
    while !hold_off_time_limit.has_passed() {
        assert!(each_has_lent(ALWAYS));
        event_loop.pump();
    }

    for (sink, recorder) in sinks.iter().zip(&recorders) {
        sink.release_frames(&[recorder.lend_id_at(0)]);
    }
    assert!(spin_until_with_default_timeout(&event_loop, || each_has_lent(
        ALWAYS + 1
    )));

    let lent_bytes = 3 * ALWAYS as u64 * byte_count_of_frame(&frame);
    assert_eq!(BUDGET.lent_bytes.load(Ordering::Relaxed), lent_bytes);
    drop(sinks);
    assert!(spin_until_with_default_timeout(&event_loop, || {
        BUDGET.lent_bytes.load(Ordering::Relaxed) == 0
    }));
}

// A stopped pump lends nothing more, but the frames it lent stay lent until the consumer releases them.
#[test]
fn stopped_pump_keeps_its_lent_frames_until_they_are_released() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    producer.append_frame(create_pooled_frame(Duration::zero()));
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(33)));
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    assert!(spin_until_with_default_timeout(&event_loop, || recorder.count() == 2));

    sink.stop();
    assert!(sink.has_lent_frames());

    sink.release_frames(&[recorder.lend_id_at(0)]);
    assert!(sink.has_lent_frames());
    sink.release_frames(&[recorder.lend_id_at(1)]);
    assert!(!sink.has_lent_frames());
}

// Whatever wakes the pump, and however often, it runs once, on the event loop, and lends all there is.
#[test]
fn wakes_before_a_run_share_it() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    for i in 0..3 {
        producer.append_frame(create_pooled_frame(Duration::from_milliseconds(i * 33)));
    }
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    producer.wake();
    assert_eq!(recorder.count(), 0);
    assert_eq!(event_loop.pump(), 1);
    assert_eq!(recorder.count(), 3);
    assert_eq!(event_loop.pump(), 0);

    // Frames come back on any thread.
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(99)));
    std::thread::scope(|scope| {
        scope.spawn(|| (0..3).for_each(|index| sink.release_frames(&[recorder.lend_id_at(index)])));
    });
    assert_eq!(event_loop.pump(), 1);
    assert_eq!(recorder.count(), 4);
}

// A consumer that suspends its input, as one that is not shown does, gets the frames before that, then the status, and
// no frames until its input has some again. None is lost or lent out of order.
#[test]
fn frames_stop_while_the_input_is_suspended_and_go_on_after_it() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(&event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    producer.append_frame(create_pooled_frame(Duration::zero()));
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    event_loop.pump();
    assert_eq!(recorder.count(), 1);

    producer.append_output(None, PipelineStatus::Suspended, 0);
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(33)));
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(66)));
    sink.suspend_input();
    assert_eq!(producer.suspend_count(), 1);
    event_loop.pump();
    sink.release_frames(&[recorder.lend_id_at(0)]);
    event_loop.pump();
    assert_eq!(recorder.count(), 1);
    assert_eq!(recorder.last_status(), Some(PipelineStatus::Suspended));

    producer.consume();
    sink.start_input();
    producer.wake();
    event_loop.pump();
    let timestamps = (0..recorder.count()).map(|index| recorder.timestamp_at(index).to_milliseconds());
    assert_eq!(timestamps.collect::<Vec<_>>(), [0, 33, 66]);
    assert_eq!(recorder.last_status(), Some(PipelineStatus::Pending));
}

type WhetherReleasedUnderTheLock = Arc<Mutex<Option<bool>>>;

// A frame that records, as its storage is released, whether the sink's lock was held.
fn create_frame_recording_its_release(
    sink: &RemoteVideoSink,
    timestamp: Duration,
) -> (Arc<VideoFrame>, WhetherReleasedUnderTheLock) {
    let released_under_the_lock = WhetherReleasedUnderTheLock::default();
    let on_release = {
        let pump = Arc::downgrade(&sink.pump);
        let released_under_the_lock = released_under_the_lock.clone();
        Box::new(move || {
            let lock_was_held = pump.upgrade().is_some_and(|pump| pump.mutex.try_lock().is_err());
            *released_under_the_lock.lock().unwrap() = Some(lock_was_held);
        })
    };
    let frame = create_test_frame_with_release_callback(timestamp, Duration::from_milliseconds(33), Some(on_release));
    (frame, released_under_the_lock)
}

// Leaves the sink with a frame to lend again that nothing else refers to, before the run that would lend it.
fn hold_the_last_reference_to_a_frame_to_lend_again(
    event_loop: &Arc<ManuallyPumpedEventLoop>,
) -> (Arc<RemoteVideoSink>, WhetherReleasedUnderTheLock) {
    let recorder = Arc::new(LentFrameRecorder::default());
    let sink = make_recorded_sink(event_loop, &recorder);

    let producer = ScriptedVideoProducer::create();
    producer.append_frame(create_pooled_frame(Duration::zero()));
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(33)));
    let (frame, released_under_the_lock) = create_frame_recording_its_release(&sink, Duration::from_milliseconds(66));
    producer.append_frame(frame);
    producer.append_frame(create_pooled_frame(Duration::from_milliseconds(99)));
    sink.connect_input(&as_input(&producer)).unwrap();
    sink.start_input();
    event_loop.pump();
    assert_eq!(recorder.count(), 4);

    sink.seek_upstream(
        Duration::from_milliseconds(70),
        InvalidateHeldData::No,
        recorder.lend_id_at(0),
    );
    assert_eq!(producer.seek_count(), 0);
    sink.release_frames(&[recorder.lend_id_at(2)]);
    assert_eq!(*released_under_the_lock.lock().unwrap(), None);
    (sink, released_under_the_lock)
}

// Releasing a frame's storage may call back into the sink, so the sink lets go of its frames with its lock released.
#[test]
fn a_seek_drops_the_frames_to_lend_again_outside_the_lock() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let (sink, released_under_the_lock) = hold_the_last_reference_to_a_frame_to_lend_again(&event_loop);
    sink.seek_upstream(Duration::from_seconds(5), InvalidateHeldData::Yes, 0);
    assert_eq!(*released_under_the_lock.lock().unwrap(), Some(false));
}

#[test]
fn a_dropped_sink_drops_the_frames_to_lend_again_outside_the_lock() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let (sink, released_under_the_lock) = hold_the_last_reference_to_a_frame_to_lend_again(&event_loop);
    drop(sink);
    assert_eq!(*released_under_the_lock.lock().unwrap(), Some(false));
    // The run that the seek posted finds no sink.
    event_loop.pump();
}

#[cfg(cpp_media_libraries)]
mod with_cpp_media_libraries;
