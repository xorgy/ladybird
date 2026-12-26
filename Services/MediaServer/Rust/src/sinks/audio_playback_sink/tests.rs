/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::sinks::audio_output_factory::test_support::*;
use crate::tests::*;

#[test]
fn audio_playback_sink_reseeks_its_input_from_the_written_output_without_moving_the_clock() {
    let event_loop = ManuallyPumpedEventLoop::create();

    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        AudioOutputFactory::create_null(),
    )
    .unwrap();
    let producer = RecordingAudioProducer::create();
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    sink.start();
    assert!(
        event_loop.pump_until(|| !producer.seeks().is_empty(), TEST_TIME_LIMIT),
        "The sink never seeked its input"
    );

    sink.resume();
    let time_reader = sink.time_reader();
    assert!(event_loop.pump_until(
        || time_reader.current_time() > Duration::from_milliseconds(300),
        TEST_TIME_LIMIT
    ));

    let time_before_reseeking = time_reader.current_time();
    sink.reseek_input();
    let time_after_reseeking = time_reader.current_time();

    // The input continues the written output, at the media time that the written blocks reached by that frame.
    let seeks = producer.seeks();
    let reseek = seeks.last().unwrap();
    assert!(reseek.output_frame.is_some());
    assert!(reseek.output_frame.unwrap() > 0);
    let sample_rate = producer.output_sample_rate();
    let expected_timestamp = Duration::from_time_units(reseek.output_frame.unwrap() * 2, 1, sample_rate);
    assert!(reseek.timestamp > expected_timestamp - Duration::from_milliseconds(1));
    assert!(reseek.timestamp < expected_timestamp + Duration::from_milliseconds(1));

    assert!(time_after_reseeking >= time_before_reseeking);
    assert!(time_after_reseeking - time_before_reseeking < Duration::from_milliseconds(50));
    assert!(event_loop.pump_until(
        || time_reader.current_time() > time_after_reseeking + Duration::from_milliseconds(200),
        TEST_TIME_LIMIT
    ));
}

// Video sinks stop watching a stopped clock until they are told it resumed, so a seek while playing must hold the clock
// rather than stop it. Pausing must then stop it, even before the stream has finished stopping for the seek.
#[test]
fn audio_playback_sink_holds_its_clock_through_a_seek_while_playing() {
    let event_loop = ManuallyPumpedEventLoop::create();

    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        AudioOutputFactory::create_null(),
    )
    .unwrap();
    let producer = RecordingAudioProducer::create();
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    sink.start();
    assert!(event_loop.pump_until(|| !producer.seeks().is_empty(), TEST_TIME_LIMIT));

    sink.resume();
    let time_reader = sink.time_reader();
    assert!(event_loop.pump_until(
        || time_reader.current_time() > Duration::from_milliseconds(100),
        TEST_TIME_LIMIT
    ));

    sink.seek(Duration::from_seconds(2));
    assert!(time_reader.time_state(MonotonicTime::now()).is_advancing);
    assert!(event_loop.pump_until(
        || time_reader.current_time() > Duration::from_milliseconds(2100),
        TEST_TIME_LIMIT
    ));

    sink.seek(Duration::from_seconds(1));
    sink.pause();
    assert!(!time_reader.time_state(MonotonicTime::now()).is_advancing);
    event_loop.pump();
    assert!(event_loop.pump_until(
        || !time_reader.time_state(MonotonicTime::now()).is_advancing,
        TEST_TIME_LIMIT
    ));
}

#[test]
fn audio_playback_sink_reports_readiness_at_zero_rate() {
    let event_loop = ManuallyPumpedEventLoop::create();

    let last_status: Arc<Mutex<Option<PipelineStatus>>> = Arc::new(Mutex::new(None));
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new({
            let last_status = last_status.clone();
            move |status, _| *last_status.lock().unwrap() = Some(status)
        })),
        AudioOutputFactory::create_null(),
    )
    .unwrap();
    let input: Arc<dyn AudioProducer> = RecordingAudioProducer::create();
    sink.connect_input(&input).unwrap();
    sink.set_playback_rate(0.0);
    sink.start();
    sink.resume();

    // Readiness must resolve while playback is stopped, without waiting for a producer's idle timeout.
    assert!(
        event_loop.pump_until(
            || *last_status.lock().unwrap() == Some(PipelineStatus::HaveData),
            TEST_TIME_LIMIT
        ),
        "The sink did not report ready data at a playback rate of zero"
    );
    let time_reader = sink.time_reader();
    assert_eq!(time_reader.current_time(), Duration::zero());
    assert!(!time_reader.time_state(MonotonicTime::now()).is_advancing);

    // Seeking must also resolve while the clock remains stopped at the new position.
    *last_status.lock().unwrap() = None;
    let seek_target = Duration::from_seconds(2);
    sink.seek(seek_target);
    assert!(
        event_loop.pump_until(
            || *last_status.lock().unwrap() == Some(PipelineStatus::HaveData),
            TEST_TIME_LIMIT
        ),
        "The sink did not report ready data after seeking at a playback rate of zero"
    );
    assert_eq!(time_reader.current_time(), seek_target);
    assert!(!time_reader.time_state(MonotonicTime::now()).is_advancing);

    sink.set_playback_rate(1.0);
    assert!(event_loop.pump_until(
        || time_reader.current_time() > seek_target + Duration::from_milliseconds(100),
        TEST_TIME_LIMIT
    ));
}

