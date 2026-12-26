/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::decode_completion_queue::DecodeCompletionQueue;
use ak::time::Duration;
use libmedia_rust::decoder_error::{DecoderError, DecoderErrorCategory, DecoderErrorOr};
use libmedia_rust::limits::MAX_HELD_VIDEO_SURFACE_COUNT;
use libmedia_rust::video_decoder::StorageFreedCallback;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_frame_pool::VideoFrameStorage;
use libmedia_rust::video_surface::VideoSurface;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static HOLDS_AS_MANY_AS_BEFORE: AtomicBool = AtomicBool::new(false);

// PROBE: whether every film may hold MAX_SMALL_SURFACE_COUNT surfaces and decodes past them, for a run that compares
// both in one boot.
pub fn set_holds_as_many_as_before(as_before: bool) {
    HOLDS_AS_MANY_AS_BEFORE.store(as_before, Ordering::Relaxed);
}

pub fn holds_as_many_as_before() -> bool {
    HOLDS_AS_MANY_AS_BEFORE.load(Ordering::Relaxed)
}

// Whoever feeds a decoder goes on until a frame comes out that may not be held. When frames come out in groups, that
// would be a group too late, so frames that are decoded or being decoded count as held here: with as many of those as
// may be held, this returns once some have come out, and answers TryAgain if there are none to come.
pub fn wait_for_a_free_surface<Pending: Send + 'static, Completed: Send + 'static>(
    queue: &DecodeCompletionQueue<Pending, Completed>,
    budget: &VideoSurfaceBudget,
) -> DecoderErrorOr<()> {
    let uncollected_count = queue.uncollected_count();
    if uncollected_count < budget.free_count() {
        return Ok(());
    }
    if uncollected_count > 0 {
        queue.wait_for_a_group();
        return Ok(());
    }
    Err(DecoderError::with_description(
        DecoderErrorCategory::TryAgain,
        "Every video surface the decoder may hand out is held elsewhere",
    ))
}

// What the process that decoded into a surface holds to keep those pixels from being decoded over, for as long as
// the frame slot they were handed out in is held anywhere.
pub type VideoSurfaceContents = Arc<dyn Send + Sync>;

struct VideoSurfaceBudgetState {
    held_surface_count: u32,
    maximum_held_surface_count: u32,
    storage_freed_callback: Option<Arc<StorageFreedCallback>>,
}

pub struct VideoSurfaceBudget {
    mutex: Mutex<VideoSurfaceBudgetState>,
}

impl VideoSurfaceBudget {
    pub const MAX_HELD_SURFACE_COUNT: u32 = MAX_HELD_VIDEO_SURFACE_COUNT;
    // For a decoder that allocates its surfaces as it needs them: two groups of eight, one to be shown while the other
    // is decoded, and the two that are on the display. A film of 120 pictures a second takes them all.
    pub const MAX_SMALL_SURFACE_COUNT: u32 = 18;
    // The surfaces that come back at once, and are decoded into at once.
    const GROUP_SURFACE_COUNT: u32 = 8;
    // The one on the display, the one replacing it, and the next one.
    const SURFACE_COUNT_IN_USE: u32 = 3;
    // How long the pictures that wait to be shown must last while a group is decoded. The slowest group measured, of
    // 1080p in VP9 with 10 bits, takes 56 ms.
    const MILLISECONDS_TO_DECODE_A_GROUP: i64 = 60;
    // What MAX_HELD_SURFACE_COUNT pictures of 4K with 10 bits take, or 16 with 8 bits.
    pub const MAX_BYTES_OF_SMALL_SURFACES: u64 = 192 * 1024 * 1024;

    pub fn new() -> Arc<VideoSurfaceBudget> {
        Arc::new(VideoSurfaceBudget {
            mutex: Mutex::new(VideoSurfaceBudgetState {
                held_surface_count: 0,
                maximum_held_surface_count: Self::MAX_HELD_SURFACE_COUNT,
                storage_freed_callback: None,
            }),
        })
    }

    // The callback runs on whichever thread releases a surface, without the budget's lock held, and may run
    // concurrently with itself.
    pub fn set_storage_freed_callback(&self, storage_freed_callback: Option<StorageFreedCallback>) {
        let mut state = self.mutex.lock().unwrap();
        assert!(state.held_surface_count == 0);
        state.storage_freed_callback = storage_freed_callback.map(Arc::new);
    }

