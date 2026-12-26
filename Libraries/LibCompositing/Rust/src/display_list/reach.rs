/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use libgfx_rust::{FloatRect, IntRect};

/// The rects a `Reach` can be bounded by.
pub trait RectOfReach: Copy + Default {
    fn united(self, other: Self) -> Self;
    fn intersected(self, other: Self) -> Self;
    fn is_empty(self) -> bool;
}

impl RectOfReach for IntRect {
    fn united(self, other: Self) -> Self {
        IntRect::united(self, other)
    }

    fn intersected(self, other: Self) -> Self {
        IntRect::intersected(self, other)
    }

    fn is_empty(self) -> bool {
        IntRect::is_empty(self)
    }
}

impl RectOfReach for FloatRect {
    fn united(self, other: Self) -> Self {
        FloatRect::united(self, other)
    }

    fn intersected(self, other: Self) -> Self {
        FloatRect::intersected(self, other)
    }

    fn is_empty(self) -> bool {
        FloatRect::is_empty(self)
    }
}

/// Where content can show or a filter can read: nowhere, within a rect, or anywhere at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach<Rect> {
    #[default]
    Nothing,
    Within(Rect),
    Anywhere,
}

impl<Rect: RectOfReach> Reach<Rect> {
    pub fn united(self, other: Self) -> Self {
        match (self, other) {
            (Self::Nothing, reach) | (reach, Self::Nothing) => reach,
            (Self::Within(rect), Self::Within(other)) => Self::Within(rect.united(other)),
            _ => Self::Anywhere,
        }
    }

    pub fn touches(self, rect: Rect) -> bool {
        match self {
            Self::Nothing => false,
            Self::Within(within) => !within.intersected(rect).is_empty(),
            Self::Anywhere => true,
        }
    }

    pub fn meets(self, other: Self) -> bool {
        match (self, other) {
            (Self::Nothing, _) | (_, Self::Nothing) => false,
            (Self::Within(rect), Self::Within(other)) => !rect.intersected(other).is_empty(),
            (Self::Within(rect), Self::Anywhere) | (Self::Anywhere, Self::Within(rect)) => !rect.is_empty(),
            (Self::Anywhere, Self::Anywhere) => true,
        }
    }

    /// The part of `area` it reaches, which is empty where it reaches none of it.
    pub fn part_of(self, area: Rect) -> Rect {
        match self {
            Self::Nothing => Rect::default(),
            Self::Within(rect) => rect.intersected(area),
            Self::Anywhere => area,
        }
    }

    pub fn limited_to(self, limit: Rect) -> Self {
        match self {
            Self::Nothing => Self::Nothing,
            Self::Within(rect) => Self::Within(rect.intersected(limit)),
            Self::Anywhere => Self::Within(limit),
        }
    }
}

/// At most `MOST` rects that together cover everything given to them: where content of a layer can show, told apart as
/// far as the bound allows. The bounds of a sidebar and a button at the other side of the viewport span the gap between
/// them, and what shows only in the gap meets neither. Rects are joined only where that covers nothing more, until there
/// are more than the bound: then the two whose bounds cover the least that neither does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReachRects<const MOST: usize> {
    rects: Vec<IntRect>,
    /// Twice the most that joining the two nearest rects covered between them so far. One that covers no more joins with
    /// no look at every pair, of which a layer then takes few: its runs can be thousands.
    joined_over: i64,
}

fn area(rect: IntRect) -> i64 {
    i64::from(rect.width) * i64::from(rect.height)
}

/// What the bounds of two rects cover that neither does.
fn area_between(first: IntRect, second: IntRect) -> i64 {
    area(IntRect::united(first, second)) - area(first) - area(second) + area(IntRect::intersected(first, second))
}

fn covers(outer: IntRect, inner: IntRect) -> bool {
    outer.x <= inner.x && outer.y <= inner.y && outer.right() >= inner.right() && outer.bottom() >= inner.bottom()
}

impl<const MOST: usize> ReachRects<MOST> {
    pub fn as_slice(&self) -> &[IntRect] {
        &self.rects
    }

