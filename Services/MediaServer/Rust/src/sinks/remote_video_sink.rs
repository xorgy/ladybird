/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::error::ErrorOr;
use ak::time::Duration;
use libcore_rust::event_loop_handle::EventLoopHandle;
use libmedia_rust::gfx::Size;
use libmedia_rust::invalidate_held_data::InvalidateHeldData;
use libmedia_rust::media_pipeline_node::MediaPipelineNode;
use libmedia_rust::media_time::MediaTimeReader;
use libmedia_rust::pipeline_status::{
    PipelineCheckpoint, PipelineResizeHandler, PipelineStateChangeHandler, PipelineStatus,
};
use libmedia_rust::producers::video_producer::VideoProducer;
use libmedia_rust::same_object::same_object;
use libmedia_rust::sinks::video_sink::VideoSink;
use libmedia_rust::synchronized_wake_handler::HandlerSlot;
use libmedia_rust::video_frame::{VideoFrame, VideoFramePixels};
use libmedia_rust::video_frame_metadata::VideoFrameMetadata;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub struct LentFrame {
    pub lend_id: u64,
    pub seek_id: u32,
    pub metadata: VideoFrameMetadata,
    pub pixels: VideoFramePixels,
    pub attached_alpha_pixels: Option<VideoFramePixels>,
}

pub struct Delegates {
    // Called from the pump, in the order the frames are lent.
    pub send_frame: Box<dyn Fn(LentFrame) + Send + Sync>,
    // Called from the pump, after the frames the status follows.
    pub send_status: Box<dyn Fn(PipelineStatus, u32, PipelineCheckpoint) + Send + Sync>,
    pub notify_clock_resumed: Box<dyn Fn() + Send + Sync>,
    // A seek reaches the far-end consumer so that its cached frames are consulted. Unless the frames lent to it
    // could satisfy the seek, the input is seeked before the seek is transmitted, and the consumer's request for
    // the same seek, which passes through the RemoteVideoProducer and across the edge, is then already answered.
    pub transmit_seek: Box<dyn Fn(InvalidateHeldData) + Send + Sync>,
    // Relays a replacement time reader (e.g. after audio is disabled) to the consumer; the initial one rides
    // video_edge_ready.
    pub transmit_time_reader: Box<dyn Fn(&MediaTimeReader) + Send + Sync>,
    pub transmit_ticking: Box<dyn Fn(bool) + Send + Sync>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PublishedStatus {
    status: PipelineStatus,
    seek_id: u32,
    checkpoint: PipelineCheckpoint,
}

struct State {
    input: Option<Arc<dyn VideoProducer>>,
    is_stopped: bool,
    // The input may still hold what it had for a previous consumer, so it is only peeked once this consumer has started
    // or suspended it, as it would be in process.
    consumer_has_started_input: bool,
    actual_seek_id: u32,
    // A seek the input was given directly, whose request from the consumer has yet to arrive.
    direct_seek_timestamp: Option<Duration>,
    // Lent again under the next seek's stamp before anything newer is taken from the input.
    frames_to_lend_again: Vec<Arc<VideoFrame>>,
    published_status: Option<PublishedStatus>,
    // Of the input's newest output.
    input_checkpoint: PipelineCheckpoint,
}

// What all the sinks of a process have lent. Memory bounds it, not the number of videos: past the limit, each sink lends
// only as many frames at once as keep its video moving, and waits for one of them to come back before it lends another.
struct LendingBudget {
    byte_limit: u64,
    lent_bytes: AtomicU64,
    hold_off_count: AtomicU64,
}

impl LendingBudget {
    const fn new(byte_limit: u64) -> Self {
        Self {
            byte_limit,
            lent_bytes: AtomicU64::new(0),
            hold_off_count: AtomicU64::new(0),
        }
    }

