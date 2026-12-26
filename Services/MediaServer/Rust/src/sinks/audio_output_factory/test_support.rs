/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::AudioOutputFactory;
use crate::tests::{EventLoopHandle, ManuallyPumpedEventLoop};
use ak::error::{Error, ErrorOr};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::playback_stream::{
    AudioDataRequestCallback, OutputState, PlaybackStream, PlaybackStreamRequestCompletion,
};
use libaudio_rust::sample_specification::SampleSpecification;
use libmedia_rust::audio_block::AudioBlock;
use libmedia_rust::media_pipeline_node::MediaPipelineNode;
use libmedia_rust::pipeline_status::{PipelineStatus, PipelineWakeHandler};
use libmedia_rust::producers::audio_producer::{AudioProducer, AudioProducerOutput};
use libmedia_rust::synchronized_wake_handler::SynchronizedWakeHandler;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// A device stream the test drives by hand: it records control calls and renders a callback on demand. Its requests
// complete on the event loop it was given, as those of a stream whose device is in another process do.
pub struct FakeDeviceStream {
    event_loop: EventLoopHandle,
    playing: AtomicBool,
    has_started: AtomicBool,
    callback: Mutex<AudioDataRequestCallback>,
    on_output_lost: Mutex<Option<Box<dyn FnOnce() + Send>>>,

    pub fails_to_resume: AtomicBool,
    // Requests stay unanswered until the output is lost, as those of a stream whose server goes away.
    pub holds_requests: AtomicBool,
    held_completions: Mutex<Vec<PlaybackStreamRequestCompletion>>,
    answers_requests_as_lost: AtomicBool,
    resume_count: AtomicUsize,
    drain_count: AtomicUsize,
    discard_count: AtomicUsize,
    // What the device claims to hold ahead of the next render.
    pub latency: Mutex<Duration>,
}

impl FakeDeviceStream {
    pub const SAMPLE_RATE: u32 = 48000;
    pub const CHANNEL_COUNT: usize = 2;

    pub fn new(event_loop: EventLoopHandle, initial_state: OutputState, callback: AudioDataRequestCallback) -> Self {
        Self {
            event_loop,
            playing: AtomicBool::new(initial_state == OutputState::Playing),
            has_started: AtomicBool::new(true),
            callback: Mutex::new(callback),
            on_output_lost: Mutex::new(None),
            fails_to_resume: AtomicBool::new(false),
            holds_requests: AtomicBool::new(false),
            held_completions: Mutex::new(Vec::new()),
            answers_requests_as_lost: AtomicBool::new(false),
            resume_count: AtomicUsize::new(0),
            drain_count: AtomicUsize::new(0),
            discard_count: AtomicUsize::new(0),
            latency: Mutex::new(Duration::zero()),
        }
    }

    // A device that has yet to play what it is given cannot say when that is heard.
    pub fn set_has_started(&self, has_started: bool) {
        self.has_started.store(has_started, Ordering::SeqCst);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }

    pub fn resume_count(&self) -> usize {
        self.resume_count.load(Ordering::SeqCst)
    }

    pub fn drain_count(&self) -> usize {
        self.drain_count.load(Ordering::SeqCst)
    }

    pub fn discard_count(&self) -> usize {
        self.discard_count.load(Ordering::SeqCst)
    }

    // The device goes away, the way a PulseAudio stream does when its daemon restarts.
    pub fn lose_output(&self) {
        let lost = self.on_output_lost.lock().unwrap().take();
        if let Some(lost) = lost {
            lost();
        }
        let held_completions = std::mem::take(&mut *self.held_completions.lock().unwrap());
        for completion in held_completions {
            self.event_loop.deferred_invoke(move || {
                completion(Err(Error::from_string_literal("The fake device stream was lost")));
            });
        }
    }

    // The device goes away while the data callback runs. From then on, the stream's requests succeed without effect,
    // including those that it held. Its owner hears of the loss only from lose_output().
    pub fn answer_requests_as_lost(&self) {
        self.answers_requests_as_lost.store(true, Ordering::SeqCst);
        self.answer_held_requests();
    }

    // The requests that the stream held succeed.
    pub fn answer_held_requests(&self) {
        let held_completions = std::mem::take(&mut *self.held_completions.lock().unwrap());
        for completion in held_completions {
            self.event_loop.deferred_invoke(move || completion(Ok(())));
        }
    }