// A sink whose playback rate is zero does not pull from its input, but nothing else reports its input's status, so it
// must still report that status as it changes.
#[test]
fn audio_playback_sink_reports_its_inputs_status_while_its_playback_rate_is_zero() {
    let event_loop = ManuallyPumpedEventLoop::create();

    let last_dispatched_status: Arc<Mutex<Option<PipelineStatus>>> = Arc::new(Mutex::new(None));
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new({
            let last_dispatched_status = last_dispatched_status.clone();
            move |status, _| *last_dispatched_status.lock().unwrap() = Some(status)
        })),
        AudioOutputFactory::create_null(),
    )
    .unwrap();
    let producer = StatusAudioProducer::create(PipelineStatus::Blocked);
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    sink.start();
    assert!(event_loop.pump_until(
        || *last_dispatched_status.lock().unwrap() == Some(PipelineStatus::Blocked),
        TEST_TIME_LIMIT
    ));

    sink.set_playback_rate(0.0);
    producer.set_status(PipelineStatus::Pending);
    assert!(event_loop.pump_until(
        || *last_dispatched_status.lock().unwrap() == Some(PipelineStatus::Pending),
        TEST_TIME_LIMIT
    ));
}

// A sink that plays the producer's blocks and drives the clock, whose output is played by hand once it has data.
struct PlaybackSinkFixture {
    outputs: Arc<FakeOutputs>,
    log: Arc<StatusLog>,
    sink: Arc<AudioPlaybackSink>,
}

impl PlaybackSinkFixture {
    fn new(event_loop: &Arc<ManuallyPumpedEventLoop>, producer: &Arc<ScriptedAudioProducer>) -> Self {
        let outputs = FakeOutputs::create();
        let log = StatusLog::create();
        let sink = AudioPlaybackSink::try_create(
            event_loop.handle(),
            Some(Box::new({
                let log = log.clone();
                move |status, _| log.statuses.lock().unwrap().push(status)
            })),
            FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
        )
        .unwrap();
        let input: Arc<dyn AudioProducer> = producer.clone();
        sink.connect_input(&input).unwrap();
        sink.start();
        sink.resume();
        // The sink takes what its input has as soon as it can, and the stream it resumes says so on the main thread.
        pump_for(event_loop, milliseconds(50));
        assert!(event_loop.pump_until(|| producer.all_blocks_taken(), TEST_TIME_LIMIT));
        Self { outputs, log, sink }
    }
}

// The clock is where the audio the output was last given is when the output says it is heard.
#[test]
fn audio_playback_sink_drives_the_clock_by_when_its_audio_is_heard() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let fixture = PlaybackSinkFixture::new(
        &event_loop,
        &ScriptedAudioProducer::create(&[(0, 1_600), (1_600, 1_600)], PipelineStatus::Pending),
    );

    let heard_at = MonotonicTime::now() + milliseconds(50);
    let output = fixture.outputs.stream().render_heard_at(480, heard_at);
    assert_eq!(output.len(), 480 * FakeDeviceStream::CHANNEL_COUNT);
    assert_eq!(first_channel_at(&output, 0), 0.0);
    assert_eq!(first_channel_at(&output, 479), 479.0);

    let time_state = fixture.sink.time_reader().time_state(heard_at + milliseconds(5));
    assert!(time_state.is_advancing);
    assert!(time_state.time >= Duration::from_microseconds(4_900));
    assert!(time_state.time <= Duration::from_microseconds(5_100));
}

