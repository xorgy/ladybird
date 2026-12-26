/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::css::css_enums::{flex_direction, flex_wrap, writing_mode};
use crate::css::css_pixels::CssPixelPoint;
use crate::layout::LayoutNodeArena;
use crate::layout::node_data::{NodeFlag, NodeKind, NodeSlotId};
use crate::layout::node_facts;
use crate::painting::paint_read::{GeometryRead, PaintRead};
use crate::painting::record::change_ticks::RowPaintChange;
use crate::painting::visual_context::dirty::VisualContextBoxDirtyKind;

pub(crate) struct PhysicalOverflowDirections {
    pub(crate) horizontal_axis_is_positive: bool,
    pub(crate) vertical_axis_is_positive: bool,
}

impl Default for PhysicalOverflowDirections {
    fn default() -> Self {
        Self {
            horizontal_axis_is_positive: true,
            vertical_axis_is_positive: true,
        }
    }
}

struct AxisDirection {
    is_horizontal: bool,
    is_reverse: bool,
}

// https://drafts.csswg.org/cssom-view/#overflow-directions
pub(crate) fn physical_overflow_directions(
    layout_arena: &LayoutNodeArena,
    node: NodeSlotId,
) -> PhysicalOverflowDirections {
    layout_arena.node_style_if_live(node).map_or_else(
        PhysicalOverflowDirections::default,
        physical_overflow_directions_of_style,
    )
}

pub(crate) fn physical_overflow_directions_of_style(
    style: crate::css::computed_value_views::ComputedValuesView<'_>,
) -> PhysicalOverflowDirections {
    // A scrolling box of a viewport or element has two overflow directions, which are the block-end and inline-end
    // directions for that viewport or element.
    let mut inline_axis = AxisDirection {
        is_horizontal: style.writing_mode() == writing_mode::HORIZONTAL_TB,
        is_reverse: style.inline_axis_is_reverse(),
    };
    let mut block_axis = AxisDirection {
        is_horizontal: !inline_axis.is_horizontal,
        is_reverse: style.block_axis_is_reverse(),
    };

    let display = style.display();
    if display.is_flex_inside() {
        let container_flex_direction = style.effective_flex_direction();
        let is_row_layout = matches!(
            container_flex_direction,
            flex_direction::ROW | flex_direction::ROW_REVERSE
        );
        let (main_axis, cross_axis) = if is_row_layout {
            (&mut inline_axis, &mut block_axis)
        } else {
            (&mut block_axis, &mut inline_axis)
        };

        if matches!(
            container_flex_direction,
            flex_direction::ROW_REVERSE | flex_direction::COLUMN_REVERSE
        ) {
            main_axis.is_reverse = !main_axis.is_reverse;
        }

        // AD-HOC: A legacy webkit box ignores `flex-wrap`, matching other engines.
        if !display.is_webkit_box_inside() && style.flex_wrap() == flex_wrap::WRAP_REVERSE {
            cross_axis.is_reverse = !cross_axis.is_reverse;
        }
    }

    let (horizontal_axis, vertical_axis) = if inline_axis.is_horizontal {
        (inline_axis, block_axis)
    } else {
        (block_axis, inline_axis)
    };
    PhysicalOverflowDirections {
        horizontal_axis_is_positive: !horizontal_axis.is_reverse,
        vertical_axis_is_positive: !vertical_axis.is_reverse,
    }
}

/// With LIBWEB_TRANSFORMS_KEEP_LAYOUT=1, a box that a changed transform paints elsewhere, such as an animated one, keeps
/// its cached layout and that of its ancestors, of which only the scrollable overflow changes.
fn transforms_keep_layout() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("LIBWEB_TRANSFORMS_KEEP_LAYOUT").is_some_and(|value| value == "1"))
}

/// The boxes a changed transform moved while cached layouts of their ancestors stayed, which may hold the scrollable
/// overflow from before the move.
#[derive(Clone)]
pub(crate) struct BoxesMovedByTransforms {
    pub(crate) keep_layout: bool,
    /// Each with its fragment cache epoch at its last move. Once that moved on, so did that of every ancestor, and no
    /// cached layout from before the move is left.
    boxes: crate::fast_hash::FastMap<NodeSlotId, u32>,
    /// While a layout commits, the containing blocks of the boxes, their containing blocks and so on.
    containing_blocks_in_commit: crate::fast_hash::FastSet<NodeSlotId>,
}