    // Asked before a frame is lent, so the sinks can pass the limit by a frame each.
    fn allows_another_frame(&self, lent_frame_count: usize) -> bool {
        if lent_frame_count >= RemoteVideoSink::MAX_LENT_FRAME_COUNT {
            return false;
        }
        let lent_bytes = self.lent_bytes.load(Ordering::Relaxed);
        if lent_frame_count < RemoteVideoSink::ALWAYS_LENT_FRAME_COUNT || lent_bytes < self.byte_limit {
            return true;
        }
        let hold_off_count = self.hold_off_count.fetch_add(1, Ordering::Relaxed) + 1;
        if hold_off_count.is_power_of_two() {
            ak::dbgln!(
                "RemoteVideoSink: Holding off frames, since {lent_bytes} of {} bytes are lent ({hold_off_count} times)",
                self.byte_limit
            );
        }
        false
    }
}

static LENDING_BUDGET: LendingBudget = LendingBudget::new(512 * 1024 * 1024);

fn byte_count_of_frame(frame: &VideoFrame) -> u64 {
    let pixels = frame
        .plane_layout_in_buffer()
        .map_or(0, |layout| layout.total_byte_count as u64);
    let size = frame.size();
    let attached_alpha = frame.attached_alpha().map_or(0, |attached_alpha| {
        u64::from(size.width()) * u64::from(size.height()) * u64::from(attached_alpha.bit_depth.div_ceil(8))
    });
    pixels + attached_alpha
}

struct LentFrames {
    lent_frames: BTreeMap<u64, Arc<VideoFrame>>,
    next_lend_id: u64,
}

struct Pump {
    delegates: Delegates,

    // The loop that every method of the sink is called on, except those that any thread may call. The pump runs on it
    // too, so no seek and no change of input comes between the peek of a frame and its consumption.
    event_loop: EventLoopHandle,
    run_is_posted: AtomicBool,
    mutex: Mutex<State>,

    lent_frames_mutex: Mutex<LentFrames>,
    lending_budget: &'static LendingBudget,
}

impl Drop for Pump {
    fn drop(&mut self) {
        let lent_frames = &self.lent_frames_mutex.get_mut().unwrap().lent_frames;
        let lent_bytes = lent_frames.values().map(|frame| byte_count_of_frame(frame)).sum();
        self.lending_budget.lent_bytes.fetch_sub(lent_bytes, Ordering::Relaxed);
    }
}

// The pump end of a cross-process video edge.
pub struct RemoteVideoSink {
    pump: Arc<Pump>,

    on_state_changed: HandlerSlot<PipelineStateChangeHandler>,
    on_resize: HandlerSlot<PipelineResizeHandler>,
    // A seek reaches the input directly, ahead of the consumer's request for it, only while the consumer ticks. One
    // that doesn't may leave its suspended input be for the seek.
    consumer_is_ticking: AtomicBool,
}

impl RemoteVideoSink {
    pub const MAX_LENT_FRAME_COUNT: usize = 32;
    // The one shown, the next one, and two on their way.
    const ALWAYS_LENT_FRAME_COUNT: usize = 4;

    pub fn create(event_loop: EventLoopHandle, delegates: Delegates) -> Arc<RemoteVideoSink> {
        Self::create_within(event_loop, delegates, &LENDING_BUDGET)
    }

    fn create_within(
        event_loop: EventLoopHandle,
        delegates: Delegates,
        lending_budget: &'static LendingBudget,
    ) -> Arc<RemoteVideoSink> {
        Arc::new(Self {
            pump: Arc::new(Pump::new(event_loop, delegates, lending_budget)),
            on_state_changed: HandlerSlot::new(),
            on_resize: HandlerSlot::new(),
            consumer_is_ticking: AtomicBool::new(false),
        })
    }

    // The newest received lend ID is the last one the consumer had seen when it asked for the seek.
    pub fn seek_upstream(
        &self,
        timestamp: Duration,
        invalidate_held_data: InvalidateHeldData,
        newest_received_lend_id: u64,
    ) {
        self.pump
            .seek_upstream(timestamp, invalidate_held_data, newest_received_lend_id);
    }