// A device may take half a second to start. The clock neither runs ahead of the sound meanwhile nor stands still after it.
#[test]
fn audio_playback_sink_holds_its_clock_until_the_device_has_started() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let fixture = PlaybackSinkFixture::new(
        &event_loop,
        &ScriptedAudioProducer::create(&[(0, 1_600), (1_600, 1_600)], PipelineStatus::Pending),
    );
    let stream = fixture.outputs.stream();
    stream.set_has_started(false);
    let guessed = MonotonicTime::now();
    let _ = stream.render_heard_at(480, guessed);
    let time_state = fixture.sink.time_reader().time_state(guessed + milliseconds(400));
    assert_eq!(time_state.time, Duration::zero());

    stream.set_has_started(true);
    let heard_at = guessed + milliseconds(470);
    let _ = stream.render_heard_at(480, heard_at + milliseconds(10));
    let time_state = fixture.sink.time_reader().time_state(heard_at + milliseconds(20));
    assert!(time_state.is_advancing);
    assert!(time_state.time >= Duration::from_microseconds(19_900));
    assert!(time_state.time <= Duration::from_microseconds(20_100));
}

// A sound may be so short that the device has all of it before it starts.
#[test]
fn audio_playback_sink_starts_its_clock_for_a_short_sound() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let fixture = PlaybackSinkFixture::new(
        &event_loop,
        &ScriptedAudioProducer::create(&[(0, 480)], PipelineStatus::Pending),
    );
    let stream = fixture.outputs.stream();
    stream.set_has_started(false);
    let _ = stream.render_heard_at(480, MonotonicTime::now());
    stream.set_has_started(true);
    let ends_at = MonotonicTime::now() + milliseconds(300);
    let _ = stream.render_heard_at(480, ends_at);
    let time_state = fixture.sink.time_reader().time_state(ends_at - milliseconds(4));
    assert!(time_state.is_advancing);
    assert!(time_state.time >= Duration::from_microseconds(5_900));
    assert!(time_state.time <= Duration::from_microseconds(6_100));
}

// Pausing stops the stream at once, rather than letting it play out what it holds.
#[test]
fn audio_playback_sink_discards_its_output_when_paused() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let fixture = PlaybackSinkFixture::new(
        &event_loop,
        &ScriptedAudioProducer::create(&[(0, 1_600)], PipelineStatus::Pending),
    );
    let _ = fixture.outputs.stream().render_heard_at(480, MonotonicTime::now());

    fixture.sink.pause();
    assert_eq!(fixture.outputs.stream().discard_count(), 1);
    assert_eq!(fixture.outputs.stream().drain_count(), 0);
}

#[test]
fn audio_playback_sink_reopens_a_lost_output_and_plays_on() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let fixture = PlaybackSinkFixture::new(
        &event_loop,
        &ScriptedAudioProducer::create(&[(0, 1_600)], PipelineStatus::Pending),
    );
    assert_eq!(fixture.outputs.stream_count(), 1);

    let lost_stream = fixture.outputs.stream();
    lost_stream.lose_output();
    // Only the test and the outputs still hold the lost stream.
    assert_eq!(Arc::strong_count(&lost_stream), 2);

    // The sink's new stream plays in place of the lost one.
    assert!(event_loop.pump_until(|| fixture.outputs.stream_count() == 2, TEST_TIME_LIMIT));
    assert!(event_loop.pump_until(|| fixture.outputs.stream().resume_count() == 1, TEST_TIME_LIMIT));
    assert!(!Arc::ptr_eq(&fixture.outputs.stream(), &lost_stream));
    assert!(fixture.outputs.stream().is_playing());
}

#[test]
fn audio_playback_sink_reopens_its_output_after_loss_with_a_seek_in_flight() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    sink.start();
    sink.resume();
    assert!(event_loop.pump_until(
        || outputs.stream_count() == 1 && outputs.stream().is_playing(),
        TEST_TIME_LIMIT
    ));

    // The output goes away with the seek's request unanswered: the sink hears of the loss, then of the request's fate.
    let lost_stream = outputs.stream();
    lost_stream.holds_requests.store(true, Ordering::SeqCst);
    sink.seek(Duration::from_seconds(1));
    lost_stream.lose_output();
    assert!(event_loop.pump_until(|| outputs.stream_count() == 2, TEST_TIME_LIMIT));

    // The new stream seeks to the pending target and plays on.
    assert!(event_loop.pump_until(|| outputs.stream().is_playing(), TEST_TIME_LIMIT));
    let time_reader = sink.time_reader();
    assert!(event_loop.pump_until(
        || time_reader.current_time() >= Duration::from_seconds(1),
        TEST_TIME_LIMIT
    ));
}

