/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::time::{Duration, MonotonicTime};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// The frames that no longer wait to be shown, or not for long: the one shown, the one replacing it, and the next one.
const FRAMES_IN_USE: usize = 3;

/// As many as a producer that lends at least [`FRAMES_LENT_FOR_GROUPS`] decodes at once.
const GROUP: usize = 8;

/// A group, the frames in use, and at least two to be shown while the group is decoded into.
const FRAMES_LENT_FOR_GROUPS: usize = GROUP + FRAMES_IN_USE + 2;

/// The longest that a returned frame waits for others, looked at whenever one is returned. A producer that hears of
/// nothing for some seconds takes its consumer for idle.
const LONGEST_WAIT_FOR_A_GROUP: Duration = Duration::from_milliseconds(1_000);

const JOURNAL_PERIOD: Duration = Duration::from_milliseconds(10_000);

static RETURNS_EACH_FRAME_AT_ONCE: AtomicBool = AtomicBool::new(false);

/// PROBE: whether every frame goes back as soon as it is dropped, for a run that compares both in one boot.
pub fn set_returns_each_frame_at_once(at_once: bool) {
    RETURNS_EACH_FRAME_AT_ONCE.store(at_once, Ordering::Relaxed);
}

struct Journal {
    since: MonotonicTime,
    groups: u64,
    frames: u64,
}

static JOURNAL: Mutex<Option<Journal>> = Mutex::new(None);

/// How many groups went back, and of how many frames, over at least ten seconds. Written as a group goes back, so it
/// wakes nothing up. A pause makes the period longer, never shorter.
fn journal_group(frame_count: usize, now: MonotonicTime) {
    let mut journal = JOURNAL.lock().unwrap();
    let current = journal.get_or_insert(Journal {
        since: now,
        groups: 0,
        frames: 0,
    });
    current.groups += 1;
    current.frames += frame_count as u64;
    let period = now - current.since;
    if period < JOURNAL_PERIOD {
        return;
    }
    let (groups, frames) = (current.groups, current.frames);
    *journal = Some(Journal {
        since: now,
        groups: 0,
        frames: 0,
    });
    drop(journal);
    ak::dbgln!(
        "FILM REFILLS: {groups} for {frames} pictures in {} ms",
        period.to_milliseconds()
    );
}

#[derive(Default)]
struct State {
    // Received, and not dropped yet.
    kept_count: usize,
    // The most that the producer has lent at once.
    most_lent: usize,
    returned: Vec<u64>,
    oldest_return: Option<MonotonicTime>,
    returns_at_once: bool,
}

/// The frames of one edge that have been dropped here, and that the producer has yet to hear of. Decoding into a frame
/// takes a chain of wakes through three processes, however many frames there are to decode into. So they go back in a
/// group, once there are eight, or, from a producer that lends too few for that, once the frames still to be shown are no
/// more than those: at the moment a frame is replaced, when this process is awake anyway. Until then the producer sleeps.
///
/// Nothing waits for a time to come: a consumer that keeps its frames holds up those returned before too, as it always
/// held up the producer with the frames it keeps.
#[derive(Default)]
pub struct ReturnedFrames {
    state: Mutex<State>,
}

impl ReturnedFrames {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn note_received(&self) {
        let mut state = self.lock();
        state.kept_count += 1;
        state.most_lent = state.most_lent.max(state.kept_count + state.returned.len());
    }

    #[cfg(test)]
    pub fn kept_count(&self) -> usize {
        self.lock().kept_count
    }

    /// The frames to send back now, the oldest first. Callable from any thread.
    #[must_use]
    pub fn give_back(&self, lend_id: u64, now: MonotonicTime) -> Vec<u64> {
        let group = {
            let mut state = self.lock();
            state.kept_count = state.kept_count.saturating_sub(1);
            state.returned.push(lend_id);
            let oldest_return = *state.oldest_return.get_or_insert(now);
            let is_due = state.returns_at_once
                || RETURNS_EACH_FRAME_AT_ONCE.load(Ordering::Relaxed)
                || if state.most_lent >= FRAMES_LENT_FOR_GROUPS {
                    state.returned.len() >= GROUP || state.kept_count <= FRAMES_IN_USE
                } else {
                    state.returned.len() + FRAMES_IN_USE >= state.kept_count
                }
                || now - oldest_return >= LONGEST_WAIT_FOR_A_GROUP;
            if !is_due {
                return Vec::new();
            }
            state.oldest_return = None;
            std::mem::take(&mut state.returned)
        };
        journal_group(group.len(), now);
        group
    }