    pub fn report_remote_status(&self, status: PipelineStatus, checkpoint: PipelineCheckpoint) {
        self.on_state_changed
            .call(|on_state_changed| on_state_changed(status, checkpoint));
    }

    pub fn report_remote_resize(&self, size: Size<u32>) {
        self.on_resize.call(|on_resize| on_resize(size));
    }

    pub fn start_input(&self) {
        self.pump.start_input();
    }

    pub fn suspend_input(&self) {
        self.pump.suspend_input();
    }

    // Callable from any thread.
    pub fn release_frames(&self, lend_ids: &[u64]) {
        self.pump.release_frames(lend_ids);
    }

    // The consumer cannot draw a frame that it was lent.
    pub fn report_undrawable_frame(&self, lend_id: u64) {
        self.pump.report_undrawable_frame(lend_id);
    }

    // The frames already lent stay lent until they are released.
    pub fn stop(&self) {
        self.pump.stop();
    }

    pub fn has_lent_frames(&self) -> bool {
        self.pump.has_lent_frames()
    }
}

impl Drop for RemoteVideoSink {
    fn drop(&mut self) {
        self.pump.stop();
    }
}

impl MediaPipelineNode for RemoteVideoSink {}

impl VideoSink for RemoteVideoSink {
    fn connect_input(&self, producer: &Arc<dyn VideoProducer>) -> ErrorOr<()> {
        self.pump.connect_input(producer);
        Ok(())
    }

    fn disconnect_input(&self, producer: &Arc<dyn VideoProducer>) {
        self.pump.disconnect_input(producer);
    }

    fn seek(&self, timestamp: Duration, invalidate_held_data: InvalidateHeldData) {
        if invalidate_held_data == InvalidateHeldData::No && self.consumer_is_ticking.load(Ordering::Relaxed) {
            self.pump.seek_input_directly(timestamp);
        }
        self.pump.transmit_seek(invalidate_held_data);
    }

    fn notify_clock_resumed(&self) {
        self.pump.notify_clock_resumed();
    }

    fn set_ticking(&self, ticking: bool) {
        self.consumer_is_ticking.store(ticking, Ordering::Relaxed);
        self.pump.transmit_ticking(ticking);
    }

    fn set_time_reader(&self, time_reader: MediaTimeReader) {
        self.pump.transmit_time_reader(&time_reader);
    }

    fn set_state_change_handler(&self, on_state_changed: Option<PipelineStateChangeHandler>) {
        self.on_state_changed.set(on_state_changed);
    }

    fn set_resize_handler(&self, on_resize: Option<PipelineResizeHandler>) {
        self.on_resize.set(on_resize);
    }
}

impl Pump {
    fn new(event_loop: EventLoopHandle, delegates: Delegates, lending_budget: &'static LendingBudget) -> Self {
        Self {
            delegates,
            event_loop,
            run_is_posted: AtomicBool::new(false),
            mutex: Mutex::new(State {
                input: None,
                is_stopped: false,
                consumer_has_started_input: false,
                actual_seek_id: 0,
                direct_seek_timestamp: None,
                frames_to_lend_again: Vec::new(),
                published_status: None,
                input_checkpoint: 0,
            }),
            lent_frames_mutex: Mutex::new(LentFrames {
                lent_frames: BTreeMap::new(),
                next_lend_id: 1,
            }),
            lending_budget,
        }
    }

    // Has the pump run once more from the event loop. Callable from any thread, under any lock.
    fn wake(self: &Arc<Self>) {
        if self.run_is_posted.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak_pump = Arc::downgrade(self);
        self.event_loop.deferred_invoke(move || {
            if let Some(pump) = weak_pump.upgrade() {
                // What changes from here on is seen by this run or posts the next one.
                pump.run_is_posted.swap(false, Ordering::AcqRel);
                pump.run();
            }
        });
    }