    // One device callback worth of output.
    pub fn render(&self, frame_count: usize) -> Vec<f32> {
        let mut buffer = vec![0.0; frame_count * Self::CHANNEL_COUNT];
        let buffer_starts_playing_at = MonotonicTime::now() + *self.latency.lock().unwrap();
        let written = (self.callback.lock().unwrap())(&mut buffer, buffer_starts_playing_at);
        assert_eq!(written, buffer.len());
        buffer
    }

    // One callback worth of output from a callback that may write nothing, as frames written.
    pub fn render_what_is_written(&self, frame_count: usize) -> usize {
        let mut buffer = vec![0.0; frame_count * Self::CHANNEL_COUNT];
        let buffer_starts_playing_at = MonotonicTime::now() + *self.latency.lock().unwrap();
        (self.callback.lock().unwrap())(&mut buffer, buffer_starts_playing_at) / Self::CHANNEL_COUNT
    }

    // One device callback worth of output that is heard from the given time, of which only what the callback wrote is
    // kept.
    pub fn render_heard_at(&self, frame_count: usize, buffer_starts_playing_at: MonotonicTime) -> Vec<f32> {
        let mut buffer = vec![0.0; frame_count * Self::CHANNEL_COUNT];
        let written = (self.callback.lock().unwrap())(&mut buffer, buffer_starts_playing_at);
        buffer.truncate(written);
        buffer
    }

    fn complete(&self, completion: PlaybackStreamRequestCompletion, result: ErrorOr<()>) {
        if self.answers_requests_as_lost.load(Ordering::SeqCst) {
            self.event_loop.deferred_invoke(move || completion(Ok(())));
            return;
        }
        if self.holds_requests.load(Ordering::SeqCst) {
            self.held_completions.lock().unwrap().push(completion);
            return;
        }
        self.event_loop.deferred_invoke(move || completion(result));
    }
}

impl PlaybackStream for FakeDeviceStream {
    fn sample_specification(&self) -> SampleSpecification {
        SampleSpecification::new(Self::SAMPLE_RATE, ChannelMap::stereo())
    }

    fn name(&self) -> String {
        "Fake device".into()
    }

    fn has_started(&self) -> bool {
        self.has_started.load(Ordering::SeqCst)
    }

    fn resume(&self, completion: PlaybackStreamRequestCompletion) {
        self.resume_count.fetch_add(1, Ordering::SeqCst);
        if self.fails_to_resume.load(Ordering::SeqCst) {
            self.complete(
                completion,
                Err(Error::from_string_literal("The fake device stream failed to resume")),
            );
            return;
        }
        self.playing.store(true, Ordering::SeqCst);
        self.complete(completion, Ok(()));
    }

    fn drain_buffer_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        self.playing.store(false, Ordering::SeqCst);
        self.drain_count.fetch_add(1, Ordering::SeqCst);
        self.complete(completion, Ok(()));
    }

    fn discard_buffer_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        self.playing.store(false, Ordering::SeqCst);
        self.discard_count.fetch_add(1, Ordering::SeqCst);
        self.complete(completion, Ok(()));
    }

    fn notify_data_available(&self) {}

    fn set_volume(&self, _volume: f64, completion: PlaybackStreamRequestCompletion) {
        self.complete(completion, Ok(()));
    }

    fn set_on_output_lost(&self, on_output_lost: Option<Box<dyn FnOnce() + Send>>) {
        *self.on_output_lost.lock().unwrap() = on_output_lost;
    }
}

// The outputs a factory opened, which the test plays by hand.
#[derive(Default)]
pub struct FakeOutputs {
    pub streams: Mutex<Vec<Arc<FakeDeviceStream>>>,
    pub fail_to_open: AtomicBool,
}

impl FakeOutputs {
    pub fn create() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn factory_for(outputs: Arc<FakeOutputs>, event_loop: EventLoopHandle) -> Arc<AudioOutputFactory> {
        AudioOutputFactory::create(Box::new(move |initial_state, _, callback, completion| {
            if outputs.fail_to_open.load(Ordering::SeqCst) {
                completion(Err(Error::from_string_literal("The fake output fails to open")));
                return;
            }
            let stream = Arc::new(FakeDeviceStream::new(event_loop.clone(), initial_state, callback));
            outputs.streams.lock().unwrap().push(stream.clone());
            completion(Ok(stream));
        }))
    }

    pub fn stream_count(&self) -> usize {
        self.streams.lock().unwrap().len()
    }

    pub fn stream(&self) -> Arc<FakeDeviceStream> {
        self.streams.lock().unwrap().last().unwrap().clone()
    }
}