    // How many surfaces decoding in groups takes: a group, those in use, and those shown while the group is decoded.
    fn surface_count_for_groups(frame_duration: Duration) -> u32 {
        if holds_as_many_as_before() {
            return Self::MAX_SMALL_SURFACE_COUNT;
        }
        // A frame that does not say how long it lasts is taken for one of 60 a second.
        let microseconds = match frame_duration.to_microseconds() {
            ..=0 => 16_667,
            microseconds => microseconds,
        };
        let shown_meanwhile = (Self::MILLISECONDS_TO_DECODE_A_GROUP * 1000 + microseconds - 1) / microseconds;
        let shown_meanwhile = u32::try_from(shown_meanwhile).unwrap_or(u32::MAX).clamp(2, 7);
        Self::GROUP_SURFACE_COUNT + Self::SURFACE_COUNT_IN_USE + shown_meanwhile
    }

    // Lets more surfaces be held if they are small, and never fewer than MAX_HELD_SURFACE_COUNT.
    pub fn allow_surfaces_of(&self, bytes_per_surface: u64, frame_duration: Duration) {
        let count_within_bytes = Self::MAX_BYTES_OF_SMALL_SURFACES / bytes_per_surface.max(1);
        let count = u32::try_from(count_within_bytes)
            .unwrap_or(u32::MAX)
            .clamp(
                Self::MAX_HELD_SURFACE_COUNT,
                Self::surface_count_for_groups(frame_duration),
            );
        self.mutex.lock().unwrap().maximum_held_surface_count = count;
    }

    // How many more surfaces may be held now.
    pub fn free_count(&self) -> usize {
        let state = self.mutex.lock().unwrap();
        state.maximum_held_surface_count.saturating_sub(state.held_surface_count) as usize
    }

    // Whether whoever shows the pictures has so many of them that it can wait for a whole group of others.
    pub fn is_well_supplied(&self) -> bool {
        let state = self.mutex.lock().unwrap();
        state.maximum_held_surface_count > Self::MAX_HELD_SURFACE_COUNT
            && state.held_surface_count >= state.maximum_held_surface_count / 2 - 1
    }

    // None once as many surfaces are held as may be, until one is released.
    pub fn try_hold(
        self: &Arc<Self>,
        surface: Arc<VideoSurface>,
        contents: VideoSurfaceContents,
    ) -> Option<Arc<VideoFrameStorage>> {
        {
            let mut state = self.mutex.lock().unwrap();
            if state.held_surface_count >= state.maximum_held_surface_count {
                return None;
            }
            state.held_surface_count = state.held_surface_count.wrapping_add(1);
        }
        // The contents go before the decoder hears that the surface is free, so that it finds the surface free to
        // decode into again by the time it looks.
        let budget = self.clone();
        Some(Arc::new(VideoFrameStorage::new(
            VideoFramePixels::Surface(surface),
            0,
            Some(Box::new(move || {
                drop(contents);
                budget.release_hold();
            })),
        )))
    }

