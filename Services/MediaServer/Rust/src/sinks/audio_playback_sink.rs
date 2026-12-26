/*
 * Copyright (c) 2026-present, the Ladybird developers.
 * Copyright (c) 2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::sinks::audio_output_factory::AudioOutputFactory;
use crate::sinks::swap_ring::SwapRing;
use ak::error::{Error, ErrorOr};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::null_playback_stream::NullPlaybackStream;
use libaudio_rust::playback_stream::{AudioDataRequestCallback, OutputState, PlaybackStream};
use libaudio_rust::sample_specification::SampleSpecification;
use libcore_rust::event_loop_handle::{EventLoopHandle, Timer};
use libmedia_rust::audio_block::AudioBlock;
use libmedia_rust::audio_block_timing_ring::AudioBlockTimingRing;
use libmedia_rust::media_clock::MediaClock;
use libmedia_rust::media_pipeline_node::MediaPipelineNode;
use libmedia_rust::media_time::{MediaTimeProgression, MediaTimeReader, MediaTimeWriter};
use libmedia_rust::pipeline_status::{
    PipelineCheckpoint, PipelineStateChangeHandler, PipelineStatus, is_waiting_for_data, status_change_should_wake,
};
use libmedia_rust::playback_debug_info::AudioOutputDebugInfo;
use libmedia_rust::producers::audio_producer::AudioProducer;
use libmedia_rust::same_object::same_object;
use libmedia_rust::sinks::audio_output_sink::{AudioOutputErrorHandler, AudioOutputSink};
use libmedia_rust::sinks::audio_sink::AudioSink;
use libmedia_rust::synchronized_wake_handler::HandlerSlot;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

const PLAYBACK_MANAGER_DEBUG: bool = false;

// More than the stream asks for at once: 90 ms are five blocks of AAC or Opus.
const OUTPUT_BLOCK_QUEUE_CAPACITY: usize = 8;

// How far ahead a stream takes the audio that nobody hears, and how much of it at a time.
const SILENT_STREAM_LATENCY_MS: u32 = 1_000;
const SILENT_STREAM_PERIOD_MS: u32 = 500;
// The format of the silence where no device has told its own.
const SILENT_STREAM_SAMPLE_RATE: u32 = 48_000;

// For how long the clock follows an output only gradually once that has taken it over. A device may take a while to say
// exactly when its first samples are heard.
const SETTLING_TIME: Duration = Duration::from_seconds(1);
const LONGEST_START_DELAY: Duration = Duration::from_milliseconds(250);
// A device that has not opened, or asked for audio, by then is taken for none.
const DEVICE_TIME_LIMIT: Duration = Duration::from_seconds(2);
// While a film plays without a device, one is looked for again after the first time, then after twice that, and so on.
const FIRST_DEVICE_RETRY_DELAY: Duration = Duration::from_seconds(1);
const LAST_DEVICE_RETRY_DELAY: Duration = Duration::from_seconds(30);
// The clock needs the timing of every block from the one that is heard on. The usual blocks have about 1000 frames, and
// the silence after the end has 512.
const _: () =
    assert!(AudioBlockTimingRing::CAPACITY * 512 >= 48_000 * SILENT_STREAM_LATENCY_MS as usize / 1000 + OUTPUT_BLOCK_QUEUE_CAPACITY * 512);

fn audio_processor_will_enqueue(status: PipelineStatus) -> bool {
    if status == PipelineStatus::EndOfStream {
        return true;
    }
    !is_waiting_for_data(status)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamState {
    Suspended,
    // Playback is wanted, but the stream is still stopping for a seek or has yet to open. The clock holds meanwhile.
    Resuming,
    Playing,
}

struct LockedOutputThreadData {
    playback_stream: Option<Arc<dyn PlaybackStream>>,
    // What the stream's data callback is known by. A stream that another one replaced may ask once more.
    playback_stream_id: u64,
    playback_stream_is_silent: bool,
    // Since it was last resumed.
    playback_stream_has_asked_for_audio: bool,
    // The device that audio went to last, by its id.
    last_stream_heard: u64,
    // The clock went on from where another stream left it, and runs by itself until this one takes it over.
    clock_runs_without_audio: bool,
    // The stream was given audio before it could say when that is heard.
    clock_awaits_start: bool,
    // Until then, and until they agree, the clock follows the stream only gradually.
    clock_settles_until: Option<MonotonicTime>,
    last_request_fell_short: bool,
    // The first audio that the stream was given since it was last resumed: its first frame, and when it was to be heard.
    first_request: Option<(i64, MonotonicTime)>,
    // A device learns only as it plays what it holds ahead, and says until then that it plays at once. It is about as
    // late at the next start as at the last.
    device_start_delay: Duration,
    sample_specification: SampleSpecification,
    input: Option<Arc<dyn AudioProducer>>,

    blocks: SwapRing<Box<AudioBlock>, OUTPUT_BLOCK_QUEUE_CAPACITY>,
    next_frame_to_play: i64,
    time_writer: MediaTimeWriter,
    playback_rate: f32,
    // Only changed on the main thread.
    stream_state: StreamState,
    eos_media_frame_remainder: f32,

    last_pull_status: PipelineStatus,
    last_pull_checkpoint: PipelineCheckpoint,
    last_dispatched_status: PipelineStatus,
    last_dispatched_checkpoint: PipelineCheckpoint,
    last_real_data_end_in_frames: i64,

    // While the input is seeking, it still reports its state from before the seek.
    input_seek_in_flight: bool,
    waiting_for_upstream_data: bool,
    resume_from_suspension_requested: bool,
    played_out_check_requested: bool,
    output_thread_signal_count: u64,
}

impl LockedOutputThreadData {
    fn block_timings(&mut self) -> &AudioBlockTimingRing {
        self.time_writer.timing_ring()
    }
}

struct OutputThreadData {
    sink: Weak<AudioPlaybackSink>,
    main_thread_event_loop: EventLoopHandle,

    output_mutex: Mutex<LockedOutputThreadData>,
    output_condition: Condvar,

    seek_id: AtomicU32,
    audio_processor_should_exit: AtomicBool,
}

impl OutputThreadData {
    fn new(
        sink: Weak<AudioPlaybackSink>,
        main_thread_event_loop: EventLoopHandle,
        time_writer: MediaTimeWriter,
    ) -> Self {
        Self {
            sink,
            main_thread_event_loop,
            output_mutex: Mutex::new(LockedOutputThreadData {
                playback_stream: None,
                playback_stream_id: 0,
                playback_stream_is_silent: false,
                playback_stream_has_asked_for_audio: false,
                last_stream_heard: 0,
                clock_runs_without_audio: false,
                clock_awaits_start: false,
                clock_settles_until: None,
                last_request_fell_short: false,
                first_request: None,
                device_start_delay: Duration::zero(),
                sample_specification: SampleSpecification::default(),
                input: None,
                blocks: SwapRing::new(),
                next_frame_to_play: 0,
                time_writer,
                playback_rate: 1.0,
                stream_state: StreamState::Suspended,
                eos_media_frame_remainder: 0.0,
                last_pull_status: PipelineStatus::Pending,
                last_pull_checkpoint: 0,
                last_dispatched_status: PipelineStatus::Pending,
                last_dispatched_checkpoint: 0,
                last_real_data_end_in_frames: 0,
                input_seek_in_flight: false,
                waiting_for_upstream_data: false,
                resume_from_suspension_requested: false,
                played_out_check_requested: false,
                output_thread_signal_count: 0,
            }),
            output_condition: Condvar::new(),
            seek_id: AtomicU32::new(0),
            audio_processor_should_exit: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LockedOutputThreadData> {
        self.output_mutex.lock().unwrap()
    }

    fn run_audio_processor(self: &Arc<Self>) {
        let output_thread_data = self;
        let mut output_block = Box::<AudioBlock>::default();
        while !output_thread_data.audio_processor_should_exit.load(Ordering::Relaxed) {
            let mut input: Option<Arc<dyn AudioProducer>>;
            let signal_count_at_start;
            {
                let locker = output_thread_data.lock();
                input = locker.input.clone();
                signal_count_at_start = locker.output_thread_signal_count;
            }

            if let Some(input) = &input {
                let seek_id_at_probe;
                let input_seek_in_flight;
                {
                    let locker = output_thread_data.lock();
                    seek_id_at_probe = output_thread_data.seek_id.load(Ordering::SeqCst);
                    input_seek_in_flight = locker.input_seek_in_flight;
                }
                if !input_seek_in_flight {
                    let mut status = PipelineStatus::Pending;
                    let mut checkpoint: PipelineCheckpoint = 0;
                    input.peek(&mut |probe| {
                        status = probe.status;
                        checkpoint = probe.checkpoint;
                    });
                    let mut locker = output_thread_data.lock();
                    let data = &mut *locker;
                    if output_thread_data.seek_id.load(Ordering::SeqCst) == seek_id_at_probe {
                        if status == PipelineStatus::Suspended {
                            output_thread_data.handle_input_suspension_while_locked(data, seek_id_at_probe);
                        } else {
                            if audio_processor_will_enqueue(status) {
                                data.last_pull_status = status;
                                data.last_pull_checkpoint = checkpoint;
                                data.waiting_for_upstream_data = false;
                            }
                            // Nothing is pulled while the playback rate is zero, so the status is reported here.
                            if data.playback_rate == 0.0 && seek_id_at_probe != 0 {
                                data.last_pull_status = status;
                                data.last_pull_checkpoint = checkpoint;
                                output_thread_data.report_input_status_while_locked(
                                    data,
                                    status,
                                    checkpoint,
                                    seek_id_at_probe,
                                );
                            }
                        }
                    }
                }
            }

            let seek_id_at_pull;
            {
                let mut locker = output_thread_data.lock();
                if output_thread_data.audio_processor_should_exit.load(Ordering::Relaxed) {
                    break;
                }
                // A signal sent since this iteration began may have changed what the probe saw, and it will not be
                // sent again, so the input must be probed again rather than waited on.
                if locker.output_thread_signal_count != signal_count_at_start {
                    continue;
                }
                if output_thread_data.seek_id.load(Ordering::SeqCst) == 0 {
                    drop(output_thread_data.output_condition.wait(locker).unwrap());
                    continue;
                }
                if locker.input.is_none() {
                    drop(output_thread_data.output_condition.wait(locker).unwrap());
                    continue;
                }
                if locker.input_seek_in_flight {
                    drop(output_thread_data.output_condition.wait(locker).unwrap());
                    continue;
                }
                if locker.blocks.is_full() {
                    drop(output_thread_data.output_condition.wait(locker).unwrap());
                    continue;
                }
                if locker.waiting_for_upstream_data {
                    drop(output_thread_data.output_condition.wait(locker).unwrap());
                    continue;
                }
                if locker.playback_rate == 0.0 {
                    drop(output_thread_data.output_condition.wait(locker).unwrap());
                    continue;
                }
                if output_thread_data.audio_processor_should_exit.load(Ordering::Relaxed) {
                    continue;
                }
                locker.waiting_for_upstream_data = true;
                seek_id_at_pull = output_thread_data.seek_id.load(Ordering::SeqCst);
                input = locker.input.clone();
            }
            let input = input.unwrap();

            let mut status = PipelineStatus::Pending;
            let mut checkpoint: PipelineCheckpoint = 0;
            input.peek(&mut |output| {
                status = output.status;
                checkpoint = output.checkpoint;
                if status == PipelineStatus::HaveData {
                    output_block.copy_from(output.block.unwrap());
                }
            });
            if status == PipelineStatus::HaveData {
                input.consume();
            } else {
                output_block.clear();
            }

            {
                let mut locker = output_thread_data.lock();
                let data = &mut *locker;
                if output_thread_data.seek_id.load(Ordering::SeqCst) != seek_id_at_pull {
                    continue;
                }
                if status == PipelineStatus::Suspended {
                    output_thread_data.handle_input_suspension_while_locked(data, seek_id_at_pull);
                    continue;
                }
                data.last_pull_status = status;
                data.last_pull_checkpoint = checkpoint;
                if status == PipelineStatus::HaveData && output_block.end_frame_index() <= data.next_frame_to_play {
                    // The clock still passes what a stream that takes it over skips, and stops at a gap.
                    if data.clock_runs_without_audio {
                        data.block_timings().enqueue(*output_block.timing());
                    }
                    data.waiting_for_upstream_data = false;
                    continue;
                }
                if status == PipelineStatus::EndOfStream {
                    assert!(output_block.is_empty());
                    assert!(data.sample_specification.is_valid());
                    let channel_count = data.sample_specification.channel_count();
                    let frame_count = 1024usize.checked_div(usize::from(channel_count)).unwrap();
                    assert!(frame_count > 0);
                    let maybe_previous_timing = data.block_timings().latest_timing();
                    let mut first_frame_index = data.last_real_data_end_in_frames;
                    if !data.clock_runs_without_audio || maybe_previous_timing.is_none() {
                        first_frame_index = first_frame_index.max(data.next_frame_to_play);
                    }
                    if let Some(previous_timing) = &maybe_previous_timing {
                        first_frame_index = first_frame_index.max(previous_timing.end_frame_index());
                    }
                    output_block.initialize_at_frame_index(data.sample_specification, first_frame_index, frame_count);
                    for channel in 0..usize::from(output_block.channel_count()) {
                        output_block.channel_data_mut(channel).fill(0.0);
                    }

                    let sample_rate = data.sample_specification.sample_rate();
                    let media_frame_count_with_remainder =
                        (frame_count as f32 * data.playback_rate) + data.eos_media_frame_remainder;
                    let media_frame_count = media_frame_count_with_remainder as i64;
                    data.eos_media_frame_remainder = media_frame_count_with_remainder - media_frame_count as f32;
                    let mut media_time_start = Duration::from_time_units(first_frame_index, 1, sample_rate);
                    if let Some(previous_timing) = &maybe_previous_timing {
                        media_time_start = previous_timing.media_time_at_frame_index(first_frame_index);
                    }
                    output_block.set_media_time_start(media_time_start);
                    output_block.set_media_time_duration(Duration::from_time_units(media_frame_count, 1, sample_rate));
                }
                if !output_block.is_empty() {
                    assert!(audio_processor_will_enqueue(status));
                    let enqueued_block_timing = *output_block.timing();
                    data.blocks.swap_in_back(&mut output_block);
                    data.block_timings().enqueue(enqueued_block_timing);

                    if let Some(playback_stream) = &data.playback_stream {
                        playback_stream.notify_data_available();
                    }

                    if status == PipelineStatus::HaveData {
                        data.last_real_data_end_in_frames = enqueued_block_timing.end_frame_index();
                        data.eos_media_frame_remainder = 0.0;
                    }
                }

                if audio_processor_will_enqueue(status) {
                    data.waiting_for_upstream_data = false;
                }

                output_thread_data.report_input_status_while_locked(data, status, checkpoint, seek_id_at_pull);
            }
        }
    }

    fn move_output_to_playback_stream_buffer(
        &self,
        stream_id: u64,
        buffer: &mut [f32],
        buffer_starts_playing_at: MonotonicTime,
    ) -> usize {
        assert!(!buffer.is_empty());

        let mut locker = self.lock();
        let data = &mut *locker;

        if data.playback_stream_id != stream_id || data.stream_state != StreamState::Playing {
            return 0;
        }
        data.playback_stream_has_asked_for_audio = true;
        let mut heard_at = buffer_starts_playing_at;
        if data.clock_runs_without_audio && !data.playback_stream_is_silent {
            heard_at += data.device_start_delay;
        }
        // The stream takes over what belongs to the time at which it is first heard, whatever came before that.
        if data.clock_runs_without_audio {
            let Some(frame_index) = data.time_writer.output_frame_index_without_audio(heard_at) else {
                return 0;
            };
            data.next_frame_to_play = frame_index;
        }

        let first_frame_to_play = data.next_frame_to_play;
        let mut samples_written: usize = 0;
        while samples_written < buffer.len() {
            let Some(head_block) = data.blocks.front() else {
                break;
            };
            let channel_count = usize::from(head_block.channel_count());
            let block_start_frame = head_block.first_frame_index();
            let block_end_frame = block_start_frame.saturating_add(head_block.frame_count() as i64);

            if data.next_frame_to_play >= block_end_frame {
                data.blocks.advance_front();
                continue;
            }

            if data.next_frame_to_play < block_start_frame {
                let silence_samples =
                    (block_start_frame.saturating_sub(data.next_frame_to_play) as usize).wrapping_mul(channel_count);
                let samples_to_silence = silence_samples.min(buffer.len().wrapping_sub(samples_written));
                buffer[samples_written..samples_written.wrapping_add(samples_to_silence)].fill(0.0);
                samples_written = samples_written.wrapping_add(samples_to_silence);
                data.next_frame_to_play = data
                    .next_frame_to_play
                    .saturating_add(samples_to_silence.checked_div(channel_count).unwrap() as i64);
                continue;
            }

            let offset_in_head_frames = data.next_frame_to_play.saturating_sub(block_start_frame) as usize;
            let samples_to_copy = head_block.copy_to_interleaved(&mut buffer[samples_written..], offset_in_head_frames);

            samples_written = samples_written.wrapping_add(samples_to_copy);
            data.next_frame_to_play = data
                .next_frame_to_play
                .saturating_add(samples_to_copy.checked_div(channel_count).unwrap() as i64);

            if offset_in_head_frames
                .wrapping_mul(channel_count)
                .wrapping_add(samples_to_copy)
                == head_block.sample_count()
            {
                data.blocks.advance_front();
            }
        }

        if samples_written > 0 || data.clock_awaits_start {
            // The clock holds while the device starts, for as long as that takes, and begins with the sound. That may be
            // all there is, and the request that tells of its start then gets nothing.
            data.clock_awaits_start = !data.clock_runs_without_audio
                && data.playback_stream.as_ref().is_some_and(|stream| !stream.has_started());
            if !data.clock_awaits_start {
                self.anchor_clock_while_locked(data, heard_at, first_frame_to_play);
            }
        }
        if samples_written > 0 {
            Self::learn_device_start_delay_while_locked(data, buffer_starts_playing_at, first_frame_to_play);
            data.last_request_fell_short = samples_written < buffer.len();
            data.last_stream_heard = stream_id;
        }

        self.request_played_out_check_if_needed_while_locked(data);

        self.signal_output_thread_while_locked(data);
        samples_written
    }

    fn learn_device_start_delay_while_locked(
        data: &mut LockedOutputThreadData,
        buffer_starts_playing_at: MonotonicTime,
        first_frame_to_play: i64,
    ) {
        if data.playback_stream_is_silent {
            return;
        }
        let Some((first_frame, first_heard_at)) = data.first_request else {
            data.first_request = Some((first_frame_to_play, buffer_starts_playing_at));
            return;
        };
        if buffer_starts_playing_at - first_heard_at > SETTLING_TIME {
            return;
        }
        let played = Duration::from_time_units(
            first_frame_to_play.saturating_sub(first_frame),
            1,
            data.sample_specification.sample_rate(),
        );
        let delay = buffer_starts_playing_at - first_heard_at - played;
        if !delay.is_negative() && delay <= LONGEST_START_DELAY {
            data.device_start_delay = delay;
        }
    }

    fn anchor_clock_while_locked(
        &self,
        data: &mut LockedOutputThreadData,
        buffer_starts_playing_at: MonotonicTime,
        first_frame_to_play: i64,
    ) {
        let sample_rate = data.sample_specification.sample_rate();
        if data.clock_runs_without_audio {
            data.clock_runs_without_audio = false;
            data.clock_settles_until = Some(buffer_starts_playing_at + SETTLING_TIME);
        } else if let Some(settles_until) = data.clock_settles_until {
            // Once there was nothing left to be heard the clock stopped, and goes on when the audio does.
            let ran_dry = data.last_request_fell_short
                && data
                    .time_writer
                    .expected_time_of_output_frame(first_frame_to_play)
                    .is_none_or(|expected_time| expected_time < MonotonicTime::now());
            if !ran_dry {
                let agrees =
                    data.time_writer
                        .settle_audio_anchor(buffer_starts_playing_at, first_frame_to_play, sample_rate);
                if agrees && buffer_starts_playing_at >= settles_until {
                    data.clock_settles_until = None;
                }
                return;
            }
            data.clock_settles_until = None;
        }
        data.time_writer.refresh_audio_anchor(
            buffer_starts_playing_at,
            first_frame_to_play,
            sample_rate,
            MediaTimeProgression::Advancing,
        );
    }

    fn hold_clock_at_played_frame_while_locked(
        &self,
        data: &mut LockedOutputThreadData,
        time_reader: &MediaTimeReader,
    ) -> i64 {
        let now = MonotonicTime::now();
        let played_frame = time_reader
            .output_frame_index(now)
            .unwrap_or(data.next_frame_to_play)
            .min(data.next_frame_to_play);
        let mut progression = MediaTimeProgression::Resuming;
        if data.stream_state == StreamState::Suspended {
            progression = MediaTimeProgression::Stopped;
        }
        data.time_writer
            .refresh_audio_anchor(now, played_frame, data.sample_specification.sample_rate(), progression);
        played_frame
    }

    fn handle_input_suspension_while_locked(self: &Arc<Self>, data: &mut LockedOutputThreadData, seek_id: u32) {
        data.blocks.clear();
        data.last_real_data_end_in_frames = data.next_frame_to_play;
        data.waiting_for_upstream_data = true;

        data.last_pull_status = PipelineStatus::Suspended;
        let (status, checkpoint) = (data.last_pull_status, data.last_pull_checkpoint);
        self.dispatch_state_if_changed(data, status, checkpoint, seek_id);
        self.request_resume_from_suspension_while_locked(data);
    }

    fn request_resume_from_suspension_while_locked(&self, data: &mut LockedOutputThreadData) {
        if data.resume_from_suspension_requested {
            return;
        }
        data.resume_from_suspension_requested = true;
        let sink = self.sink.clone();
        self.main_thread_event_loop.deferred_invoke(move || {
            if let Some(strong_sink) = sink.upgrade() {
                strong_sink.resume_input_from_suspension();
            }
        });
    }

    fn request_played_out_check_if_needed_while_locked(&self, data: &mut LockedOutputThreadData) {
        if !is_waiting_for_data(data.last_pull_status) {
            return;
        }
        if data.last_pull_status == data.last_dispatched_status
            && data.last_pull_checkpoint == data.last_dispatched_checkpoint
        {
            return;
        }
        if data.next_frame_to_play < data.last_real_data_end_in_frames {
            return;
        }
        if data.played_out_check_requested {
            return;
        }
        data.played_out_check_requested = true;
        let sink = self.sink.clone();
        self.main_thread_event_loop.deferred_invoke(move || {
            if let Some(strong_sink) = sink.upgrade() {
                strong_sink.dispatch_waiting_status_once_played_out();
            }
        });
    }

    // The input is to be sought before anything is taken from it again.
    fn start_input_over_at_frame_while_locked(&self, data: &mut LockedOutputThreadData, output_frame: i64) {
        self.seek_id.fetch_add(1, Ordering::SeqCst);
        // Discard the stale output ring; upstream no longer signals the move in-band.
        data.blocks.clear();
        data.next_frame_to_play = output_frame;
        data.last_real_data_end_in_frames = output_frame;
        data.eos_media_frame_remainder = 0.0;
        data.last_pull_status = PipelineStatus::Pending;
        data.last_dispatched_status = PipelineStatus::Pending;
        data.played_out_check_requested = false;
        data.waiting_for_upstream_data = true;
        data.input_seek_in_flight = data.input.is_some();
    }

    fn signal_output_thread_while_locked(&self, data: &mut LockedOutputThreadData) {
        data.output_thread_signal_count = data.output_thread_signal_count.wrapping_add(1);
        self.output_condition.notify_all();
    }

    fn report_input_status_while_locked(
        self: &Arc<Self>,
        data: &mut LockedOutputThreadData,
        status: PipelineStatus,
        checkpoint: PipelineCheckpoint,
        seek_id: u32,
    ) {
        if is_waiting_for_data(status) {
            // The output may run dry due to the input running slightly behind our playback rate, so we need to start
            // the timer here as well to ensure that it triggers even if the PlaybackStream goes idle due to underrun.
            self.request_played_out_check_if_needed_while_locked(data);
            return;
        }
        if !status_change_should_wake(data.last_dispatched_status, status) {
            return;
        }
        self.dispatch_state_if_changed(data, status, checkpoint, seek_id);
    }

    fn dispatch_state_if_changed(
        self: &Arc<Self>,
        data: &mut LockedOutputThreadData,
        status: PipelineStatus,
        checkpoint: PipelineCheckpoint,
        seek_id: u32,
    ) {
        if status == data.last_dispatched_status && checkpoint == data.last_dispatched_checkpoint {
            return;
        }
        data.last_dispatched_status = status;
        data.last_dispatched_checkpoint = checkpoint;
        let output_thread_data = self.clone();
        self.main_thread_event_loop.deferred_invoke(move || {
            if output_thread_data.seek_id.load(Ordering::SeqCst) != seek_id {
                return;
            }
            let Some(sink) = output_thread_data.sink.upgrade() else {
                return;
            };
            if let Some(on_state_changed) = sink.on_state_changed.lock().unwrap().as_mut() {
                on_state_changed(status, checkpoint);
            }
        });
    }
}

#[derive(Clone)]
struct Output {
    stream: Arc<dyn PlaybackStream>,
    stream_id: u64,
    is_silent: bool,
}

struct MainThreadData {
    started: bool,
    playing: bool,
    volume: f64,

    next_stream_id: u64,
    // Kept suspended while a silent stream plays in its place.
    device: Option<Output>,
    // Of the device that is being opened.
    opening_stream_id: Option<u64>,
    device_retry_delay: Duration,
    waits_to_retry_device: bool,
    reported_missing_device: bool,

    seek_target_awaiting_discard: Option<Duration>,
}

pub struct AudioPlaybackSink {
    weak_self: Weak<AudioPlaybackSink>,

    main_thread_event_loop: EventLoopHandle,
    on_state_changed: Mutex<Option<PipelineStateChangeHandler>>,
    on_audio_output_error: HandlerSlot<AudioOutputErrorHandler>,
    output_factory: Arc<AudioOutputFactory>,

    main_thread_data: Mutex<MainThreadData>,

    output_thread_data: Arc<OutputThreadData>,
    played_out_timer: Timer,
    device_limit_timer: Timer,
    device_retry_timer: Timer,
    time_reader: Mutex<MediaTimeReader>,
}

impl AudioPlaybackSink {
    pub fn try_create(
        main_thread_event_loop: EventLoopHandle,
        on_state_changed: Option<PipelineStateChangeHandler>,
        output_factory: Arc<AudioOutputFactory>,
    ) -> ErrorOr<Arc<AudioPlaybackSink>> {
        let time_writer = MediaTimeWriter::create()?;
        let time_reader = MediaTimeReader::create(time_writer.duplicate_buffer()?)?;
        let sink = Arc::new_cyclic(|weak_sink: &Weak<AudioPlaybackSink>| {
            let output_thread_data = Arc::new(OutputThreadData::new(
                weak_sink.clone(),
                main_thread_event_loop.clone(),
                time_writer,
            ));
            AudioPlaybackSink::new(
                weak_sink.clone(),
                main_thread_event_loop,
                output_thread_data,
                time_reader,
                on_state_changed,
                output_factory,
            )
        });

        let output_thread_data = sink.output_thread_data.clone();
        std::thread::Builder::new()
            .name("Audio Processor".into())
            .spawn(move || output_thread_data.run_audio_processor())?;

        Ok(sink)
    }

    fn new(
        weak_self: Weak<AudioPlaybackSink>,
        main_thread_event_loop: EventLoopHandle,
        output_thread_data: Arc<OutputThreadData>,
        time_reader: MediaTimeReader,
        on_state_changed: Option<PipelineStateChangeHandler>,
        output_factory: Arc<AudioOutputFactory>,
    ) -> Self {
        let create_timer = |on_timeout: fn(&AudioPlaybackSink)| {
            let weak_sink = weak_self.clone();
            Timer::create_single_shot(main_thread_event_loop.clone(), Duration::zero(), move || {
                if let Some(sink) = weak_sink.upgrade() {
                    on_timeout(&sink);
                }
            })
        };
        let played_out_timer = create_timer(AudioPlaybackSink::dispatch_waiting_status_once_played_out);
        let device_limit_timer = create_timer(AudioPlaybackSink::play_on_if_nothing_took_the_clock_over);
        let device_retry_timer = create_timer(AudioPlaybackSink::look_for_device_again);
        Self {
            weak_self,
            main_thread_event_loop,
            on_state_changed: Mutex::new(on_state_changed),
            on_audio_output_error: HandlerSlot::new(),
            output_factory,
            main_thread_data: Mutex::new(MainThreadData {
                started: false,
                playing: false,
                volume: 1.0,
                next_stream_id: 1,
                device: None,
                opening_stream_id: None,
                device_retry_delay: FIRST_DEVICE_RETRY_DELAY,
                waits_to_retry_device: false,
                reported_missing_device: false,
                seek_target_awaiting_discard: None,
            }),
            output_thread_data,
            played_out_timer,
            device_limit_timer,
            device_retry_timer,
            time_reader: Mutex::new(time_reader),
        }
    }

    fn main_thread_data(&self) -> MutexGuard<'_, MainThreadData> {
        self.main_thread_data.lock().unwrap()
    }

    fn current_time(&self) -> Duration {
        self.time_reader.lock().unwrap().current_time()
    }

    fn seek_target_awaiting_discard(&self) -> Option<Duration> {
        self.main_thread_data().seek_target_awaiting_discard
    }

    fn dispatch_audio_output_error(&self, error: Error) {
        self.on_audio_output_error.call(|handler| handler(error));
    }

    // A stream may complete a request on any thread. The sink is let go of on the main thread.
    fn release_on_main_thread(sink: Arc<AudioPlaybackSink>, stream: Arc<dyn PlaybackStream>) {
        let main_thread_event_loop = sink.main_thread_event_loop.clone();
        main_thread_event_loop.deferred_invoke(move || {
            drop(stream);
            drop(sink);
        });
    }

    fn take_stream_id(&self) -> u64 {
        let mut main_thread_data = self.main_thread_data();
        let stream_id = main_thread_data.next_stream_id;
        main_thread_data.next_stream_id = stream_id.wrapping_add(1);
        stream_id
    }

    fn has_playback_stream(&self) -> bool {
        self.output_thread_data.lock().playback_stream.is_some()
    }

    fn open_device(&self) {
        let stream_id = self.take_stream_id();
        self.main_thread_data().opening_stream_id = Some(stream_id);
        self.device_limit_timer.restart_with_interval(DEVICE_TIME_LIMIT);

        // Longer than what Web Audio asks for (100 ms): nobody waits to hear what a film plays next, so the device, the
        // server and this process may all wake less often for it. The clock follows what the device played, a pause or
        // seek discards the rest, and the server gives it its volume.
        let target_latency_ms: u32 = 400;

        let sink = self.weak_self.upgrade().unwrap();
        self.output_factory.open_output(
            OutputState::Suspended,
            target_latency_ms,
            self.data_callback(stream_id),
            Box::new(move |result| sink.device_has_opened(stream_id, result)),
        );
    }

    fn device_has_opened(&self, stream_id: u64, result: ErrorOr<Arc<dyn PlaybackStream>>) {
        {
            let mut main_thread_data = self.main_thread_data();
            if main_thread_data.opening_stream_id != Some(stream_id) {
                return;
            }
            main_thread_data.opening_stream_id = None;
        }
        let is_first_stream = !self.has_playback_stream();
        let stream = match result {
            Ok(stream) => stream,
            Err(error) if is_first_stream => {
                self.main_thread_data().started = false;
                self.dispatch_audio_output_error(error);
                return;
            }
            Err(error) => {
                self.device_is_missing(&format!("{error}"));
                return;
            }
        };
        if !stream.plays_to_a_device() {
            if is_first_stream {
                self.play_into_first_stream(self.create_silent_stream(stream.sample_specification()));
            }
            self.device_is_missing("none opened");
            return;
        }

        let weak_self = self.weak_self.clone();
        stream.set_on_output_lost(Some(Box::new(move || {
            if let Some(sink) = weak_self.upgrade() {
                sink.device_is_lost(stream_id);
            }
        })));
        let device = Output {
            stream: stream.clone(),
            stream_id,
            is_silent: false,
        };
        let volume;
        {
            let mut main_thread_data = self.main_thread_data();
            volume = main_thread_data.volume;
            main_thread_data.reported_missing_device = false;
            main_thread_data.device = Some(device.clone());
        }
        stream.set_volume(volume, Box::new(|_| {}));
        if !is_first_stream {
            self.change_playback_stream_if_needed();
        } else if volume == 0.0 {
            self.play_into_first_stream(self.create_silent_stream(stream.sample_specification()));
        } else {
            self.play_into_first_stream(device);
        }
    }

    fn data_callback(&self, stream_id: u64) -> AudioDataRequestCallback {
        let output_thread_data = self.output_thread_data.clone();
        Box::new(
            move |buffer: &mut [f32], buffer_starts_playing_at: MonotonicTime| -> usize {
                output_thread_data.move_output_to_playback_stream_buffer(stream_id, buffer, buffer_starts_playing_at)
            },
        )
    }

    // What plays while nothing is to be heard, or nothing is there to hear it with.
    //
    // A film without sound still runs by the clock of its audio. A device, or what stands in for one in the AudioServer,
    // takes the samples a few milliseconds at a time, through several threads of two processes. Here they are taken a few
    // times a second instead, and the clock is computed between those times as it always is.
    fn create_silent_stream(&self, sample_specification: SampleSpecification) -> Output {
        let stream_id = self.take_stream_id();
        let stream = NullPlaybackStream::create_with_period(
            sample_specification,
            OutputState::Suspended,
            SILENT_STREAM_LATENCY_MS,
            SILENT_STREAM_PERIOD_MS,
            self.data_callback(stream_id),
        );
        Output {
            stream,
            stream_id,
            is_silent: true,
        }
    }

    fn give_input_the_format_of(&self, stream: &Arc<dyn PlaybackStream>) -> bool {
        let sample_specification = stream.sample_specification();
        let input = self.output_thread_data.lock().input.clone();
        if let Some(input) = &input
            && let Err(error) = input.set_output_sample_specification(sample_specification)
        {
            {
                let mut main_thread_data = self.main_thread_data();
                main_thread_data.started = false;
                main_thread_data.device = None;
            }
            self.dispatch_audio_output_error(error);
            return false;
        }
        self.output_thread_data.lock().sample_specification = sample_specification;
        true
    }

    fn play_into_first_stream(&self, output: Output) {
        if !self.give_input_the_format_of(&output.stream) {
            return;
        }
        let input;
        {
            let mut locker = self.output_thread_data.lock();
            assert!(locker.playback_stream.is_none());
            locker.playback_stream = Some(output.stream);
            locker.playback_stream_id = output.stream_id;
            locker.playback_stream_is_silent = output.is_silent;
            input = locker.input.clone();
        }

        let seek_target_awaiting_discard = self.main_thread_data().seek_target_awaiting_discard.take();
        if let Some(seek_target_awaiting_discard) = seek_target_awaiting_discard {
            self.seek(seek_target_awaiting_discard);
            if let Some(input) = &input {
                input.start();
            }
            return;
        }

        if let Some(input) = &input {
            input.seek(self.current_time());
            input.start();
        }

        {
            let mut locker = self.output_thread_data.lock();
            self.output_thread_data.seek_id.fetch_add(1, Ordering::SeqCst);
            self.output_thread_data.signal_output_thread_while_locked(&mut locker);
        }

        self.update_playback_stream_state();
    }

    // Plays into the device if there is one and something is to be heard, and into a silent stream otherwise.
    fn change_playback_stream_if_needed(&self) {
        let (plays_silently, sample_specification) = {
            let locker = self.output_thread_data.lock();
            if locker.playback_stream.is_none() {
                return;
            }
            (locker.playback_stream_is_silent, locker.sample_specification)
        };
        let audible_output = {
            let main_thread_data = self.main_thread_data();
            main_thread_data
                .device
                .clone()
                .filter(|_| main_thread_data.volume != 0.0)
        };
        match audible_output {
            Some(device) if plays_silently => self.change_playback_stream(device),
            None if !plays_silently => self.change_playback_stream(self.create_silent_stream(sample_specification)),
            _ => {}
        }
    }

    // The clock goes on from where the old stream leaves it, at the rate that it had there. Beside it the new stream
    // starts at once, with the audio that belongs to the time at which it is first heard, and then takes the clock over.
    fn change_playback_stream(&self, output: Output) {
        let stream = output.stream;
        let seek_target_awaiting_discard = self.main_thread_data().seek_target_awaiting_discard.take();
        let has_other_format;
        let clock_runs;
        let old_stream;
        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            clock_runs = seek_target_awaiting_discard.is_none() && self.let_clock_run_without_audio_while_locked(data);
            if !clock_runs {
                data.stream_state = StreamState::Suspended;
            }
            has_other_format = data.sample_specification != stream.sample_specification();
            old_stream = data.playback_stream.replace(stream.clone());
            data.playback_stream_id = output.stream_id;
            data.playback_stream_is_silent = output.is_silent;
            data.clock_settles_until = None;
            // Nothing in the old format is taken from the input from here on.
            self.output_thread_data.seek_id.fetch_add(1, Ordering::SeqCst);
            data.blocks.clear();
            data.input_seek_in_flight = data.input.is_some();
        }
        if let Some(old_stream) = old_stream {
            old_stream.discard_buffer_and_suspend(Box::new(|_| {}));
        }
        let time = self.current_time();
        if has_other_format && !self.give_input_the_format_of(&stream) {
            return;
        }
        if !clock_runs {
            self.seek(seek_target_awaiting_discard.unwrap_or(time));
            return;
        }
        self.seek_input_to_clock_that_runs_without_audio();
        self.resume_playback_stream();
    }

    // Returns whether the clock runs. It holds while playback has yet to begin, and where the film has run out of data.
    fn let_clock_run_without_audio_while_locked(&self, data: &mut LockedOutputThreadData) -> bool {
        if data.clock_runs_without_audio {
            data.stream_state = StreamState::Resuming;
            return true;
        }
        if data.stream_state != StreamState::Playing {
            return false;
        }
        let now = MonotonicTime::now();
        let time_reader = self.time_reader.lock().unwrap();
        let time = time_reader.current_time_at(now);
        if time_reader.monotonic_time_of(time).is_none() {
            return false;
        }
        let has_run_out_of_data = data.last_pull_status != PipelineStatus::EndOfStream
            && time_reader
                .output_frame_index(now)
                .is_none_or(|frame_index| frame_index >= data.last_real_data_end_in_frames);
        if has_run_out_of_data {
            return false;
        }
        data.time_writer
            .publish_monotonic_anchor(now, time, data.playback_rate, MediaTimeProgression::Advancing);
        data.clock_runs_without_audio = true;
        data.stream_state = StreamState::Resuming;
        true
    }

    // The stream skips what the clock has passed by the time that the stream is heard. Returns whether the clock runs
    // without audio: the stream may take it over at any time.
    fn seek_input_to_clock_that_runs_without_audio(&self) -> bool {
        let input;
        let time;
        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            let Some(time_of_clock) = data.time_writer.media_time_without_audio(MonotonicTime::now()) else {
                return false;
            };
            time = time_of_clock;
            let frame_index = time.to_time_units(1, data.sample_specification.sample_rate());
            self.output_thread_data
                .start_input_over_at_frame_while_locked(data, frame_index);
            data.block_timings().clear();
            input = data.input.clone();
        }
        self.played_out_timer.stop();
        let Some(input) = input else {
            return true;
        };
        input.seek(time);

        let mut locker = self.output_thread_data.lock();
        locker.input_seek_in_flight = false;
        self.output_thread_data.signal_output_thread_while_locked(&mut locker);
        true
    }

    // Holding the clock only makes sense while the film itself has no data.
    fn play_on_if_nothing_took_the_clock_over(&self) {
        let (is_opening, device_stream_id) = {
            let main_thread_data = self.main_thread_data();
            (
                main_thread_data.opening_stream_id.is_some(),
                main_thread_data.device.as_ref().map(|device| device.stream_id),
            )
        };
        if is_opening {
            // It may still open.
            self.report_missing_device("still opening");
            if !self.has_playback_stream() {
                let sample_specification = SampleSpecification::new(SILENT_STREAM_SAMPLE_RATE, ChannelMap::stereo());
                self.play_into_first_stream(self.create_silent_stream(sample_specification));
                return;
            }
        }
        let playback_stream_id;
        {
            let locker = self.output_thread_data.lock();
            if locker.stream_state != StreamState::Playing {
                return;
            }
            if locker.playback_stream_has_asked_for_audio {
                if !locker.clock_runs_without_audio {
                    return;
                }
                drop(locker);
                self.seek(self.current_time());
                return;
            }
            playback_stream_id = locker.playback_stream_id;
        }
        if device_stream_id == Some(playback_stream_id) {
            self.main_thread_data().device = None;
            self.change_playback_stream_if_needed();
            self.device_is_missing("asks for nothing");
        }
    }

    fn device_is_missing(&self, cause: &str) {
        self.report_missing_device(cause);
        let delay;
        {
            let mut main_thread_data = self.main_thread_data();
            delay = main_thread_data.device_retry_delay;
            main_thread_data.device_retry_delay = (delay + delay).min(LAST_DEVICE_RETRY_DELAY);
            main_thread_data.waits_to_retry_device = true;
        }
        self.device_retry_timer.restart_with_interval(delay);
    }

    fn report_missing_device(&self, cause: &str) {
        if std::mem::replace(&mut self.main_thread_data().reported_missing_device, true) {
            return;
        }
        ak::dbgln!("AUDIO OUTPUT NONE CAUSE={cause}: a film plays on without sound, and looks for one again");
    }

    fn look_for_device_again(&self) {
        self.main_thread_data().waits_to_retry_device = false;
        self.open_device_if_one_is_missed();
    }

    // Nobody misses a device while nothing plays or is to be heard. The next to play or to be heard looks for one.
    fn open_device_if_one_is_missed(&self) {
        {
            let main_thread_data = self.main_thread_data();
            if !main_thread_data.started
                || !main_thread_data.playing
                || main_thread_data.volume == 0.0
                || main_thread_data.device.is_some()
                || main_thread_data.opening_stream_id.is_some()
                || main_thread_data.waits_to_retry_device
            {
                return;
            }
        }
        if self.has_playback_stream() {
            self.open_device();
        }
    }

    fn device_is_lost(&self, stream_id: u64) {
        let lost_device;
        {
            let mut main_thread_data = self.main_thread_data();
            if main_thread_data
                .device
                .as_ref()
                .is_none_or(|device| device.stream_id != stream_id)
            {
                return;
            }
            lost_device = main_thread_data.device.take();
        }
        if PLAYBACK_MANAGER_DEBUG {
            ak::dbgln!(
                "AudioPlaybackSink({:p}): The audio output is gone; opening a new one",
                std::ptr::from_ref(self)
            );
        }
        drop(lost_device);
        self.change_playback_stream_if_needed();

        // One that goes away again before anything was heard is not opened over and over.
        let device_was_heard = self.output_thread_data.lock().last_stream_heard == stream_id;
        let opens_at_once;
        {
            let mut main_thread_data = self.main_thread_data();
            opens_at_once = device_was_heard || main_thread_data.device_retry_delay == FIRST_DEVICE_RETRY_DELAY;
            if opens_at_once {
                main_thread_data.device_retry_delay = FIRST_DEVICE_RETRY_DELAY + FIRST_DEVICE_RETRY_DELAY;
            }
        }
        if opens_at_once {
            self.open_device();
        } else {
            self.device_is_missing("lost before it was heard");
        }
    }

    fn dispatch_waiting_status_once_played_out(&self) {
        let output_thread_data = &self.output_thread_data;
        let mut locker = output_thread_data.lock();
        let data = &mut *locker;
        if data.playback_stream.is_none() || !data.sample_specification.is_valid() {
            return;
        }
        if self.seek_target_awaiting_discard().is_some() {
            return;
        }

        if !data.played_out_check_requested {
            return;
        }
        let status = data.last_pull_status;
        if !is_waiting_for_data(status) || data.next_frame_to_play < data.last_real_data_end_in_frames {
            data.played_out_check_requested = false;
            return;
        }

        // Until a buffer has anchored the clock, nothing has been written that could still be playing.
        let played_frame_index = self
            .time_reader
            .lock()
            .unwrap()
            .output_frame_index(MonotonicTime::now())
            .unwrap_or(data.next_frame_to_play);
        let frames_until_played_out = data.last_real_data_end_in_frames.saturating_sub(played_frame_index);
        if frames_until_played_out > 0 {
            // The played position only advances while the stream is playing, and resuming the stream checks again.
            // Timers are imprecise, so this may fire early, in which case it waits for the remainder.
            if data.stream_state == StreamState::Playing {
                let delay =
                    Duration::from_time_units(frames_until_played_out, 1, data.sample_specification.sample_rate());
                self.played_out_timer.start_with_interval(delay);
            }
            return;
        }

        data.played_out_check_requested = false;
        let checkpoint = data.last_pull_checkpoint;
        let seek_id = output_thread_data.seek_id.load(Ordering::SeqCst);
        output_thread_data.dispatch_state_if_changed(data, status, checkpoint, seek_id);
    }

    fn resume_input_from_suspension(&self) {
        {
            let mut locker = self.output_thread_data.lock();
            locker.resume_from_suspension_requested = false;
            if locker.last_pull_status != PipelineStatus::Suspended {
                return;
            }
        }
        if !self.main_thread_data().playing {
            return;
        }

        // Seeking realigns our output frame indices with the media time that the reseeked chain will produce.
        if PLAYBACK_MANAGER_DEBUG {
            ak::dbgln!(
                "AudioPlaybackSink({:p}): Resuming the suspended input",
                std::ptr::from_ref(self)
            );
        }
        if self.seek_input_to_clock_that_runs_without_audio() {
            return;
        }
        self.seek(self.current_time());
    }

    fn playback_is_wanted_while_locked(&self, data: &LockedOutputThreadData) -> bool {
        self.main_thread_data().playing && data.playback_rate != 0.0
    }

    fn playback_is_wanted(&self) -> bool {
        self.playback_is_wanted_while_locked(&self.output_thread_data.lock())
    }

    fn set_stream_state(&self, state: StreamState) {
        let mut locker = self.output_thread_data.lock();
        locker.stream_state = state;
    }

    fn update_playback_stream_state(&self) {
        if !self.playback_is_wanted() {
            self.pause_playback_stream();
            return;
        }
        if self.seek_target_awaiting_discard().is_some() || self.output_thread_data.lock().playback_stream.is_none() {
            self.hold_clock_until_stream_can_resume();
            return;
        }
        self.resume_playback_stream();
    }

    fn hold_clock_until_stream_can_resume(&self) {
        let mut locker = self.output_thread_data.lock();
        let data = &mut *locker;
        if data.stream_state == StreamState::Resuming {
            return;
        }
        // Only a seek stops a playing stream for playback that is still wanted, and it changes the state itself.
        assert!(data.stream_state == StreamState::Suspended);
        data.stream_state = StreamState::Resuming;
        if data.sample_specification.is_valid() {
            let _ = self
                .output_thread_data
                .hold_clock_at_played_frame_while_locked(data, &self.time_reader.lock().unwrap());
        }
    }

    fn playback_stream_is_current(&self, stream_id: u64) -> bool {
        self.output_thread_data.lock().playback_stream_id == stream_id
    }

    fn resume_playback_stream(&self) {
        let stream;
        let stream_id;
        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            if data.stream_state == StreamState::Playing {
                return;
            }
            let Some(playback_stream) = &data.playback_stream else {
                return;
            };
            stream = playback_stream.clone();

            if PLAYBACK_MANAGER_DEBUG {
                ak::dbgln!(
                    "AudioPlaybackSink({:p}): Resuming the playback stream",
                    std::ptr::from_ref(self)
                );
            }
            stream_id = data.playback_stream_id;
            data.playback_stream_has_asked_for_audio = false;
            data.last_request_fell_short = false;
            data.first_request = None;
            data.stream_state = StreamState::Playing;
            if !data.clock_runs_without_audio {
                data.time_writer.refresh_audio_anchor(
                    MonotonicTime::now(),
                    data.next_frame_to_play,
                    data.sample_specification.sample_rate(),
                    MediaTimeProgression::Resuming,
                );
            }
        }
        self.device_limit_timer.restart_with_interval(DEVICE_TIME_LIMIT);
        let sink = self.weak_self.upgrade().unwrap();
        let resumed_stream = stream.clone();
        stream.resume(Box::new(move |result| {
            let stream = resumed_stream;
            if let Err(error) = result {
                ak::warnln!("Unexpected error while resuming AudioPlaybackSink: {error}");
                AudioPlaybackSink::release_on_main_thread(sink, stream);
                return;
            }
            let main_thread_event_loop = sink.main_thread_event_loop.clone();
            main_thread_event_loop.deferred_invoke(move || {
                drop(stream);
                if !sink.playback_stream_is_current(stream_id) {
                    return;
                }
                if PLAYBACK_MANAGER_DEBUG {
                    ak::dbgln!("AudioPlaybackSink({:p}): Playback stream resumed", Arc::as_ptr(&sink));
                }
                sink.dispatch_waiting_status_once_played_out();
            });
        }));
    }

    fn pause_playback_stream(&self) {
        // No stream plays what the clock shows, so there is nothing to ask one for: this only stops the clock there.
        if self.output_thread_data.lock().clock_runs_without_audio {
            self.seek(self.current_time());
            return;
        }
        let stream_id;
        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            if data.stream_state == StreamState::Suspended {
                return;
            }

            // A stream that is not playing is already stopped or stopping, so only the clock changes from holding to
            // stopped.
            if data.stream_state == StreamState::Resuming {
                data.stream_state = StreamState::Suspended;
                if data.sample_specification.is_valid() {
                    let _ = self
                        .output_thread_data
                        .hold_clock_at_played_frame_while_locked(data, &self.time_reader.lock().unwrap());
                }
                return;
            }
            if data.playback_stream.is_none() {
                return;
            }
            stream_id = data.playback_stream_id;
        }

        if PLAYBACK_MANAGER_DEBUG {
            ak::dbgln!(
                "AudioPlaybackSink({:p}): Discarding and suspending the playback stream",
                std::ptr::from_ref(self)
            );
        }
        self.set_stream_state(StreamState::Suspended);
        let stream = self.output_thread_data.lock().playback_stream.clone().unwrap();
        let sink = self.weak_self.upgrade().unwrap();
        let discarded_stream = stream.clone();
        stream.discard_buffer_and_suspend(Box::new(move |result| {
            let stream = discarded_stream;
            if let Err(error) = result {
                ak::warnln!("Unexpected error while pausing AudioPlaybackSink: {error}");
                AudioPlaybackSink::release_on_main_thread(sink, stream);
                return;
            }
            // The frames the stream still held were never heard, so the clock stops where the device got to and the
            // input is read again from there.
            let played_frame;
            {
                let mut locker = sink.output_thread_data.lock();
                let data = &mut *locker;
                if data.playback_stream_id != stream_id || data.clock_runs_without_audio {
                    drop(locker);
                    AudioPlaybackSink::release_on_main_thread(sink, stream);
                    return;
                }
                played_frame = sink
                    .output_thread_data
                    .hold_clock_at_played_frame_while_locked(data, &sink.time_reader.lock().unwrap());
            }
            let main_thread_event_loop = sink.main_thread_event_loop.clone();
            main_thread_event_loop.deferred_invoke(move || {
                drop(stream);
                if !sink.playback_stream_is_current(stream_id)
                    || sink.seek_target_awaiting_discard().is_some()
                    || sink.output_thread_data.lock().clock_runs_without_audio
                {
                    return;
                }
                sink.reseek_input_continuing_at_output_frame(Some(played_frame));
            });
        }));
    }

    pub fn reseek_input_continuing_at_output_frame(&self, continue_at_output_frame: Option<i64>) {
        let input;
        let mut timestamp;
        let output_frame;
        self.played_out_timer.stop();
        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            // Without a playback stream, the input will be seeked once the stream is created.
            if data.input.is_none() || data.playback_stream.is_none() {
                return;
            }
            input = data.input.clone().unwrap();

            output_frame = continue_at_output_frame.unwrap_or(data.next_frame_to_play);
            timestamp = Duration::from_time_units(output_frame, 1, data.sample_specification.sample_rate());
            if let Some(timing) = data.block_timings().find_timing_for_frame_index(output_frame) {
                timestamp = timing.media_time_at_frame_index(output_frame);
            }

            self.output_thread_data
                .start_input_over_at_frame_while_locked(data, output_frame);
            self.output_thread_data.signal_output_thread_while_locked(data);
        }

        input.seek_continuing_at_output_frame(timestamp, output_frame);

        let mut locker = self.output_thread_data.lock();
        locker.input_seek_in_flight = false;
        self.output_thread_data.signal_output_thread_while_locked(&mut locker);
    }
}

impl Drop for AudioPlaybackSink {
    fn drop(&mut self) {
        let input;
        // The stream's data callback keeps the output thread data alive, so the two would keep each other going.
        let playback_stream;
        {
            let mut locker = self.output_thread_data.lock();
            input = locker.input.take();
            playback_stream = locker.playback_stream.take();
            self.output_thread_data
                .audio_processor_should_exit
                .store(true, Ordering::Relaxed);
            self.output_thread_data.signal_output_thread_while_locked(&mut locker);
        }
        if let Some(input) = &input {
            input.set_wake_handler(None);
        }
        drop(playback_stream);
    }
}

impl MediaPipelineNode for AudioPlaybackSink {}

impl AudioSink for AudioPlaybackSink {
    fn connect_input(&self, input: &Arc<dyn AudioProducer>) -> ErrorOr<()> {
        let weak_output_thread_data = Arc::downgrade(&self.output_thread_data);
        input.set_wake_handler(Some(Box::new(move || {
            // Pure relay: never peek here (that would race the output thread). Just wake it to pull.
            let Some(output_thread_data) = weak_output_thread_data.upgrade() else {
                return;
            };
            let mut locker = output_thread_data.lock();
            locker.waiting_for_upstream_data = false;
            output_thread_data.signal_output_thread_while_locked(&mut locker);
        })));
        let sample_specification = self.output_thread_data.lock().sample_specification;
        if sample_specification.is_valid() {
            if let Err(error) = input.set_output_sample_specification(sample_specification) {
                input.set_wake_handler(None);
                return Err(error);
            }
            let playback_rate = self.output_thread_data.lock().playback_rate;
            if playback_rate != 0.0 {
                input.set_playback_rate(playback_rate);
            }
            input.seek(self.current_time());
            input.start();
        }
        let mut locker = self.output_thread_data.lock();
        assert!(locker.input.is_none());
        locker.input = Some(input.clone());
        self.output_thread_data.signal_output_thread_while_locked(&mut locker);
        Ok(())
    }

    fn disconnect_input(&self, input: &Arc<dyn AudioProducer>) {
        {
            let mut locker = self.output_thread_data.lock();
            assert!(
                locker
                    .input
                    .as_ref()
                    .is_some_and(|connected_input| same_object(connected_input, input))
            );
            locker.input = None;
        }
        input.set_wake_handler(None);
    }

    fn seek(&self, time: Duration) {
        AudioPlaybackSink::seek(self, time);
    }
}

impl AudioPlaybackSink {
    pub fn seek(&self, time: Duration) {
        let already_discarding_for_seek;
        {
            let mut main_thread_data = self.main_thread_data();
            already_discarding_for_seek = main_thread_data.seek_target_awaiting_discard.is_some();
            main_thread_data.seek_target_awaiting_discard = Some(time);
        }

        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            if data.playback_stream.is_none() {
                data.stream_state = StreamState::Suspended;
                if self.playback_is_wanted_while_locked(data) {
                    data.stream_state = StreamState::Resuming;
                }
                data.time_writer.seek(time);
                if data.sample_specification.is_valid() && data.stream_state == StreamState::Resuming {
                    data.time_writer.refresh_audio_anchor(
                        MonotonicTime::now(),
                        time.to_time_units(1, data.sample_specification.sample_rate()),
                        data.sample_specification.sample_rate(),
                        MediaTimeProgression::Resuming,
                    );
                }
                return;
            }
        }

        let seek_target_in_frames =
            time.to_time_units(1, self.output_thread_data.lock().sample_specification.sample_rate());
        self.played_out_timer.stop();
        let stream_id;
        {
            let mut locker = self.output_thread_data.lock();
            let data = &mut *locker;
            stream_id = data.playback_stream_id;
            self.output_thread_data
                .start_input_over_at_frame_while_locked(data, seek_target_in_frames);
            data.block_timings().clear();
            data.clock_runs_without_audio = false;
            data.clock_settles_until = None;
            data.stream_state = StreamState::Suspended;
            if self.playback_is_wanted_while_locked(data) {
                data.stream_state = StreamState::Resuming;
            }
            data.time_writer.seek(time);
            if data.stream_state == StreamState::Resuming {
                data.time_writer.refresh_audio_anchor(
                    MonotonicTime::now(),
                    seek_target_in_frames,
                    data.sample_specification.sample_rate(),
                    MediaTimeProgression::Resuming,
                );
            }
        }

        let input = self.output_thread_data.lock().input.clone();
        if let Some(input) = &input {
            input.seek(time);

            let mut locker = self.output_thread_data.lock();
            locker.input_seek_in_flight = false;
            self.output_thread_data.signal_output_thread_while_locked(&mut locker);
        }

        if already_discarding_for_seek {
            return;
        }

        if PLAYBACK_MANAGER_DEBUG {
            ak::dbgln!(
                "AudioPlaybackSink({:p}): Discarding the playback stream's buffer for a seek to {}",
                std::ptr::from_ref(self),
                time
            );
        }
        let stream = self.output_thread_data.lock().playback_stream.clone().unwrap();
        let sink = self.weak_self.upgrade().unwrap();
        let discarded_stream = stream.clone();
        stream.discard_buffer_and_suspend(Box::new(move |result| {
            let stream = discarded_stream;
            if let Err(error) = result {
                ak::warnln!("Unexpected error while seeking AudioPlaybackSink: {error}");
                AudioPlaybackSink::release_on_main_thread(sink, stream);
                return;
            }
            let main_thread_event_loop = sink.main_thread_event_loop.clone();
            main_thread_event_loop.deferred_invoke(move || {
                drop(stream);
                // The stream that replaced this one took the target over.
                if !sink.playback_stream_is_current(stream_id) {
                    return;
                }
                if PLAYBACK_MANAGER_DEBUG {
                    ak::dbgln!(
                        "AudioPlaybackSink({:p}): Playback stream stopped for the seek",
                        Arc::as_ptr(&sink)
                    );
                }
                sink.main_thread_data().seek_target_awaiting_discard = None;
                sink.update_playback_stream_state();
                sink.dispatch_waiting_status_once_played_out();
            });
        }));
    }
}

impl AudioOutputSink for AudioPlaybackSink {
    fn start(&self) {
        if std::mem::replace(&mut self.main_thread_data().started, true) {
            return;
        }
        self.open_device();
    }

    fn set_volume(&self, volume: f64) {
        let device_stream;
        {
            let mut main_thread_data = self.main_thread_data();
            main_thread_data.volume = volume;
            device_stream = main_thread_data.device.as_ref().map(|device| device.stream.clone());
        }
        if let Some(device_stream) = device_stream {
            device_stream.set_volume(
                volume,
                Box::new(|_| {
                    // FIXME: Do we even need this function to return a promise?
                }),
            );
        }
        self.change_playback_stream_if_needed();
        self.open_device_if_one_is_missed();
    }

    // The clock is this sink's own, so it stays where it is.
    fn reseek_input(&self) {
        // A seek whose stream is still stopping has yet to read its data, so it can simply read the new data instead.
        if let Some(seek_target_awaiting_discard) = self.seek_target_awaiting_discard() {
            self.seek(seek_target_awaiting_discard);
            return;
        }

        if self.seek_input_to_clock_that_runs_without_audio() {
            return;
        }

        // Continue from what was already written to the stream, so that neither a gap nor a repeat can be heard.
        self.reseek_input_continuing_at_output_frame(None);
    }

    fn debug_info(&self) -> AudioOutputDebugInfo {
        let locker = self.output_thread_data.lock();
        let Some(stream) = &locker.playback_stream else {
            return AudioOutputDebugInfo::default();
        };
        AudioOutputDebugInfo {
            stream_name: Some(stream.name()),
            stream_sample_specification: Some(stream.sample_specification()),
            disabled_reason: None,
        }
    }

    fn set_on_audio_output_error(&self, handler: Option<AudioOutputErrorHandler>) {
        self.on_audio_output_error.set(handler);
    }
}

impl MediaClock for AudioPlaybackSink {
    fn time_reader(&self) -> MediaTimeReader {
        self.time_reader.lock().unwrap().clone()
    }

    fn resume(&self) {
        self.main_thread_data().playing = true;
        self.resume_input_from_suspension();
        self.update_playback_stream_state();
        self.open_device_if_one_is_missed();
    }

    fn pause(&self) {
        self.main_thread_data().playing = false;
        self.update_playback_stream_state();
    }

    fn seek(&self, time: Duration) {
        AudioPlaybackSink::seek(self, time);
    }

    fn set_playback_rate(&self, rate: f32) {
        assert!(rate >= 0.0);
        let input;
        {
            let mut locker = self.output_thread_data.lock();
            input = locker.input.clone();
            locker.playback_rate = rate;
            let now = MonotonicTime::now();
            if rate != 0.0
                && let Some(time) = locker.time_writer.media_time_without_audio(now)
            {
                locker
                    .time_writer
                    .publish_monotonic_anchor(now, time, rate, MediaTimeProgression::Advancing);
            }
            self.output_thread_data.signal_output_thread_while_locked(&mut locker);
        }

        if let Some(input) = &input
            && rate != 0.0
        {
            input.set_playback_rate(rate);
        }

        self.update_playback_stream_state();
    }
}

#[cfg(test)]
mod tests;