    fn connect_input(self: &Arc<Self>, producer: &Arc<dyn VideoProducer>) {
        assert!(self.event_loop.is_current());
        let weak_pump = Arc::downgrade(self);
        producer.set_wake_handler(Some(Box::new(move || {
            if let Some(pump) = weak_pump.upgrade() {
                pump.wake();
            }
        })));
        {
            let mut state = self.mutex.lock().unwrap();
            assert!(state.input.is_none());
            state.input = Some(producer.clone());
        }
        self.wake();
    }

    fn disconnect_input(&self, producer: &Arc<dyn VideoProducer>) {
        assert!(self.event_loop.is_current());
        producer.set_wake_handler(None);
        let mut state = self.mutex.lock().unwrap();
        assert!(state.input.as_ref().is_some_and(|input| same_object(input, producer)));
        state.input = None;
        state.direct_seek_timestamp = None;
    }

    fn notify_clock_resumed(&self) {
        (self.delegates.notify_clock_resumed)();
    }

    fn transmit_seek(&self, invalidate_held_data: InvalidateHeldData) {
        (self.delegates.transmit_seek)(invalidate_held_data);
    }

    fn transmit_time_reader(&self, time_reader: &MediaTimeReader) {
        (self.delegates.transmit_time_reader)(time_reader);
    }

    fn transmit_ticking(&self, ticking: bool) {
        (self.delegates.transmit_ticking)(ticking);
    }

    fn frames_lent_after_holding(&self, newest_received_lend_id: u64, timestamp: Duration) -> Vec<Arc<VideoFrame>> {
        // A frame lent again for an earlier seek is lent twice.
        let mut frames: Vec<Arc<VideoFrame>> = Vec::new();
        {
            let lent_frames = self.lent_frames_mutex.lock().unwrap();
            for (lend_id, frame) in &lent_frames.lent_frames {
                if *lend_id <= newest_received_lend_id {
                    continue;
                }
                if !frames.iter().any(|lent_frame| Arc::ptr_eq(lent_frame, frame)) {
                    frames.push(frame.clone());
                }
            }
        }
        frames.sort_by_key(|frame| frame.timestamp());
        let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
            return Vec::new();
        };
        if timestamp < first.timestamp() || timestamp >= last.conservative_end() {
            return Vec::new();
        }

        frames.retain(|frame| frame.end() > timestamp);
        frames
    }

    fn seek_upstream(
        self: &Arc<Self>,
        timestamp: Duration,
        invalidate_held_data: InvalidateHeldData,
        newest_received_lend_id: u64,
    ) {
        assert!(self.event_loop.is_current());
        let mut state = self.mutex.lock().unwrap();
        let direct_seek_timestamp = state.direct_seek_timestamp;
        state.direct_seek_timestamp = None;
        let superseded_frames_to_lend_again = std::mem::take(&mut state.frames_to_lend_again);
        state.actual_seek_id = state.actual_seek_id.wrapping_add(1);

        let seek_was_given_directly =
            direct_seek_timestamp == Some(timestamp) && invalidate_held_data == InvalidateHeldData::No;
        if !seek_was_given_directly {
            if invalidate_held_data == InvalidateHeldData::No {
                state.frames_to_lend_again = self.frames_lent_after_holding(newest_received_lend_id, timestamp);
            }
            if state.frames_to_lend_again.is_empty()
                && let Some(input) = &state.input
            {
                input.seek(timestamp, invalidate_held_data);
            }
        }
        // The frames are dropped outside the lock, since releasing their storage may wake their decoder.
        drop(state);
        drop(superseded_frames_to_lend_again);
        self.wake();
    }