impl Default for BoxesMovedByTransforms {
    fn default() -> Self {
        Self {
            keep_layout: transforms_keep_layout(),
            boxes: Default::default(),
            containing_blocks_in_commit: Default::default(),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct ScrollableOverflowState {
    pub(crate) moved_by_transforms: BoxesMovedByTransforms,
    pub(crate) recalculation_requests: Vec<NodeSlotId>,
    pub(crate) scroll_offset_clamp_candidates: Vec<NodeSlotId>,
    pub(crate) geometry_changed: bool,
    pub(crate) needs_visual_context_update: bool,
}

impl ScrollableOverflowState {
    pub(crate) fn change_awaits_preparation(&self) -> bool {
        self.geometry_changed || self.needs_visual_context_update
    }
}

impl LayoutNodeArena {
    pub(crate) fn note_scrollable_overflow_change(
        &mut self,
        node: NodeSlotId,
        had_scrollable_overflow: bool,
        has_scrollable_overflow: bool,
        other_paint_changes: RowPaintChange,
    ) {
        self.note_paint_change(node, RowPaintChange::EVERYTHING_IT_PAINTS | other_paint_changes);
        self.update_viewport_background_and_scroll_state(node, had_scrollable_overflow, has_scrollable_overflow);
    }

    /// The caller has already invalidated the paint of the box itself.
    pub(crate) fn update_viewport_background_and_scroll_state(
        &mut self,
        node: NodeSlotId,
        had_scrollable_overflow: bool,
        has_scrollable_overflow: bool,
    ) {
        // The root background covers the viewport united with the overflow of the viewport box.
        if self.node_kind_if_live(node) == Some(NodeKind::Viewport)
            && let Some(source) = self.paint_state().root_background_source
        {
            self.note_paint_change(source.root_layout_node, RowPaintChange::DRAWING);
            if self
                .paintable_visual_context_node_handles(source.root_layout_node)
                .is_some_and(|handles| !handles.backgrounds.is_empty())
            {
                self.scrollable_overflow.needs_visual_context_update = true;
                self.note_visual_context_box_dirty(
                    source.root_layout_node,
                    VisualContextBoxDirtyKind::RecommittedInPlace,
                );
            }
        }
        if had_scrollable_overflow != has_scrollable_overflow {
            self.scrollable_overflow.needs_visual_context_update = true;
            self.paintable_rows_mut()
                .note_paint_change_in_paint_subtree(node, RowPaintChange::SCROLL_METADATA);
            self.note_visual_context_box_dirty(node, VisualContextBoxDirtyKind::ScrollableOverflowFlipped);
        }
    }

    pub(crate) fn note_scroll_offset_may_leave_range(&mut self, node: NodeSlotId) {
        if box_holds_scroll_state(self, node) {
            self.scrollable_overflow.scroll_offset_clamp_candidates.push(node);
        }
    }

    pub(crate) fn scrollable_overflow_is_settled(&self) -> bool {
        self.scrollable_overflow.recalculation_requests.is_empty()
    }

    pub(crate) fn settle_scrollable_overflow(&mut self) {
        self.recalculate_requested_fragment_overflow();
    }
}

/// Whether a box is a scroll container, or a box whose element or pseudo-element stores a scroll offset that new
/// overflow may have to clamp. The arena sets `NodeFlag::HasScrollOffset` whenever the offset a box holds changes and
/// whenever a box becomes an element's or pseudo-element's box, so the answer is one style query and one flag read.
fn box_holds_scroll_state(arena: &LayoutNodeArena, slot: NodeSlotId) -> bool {
    crate::painting::style_queries::is_scroll_container(arena, slot)
        || arena.node_flags_if_live(slot) & NodeFlag::HasScrollOffset as u32 != 0
}

/// Settles the requested overflow recalculation. Answers the scroll offsets new overflow moved out of range, each
/// clamped into it, for the document to store.
#[must_use = "the document stores the clamped scroll offsets"]
pub(crate) fn update_scrollable_overflow(arena: &mut LayoutNodeArena) -> Vec<(NodeSlotId, CssPixelPoint)> {
    arena.settle_scrollable_overflow();
    let mut clamped = Vec::new();
    let candidates = std::mem::take(&mut arena.scrollable_overflow.scroll_offset_clamp_candidates);
    let mut met = crate::fast_hash::FastSet::default();
    for slot in candidates {
        if !met.insert(slot) || !arena.slot_is_live(slot) || !arena.paintable_row_is_populated(slot) {
            continue;
        }
        let offset = arena.row_scroll_offset(slot);
        if offset == CssPixelPoint::default() {
            continue;
        }
        let Some((minimum, maximum)) =
            crate::painting::chrome_geometry::scroll_offset_bounds(&arena.paintable_rows(), slot)
        else {
            continue;
        };
        let offset_in_range = CssPixelPoint::new(
            offset.x.clamp(minimum.x, maximum.x),
            offset.y.clamp(minimum.y, maximum.y),
        );
        if offset_in_range != offset {
            clamped.push((slot, offset_in_range));
        }
    }
    clamped
}

fn overflow_directions_are_positive(style: crate::css::computed_value_views::ComputedValuesView<'_>) -> (bool, bool) {
    let directions = physical_overflow_directions_of_style(style);
    (
        directions.horizontal_axis_is_positive,
        directions.vertical_axis_is_positive,
    )
}

fn same_transforms(
    old: &crate::css::computed_value_types::TransformValues,
    new: &crate::css::computed_value_types::TransformValues,
) -> bool {
    std::ptr::eq(old, new)
        || (old.transformations == new.transformations
            && old.translate == new.translate
            && old.rotate == new.rotate
            && old.scale == new.scale
            && old.transform_box == new.transform_box
            && old.transform_origin_x == new.transform_origin_x
            && old.transform_origin_y == new.transform_origin_y
            && old.transform_origin_z == new.transform_origin_z
            && old.has_offset_path == new.has_offset_path
            && old.offset_path == new.offset_path
            && old.offset_distance == new.offset_distance
            && old.offset_position == new.offset_position
            && old.offset_anchor == new.offset_anchor
            && old.offset_rotate == new.offset_rotate)
}

impl LayoutNodeArena {
    /// Whether a change of the transforms of `slot` leaves its layout and that of its ancestors as they are, apart from
    /// their scrollable overflow. The transform of an element in SVG content is an input of the layout of that content.
    pub(crate) fn transforms_only_move_box(&self, slot: NodeSlotId) -> bool {
        self.scrollable_overflow.moved_by_transforms.keep_layout
            && crate::painting::style_queries::is_clipped_as_css_box(self, slot)
    }

    fn containing_blocks_of_boxes_moved_by_transforms(&mut self) -> crate::fast_hash::FastSet<NodeSlotId> {
        let mut containing_blocks = crate::fast_hash::FastSet::default();
        let mut boxes = std::mem::take(&mut self.scrollable_overflow.moved_by_transforms.boxes);
        boxes.retain(|&moved, &mut epoch| {
            if !self.slot_is_live(moved) || self.data(moved).fragment_cache_epoch != epoch {
                return false;
            }
            let mut node = moved;
            while self.paintable_row_is_populated(node) {
                node = self.paintable_data(node).containing_block;
                if node.is_invalid() || !self.slot_is_live(node) || !containing_blocks.insert(node) {
                    break;
                }
            }
            true
        });
        self.scrollable_overflow.moved_by_transforms.boxes = boxes;
        containing_blocks
    }

    /// The scrollable overflow in the fragments of a layout that is about to commit may be from before a transform
    /// moved a box, where the layout reused cached runs.
    pub(crate) fn begin_commit_beside_boxes_moved_by_transforms(&mut self) {
        if !self.scrollable_overflow.moved_by_transforms.boxes.is_empty() {
            self.scrollable_overflow.moved_by_transforms.containing_blocks_in_commit =
                self.containing_blocks_of_boxes_moved_by_transforms();
        }
    }

    /// Whether the scrollable overflow the box committed last is to be believed rather than that of an equal fragment
    /// the current commit brings.
    pub(crate) fn keeps_committed_overflow_of_boxes_moved_by_transforms(&self, node: NodeSlotId) -> bool {
        let containing_blocks = &self.scrollable_overflow.moved_by_transforms.containing_blocks_in_commit;
        !containing_blocks.is_empty() && containing_blocks.contains(&node)
    }

    /// Has the scrollable overflow recalculated that the commit `number` may have brought from before a transform moved a
    /// box: that of the box's containing blocks the commit met. The others keep what was recalculated before.
    pub(crate) fn end_commit_beside_boxes_moved_by_transforms(&mut self, number: u32) {
        if self.scrollable_overflow.moved_by_transforms.boxes.is_empty() {
            return;
        }
        self.scrollable_overflow
            .moved_by_transforms
            .containing_blocks_in_commit
            .clear();
        for node in self.containing_blocks_of_boxes_moved_by_transforms() {
            if self
                .committed_link_holder(node)
                .is_some_and(|(_, met_at)| met_at == number)
            {
                self.request_fragment_overflow_recalculation(node);
            }
        }
    }

    /// Compare the styles while the previous record is still pinned, as for layout inputs.
    pub(crate) fn invalidate_overflow_after_style_change(
        &mut self,
        slot: NodeSlotId,
        previous: Option<crate::layout::node_data::LayoutStyleRef>,
    ) {
        if !self.paintable_row_is_populated(slot) {
            return;
        }
        self.request_ink_overflow_recalculation(slot);
        self.request_inline_ink_overflow_recalculation(slot);
        // A style decides whether a box can be hit, its corners, its writing mode and its stroke.
        self.note_hit_test_items_changed();
        let (Some(previous), Some(style)) = (previous, self.node_style_if_live(slot)) else {
            return;
        };
        // SAFETY: The caller keeps the previous style pinned through this comparison.
        let previous = unsafe { previous.view() };
        let transform_changed = !same_transforms(previous.transform(), style.transform());
        let overflow_changed = previous.overflow_x() != style.overflow_x()
            || previous.overflow_y() != style.overflow_y()
            || overflow_directions_are_positive(previous) != overflow_directions_are_positive(style);
        let only_moves_box = !overflow_changed
            && self.transforms_only_move_box(slot)
            && crate::css::computed_values::transforms_only_move_box_apart(previous.transform(), style.transform());
        if transform_changed {
            self.request_containing_block_ink_overflow_recalculation(slot);
        }
        if !transform_changed && !overflow_changed {
            return;
        }
        if self.node_kind_if_live(slot).is_some_and(node_facts::kind_is_svg_box) {
            // SVG consumes transforms during layout, unlike CSS box overflow measurement.
            if transform_changed {
                self.set_needs_layout_update(slot, true);
            }
            return;
        }
        if only_moves_box {
            let epoch = self.data(slot).fragment_cache_epoch;
            self.scrollable_overflow.moved_by_transforms.boxes.insert(slot, epoch);
        } else {
            // NB: No cached layout of the box or its ancestors may hold the overflow the style change made stale.
            self.invalidate_fragments_of_self_and_ancestors_for_change_that_sizes_no_box(slot);
        }
        if overflow_changed {
            self.request_fragment_overflow_recalculation(slot);
        }
        self.request_fragment_overflow_recalculation_of_containing_block(slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::computed_values::ComputedStyleValueHandle;
    use crate::css::css_enums::overflow;
    use crate::css::style::layout_style::LayoutScratchStyle;
    use crate::layout::fragment_tree::FragmentLink;

    fn style_translated_by(percentage: f64) -> LayoutScratchStyle {
        LayoutScratchStyle::over_defaults(|style| {
            style.transform_mut().translate = ComputedStyleValueHandle::percentage(percentage);
        })
    }

    struct MovedBox {
        arena: LayoutNodeArena,
        root: NodeSlotId,
        container: NodeSlotId,
        moved: NodeSlotId,
    }

    impl MovedBox {
        /// A box in two others, laid out and showing `style`.
        fn showing(style: &LayoutScratchStyle, keep_layout: bool) -> Self {
            let mut arena = LayoutNodeArena::new();
            arena.scrollable_overflow.moved_by_transforms.keep_layout = keep_layout;
            let [root, container, moved] = std::array::from_fn(|_| arena.allocate_for_test().slot);
            for (node, parent) in [(root, NodeSlotId::INVALID), (container, root), (moved, container)] {
                arena.write_shape(node).set_kind(NodeKind::BlockContainer);
                arena.set_node_style(node, 0, Some(style.style()));
                if !parent.is_invalid() {
                    arena.insert_child(parent, node, NodeSlotId::INVALID);
                }
                arena.populate_paintable_row(node);
                arena.paintable_rows_mut().paintable_data_mut(node).containing_block = parent;
                let epoch = arena.data(node).fragment_cache_epoch;
                arena.set_committed_fragment_link(node, FragmentLink::for_test(node), Some(epoch));
            }
            arena.settle_scrollable_overflow();
            Self {
                arena,
                root,
                container,
                moved,
            }
        }

        fn epochs(&self) -> [u32; 3] {
            [self.root, self.container, self.moved].map(|node| self.arena.data(node).fragment_cache_epoch)
        }

        /// Whether the box and its ancestors keep their cached layouts as the box shows `style`.
        fn keeps_layouts_showing(&mut self, style: &LayoutScratchStyle) -> bool {
            let before = self.epochs();
            self.arena.install_style_record(
                self.moved,
                0,
                Some(style.style()),
                Some(self.arena.data(self.moved).style.get()),
            );
            assert!(
                !self.arena.scrollable_overflow_is_settled(),
                "the overflow of the containing block is recalculated whether or not the layouts stay"
            );
            self.arena.settle_scrollable_overflow();
            let after = self.epochs();
            assert!(after == before || after.iter().zip(before).all(|(&after, before)| after != before));
            after == before
        }

        fn free(mut self) {
            self.arena
                .free_subtree(self.root)
                .destroy_shells_and_invoke_callbacks(&crate::stage::MainThread::for_test());
        }
    }

    #[test]
    fn a_box_moved_by_a_transform_and_its_ancestors_keep_their_cached_layouts() {
        let [here, there] = [10.0, 20.0].map(style_translated_by);
        let mut kept = MovedBox::showing(&here, true);
        assert!(kept.keeps_layouts_showing(&there));
        kept.free();
        let mut relaid = MovedBox::showing(&here, false);
        assert!(!relaid.keeps_layouts_showing(&there));
        relaid.free();
    }

    #[test]
    fn a_box_that_gains_a_transform_or_changes_its_overflow_too_is_laid_out_again() {
        let untransformed = LayoutScratchStyle::over_defaults(|_| {});
        let here = style_translated_by(10.0);
        let there_and_clipped = LayoutScratchStyle::over_defaults(|style| {
            style.transform_mut().translate = ComputedStyleValueHandle::percentage(20.0);
            style.set_overflow(overflow::HIDDEN, overflow::HIDDEN);
        });
        let mut gaining = MovedBox::showing(&untransformed, true);
        assert!(!gaining.keeps_layouts_showing(&here));
        gaining.free();
        let mut losing = MovedBox::showing(&here, true);
        assert!(!losing.keeps_layouts_showing(&untransformed));
        losing.free();
        let mut clipped = MovedBox::showing(&here, true);
        assert!(!clipped.keeps_layouts_showing(&there_and_clipped));
        clipped.free();
    }

    #[test]
    fn a_commit_has_the_overflow_around_moved_boxes_recalculated_where_it_met_their_containing_blocks() {
        let [here, there] = [10.0, 20.0].map(style_translated_by);
        let mut moved = MovedBox::showing(&here, true);
        moved.arena.end_commit_beside_boxes_moved_by_transforms(1);
        assert!(moved.arena.scrollable_overflow_is_settled(), "no box moved");

        assert!(moved.keeps_layouts_showing(&there));
        moved.arena.begin_commit_beside_boxes_moved_by_transforms();
        for (node, is_around) in [(moved.root, true), (moved.container, true), (moved.moved, false)] {
            assert_eq!(
                moved.arena.keeps_committed_overflow_of_boxes_moved_by_transforms(node),
                is_around
            );
        }
        moved
            .arena
            .note_committed_link_holder(moved.root, NodeSlotId::INVALID, 2);
        moved.arena.end_commit_beside_boxes_moved_by_transforms(2);
        assert_eq!(moved.arena.scrollable_overflow.recalculation_requests, [moved.root]);
        assert!(
            !moved
                .arena
                .keeps_committed_overflow_of_boxes_moved_by_transforms(moved.root)
        );
        moved.arena.settle_scrollable_overflow();

        // Once the box is laid out again for another reason, no layout from before the move is left.
        let node = moved.moved;
        moved
            .arena
            .invalidate_fragments_of_self_and_ancestors_for_change_that_sizes_no_box(node);
        moved
            .arena
            .note_committed_link_holder(moved.root, NodeSlotId::INVALID, 3);
        moved.arena.end_commit_beside_boxes_moved_by_transforms(3);
        assert!(moved.arena.scrollable_overflow_is_settled());
        moved.free();
    }
}