#[test]
fn audio_playback_sink_reopens_an_output_whose_requests_succeeded_before_its_loss_was_reported() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    sink.start();
    sink.resume();
    assert!(event_loop.pump_until(
        || outputs.stream_count() == 1 && outputs.stream().is_playing(),
        TEST_TIME_LIMIT
    ));

    // The output goes away while its data callback runs: the sink hears of the seek's request, then of the loss.
    let lost_stream = outputs.stream();
    lost_stream.holds_requests.store(true, Ordering::SeqCst);
    sink.seek(Duration::from_seconds(1));
    lost_stream.answer_requests_as_lost();
    while event_loop.pump() > 0 {}
    assert_eq!(outputs.stream_count(), 1);
    lost_stream.lose_output();
    assert!(event_loop.pump_until(|| outputs.stream_count() == 2, TEST_TIME_LIMIT));

    // The new stream seeks to where the sink was and plays on.
    assert!(event_loop.pump_until(|| outputs.stream().is_playing(), TEST_TIME_LIMIT));
    let time_reader = sink.time_reader();
    assert!(event_loop.pump_until(
        || time_reader.current_time() >= Duration::from_seconds(1),
        TEST_TIME_LIMIT
    ));
}

// A stream goes on asking for audio until it has stopped for a seek, and then discards what it was given.
#[test]
fn audio_playback_sink_plays_the_first_audio_of_a_seek_target_once_its_stream_has_stopped_for_the_seek() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    // The sink holds the first blocks, so it takes the last two only once the seek has let go of those.
    let mut blocks: Vec<_> = (0..OUTPUT_BLOCK_QUEUE_CAPACITY).map(|index| (index as i64 * 480, 480)).collect();
    blocks.extend([(48_000, 480), (48_480, 480)]);
    let producer = ScriptedAudioProducer::create(&blocks, PipelineStatus::Pending);
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    sink.start();
    sink.resume();
    assert!(event_loop.pump_until(
        || outputs.stream().is_playing() && producer.taken_block_count() == OUTPUT_BLOCK_QUEUE_CAPACITY,
        TEST_TIME_LIMIT
    ));

    let stream = outputs.stream();
    stream.holds_requests.store(true, Ordering::SeqCst);
    sink.seek(Duration::from_seconds(1));
    assert!(event_loop.pump_until(|| producer.all_blocks_taken(), TEST_TIME_LIMIT));
    pump_for(&event_loop, milliseconds(50));
    let _ = stream.render_what_is_written(480);

    stream.holds_requests.store(false, Ordering::SeqCst);
    stream.answer_held_requests();
    assert!(event_loop.pump_until(|| stream.is_playing(), TEST_TIME_LIMIT));
    let output = stream.render_heard_at(480, MonotonicTime::now());
    assert_eq!(output.len(), 480 * FakeDeviceStream::CHANNEL_COUNT);
    assert_eq!(first_channel_at(&output, 0), 48_000.0);
}

#[test]
fn audio_playback_sink_can_be_started_again_after_its_input_refused_the_format_of_its_output() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    let error_count = Arc::new(AtomicU32::new(0));
    sink.set_on_audio_output_error(Some(Box::new({
        let error_count = error_count.clone();
        move |_| {
            error_count.fetch_add(1, Ordering::SeqCst);
        }
    })));
    let producer = RecordingAudioProducer::create();
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();

    producer.refuses_sample_specifications.store(true, Ordering::SeqCst);
    sink.start();
    assert_eq!(error_count.load(Ordering::SeqCst), 1);
    assert_eq!(outputs.stream_count(), 1);

    producer.refuses_sample_specifications.store(false, Ordering::SeqCst);
    sink.start();
    assert_eq!(error_count.load(Ordering::SeqCst), 1);
    assert_eq!(outputs.stream_count(), 2);
    sink.resume();
    assert!(event_loop.pump_until(|| outputs.stream().is_playing(), TEST_TIME_LIMIT));
}

#[test]
fn audio_playback_sink_does_not_give_a_refused_format_to_its_next_input() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    sink.set_on_audio_output_error(Some(Box::new(|_| {})));
    let refusing_producer = RecordingAudioProducer::create();
    refusing_producer
        .refuses_sample_specifications
        .store(true, Ordering::SeqCst);
    let refusing_input: Arc<dyn AudioProducer> = refusing_producer;
    sink.connect_input(&refusing_input).unwrap();
    sink.start();
    assert_eq!(outputs.stream_count(), 1);
    sink.disconnect_input(&refusing_input);

    let producer = RecordingAudioProducer::create();
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    assert_eq!(producer.output_sample_rate(), 0);
    assert!(producer.seeks().is_empty());
}