    fn consumer_may_satisfy_seek_locally(&self, state: &State, timestamp: Duration) -> bool {
        let mut earliest_timestamp: Option<Duration> = None;
        let mut latest_end: Option<Duration> = None;
        let mut include_frame = |frame: &VideoFrame| {
            if earliest_timestamp.is_none_or(|earliest_timestamp| frame.timestamp() < earliest_timestamp) {
                earliest_timestamp = Some(frame.timestamp());
            }
            if latest_end.is_none_or(|latest_end| frame.conservative_end() > latest_end) {
                latest_end = Some(frame.conservative_end());
            }
        };
        {
            let lent_frames = self.lent_frames_mutex.lock().unwrap();
            for frame in lent_frames.lent_frames.values() {
                include_frame(frame);
            }
        }
        let (Some(earliest_timestamp), Some(latest_end)) = (earliest_timestamp, latest_end) else {
            return false;
        };
        if timestamp < earliest_timestamp {
            return false;
        }
        if timestamp < latest_end {
            return true;
        }
        state.published_status.is_some_and(|published_status| {
            published_status.seek_id == state.actual_seek_id && published_status.status == PipelineStatus::EndOfStream
        })
    }

    fn seek_input_directly(&self, timestamp: Duration) {
        assert!(self.event_loop.is_current());
        let mut state = self.mutex.lock().unwrap();
        let Some(input) = state.input.clone() else {
            return;
        };
        if state.direct_seek_timestamp.is_some() || self.consumer_may_satisfy_seek_locally(&state, timestamp) {
            return;
        }
        // Pumping stops until the consumer's request for this seek arrives, so that no frame of the new position is
        // stamped with the seek before it.
        state.direct_seek_timestamp = Some(timestamp);
        input.seek(timestamp, InvalidateHeldData::No);
    }

    fn start_input(self: &Arc<Self>) {
        let input = {
            let state = self.mutex.lock().unwrap();
            state.input.clone()
        };
        if let Some(input) = input {
            input.start();
        }
        self.consumer_started_input();
    }

    fn suspend_input(self: &Arc<Self>) {
        let input = {
            let state = self.mutex.lock().unwrap();
            state.input.clone()
        };
        if let Some(input) = input {
            input.suspend();
        }
        self.consumer_started_input();
    }

    fn consumer_started_input(self: &Arc<Self>) {
        self.mutex.lock().unwrap().consumer_has_started_input = true;
        self.wake();
    }

    fn release_frames(self: &Arc<Self>, lend_ids: &[u64]) {
        // The frames are dropped outside the lock, since releasing their storage may wake their decoder.
        let released_frames: Vec<Arc<VideoFrame>> = {
            let mut lent_frames = self.lent_frames_mutex.lock().unwrap();
            lend_ids
                .iter()
                .filter_map(|lend_id| lent_frames.lent_frames.remove(lend_id))
                .collect()
        };
        if released_frames.is_empty() {
            return;
        }
        let released_bytes = released_frames.iter().map(|frame| byte_count_of_frame(frame)).sum();
        self.lending_budget
            .lent_bytes
            .fetch_sub(released_bytes, Ordering::Relaxed);
        drop(released_frames);
        self.wake();
    }

    fn report_undrawable_frame(&self, lend_id: u64) {
        assert!(self.event_loop.is_current());
        let frame = self
            .lent_frames_mutex
            .lock()
            .unwrap()
            .lent_frames
            .get(&lend_id)
            .cloned();
        let input = self.mutex.lock().unwrap().input.clone();
        // The frames that were decoded the same way are of no use, wherever they are. The consumer drops them and asks
        // for those at its time again.
        if let (Some(frame), Some(input)) = (frame, input)
            && input.pass_over_decoder_of(&frame)
        {
            self.transmit_seek(InvalidateHeldData::Yes);
        }
    }

    // Nothing is lent from here on: a run that is still posted finds that it was stopped.
    fn stop(&self) {
        let (input, frames_to_lend_again) = {
            let mut state = self.mutex.lock().unwrap();
            state.is_stopped = true;
            (state.input.take(), std::mem::take(&mut state.frames_to_lend_again))
        };
        drop(frames_to_lend_again);
        if let Some(input) = input {
            input.set_wake_handler(None);
        }
    }

    fn has_lent_frames(&self) -> bool {
        let lent_frames = self.lent_frames_mutex.lock().unwrap();
        !lent_frames.lent_frames.is_empty()
    }