    /// From here on nothing waits: the frames to send back now are those that waited until here.
    #[must_use]
    pub fn stop_waiting(&self) -> Vec<u64> {
        let mut state = self.lock();
        state.returns_at_once = true;
        state.oldest_return = None;
        std::mem::take(&mut state.returned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(milliseconds: i64) -> MonotonicTime {
        static START: std::sync::OnceLock<MonotonicTime> = std::sync::OnceLock::new();
        *START.get_or_init(MonotonicTime::now) + Duration::from_milliseconds(milliseconds)
    }

    // Shows a film whose producer lends again as many frames as it gets back, and answers the sizes of the groups.
    fn groups_of_a_film(lent_at_once: usize, frame_count: u64, milliseconds_a_frame: i64) -> Vec<usize> {
        let returned = ReturnedFrames::default();
        (0..lent_at_once).for_each(|_| returned.note_received());
        let mut kept = lent_at_once;
        let mut groups = Vec::new();
        for frame in 0..frame_count {
            let group = returned.give_back(frame, at(frame as i64 * milliseconds_a_frame));
            kept -= 1;
            assert!(kept >= 1, "The film ran out of frames");
            if group.is_empty() {
                continue;
            }
            groups.push(group.len());
            kept += group.len();
            group.iter().for_each(|_| returned.note_received());
        }
        groups
    }

    #[test]
    fn a_full_queue_is_refilled_when_half_of_it_has_been_shown() {
        assert_eq!(groups_of_a_film(18, 80, 42), [8; 10]);
        assert_eq!(groups_of_a_film(8, 30, 42), [3; 10]);
    }

    // A decoder with few surfaces, or a live stream that has no frames ahead, loses nothing to waiting.
    // What a decoder lends that holds no more than groups take, at 24 and at 60 pictures a second.
    #[test]
    fn a_queue_just_long_enough_is_refilled_in_whole_groups() {
        assert_eq!(groups_of_a_film(13, 80, 42), vec![8; 10]);
        assert_eq!(groups_of_a_film(15, 80, 17), vec![8; 10]);
    }

    // While a group is decoded, the few frames that are left are shown, and each would be a wake for one picture.
    #[test]
    fn frames_shown_while_a_group_is_decoded_wait_for_the_next() {
        let returned = ReturnedFrames::default();
        (0..15).for_each(|_| returned.note_received());
        assert!((0..7).all(|frame| returned.give_back(frame, at(0)).is_empty()));
        assert_eq!(returned.give_back(7, at(0)).len(), 8);
        // 7 are left: three can be shown before the decoder must hear of them.
        assert!((8..11).all(|frame| returned.give_back(frame, at(50)).is_empty()));
        assert_eq!(returned.give_back(11, at(60)).len(), 4);
    }

    #[test]
    fn a_short_queue_is_refilled_with_every_frame() {
        assert_eq!(groups_of_a_film(4, 5, 42), [1; 5]);
        assert_eq!(groups_of_a_film(2, 5, 42), [1; 5]);
    }

    // The producer suspends once it has heard nothing for five seconds.
    #[test]
    fn a_slow_film_is_heard_of_every_second() {
        assert_eq!(groups_of_a_film(16, 6, 1_000), [2; 3]);
    }

    // A seek or a suspension drops every frame that was still to be shown.
    #[test]
    fn dropping_the_queue_returns_all_of_it() {
        let returned = ReturnedFrames::default();
        (0..16).for_each(|_| returned.note_received());
        let mut sent = returned.give_back(0, at(0));
        assert!(sent.is_empty());
        (1..15).for_each(|lend_id| sent.extend(returned.give_back(lend_id, at(1))));
        assert_eq!(sent, (0..15).collect::<Vec<_>>());
    }

    #[test]
    fn nothing_waits_once_the_edge_is_gone() {
        let returned = ReturnedFrames::default();
        (0..16).for_each(|_| returned.note_received());
        assert!(returned.give_back(0, at(0)).is_empty());
        assert_eq!(returned.stop_waiting(), [0]);
        assert_eq!(returned.give_back(1, at(1)), [1]);
    }
}