#[test]
fn audio_playback_sink_can_be_started_again_after_its_output_failed_to_open() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    let error_count = Arc::new(AtomicU32::new(0));
    sink.set_on_audio_output_error(Some(Box::new({
        let error_count = error_count.clone();
        move |_| {
            error_count.fetch_add(1, Ordering::SeqCst);
        }
    })));
    let input: Arc<dyn AudioProducer> = RecordingAudioProducer::create();
    sink.connect_input(&input).unwrap();

    outputs.fail_to_open.store(true, Ordering::SeqCst);
    sink.start();
    assert_eq!(error_count.load(Ordering::SeqCst), 1);
    assert_eq!(outputs.stream_count(), 0);

    outputs.fail_to_open.store(false, Ordering::SeqCst);
    sink.start();
    assert_eq!(error_count.load(Ordering::SeqCst), 1);
    assert_eq!(outputs.stream_count(), 1);
    sink.resume();
    assert!(event_loop.pump_until(|| outputs.stream().is_playing(), TEST_TIME_LIMIT));
}

// Once what the sink was given has been played and its input has nothing more, it says that it is waiting.
#[test]
fn audio_playback_sink_reports_waiting_once_it_runs_dry() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let fixture = PlaybackSinkFixture::new(
        &event_loop,
        &ScriptedAudioProducer::create(&[(0, 480)], PipelineStatus::Pending),
    );
    fixture.log.statuses.lock().unwrap().clear();

    let now = MonotonicTime::now();
    let _ = fixture.outputs.stream().render_heard_at(480, now);
    let _ = fixture.outputs.stream().render_heard_at(480, now + milliseconds(10));
    assert!(event_loop.pump_until(|| fixture.log.contains(PipelineStatus::Pending), TEST_TIME_LIMIT));
}

// The device rests while nothing is to be heard, and the clock goes on from where it was. Sound that comes back goes on
// from there too.
#[test]
fn audio_playback_sink_leaves_the_device_alone_while_it_is_muted() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    let producer = RecordingAudioProducer::create();
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    sink.start();
    sink.resume();
    assert!(event_loop.pump_until(
        || outputs.stream_count() == 1 && outputs.stream().is_playing(),
        TEST_TIME_LIMIT
    ));

    sink.set_volume(0.0);
    let time_reader = sink.time_reader();
    assert!(time_reader.time_state(MonotonicTime::now()).is_advancing);
    assert!(event_loop.pump_until(|| !outputs.stream().is_playing(), TEST_TIME_LIMIT));
    assert!(event_loop.pump_until(
        || time_reader.current_time() > Duration::from_milliseconds(300),
        TEST_TIME_LIMIT
    ));
    assert_eq!(outputs.stream_count(), 1);
    assert_eq!(outputs.stream().resume_count(), 1);

    let time_before_unmuting = time_reader.current_time();
    sink.set_volume(0.5);
    assert!(event_loop.pump_until(|| outputs.stream().is_playing(), TEST_TIME_LIMIT));
    assert_eq!(outputs.stream_count(), 1);
    assert!(time_reader.current_time() >= time_before_unmuting);
    assert!(time_reader.current_time() < time_before_unmuting + Duration::from_milliseconds(200));
}

// A pause, a seek and a loss of the device while the streams change are what decides in the end.
#[test]
fn audio_playback_sink_keeps_what_is_asked_of_it_while_its_streams_change() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    let input: Arc<dyn AudioProducer> = RecordingAudioProducer::create();
    sink.connect_input(&input).unwrap();
    sink.start();
    sink.resume();
    assert!(event_loop.pump_until(
        || outputs.stream_count() == 1 && outputs.stream().is_playing(),
        TEST_TIME_LIMIT
    ));

    sink.set_volume(0.0);
    sink.seek(Duration::from_seconds(5));
    sink.pause();
    while event_loop.pump() > 0 {}
    let time_reader = sink.time_reader();
    assert!(!time_reader.time_state(MonotonicTime::now()).is_advancing);
    assert_eq!(time_reader.current_time(), Duration::from_seconds(5));

    // Back and forth before the first change is through.
    sink.resume();
    sink.set_volume(1.0);
    sink.set_volume(0.0);
    sink.set_volume(1.0);
    assert!(event_loop.pump_until(|| outputs.stream().is_playing(), TEST_TIME_LIMIT));
    assert!(time_reader.current_time() >= Duration::from_seconds(5));

    sink.set_volume(0.0);
    let lost_stream = outputs.stream();
    lost_stream.lose_output();
    assert!(event_loop.pump_until(|| outputs.stream_count() == 2, TEST_TIME_LIMIT));
    let time_after_the_loss = time_reader.current_time();
    assert!(event_loop.pump_until(
        || time_reader.current_time() > time_after_the_loss + Duration::from_milliseconds(100),
        TEST_TIME_LIMIT
    ));
    assert!(!outputs.stream().is_playing());
}

