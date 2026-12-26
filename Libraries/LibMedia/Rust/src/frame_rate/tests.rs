/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;

fn rate(numerator: u32, denominator: u32) -> Option<FrameRate> {
    Some(FrameRate { numerator, denominator })
}

fn of_runs(runs: &[(u32, u32)], ticks_per_second: u32) -> Option<FrameRate> {
    FrameRate::from_frame_durations(runs.iter().copied(), ticks_per_second)
}

// The runs of a track whose every timestamp is the rate's own, rounded to a tick.
fn rounded(numerator: u64, denominator: u64, ticks_per_second: u64, frames: u64) -> Vec<(u32, u32)> {
    let at = |frame: u64| (frame * denominator * ticks_per_second + numerator / 2) / numerator;
    (0..frames)
        .map(|frame| (1, (at(frame + 1) - at(frame)) as u32))
        .collect()
}

#[test]
fn a_constant_duration_is_the_exact_rate() {
    assert_eq!(of_runs(&[(1000, 1001)], 24000), rate(24000, 1001));
    assert_eq!(of_runs(&[(1000, 1001)], 30000), rate(30000, 1001));
    assert_eq!(of_runs(&[(1000, 512)], 12288), rate(24, 1));
    assert_eq!(of_runs(&[(1000, 3600)], 90000), rate(25, 1));
    assert_eq!(of_runs(&[(1000, 1)], 60), rate(60, 1));
    // Also an unusual one: it is what the track states.
    assert_eq!(of_runs(&[(1000, 7)], 100), rate(100, 7));
}

#[test]
fn the_last_frame_may_last_any_time() {
    assert_eq!(of_runs(&[(500, 1001), (1, 4004)], 24000), rate(24000, 1001));
    assert_eq!(of_runs(&[(500, 1001), (1, 0)], 24000), rate(24000, 1001));
    // One frame alone tells nothing.
    assert_eq!(of_runs(&[(1, 1001)], 24000), None);
    assert_eq!(of_runs(&[], 24000), None);
}

#[test]
fn rounded_timestamps_give_the_rate_behind_them() {
    for ticks_per_second in [1000, 600, 90000] {
        for (numerator, denominator) in [
            (24000, 1001),
            (24, 1),
            (25, 1),
            (30000, 1001),
            (30, 1),
            (60000, 1001),
            (60, 1),
        ] {
            let runs = rounded(numerator, denominator, ticks_per_second, 2000);
            assert_eq!(
                of_runs(&runs, ticks_per_second as u32),
                rate(numerator as u32, denominator as u32),
                "{numerator}/{denominator} in {ticks_per_second}"
            );
        }
    }
    // Too few frames to tell 24 from 24000/1001 must not be the wrong one: whichever is nearest is not known then.
    let short = of_runs(&rounded(24000, 1001, 1000, 24), 1000);
    assert!(short.is_none() || short == rate(24000, 1001) || short == rate(24, 1));
}

#[test]
fn left_out_frames_keep_the_rate_and_a_variable_one_has_none() {
    assert_eq!(
        of_runs(&[(300, 1001), (2, 2002), (300, 1001), (1, 5005)], 24000),
        rate(24000, 1001)
    );
    assert_eq!(of_runs(&[(10, 1001), (10, 2002)], 24000), None);
    assert_eq!(of_runs(&[(10, 100), (10, 137), (10, 90)], 3000), None);
}

#[test]
fn nonsense_has_no_rate() {
    assert_eq!(of_runs(&[(100, 0)], 24000), None);
    assert_eq!(of_runs(&[(100, 1001)], 0), None);
    assert_eq!(
        of_runs(&[(u32::MAX, u32::MAX), (u32::MAX, u32::MAX)], u32::MAX),
        rate(1, 1)
    );
    // A slide show, and a duration of a tick that is no frame's.
    assert_eq!(of_runs(&[(100, 50000)], 1000), None);
    assert_eq!(of_runs(&[(100, 1)], 90000), None);
}

#[test]
fn a_duration_in_nanoseconds_is_rounded_too() {
    let of_nanoseconds = |nanoseconds: u64| FrameRate::from_rounded_frame_duration(nanoseconds as f64 / 1e9, 1e-6);
    assert_eq!(of_nanoseconds(41_708_333), rate(24000, 1001));
    assert_eq!(of_nanoseconds(41_708_000), rate(24000, 1001));
    assert_eq!(of_nanoseconds(41_666_666), rate(24, 1));
    assert_eq!(of_nanoseconds(41_667_000), rate(24, 1));
    assert_eq!(of_nanoseconds(33_366_666), rate(30000, 1001));
    assert_eq!(of_nanoseconds(33_333_333), rate(30, 1));
    assert_eq!(of_nanoseconds(16_683_333), rate(60000, 1001));
    assert_eq!(of_nanoseconds(16_666_666), rate(60, 1));
    assert_eq!(of_nanoseconds(8_341_666), rate(120000, 1001));
    assert_eq!(of_nanoseconds(40_000_000), rate(25, 1));
    assert_eq!(of_nanoseconds(42_000_000), None);
    assert_eq!(of_nanoseconds(0), None);
}
