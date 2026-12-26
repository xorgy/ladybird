/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::geometry::{FloatPoint, FloatRect, IntPoint, IntRect};
use libipc_rust::wire::{Decode, Encode};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Encode, Decode)]
#[repr(C)]
pub struct CornerRadius {
    pub horizontal_radius: i32,
    pub vertical_radius: i32,
}

impl CornerRadius {
    pub const fn is_present(self) -> bool {
        self.horizontal_radius > 0 && self.vertical_radius > 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Encode, Decode)]
#[repr(C)]
pub struct CornerRadii {
    pub top_left: CornerRadius,
    pub top_right: CornerRadius,
    pub bottom_right: CornerRadius,
    pub bottom_left: CornerRadius,
}

impl CornerRadii {
    pub const fn has_any_radius(self) -> bool {
        self.top_left.is_present()
            || self.top_right.is_present()
            || self.bottom_right.is_present()
            || self.bottom_left.is_present()
    }
    pub const fn uniform(radius: i32) -> Self {
        let corner = CornerRadius {
            horizontal_radius: radius,
            vertical_radius: radius,
        };
        Self {
            top_left: corner,
            top_right: corner,
            bottom_right: corner,
            bottom_left: corner,
        }
    }

    /// The parts of `rect`, clipped to with these corners, that a repaint takes in whole where it reaches them, as drawing
    /// only some of the rows and columns there draws other pixels along the edges. Four equal circular corners of a rect on
    /// whole pixels are known to be drawn alike by whatever leaves the corners whole, each with the pixel around it that
    /// antialiasing reaches. All of any other rounded rect is one part.
    pub fn parts_never_to_cut_of(self, rect: FloatRect) -> Vec<FloatRect> {
        if !self.has_any_radius() {
            return Vec::new();
        }
        let is_on_whole_pixels = [rect.x, rect.y, rect.width, rect.height]
            .into_iter()
            .all(|edge| edge.fract() == 0.0);
        if self != Self::uniform(self.top_left.horizontal_radius) || !is_on_whole_pixels {
            return vec![FloatRect {
                x: rect.x - 1.0,
                y: rect.y - 1.0,
                width: rect.width + 2.0,
                height: rect.height + 2.0,
            }];
        }
        self.corners_of(rect).to_vec()
    }

    /// Whether a corner is part of an ellipse and not of a circle. A GPU can draw all of such an edge otherwise when any
    /// part of the target is left out, however far away.
    pub fn has_an_elliptical_corner(self) -> bool {
        [self.top_left, self.top_right, self.bottom_right, self.bottom_left]
            .into_iter()
            .any(|corner| corner.is_present() && corner.horizontal_radius != corner.vertical_radius)
    }

    /// Where the four corners of `rect` curve, with the pixel around them.
    pub fn corners_of(self, rect: FloatRect) -> [FloatRect; 4] {
        [
            (self.top_left, true, true),
            (self.top_right, false, true),
            (self.bottom_right, false, false),
            (self.bottom_left, true, false),
        ]
        .map(|(corner, at_left, at_top)| {
            // Radii that do not fit are scaled down, never up.
            let width = (corner.horizontal_radius as f32).min(rect.width);
            let height = (corner.vertical_radius as f32).min(rect.height);
            FloatRect {
                x: if at_left { rect.x } else { rect.x + rect.width - width } - 1.0,
                y: if at_top { rect.y } else { rect.y + rect.height - height } - 1.0,
                width: width + 2.0,
                height: height + 2.0,
            }
        })
    }

    pub fn contains_int_point(self, point: IntPoint, rect: IntRect) -> bool {
        if !rect.contains_point(point) {
            return false;
        }
        if !self.has_any_radius() {
            return true;
        }
        let px = point.x;
        let py = point.y;
        let outside_ellipse = |r: CornerRadius, cx: i32, cy: i32| {
            let dx = (px - cx) as f32 / r.horizontal_radius as f32;
            let dy = (py - cy) as f32 / r.vertical_radius as f32;
            dx * dx + dy * dy > 1.0
        };
        if self.top_left.is_present() {
            let cx = rect.x + self.top_left.horizontal_radius;
            let cy = rect.y + self.top_left.vertical_radius;
            if px < cx && py < cy && outside_ellipse(self.top_left, cx, cy) {
                return false;
            }
        }
        if self.top_right.is_present() {
            let cx = rect.right() - self.top_right.horizontal_radius;
            let cy = rect.y + self.top_right.vertical_radius;
            if px > cx && py < cy && outside_ellipse(self.top_right, cx, cy) {
                return false;
            }
        }
        if self.bottom_right.is_present() {
            let cx = rect.right() - self.bottom_right.horizontal_radius;
            let cy = rect.bottom() - self.bottom_right.vertical_radius;
            if px > cx && py > cy && outside_ellipse(self.bottom_right, cx, cy) {
                return false;
            }
        }
        if self.bottom_left.is_present() {
            let cx = rect.x + self.bottom_left.horizontal_radius;
            let cy = rect.bottom() - self.bottom_left.vertical_radius;
            if px < cx && py > cy && outside_ellipse(self.bottom_left, cx, cy) {
                return false;
            }
        }
        true
    }

    pub fn contains_float_point(self, point: FloatPoint, rect: FloatRect) -> bool {
        if !rect.contains_point(point) {
            return false;
        }
        if !self.has_any_radius() {
            return true;
        }
        let px = point.x;
        let py = point.y;
        let outside_ellipse = |r: CornerRadius, cx: f32, cy: f32| {
            let dx = (px - cx) / r.horizontal_radius as f32;
            let dy = (py - cy) / r.vertical_radius as f32;
            dx * dx + dy * dy > 1.0
        };
        if self.top_left.is_present() {
            let cx = rect.x + self.top_left.horizontal_radius as f32;
            let cy = rect.y + self.top_left.vertical_radius as f32;
            if px < cx && py < cy && outside_ellipse(self.top_left, cx, cy) {
                return false;
            }
        }
        if self.top_right.is_present() {
            let cx = rect.right() - self.top_right.horizontal_radius as f32;
            let cy = rect.y + self.top_right.vertical_radius as f32;
            if px > cx && py < cy && outside_ellipse(self.top_right, cx, cy) {
                return false;
            }
        }
        if self.bottom_right.is_present() {
            let cx = rect.right() - self.bottom_right.horizontal_radius as f32;
            let cy = rect.bottom() - self.bottom_right.vertical_radius as f32;
            if px > cx && py > cy && outside_ellipse(self.bottom_right, cx, cy) {
                return false;
            }
        }
        if self.bottom_left.is_present() {
            let cx = rect.x + self.bottom_left.horizontal_radius as f32;
            let cy = rect.bottom() - self.bottom_left.vertical_radius as f32;
            if px < cx && py > cy && outside_ellipse(self.bottom_left, cx, cy) {
                return false;
            }
        }
        true
    }
}