// The audio that nobody hears is taken in large pieces, which must not show in the clock that the pictures follow.
#[test]
fn audio_playback_sink_runs_its_clock_evenly_while_it_is_muted() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let sink = AudioPlaybackSink::try_create(
        event_loop.handle(),
        Some(Box::new(|_, _| {})),
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    )
    .unwrap();
    let input: Arc<dyn AudioProducer> = RecordingAudioProducer::create();
    sink.connect_input(&input).unwrap();
    sink.set_volume(0.0);
    sink.start();
    sink.resume();
    let time_reader = sink.time_reader();
    assert!(event_loop.pump_until(|| time_reader.current_time() > Duration::zero(), TEST_TIME_LIMIT));
    assert_eq!(outputs.stream().resume_count(), 0);

    // RecordingAudioProducer's media time runs at twice the speed of its output.
    let started_at = MonotonicTime::now();
    let media_time_at_start = time_reader.current_time();
    let mut largest_error = Duration::zero();
    while MonotonicTime::now() - started_at < Duration::from_milliseconds(1_600) {
        event_loop.pump();
        let before = MonotonicTime::now() - started_at;
        let media_time = time_reader.current_time() - media_time_at_start;
        let after = MonotonicTime::now() - started_at;
        largest_error = largest_error.max(before + before - media_time);
        largest_error = largest_error.max(media_time - after - after);
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert!(
        largest_error < Duration::from_milliseconds(20),
        "The clock was off by {largest_error:?}"
    );
}

const REFRESH: Duration = Duration::from_microseconds(16_667);

fn sink_playing_into(
    event_loop: &Arc<ManuallyPumpedEventLoop>,
    producer: &Arc<RecordingAudioProducer>,
    factory: Arc<AudioOutputFactory>,
) -> Arc<AudioPlaybackSink> {
    let sink = AudioPlaybackSink::try_create(event_loop.handle(), Some(Box::new(|_, _| {})), factory).unwrap();
    let input: Arc<dyn AudioProducer> = producer.clone();
    sink.connect_input(&input).unwrap();
    // What the producer's blocks say.
    sink.set_playback_rate(2.0);
    sink.start();
    sink.resume();
    let time_reader = sink.time_reader();
    assert!(event_loop.pump_until(
        || time_reader.current_time() > Duration::from_milliseconds(100),
        TEST_TIME_LIMIT
    ));
    sink
}

// Watches a clock that runs at twice the speed of time.
struct ClockWatch {
    time_reader: MediaTimeReader,
    started_at: MonotonicTime,
    time_at_start: Duration,
    last: (MonotonicTime, Duration),
    // Of a picture against when it was due by the clock's first reading, and between two readings.
    largest_error: Duration,
    largest_jump: Duration,
}

impl ClockWatch {
    fn new(sink: &AudioPlaybackSink) -> Self {
        let time_reader = sink.time_reader();
        let started_at = MonotonicTime::now();
        let time_at_start = time_reader.current_time_at(started_at);
        Self {
            time_reader,
            started_at,
            time_at_start,
            last: (started_at, time_at_start),
            largest_error: Duration::zero(),
            largest_jump: Duration::zero(),
        }
    }