    pub fn add(&mut self, rect: IntRect) {
        if IntRect::is_empty(rect) || self.rects.iter().any(|held| covers(*held, rect)) {
            return;
        }
        self.rects.retain(|held| !covers(rect, *held));
        let is_full = self.rects.len() >= MOST.max(1);
        let joins_over = if is_full { self.joined_over } else { 0 };
        let nearest = self
            .rects
            .iter_mut()
            .map(|held| (area_between(*held, rect), held))
            .min_by_key(|(between, _)| *between);
        if let Some((between, held)) = nearest
            && between <= joins_over
        {
            *held = IntRect::united(*held, rect);
            return;
        }
        self.rects.push(rect);
        if !is_full {
            return;
        }
        let (between, first, second) = (1..self.rects.len())
            .flat_map(|second| (0..second).map(move |first| (first, second)))
            .map(|(first, second)| (area_between(self.rects[first], self.rects[second]), first, second))
            .min()
            .expect("more than one rect is held");
        self.joined_over = self.joined_over.max(2 * between);
        self.rects[first] = IntRect::united(self.rects[first], self.rects[second]);
        self.rects.swap_remove(second);
    }

    pub(crate) fn map_in_place(&mut self, map: impl Fn(IntRect) -> IntRect) {
        for rect in &mut self.rects {
            *rect = map(*rect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects<const MOST: usize>(given: &[IntRect]) -> ReachRects<MOST> {
        let mut rects = ReachRects::default();
        for rect in given {
            rects.add(*rect);
        }
        rects
    }

    #[test]
    fn rects_join_only_where_their_bounds_cover_nothing_more() {
        let header = IntRect::new(0, 0, 1000, 60);
        let sidebar = IntRect::new(0, 60, 300, 1000);
        assert_eq!(
            rects::<8>(&[header, sidebar]).as_slice(),
            [header, sidebar],
            "a header and the sidebar it touches leave the rest of the viewport"
        );
        assert_eq!(
            rects::<8>(&[
                header,
                IntRect::new(0, 60, 1000, 20),
                IntRect::new(10, 10, 5, 5),
                IntRect::default()
            ])
            .as_slice(),
            [IntRect::new(0, 0, 1000, 80)]
        );
        assert_eq!(
            rects::<8>(&[IntRect::new(10, 10, 5, 5), IntRect::new(40, 10, 5, 5), header]).as_slice(),
            [header],
            "one that covers those held takes their place"
        );
    }

    #[test]
    fn past_the_bound_the_rects_nearest_each_other_join_and_everything_stays_covered() {
        // A column of buttons, and one far across from it, which comes last.
        let mut given: Vec<IntRect> = (0..40).map(|row| IntRect::new(1400, row * 300, 40, 30)).collect();
        let across = IntRect::new(0, 100, 40, 30);
        given.push(across);
        let held = rects::<8>(&given);
        assert_eq!(held.as_slice().len(), 8);
        assert!(held.as_slice().contains(&across), "it joins none: {held:?}");
        assert!(held.as_slice().iter().all(|rect| rect.x == 1400 || *rect == across));

        // A sidebar that comes last leaves the gap to the button beside it, and two buttons join that are nearer.
        let sidebar = IntRect::new(0, 0, 300, 1000);
        let beside = IntRect::new(360, 500, 40, 40);
        let mut given: Vec<IntRect> = (0..7).map(|row| IntRect::new(1800, 100 * row, 40, 40)).collect();
        given.extend([beside, sidebar]);
        let held = rects::<8>(&given);
        assert_eq!(held.as_slice().len(), 8);
        assert!(
            held.as_slice().contains(&sidebar) && held.as_slice().contains(&beside),
            "{held:?}"
        );

        let mut seed = 7u32;
        let mut random = |limit: i32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) % limit as u32) as i32
        };
        for _ in 0..200 {
            let given: Vec<IntRect> = (0..random(60))
                .map(|_| IntRect::new(random(1900) - 20, random(4000) - 20, random(400), random(200)))
                .collect();
            let held = rects::<8>(&given);
            assert!(held.as_slice().len() <= 8);
            let bounds = |rects: &[IntRect]| {
                rects
                    .iter()
                    .filter(|rect| !IntRect::is_empty(**rect))
                    .fold(IntRect::default(), |bounds, rect| IntRect::united(bounds, *rect))
            };
            assert_eq!(bounds(held.as_slice()), bounds(&given));
            for rect in given.iter().filter(|rect| !IntRect::is_empty(**rect)) {
                assert!(
                    held.as_slice().iter().any(|held| covers(*held, *rect)),
                    "{rect:?} of {held:?}"
                );
            }
        }
    }
}