    fn publish_status(&self, status: PublishedStatus) {
        {
            let mut state = self.mutex.lock().unwrap();
            if state.published_status == Some(status) {
                return;
            }
            state.published_status = Some(status);
        }
        (self.delegates.send_status)(status.status, status.seek_id, status.checkpoint);
    }

    #[must_use]
    fn lend_frame(&self, frame: &Arc<VideoFrame>, seek_id: u32) -> bool {
        let pixels = frame.storage().pixels().duplicate();
        let attached_alpha_pixels = frame
            .attached_alpha()
            .map(|attached_alpha| attached_alpha.storage.pixels().duplicate())
            .transpose();
        let (Ok(pixels), Ok(attached_alpha_pixels)) = (pixels, attached_alpha_pixels) else {
            ak::dbgln!("RemoteVideoSink: Not lending a frame whose pixels could not be duplicated");
            return false;
        };

        let lend_id = {
            let mut lent_frames = self.lent_frames_mutex.lock().unwrap();
            let lend_id = lent_frames.next_lend_id;
            lent_frames.next_lend_id = lent_frames.next_lend_id.wrapping_add(1);
            lent_frames.lent_frames.insert(lend_id, frame.clone());
            self.lending_budget
                .lent_bytes
                .fetch_add(byte_count_of_frame(frame), Ordering::Relaxed);
            lend_id
        };

        (self.delegates.send_frame)(LentFrame {
            lend_id,
            seek_id,
            metadata: VideoFrameMetadata::for_frame(frame),
            pixels,
            attached_alpha_pixels,
        });
        true
    }

    // Lends what the input has, until it has no more or a wake is to come: from the input, from a frame that comes back,
    // or from the consumer. The limit of frames lent at once bounds a run.
    fn run(&self) {
        loop {
            let seek_id;
            let input;
            let output;
            {
                let mut state = self.mutex.lock().unwrap();
                if state.is_stopped {
                    return;
                }
                seek_id = state.actual_seek_id;
                let frames_to_lend_again = std::mem::take(&mut state.frames_to_lend_again);
                if !frames_to_lend_again.is_empty() {
                    let checkpoint = state.input_checkpoint;
                    drop(state);
                    if !self.lend_frames_again(frames_to_lend_again, seek_id, checkpoint) {
                        return;
                    }
                    continue;
                }
                let may_lend_another_frame = {
                    let lent_frames = self.lent_frames_mutex.lock().unwrap();
                    self.lending_budget.allows_another_frame(lent_frames.lent_frames.len())
                };
                let Some(connected_input) = state.input.clone().filter(|_| {
                    state.consumer_has_started_input && may_lend_another_frame && state.direct_seek_timestamp.is_none()
                }) else {
                    return;
                };
                input = connected_input;
                output = input.peek();
                state.input_checkpoint = output.checkpoint;
            }

            if output.status != PipelineStatus::HaveData {
                self.publish_status(PublishedStatus {
                    status: output.status,
                    seek_id,
                    checkpoint: output.checkpoint,
                });
                return;
            }
            let frame = output.frame.expect("a frame with the data");
            if !self.lend_frame(&frame, seek_id) {
                return;
            }
            input.consume();
            drop(frame);
            self.publish_status(PublishedStatus {
                status: PipelineStatus::Pending,
                seek_id,
                checkpoint: output.checkpoint,
            });
        }
    }

    // Returns false if a frame could not be lent. It and those after it are kept for the next run.
    #[must_use]
    fn lend_frames_again(
        &self,
        mut frames: Vec<Arc<VideoFrame>>,
        seek_id: u32,
        checkpoint: PipelineCheckpoint,
    ) -> bool {
        if let Some(unsent_frame_index) = frames.iter().position(|frame| !self.lend_frame(frame, seek_id)) {
            self.mutex.lock().unwrap().frames_to_lend_again = frames.split_off(unsent_frame_index);
            return false;
        }
        self.publish_status(PublishedStatus {
            status: PipelineStatus::Pending,
            seek_id,
            checkpoint,
        });
        true
    }
}

#[cfg(test)]
mod tests;