// Plays what the newest output gives, on a thread as a device does, and says when it is heard.
pub struct RunningDevice {
    should_stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningDevice {
    const FRAMES_PER_PERIOD: usize = 480;

    // Each time the device starts, it finds after its first period that all is heard this much later than it had said,
    // give or take what the start delay varies by in turn. The callback is given the first sample of each period and when
    // it is really heard.
    pub fn start(
        outputs: Arc<FakeOutputs>,
        start_delay: Duration,
        variation: Duration,
        mut on_period: impl FnMut(f32, MonotonicTime) + Send + 'static,
    ) -> Self {
        let should_stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let should_stop = should_stop.clone();
            move || {
                let latency = Duration::from_milliseconds(120);
                let mut variation = variation;
                let mut playing: Option<(Arc<FakeDeviceStream>, usize, MonotonicTime, bool)> = None;
                while !should_stop.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    let Some(stream) = outputs.streams.lock().unwrap().last().cloned() else {
                        continue;
                    };
                    if !stream.is_playing() {
                        continue;
                    }
                    let now = MonotonicTime::now();
                    let resume_count = stream.resume_count();
                    if playing
                        .as_ref()
                        .is_none_or(|(played, count, ..)| !Arc::ptr_eq(played, &stream) || *count != resume_count)
                    {
                        playing = Some((stream.clone(), resume_count, now + latency, true));
                    }
                    let (_, _, heard_at, is_first) = playing.as_mut().unwrap();
                    while *heard_at < now + latency + Duration::from_milliseconds(10) {
                        let period = stream.render_heard_at(Self::FRAMES_PER_PERIOD, *heard_at);
                        if period.is_empty() {
                            // What it still holds goes on being heard.
                            let earliest = if *is_first { now + latency } else { now };
                            *heard_at = (*heard_at).max(earliest);
                            break;
                        }
                        let delay = if *is_first {
                            start_delay + variation
                        } else {
                            Duration::zero()
                        };
                        *heard_at += delay;
                        on_period(period[0], *heard_at);
                        let frame_count = (period.len() / FakeDeviceStream::CHANNEL_COUNT) as i64;
                        *heard_at += Duration::from_time_units(frame_count, 1, FakeDeviceStream::SAMPLE_RATE);
                        if std::mem::replace(is_first, false) {
                            variation = Duration::zero() - variation;
                        }
                    }
                }
            }
        });
        Self {
            should_stop,
            thread: Some(thread),
        }
    }
}