    fn look(&mut self) {
        let mut now = MonotonicTime::now();
        let mut state = self.time_reader.time_state(now);
        // The clock's writer may be kept from running halfway through a record, which reads as stopped.
        for _ in 0..20 {
            if state.is_advancing {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            now = MonotonicTime::now();
            state = self.time_reader.time_state(now);
        }
        let time = state.time;
        let error_since = |then: MonotonicTime, time_then: Duration| {
            let error = (time - time_then).to_nanoseconds() / 2 - (now - then).to_nanoseconds();
            Duration::from_nanoseconds(error.abs())
        };
        self.largest_error = self.largest_error.max(error_since(self.started_at, self.time_at_start));
        self.largest_jump = self.largest_jump.max(error_since(self.last.0, self.last.1));
        self.last = (now, time);
    }

    fn look_for(&mut self, event_loop: &ManuallyPumpedEventLoop, duration: Duration) {
        let until = MonotonicTime::now() + duration;
        while MonotonicTime::now() < until {
            event_loop.pump();
            self.look();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

// Whatever becomes of the sound, every picture comes at its time: the clock neither stops nor jumps. What is heard is
// what belongs to the picture that is seen then.
#[test]
fn audio_playback_sink_runs_its_clock_on_while_its_sound_comes_and_goes() {
    // A device that knows when it starts to play, and one that learns it only then, and not the same each time.
    for (seed, start_delay, variation) in [(2_u64, 0, 0), (3, 40, 2)] {
        let event_loop = ManuallyPumpedEventLoop::create();
        let outputs = FakeOutputs::create();
        let producer = RecordingAudioProducer::create();
        let clock_of_device = Arc::new(Mutex::new(None::<MediaTimeReader>));
        let largest_offset = Arc::new(Mutex::new(0.0_f64));
        let heard_periods = Arc::new(AtomicU32::new(0));
        let _device = RunningDevice::start(outputs.clone(), milliseconds(start_delay), milliseconds(variation), {
            let clock_of_device = clock_of_device.clone();
            let largest_offset = largest_offset.clone();
            let heard_periods = heard_periods.clone();
            move |first_sample, heard_at| {
                // A fresh reader each time, as one never goes back from when this will be heard.
                let Some(time_reader) = clock_of_device.lock().unwrap().clone() else {
                    return;
                };
                let offset = f64::from(first_sample) - time_reader.current_time_at(heard_at).to_seconds_f64();
                let mut largest_offset = largest_offset.lock().unwrap();
                *largest_offset = largest_offset.max(offset.abs() / 2.0);
                heard_periods.fetch_add(1, Ordering::Relaxed);
            }
        });
        let sink = sink_playing_into(
            &event_loop,
            &producer,
            FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
        );
        pump_for(&event_loop, milliseconds(1_200));
        *clock_of_device.lock().unwrap() = Some(sink.time_reader());

        let mut random = seed;
        let mut next_random = |below: u64| {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (random >> 33) % below
        };
        let mut watch = ClockWatch::new(&sink);
        let mut volume = 1.0;
        for _ in 0..24 {
            watch.look_for(&event_loop, milliseconds(next_random(250) as i64));
            if next_random(5) == 0 {
                outputs.stream().lose_output();
            } else {
                volume = 1.0 - volume;
                sink.set_volume(volume);
            }
            watch.look();
        }
        sink.set_volume(1.0);
        // One that was lost over and over before it was heard is opened again after a while.
        let until = MonotonicTime::now() + TEST_TIME_LIMIT;
        while !outputs.stream().is_playing() && MonotonicTime::now() < until {
            watch.look_for(&event_loop, milliseconds(100));
        }
        watch.look_for(&event_loop, milliseconds(500));
        assert!(outputs.stream().is_playing());

        let (largest_error, largest_jump) = (watch.largest_error, watch.largest_jump);
        let largest_offset = *largest_offset.lock().unwrap();
        println!("seed {seed}: error {largest_error}, jump {largest_jump}, sound off by {largest_offset} s");
        assert!(
            largest_error < REFRESH,
            "seed {seed}: a picture was {largest_error} off"
        );
        assert!(
            largest_jump < milliseconds(4),
            "seed {seed}: the clock jumped by {largest_jump}"
        );
        assert!(
            largest_offset < 0.012,
            "seed {seed}: the sound was off by {largest_offset} s"
        );
        assert!(heard_periods.load(Ordering::Relaxed) > 20);
    }
}

// A pause, a seek and another rate count as ever while no stream has taken the clock over yet.
#[test]
fn audio_playback_sink_obeys_while_its_clock_runs_without_audio() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let producer = RecordingAudioProducer::create();
    let device = RunningDevice::start(outputs.clone(), Duration::zero(), Duration::zero(), |_, _| {});
    let sink = sink_playing_into(
        &event_loop,
        &producer,
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    );
    let time_reader = sink.time_reader();
    sink.set_volume(0.0);
    pump_for(&event_loop, milliseconds(100));
    // From here on the device never asks for anything.
    drop(device);

    sink.set_volume(1.0);
    let started_at = MonotonicTime::now();
    let time_at_start = time_reader.current_time_at(started_at);
    sink.set_playback_rate(0.5);
    let now = MonotonicTime::now();
    let time = time_reader.current_time_at(now + Duration::from_seconds(1));
    let expected_time = time_at_start + milliseconds(500);
    assert!(time >= expected_time - milliseconds(1));
    assert!(time <= expected_time + milliseconds(1) + (now - started_at) + (now - started_at));

    let time_reader = sink.time_reader();
    sink.pause();
    let time_of_pause = time_reader.current_time();
    assert!(!time_reader.time_state(MonotonicTime::now()).is_advancing);
    pump_for(&event_loop, milliseconds(50));
    assert_eq!(time_reader.current_time(), time_of_pause);
    assert_eq!(producer.seeks().last().unwrap().timestamp, time_of_pause);

    let _device = RunningDevice::start(outputs.clone(), Duration::zero(), Duration::zero(), |_, _| {});
    sink.resume();
    assert!(event_loop.pump_until(|| time_reader.current_time() > time_of_pause, TEST_TIME_LIMIT));
    sink.set_volume(0.0);
    sink.set_volume(1.0);
    sink.seek(Duration::from_seconds(50));
    assert_eq!(time_reader.current_time(), Duration::from_seconds(50));
    assert!(event_loop.pump_until(
        || time_reader.current_time() > Duration::from_milliseconds(50_100),
        TEST_TIME_LIMIT
    ));
}

// A device that accepts all and plays nothing does not hold a film up, nor does one that is not there. The next one
// takes over as at any other change.
#[test]
fn audio_playback_sink_plays_on_silently_without_a_working_device() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let producer = RecordingAudioProducer::create();
    let device = RunningDevice::start(outputs.clone(), Duration::zero(), Duration::zero(), |_, _| {});
    let sink = sink_playing_into(
        &event_loop,
        &producer,
        FakeOutputs::factory_for(outputs.clone(), event_loop.handle()),
    );
    sink.set_volume(0.0);
    pump_for(&event_loop, milliseconds(100));
    drop(device);

    let mut watch = ClockWatch::new(&sink);
    sink.set_volume(1.0);
    watch.look_for(&event_loop, DEVICE_TIME_LIMIT + milliseconds(300));
    assert_eq!(outputs.stream_count(), 1);
    // Only the test and the outputs still hold it.
    assert_eq!(Arc::strong_count(&outputs.stream()), 2);

    let _device = RunningDevice::start(outputs.clone(), Duration::zero(), Duration::zero(), |_, _| {});
    watch.look_for(&event_loop, FIRST_DEVICE_RETRY_DELAY + milliseconds(500));
    assert_eq!(outputs.stream_count(), 2);
    assert!(outputs.stream().is_playing());
    assert!(watch.largest_error < milliseconds(4), "{}", watch.largest_error);
}

#[test]
fn audio_playback_sink_starts_without_a_device_and_hands_over_to_the_first_that_appears() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let producer = RecordingAudioProducer::create();
    let _device = RunningDevice::start(outputs.clone(), Duration::zero(), Duration::zero(), |_, _| {});
    let device_is_there = Arc::new(AtomicBool::new(false));
    let factory = AudioOutputFactory::create(Box::new({
        let device_is_there = device_is_there.clone();
        let devices = FakeOutputs::factory_for(outputs.clone(), event_loop.handle());
        move |state, latency, callback, completion| {
            if device_is_there.load(Ordering::SeqCst) {
                devices.open_output(state, latency, callback, completion);
            } else {
                completion(Ok(NullPlaybackStream::create(state, latency, callback)));
            }
        }
    }));
    let sink = sink_playing_into(&event_loop, &producer, factory);
    assert_ne!(producer.output_sample_rate(), FakeDeviceStream::SAMPLE_RATE);

    let mut watch = ClockWatch::new(&sink);
    device_is_there.store(true, Ordering::SeqCst);
    watch.look_for(&event_loop, FIRST_DEVICE_RETRY_DELAY + milliseconds(500));
    assert_eq!(outputs.stream_count(), 1);
    assert!(outputs.stream().is_playing());
    assert_eq!(producer.output_sample_rate(), FakeDeviceStream::SAMPLE_RATE);
    assert!(watch.largest_error < milliseconds(4), "{}", watch.largest_error);
}

// The film has to have data. Without any, a clock that ran on would leave it behind.
#[test]
fn audio_playback_sink_holds_its_clock_if_the_film_has_no_data_after_a_change() {
    let event_loop = ManuallyPumpedEventLoop::create();
    let outputs = FakeOutputs::create();
    let producer = RecordingAudioProducer::create();
    let _device = RunningDevice::start(outputs.clone(), Duration::zero(), Duration::zero(), |_, _| {});
    let sink = sink_playing_into(
        &event_loop,
        &producer,
        FakeOutputs::factory_for(outputs, event_loop.handle()),
    );
    let time_reader = sink.time_reader();

    producer.set_has_no_data(true);
    sink.set_volume(0.0);
    pump_for(&event_loop, DEVICE_TIME_LIMIT + milliseconds(300));
    let time = time_reader.current_time();
    pump_for(&event_loop, milliseconds(100));
    assert_eq!(time_reader.current_time(), time);

    producer.set_has_no_data(false);
    assert!(event_loop.pump_until(|| time_reader.current_time() > time, TEST_TIME_LIMIT));
}