    fn release_hold(&self) {
        let storage_freed_callback = {
            let mut state = self.mutex.lock().unwrap();
            assert!(state.held_surface_count > 0);
            state.held_surface_count = state.held_surface_count.wrapping_sub(1);
            state.storage_freed_callback.clone()
        };
        if let Some(storage_freed_callback) = storage_freed_callback {
            storage_freed_callback();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PICTURE_OF_1080P: u64 = 1920 * 1080 * 3 / 2;

    fn count_of(bytes: u64, microseconds: i64) -> usize {
        let budget = VideoSurfaceBudget::new();
        budget.allow_surfaces_of(bytes, Duration::from_microseconds(microseconds));
        budget.free_count()
    }

    #[test]
    fn a_film_holds_a_group_and_what_is_shown_while_the_group_is_decoded() {
        assert_eq!(count_of(PICTURE_OF_1080P, 41_708), 13);
        assert_eq!(count_of(PICTURE_OF_1080P, 33_333), 13);
        assert_eq!(count_of(PICTURE_OF_1080P, 16_667), 15);
        assert_eq!(count_of(PICTURE_OF_1080P, 0), 15);
        assert_eq!(count_of(PICTURE_OF_1080P, 8_333), 18);
        assert_eq!(count_of(PICTURE_OF_1080P, 1), 18);
        assert_eq!(count_of(PICTURE_OF_1080P, i64::MAX / 2), 13);
    }

    // Plays a film with this process's queue and the compositor's rule, and answers the most pictures there were at
    // once and how often the decoder's thread went to sleep. A picture takes 1 ms to decode and is shown for 8, on a
    // clock of the film's own: it goes on with each decode, and with each look of the decoder's thread while that has
    // no use for another. So a machine that is busy with something else makes the test longer, and the film no later.
    fn play(as_before: bool, frame_duration: Duration) -> (usize, usize) {
        use libmedia_rust::video_presentation::returned_frames::ReturnedFrames;
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicU64;

        const PICTURES: u64 = 160;
        let budget = VideoSurfaceBudget::new();
        budget.allow_surfaces_of(PICTURE_OF_1080P, frame_duration);
        if as_before {
            budget.mutex.lock().unwrap().maximum_held_surface_count = VideoSurfaceBudget::MAX_SMALL_SURFACE_COUNT;
        }
        let mut queue = DecodeCompletionQueue::<u64, u64>::new();
        let well_supplied = budget.clone();
        let microseconds = Arc::new(AtomicU64::new(0));
        let decoding = microseconds.clone();
        queue
            .start_with_groups(
                "Completion",
                Box::new(move |picture| {
                    decoding.fetch_add(1000, Ordering::SeqCst);
                    Ok(*picture)
                }),
                Box::new(move || well_supplied.is_well_supplied()),
            )
            .unwrap();

        let hold = |count: usize| budget.mutex.lock().unwrap().held_surface_count += count as u32;
        let release = |count: usize| budget.mutex.lock().unwrap().held_surface_count -= count as u32;
        let returned = ReturnedFrames::default();
        let mut waiting = VecDeque::new();
        let (mut fed, mut shown, mut most, mut sleeps) = (0, 0, 0, 0);
        let mut sleeps_now = false;
        while shown < PICTURES {
            // The compositor shows a picture every 8 ms from the first group on.
            if microseconds.load(Ordering::SeqCst) >= (60 + shown * 8) * 1000 {
                assert!(!waiting.is_empty(), "the film ran dry at picture {shown}");
                let picture = waiting.pop_front().unwrap();
                release(returned.give_back(picture, ak::time::MonotonicTime::now()).len());
                shown += 1;
            }
            // The decoder's thread takes outputs until there is none, and feeds one more picture only then.
            let mut wants_storage = false;
            loop {
                if !as_before && wait_for_a_free_surface(&queue, &budget).is_err() {
                    wants_storage = true;
                    break;
                }
                let Ok(picture) = queue.take_completed(false) else {
                    break;
                };
                if budget.free_count() == 0 {
                    queue.return_to_front(picture);
                    wants_storage = true;
                    break;
                }
                hold(1);
                returned.note_received();
                waiting.push_back(picture);
            }
            sleeps += usize::from(wants_storage && !sleeps_now);
            sleeps_now = wants_storage;
            // As many are submitted ahead as the media process allows.
            if !wants_storage && fed < PICTURES && queue.uncollected_count() < 10 {
                queue.enqueue(fed);
                fed += 1;
            } else if !wants_storage && queue.has_any_decode_in_progress() {
                std::thread::yield_now();
            } else {
                microseconds.fetch_add(200, Ordering::SeqCst);
            }
            let held = budget.mutex.lock().unwrap().held_surface_count as usize;
            most = most.max(held + queue.uncollected_count());
        }
        queue.stop();
        (most, sleeps)
    }

    #[test]
    fn a_film_never_has_more_pictures_than_it_may_hold() {
        let (few, sleeps) = play(false, Duration::from_microseconds(41_708));
        let (many, sleeps_before) = play(true, Duration::from_microseconds(41_708));
        println!("PICTURES few={few} many={many} SLEEPS few={sleeps} many={sleeps_before}");
        assert!(few <= 13, "{few} pictures");
        assert!(many > few + 3, "{many} pictures");
        // Still a group at a time: 160 pictures are 20 groups.
        assert!(sleeps <= 26, "{sleeps} sleeps");
    }

    #[test]
    fn large_pictures_are_still_bounded_by_their_bytes() {
        assert_eq!(count_of(PICTURE_OF_1080P * 8, 16_667), 8);
        assert_eq!(count_of(PICTURE_OF_1080P * 4, 16_667), 15);
        assert_eq!(count_of(PICTURE_OF_1080P * 400, 16_667), 8);
    }
}