impl Drop for RunningDevice {
    fn drop(&mut self) {
        self.should_stop.store(true, Ordering::SeqCst);
        let result = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}

pub fn first_channel_at(samples: &[f32], frame: usize) -> f32 {
    samples[frame * FakeDeviceStream::CHANNEL_COUNT]
}

pub fn pump_for(event_loop: &ManuallyPumpedEventLoop, duration: Duration) {
    let deadline = MonotonicTime::now() + duration;
    while MonotonicTime::now() < deadline {
        event_loop.pump();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[derive(Default)]
pub struct StatusLog {
    pub statuses: Mutex<Vec<PipelineStatus>>,
}

impl StatusLog {
    pub fn create() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn contains(&self, status: PipelineStatus) -> bool {
        self.statuses.lock().unwrap().contains(&status)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordedSeek {
    pub timestamp: Duration,
    pub output_frame: Option<i64>,
}

struct RecordingAudioProducerState {
    sample_specification: SampleSpecification,
    block: Box<AudioBlock>,
    next_output_frame: i64,
    next_media_time: Duration,
    seeks: Vec<RecordedSeek>,
}

// Produces blocks endlessly, with media time advancing at twice the rate of the output frames as a time stretcher at a
// rate of 2 would number them, and records the seeks it receives. Every sample is the media time of its frame, in
// seconds.
pub struct RecordingAudioProducer {
    mutex: Mutex<RecordingAudioProducerState>,
    wake_handler: SynchronizedWakeHandler,
    pub refuses_sample_specifications: AtomicBool,
    has_no_data: AtomicBool,
}

impl RecordingAudioProducer {
    const FRAMES_PER_BLOCK: usize = 1024;

    pub fn create() -> Arc<Self> {
        Arc::new(Self {
            mutex: Mutex::new(RecordingAudioProducerState {
                sample_specification: SampleSpecification::default(),
                block: Box::default(),
                next_output_frame: 0,
                next_media_time: Duration::zero(),
                seeks: Vec::new(),
            }),
            wake_handler: SynchronizedWakeHandler::new(),
            refuses_sample_specifications: AtomicBool::new(false),
            has_no_data: AtomicBool::new(false),
        })
    }

    pub fn set_has_no_data(&self, has_no_data: bool) {
        self.has_no_data.store(has_no_data, Ordering::SeqCst);
        self.wake_handler.dispatch();
    }

    pub fn seeks(&self) -> Vec<RecordedSeek> {
        self.mutex.lock().unwrap().seeks.clone()
    }

    pub fn output_sample_rate(&self) -> u32 {
        self.mutex.lock().unwrap().sample_specification.sample_rate()
    }

    fn media_time_per_block(sample_specification: &SampleSpecification) -> Duration {
        Duration::from_time_units(
            (Self::FRAMES_PER_BLOCK * 2) as i64,
            1,
            sample_specification.sample_rate(),
        )
    }

    fn reposition(&self, timestamp: Duration, output_frame: i64, recorded_output_frame: Option<i64>) {
        {
            let mut state = self.mutex.lock().unwrap();
            state.seeks.push(RecordedSeek {
                timestamp,
                output_frame: recorded_output_frame,
            });
            state.next_output_frame = output_frame;
            state.next_media_time = timestamp;
            state.block.clear();
        }
        self.wake_handler.dispatch();
    }
}

impl MediaPipelineNode for RecordingAudioProducer {}

impl AudioProducer for RecordingAudioProducer {
    fn start(&self) {}

    fn set_output_sample_specification(&self, sample_specification: SampleSpecification) -> ErrorOr<()> {
        if self.refuses_sample_specifications.load(Ordering::SeqCst) {
            return Err(Error::from_string_literal(
                "The recording audio producer refused the sample specification",
            ));
        }
        self.mutex.lock().unwrap().sample_specification = sample_specification;
        Ok(())
    }

    fn peek(&self, callback: &mut dyn FnMut(AudioProducerOutput<'_>)) {
        let mut state = self.mutex.lock().unwrap();
        let state = &mut *state;
        if !state.sample_specification.is_valid() || self.has_no_data.load(Ordering::SeqCst) {
            callback(AudioProducerOutput {
                block: None,
                status: PipelineStatus::Pending,
                checkpoint: 0,
            });
            return;
        }
        if state.block.is_empty() {
            state.block.initialize_at_frame_index(
                state.sample_specification,
                state.next_output_frame,
                Self::FRAMES_PER_BLOCK,
            );
            let first_sample = state.next_media_time.to_seconds_f64();
            let step = 2.0 / f64::from(state.sample_specification.sample_rate());
            for channel in 0..usize::from(state.block.channel_count()) {
                let data = state.block.channel_data_mut(channel);
                for (frame, sample) in data.iter_mut().enumerate() {
                    *sample = (first_sample + frame as f64 * step) as f32;
                }
            }
            state.block.set_media_time_start(state.next_media_time);
            state
                .block
                .set_media_time_duration(Self::media_time_per_block(&state.sample_specification));
        }
        callback(AudioProducerOutput {
            block: Some(&state.block),
            status: PipelineStatus::HaveData,
            checkpoint: 0,
        });
    }

    fn consume(&self) {
        let mut state = self.mutex.lock().unwrap();
        let state = &mut *state;
        state.next_output_frame += Self::FRAMES_PER_BLOCK as i64;
        state.next_media_time += Self::media_time_per_block(&state.sample_specification);
        state.block.clear();
    }

    fn set_wake_handler(&self, handler: Option<PipelineWakeHandler>) {
        self.wake_handler.set(handler);
    }

    // The blocks are as they are at any rate.
    fn set_playback_rate(&self, _: f32) {}

    fn seek(&self, timestamp: Duration) {
        self.reposition(timestamp, timestamp.to_time_units(1, self.output_sample_rate()), None);
    }

    fn seek_continuing_at_output_frame(&self, timestamp: Duration, output_frame: i64) {
        self.reposition(timestamp, output_frame, Some(output_frame));
    }
}

// Has no data to hand out, and reports whatever status the test gives it.
pub struct StatusAudioProducer {
    mutex: Mutex<PipelineStatus>,
    wake_handler: SynchronizedWakeHandler,
}

impl StatusAudioProducer {
    pub fn create(status: PipelineStatus) -> Arc<Self> {
        Arc::new(Self {
            mutex: Mutex::new(status),
            wake_handler: SynchronizedWakeHandler::new(),
        })
    }

    pub fn set_status(&self, status: PipelineStatus) {
        *self.mutex.lock().unwrap() = status;
        self.wake_handler.dispatch();
    }
}

impl MediaPipelineNode for StatusAudioProducer {}

impl AudioProducer for StatusAudioProducer {
    fn start(&self) {}

    fn set_output_sample_specification(&self, _: SampleSpecification) -> ErrorOr<()> {
        Ok(())
    }

    fn peek(&self, callback: &mut dyn FnMut(AudioProducerOutput<'_>)) {
        let status = self.mutex.lock().unwrap();
        callback(AudioProducerOutput {
            block: None,
            status: *status,
            checkpoint: 0,
        });
    }

    fn consume(&self) {}

    fn set_wake_handler(&self, handler: Option<PipelineWakeHandler>) {
        self.wake_handler.set(handler);
    }

    fn seek(&self, _: Duration) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptedBlock {
    pub first_frame: i64,
    pub frame_count: usize,
}

struct ScriptedAudioProducerState {
    sample_specification: SampleSpecification,
    blocks: Vec<ScriptedBlock>,
    next_block: usize,
    end_status: PipelineStatus,
    block: Box<AudioBlock>,
}

// Hands out the blocks it is given, whose every sample is the index of its frame, and then the status it is given.
pub struct ScriptedAudioProducer {
    mutex: Mutex<ScriptedAudioProducerState>,
    wake_handler: SynchronizedWakeHandler,
}

impl ScriptedAudioProducer {
    pub const SAMPLE_RATE: u32 = FakeDeviceStream::SAMPLE_RATE;

    pub fn create(blocks: &[(i64, usize)], end_status: PipelineStatus) -> Arc<Self> {
        Arc::new(Self {
            mutex: Mutex::new(ScriptedAudioProducerState {
                sample_specification: SampleSpecification::default(),
                blocks: blocks
                    .iter()
                    .map(|&(first_frame, frame_count)| ScriptedBlock {
                        first_frame,
                        frame_count,
                    })
                    .collect(),
                next_block: 0,
                end_status,
                block: Box::default(),
            }),
            wake_handler: SynchronizedWakeHandler::new(),
        })
    }

    pub fn give_more_blocks(&self, blocks: impl IntoIterator<Item = (i64, usize)>) {
        self.mutex
            .lock()
            .unwrap()
            .blocks
            .extend(blocks.into_iter().map(|(first_frame, frame_count)| ScriptedBlock {
                first_frame,
                frame_count,
            }));
        self.wake_handler.dispatch();
    }

    pub fn all_blocks_taken(&self) -> bool {
        let state = self.mutex.lock().unwrap();
        state.next_block >= state.blocks.len()
    }

    pub fn taken_block_count(&self) -> usize {
        self.mutex.lock().unwrap().next_block
    }
}

impl MediaPipelineNode for ScriptedAudioProducer {}

impl AudioProducer for ScriptedAudioProducer {
    fn start(&self) {}

    fn set_output_sample_specification(&self, sample_specification: SampleSpecification) -> ErrorOr<()> {
        self.mutex.lock().unwrap().sample_specification = sample_specification;
        Ok(())
    }

    fn peek(&self, callback: &mut dyn FnMut(AudioProducerOutput<'_>)) {
        let mut state = self.mutex.lock().unwrap();
        let state = &mut *state;
        if !state.sample_specification.is_valid() {
            callback(AudioProducerOutput {
                block: None,
                status: PipelineStatus::Pending,
                checkpoint: 0,
            });
            return;
        }
        if state.next_block >= state.blocks.len() {
            callback(AudioProducerOutput {
                block: None,
                status: state.end_status,
                checkpoint: 0,
            });
            return;
        }
        if state.block.is_empty() {
            let block = state.blocks[state.next_block];
            state
                .block
                .initialize_at_frame_index(state.sample_specification, block.first_frame, block.frame_count);
            for channel in 0..usize::from(state.block.channel_count()) {
                let data = state.block.channel_data_mut(channel);
                for (frame, sample) in data.iter_mut().enumerate() {
                    *sample = (block.first_frame + frame as i64) as f32;
                }
            }
            state
                .block
                .set_media_time_start(Duration::from_time_units(block.first_frame, 1, Self::SAMPLE_RATE));
            state.block.set_media_time_duration(Duration::from_time_units(
                block.frame_count as i64,
                1,
                Self::SAMPLE_RATE,
            ));
        }
        callback(AudioProducerOutput {
            block: Some(&state.block),
            status: PipelineStatus::HaveData,
            checkpoint: 0,
        });
    }

    fn consume(&self) {
        let mut state = self.mutex.lock().unwrap();
        state.next_block += 1;
        state.block.clear();
    }

    fn set_wake_handler(&self, handler: Option<PipelineWakeHandler>) {
        self.wake_handler.set(handler);
    }

    // The blocks are where they are, wherever playback goes.
    fn seek(&self, _: Duration) {
        self.wake_handler.dispatch();
    }
}
