/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

/// The rate a video track was made at, in frames per second: `numerator / denominator` in lowest terms, neither zero.
///
/// Containers state how long a frame lasts in ticks of their own, often rounded. The rate behind that is nearly always a
/// whole number of frames per second, or a whole number divided by 1.001, so a stated duration close to one of those is
/// taken as exactly that: a compositor that repeats every frame for a whole number of refreshes needs 24000/1001 to be
/// neither 23.976 nor 24.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameRate {
    pub numerator: u32,
    pub denominator: u32,
}

/// The rates that a track can state. Below, the track is a slide show, and above, its durations are nonsense.
const FRAMES_PER_SECOND: std::ops::RangeInclusive<f64> = 1.0..=1000.0;

impl FrameRate {
    /// For frames of `ticks / ticks_per_second` seconds each, when that is what the track states exactly.
    pub fn from_exact_frame_duration(ticks: u64, ticks_per_second: u64) -> Option<Self> {
        Self::in_lowest_terms(ticks_per_second, ticks)
    }

    /// For frames of about `seconds` each, known to within `tolerance` seconds: the usual rate in that range, or none.
    pub fn from_rounded_frame_duration(seconds: f64, tolerance: f64) -> Option<Self> {
        // As long as the usual rates next to each other are further apart than the tolerance.
        let frames_per_second = seconds.recip();
        if !FRAMES_PER_SECOND.contains(&frames_per_second) {
            return None;
        }
        let whole = frames_per_second.round();
        let divided = (frames_per_second * 1.001).round();
        [(whole, 1.0), (divided * 1000.0, 1001.0)]
            .into_iter()
            .map(|(numerator, denominator)| (((denominator / numerator) - seconds).abs(), numerator, denominator))
            .filter(|(distance, ..)| *distance <= tolerance)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .and_then(|(_, numerator, denominator)| Self::in_lowest_terms(numerator as u64, denominator as u64))
    }

    /// For a track whose frames last the given ticks, as (how many in a row, ticks): the rate all of them keep, or none if
    /// the track has no constant rate. The last frame may last any time.
    pub fn from_frame_durations(runs: impl Iterator<Item = (u32, u32)> + Clone, ticks_per_second: u32) -> Option<Self> {
        let mut runs_but_last_frame = Vec::new();
        for (count, ticks) in runs {
            // An encoder splits runs only where the duration changes, so a constant rate has few of them, and a rounded
            // one has one every few frames. Enough of those tell the rate.
            if runs_but_last_frame.len() == MOST_RUNS {
                break;
            }
            runs_but_last_frame.push((u64::from(count), u64::from(ticks)));
        }
        if let Some((count, _)) = runs_but_last_frame.last_mut() {
            *count = count.saturating_sub(1);
        }
        runs_but_last_frame.retain(|(count, _)| *count != 0);
        let frames = runs_but_last_frame.iter().map(|(count, _)| count).sum::<u64>();
        let shortest = runs_but_last_frame.iter().map(|(_, ticks)| *ticks).min()?;
        let longest = runs_but_last_frame.iter().map(|(_, ticks)| *ticks).max()?;
        if shortest == longest {
            return Self::from_exact_frame_duration(shortest, u64::from(ticks_per_second));
        }
        // Rounded to ticks: neighbors are at most one tick apart, and the average is off by at most one in all.
        let total = runs_but_last_frame
            .iter()
            .map(|(count, ticks)| u128::from(*count) * u128::from(*ticks))
            .sum::<u128>();
        if longest - shortest == 1 {
            let average = total as f64 / frames as f64;
            return Self::from_rounded_frame_duration(
                average / f64::from(ticks_per_second),
                (1.0 / frames as f64) / f64::from(ticks_per_second),
            );
        }
        // Frames left out where nothing moved: those before last a whole number of frames.
        let single = runs_but_last_frame
            .iter()
            .filter(|(_, ticks)| *ticks == shortest)
            .map(|(count, _)| count)
            .sum::<u64>();
        if single * 10 >= frames * 9
            && runs_but_last_frame
                .iter()
                .all(|(_, ticks)| ticks.is_multiple_of(shortest.max(1)))
        {
            return Self::from_exact_frame_duration(shortest, u64::from(ticks_per_second));
        }
        None
    }

    fn in_lowest_terms(numerator: u64, denominator: u64) -> Option<Self> {
        let (mut a, mut b) = (numerator, denominator);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let numerator = u32::try_from(numerator.checked_div(a)?).ok()?;
        let denominator = u32::try_from(denominator / a).ok()?;
        (denominator != 0 && FRAMES_PER_SECOND.contains(&(f64::from(numerator) / f64::from(denominator))))
            .then_some(Self { numerator, denominator })
    }
}

/// More than a rounded rate needs before its average is exact enough to tell 24 from 24000/1001 in milliseconds.
const MOST_RUNS: usize = 4096;

#[cfg(test)]
mod tests;
