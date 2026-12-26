/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Whether the tiles of a page that did not change key alike from one display list of it to the next, as WebContent
//! records them while the page scrolls: each list for a window of its own around the view. A page store keeps rows by
//! the keys of what they show (layer identity, cell and content hash), so a key that differs for the same pixels
//! repaints rows that showed the right content.

use super::*;
use crate::display_list::commands::VISUAL_VIEWPORT_NODE_INDEX;
use crate::display_list::commands::{ContextRef, SpatialNodeIndex};
use crate::display_list::layers::planning::{LayerStackInputs, plan_layer_stack};
use crate::display_list::layers::{CompositingIdentity, LayerIdentity};
use crate::display_list::placement::{RasterSpaces, WhatEverySpaceOfTreeShares, raster_scroll_offsets};
use crate::display_list::test_fixtures::{
    GREEN, ListOfOneChunk, NO_FRAME_STATE, VIEWPORT, canvas, fill, nested_context, scroll_bar, scroll_node,
    scroll_record, tree_with_root_isolation_effect,
};
use crate::display_list::tiles::{TILE_HEIGHT_IN_DEVICE_PIXELS, TILE_WIDTH_IN_DEVICE_PIXELS};
use crate::visual_context::{
    ClipData, ClipNodeData, ClipNodeIndex, CompositorScrollTable, SpatialData, VisualContextTree,
};
use libgfx_rust::{AffineTransform, Color, CornerRadii, FloatPoint, IntRect};

const PAGE_HEIGHT: i32 = 9000;
const TEXT: Color = Color::from_rgb(32, 33, 34);
const PAGE: Color = Color::from_rgb(255, 255, 255);
const CODE: Color = Color::from_rgb(246, 246, 246);
const BUTTON: Color = Color::from_rgb(208, 215, 222);

type TileKeysOfPage = HashMap<(LayerIdentity, TileCoord), ContentHash>;
type MediaKeysOfPage = HashMap<LayerIdentity, ContentHash>;

/// A page of lines of text with a code block every `spacing` rows, as GitHub and Stack Overflow show code: a scroller of
/// its own with a scroll bar, and a copy button over its corner, painted after it. Some of the blocks are scrollers in
/// use, which get layers of their own.
struct PageWithCodeBlocks {
    tree: VisualContextTree,
    document: ContextRef,
    blocks: Vec<(IntRect, ContextRef)>,
    /// Beside each block, an advertisement's frame and a canvas, each a layer of its own, in clips of their own inside
    /// the viewport's: none where the page draws no media.
    media: Option<Vec<ContextRef>>,
    /// A scroller in use as wide as the page, a note of which is painted after each block over its lower edge, as
    /// positioned content interleaves with the blocks in paint order: a placement that every block's run shares.
    aside: Option<ContextRef>,
}

impl PageWithCodeBlocks {
    /// The page with media beside each block, as Stack Overflow shows advertisements, and its document clipped to the
    /// viewport, as WebContent clips it.
    fn with_media_every(spacing: i32) -> Self {
        let mut page = Self::every(spacing);
        let viewport_clip = page.tree.append_clip(
            ClipNodeData::rect_clip(VIEWPORT.to_float()),
            ClipNodeIndex::NONE,
            VISUAL_VIEWPORT_NODE_INDEX,
        );
        page.document.clip = viewport_clip;
        for (_, context) in &mut page.blocks {
            context.clip = viewport_clip;
        }
        let media = page
            .blocks
            .iter()
            .map(|&(block, _)| {
                let frame = IntRect::new(block.right() + 20, block.y, 120, 90);
                let clip = page.tree.append_clip(
                    ClipNodeData::rect_clip(frame.to_float()),
                    viewport_clip,
                    page.document.spatial,
                );
                ContextRef { clip, ..page.document }
            })
            .collect();
        page.media = Some(media);
        page
    }

    /// The page with media beside each block, each faded inside an effect of its own, which the compositor composites
    /// as it holds a layer of its own: an effect whose tiles a page store keys by the composited node.
    fn with_faded_media_every(spacing: i32) -> Self {
        Self::with_media_every_faded_to(spacing, 0.5)
    }

    /// The page with media beside each block, each faded to `opacity` inside an effect of its own.
    fn with_media_every_faded_to(spacing: i32, opacity: f32) -> Self {
        let mut page = Self::with_media_every(spacing);
        let faded = |tree: &mut VisualContextTree, context: ContextRef| {
            tree.append_effect_node_under(
                context,
                crate::display_list::test_fixtures::effects(
                    opacity,
                    libgfx_rust::CompositingAndBlendingOperator::Normal,
                ),
            )
        };
        let media = page.media.take().expect("the page has media");
        page.media = Some(
            media
                .into_iter()
                .map(|context| faded(&mut page.tree, context))
                .collect(),
        );
        page
    }

    fn every(spacing: i32) -> Self {
        Self::of(spacing, false)
    }

    /// The page with a note of an aside painted after each block.
    fn with_aside_every(spacing: i32) -> Self {
        Self::of(spacing, true)
    }

    fn of(spacing: i32, with_aside: bool) -> Self {
        let rects: Vec<IntRect> = (1..PAGE_HEIGHT / spacing)
            .map(|index| IntRect::new(40, index * spacing, 600, 180))
            .collect();
        let (mut tree, viewport) = tree_with_root_isolation_effect(1.0);
        let document = scroll_node(&mut tree, VISUAL_VIEWPORT_NODE_INDEX);
        let max_scroll = (PAGE_HEIGHT - VIEWPORT.height) as f32;
        let mut records = vec![scroll_record(
            document,
            VISUAL_VIEWPORT_NODE_INDEX,
            VIEWPORT,
            max_scroll,
            true,
        )];
        let mut contexts = vec![ContextRef {
            spatial: document,
            ..viewport
        }];
        for &scrollport in &rects {
            let block = scroll_node(&mut tree, document);
            records.push(scroll_record(block, document, scrollport, 500.0, false));
            contexts.push(ContextRef {
                spatial: block,
                ..viewport
            });
        }
        let aside = with_aside.then(|| {
            let node = scroll_node(&mut tree, document);
            records.push(scroll_record(
                node,
                document,
                IntRect::new(0, 0, VIEWPORT.width, PAGE_HEIGHT),
                500.0,
                false,
            ));
            ContextRef {
                spatial: node,
                ..viewport
            }
        });
        assert!(tree.set_compositor_scroll_table(CompositorScrollTable {
            nodes: records.into(),
            ..CompositorScrollTable::default()
        }));
        Self {
            tree,
            document: contexts[0],
            blocks: rects.into_iter().zip(contexts[1..].iter().copied()).collect(),
            media: None,
            aside,
        }
    }

    /// The scrollers in use, which get spaces of their own: as many as the compositor keeps in use, every other code
    /// block from the third, which the pointer rested over or the wheel scrolled.
    fn scrollers_in_use(&self) -> Vec<SpatialNodeIndex> {
        let mut scrollers = vec![self.document.spatial];
        scrollers.extend(self.aside.map(|aside| aside.spatial));
        scrollers.extend(
            self.blocks
                .iter()
                .skip(2)
                .step_by(2)
                .take(6)
                .map(|(_, context)| context.spatial),
        );
        scrollers.sort_by_key(|node| node.0);
        scrollers
    }

    /// The list WebContent records for the page rows `window`, with `id` in its records nowhere: the page's background,
    /// which reaches into every window, and the boxes that show in the window, in paint order.
    fn recorded_for(&self, window: (i32, i32)) -> Arc<DisplayListStorage> {
        let shows = |rect: IntRect| rect.y < window.1 && rect.bottom() > window.0;
        let mut list = ListOfOneChunk::default().with(
            fill(IntRect::new(0, 0, VIEWPORT.width, PAGE_HEIGHT), PAGE),
            self.document,
        );
        let mut blocks = self.blocks.iter().enumerate().peekable();
        for line in (20..PAGE_HEIGHT - 20).step_by(24) {
            let text = IntRect::new(40, line, 400, 14);
            if let Some(&(index, &(block, context))) = blocks.peek()
                && block.y <= text.bottom()
            {
                blocks.next();
                if let Some(media) = &self.media
                    && shows(block)
                {
                    let frame = IntRect::new(block.right() + 20, block.y, 120, 90);
                    list = list
                        .with(nested_context(frame, 100 + index as u64, media[index]), media[index])
                        .with(
                            canvas(IntRect::new(frame.x, frame.bottom() + 10, 120, 60), index as u64),
                            self.document,
                        );
                }
                if shows(block) {
                    let button = IntRect::new(block.right() - 48, block.y + 8, 32, 24);
                    list = list
                        .with(fill(block, CODE), self.document)
                        .with(fill(IntRect::new(block.x + 8, block.y + 8, 900, 14), GREEN), context)
                        .with(
                            scroll_bar(
                                context.spatial,
                                IntRect::new(block.right() - 10, block.y, 10, block.height),
                            ),
                            self.document,
                        )
                        .with(fill(button, BUTTON), self.document);
                    if let Some(aside) = self.aside {
                        // Over the block's lower edge and the line below it, which is painted after it.
                        list = list.with(fill(IntRect::new(100, block.bottom() - 10, 300, 60), BUTTON), aside);
                    }
                }
                continue;
            }
            if !self.blocks.iter().any(|(block, _)| !block.intersected(text).is_empty()) && shows(text) {
                list = list.with(fill(text, TEXT), self.document);
            }
        }
        list.storage()
    }

    /// The key of every layer of media of the document's space whose reach lies within page rows `rows`, as the list
    /// recorded for the window around `view` keys them with the page scrolled to `view`.
    fn media_keys_at(&self, view: i32, rows: (i32, i32)) -> MediaKeysOfPage {
        let list = self.recorded_for(window_around(view));
        let offsets = self.scroll_offsets_at(view);
        let stack = plan_layer_stack(&LayerStackInputs {
            list: &list,
            tree: &self.tree,
            scroll_offsets: &offsets,
            viewport_rect: VIEWPORT,
            scrollers_in_use: &self.scrollers_in_use(),
            still_canvases: &[],
        })
        .stack;
        let list_keying = TileKeyingOfList::new(&list, &self.tree, &stack, NO_FRAME_STATE);
        let spaces = RasterSpaces::of_spaces(&self.tree, stack.spaces.clone());
        let shares = WhatEverySpaceOfTreeShares::of(&self.tree);
        let mut keys = HashMap::new();
        for (index, layer) in stack.layers().enumerate() {
            let space = stack.space_of_layer(LayerIndex(index));
            let Some(media) = layer.content.placed_media() else {
                continue;
            };
            if layer.reach.y < rows.0 || layer.reach.bottom() > rows.1 {
                continue;
            }
            let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
            let geometry = RasterSpaceGeometry::new(&self.tree, &spaces, space, offsets, &shares);
            let raster_space = TileKeyingOfRasterSpace::new(&list_keying, &geometry);
            keys.insert(layer.identity, raster_space.content_hash_of_media(media));
        }
        keys
    }

    /// The identity and key of every composited effect of the document's space whose reach lies within page rows `rows`,
    /// as the list recorded for the window around `view` keys them with the page scrolled to `view`.
    fn effect_keys_at(&self, view: i32, rows: (i32, i32)) -> HashMap<CompositingIdentity, ContentHash> {
        let list = self.recorded_for(window_around(view));
        let offsets = self.scroll_offsets_at(view);
        let stack = plan_layer_stack(&LayerStackInputs {
            list: &list,
            tree: &self.tree,
            scroll_offsets: &offsets,
            viewport_rect: VIEWPORT,
            scrollers_in_use: &self.scrollers_in_use(),
            still_canvases: &[],
        })
        .stack;
        let list_keying = TileKeyingOfList::new(&list, &self.tree, &stack, NO_FRAME_STATE);
        let spaces = RasterSpaces::of_spaces(&self.tree, stack.spaces.clone());
        let shares = WhatEverySpaceOfTreeShares::of(&self.tree);
        let mut keys = HashMap::new();
        for group in stack.groups() {
            let crate::display_list::reach::Reach::Within(reach) = group.reach else {
                continue;
            };
            if reach.y < rows.0 || reach.bottom() > rows.1 {
                continue;
            }
            let space = group.placement.raster_space_index;
            let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
            let geometry = RasterSpaceGeometry::new(&self.tree, &spaces, space, offsets, &shares);
            let raster_space = TileKeyingOfRasterSpace::new(&list_keying, &geometry);
            keys.insert(
                group.identity,
                raster_space.content_hash_of_composited_effect(group.effect),
            );
        }
        keys
    }

    fn scroll_offsets_at(&self, view: i32) -> Vec<FloatPoint> {
        let mut offsets = vec![FloatPoint::default(); self.tree.spatial_nodes.len()];
        offsets[self.document.spatial.0 as usize] = FloatPoint { x: 0.0, y: view as f32 };
        offsets
    }

    /// What each placement of the document's space composites in each tile within page rows `rows`, its layers' tiles
    /// folded bottom up as a page store folds them, as the list recorded for the window around `view` keys them with
    /// the page scrolled to `view`.
    fn composited_keys_at(
        &self,
        view: i32,
        rows: (i32, i32),
    ) -> HashMap<(CompositingIdentity, TileCoord), ContentHash> {
        let list = self.recorded_for(window_around(view));
        let offsets = self.scroll_offsets_at(view);
        let stack = plan_layer_stack(&LayerStackInputs {
            list: &list,
            tree: &self.tree,
            scroll_offsets: &offsets,
            viewport_rect: VIEWPORT,
            scrollers_in_use: &self.scrollers_in_use(),
            still_canvases: &[],
        })
        .stack;
        let list_keying = TileKeyingOfList::new(&list, &self.tree, &stack, NO_FRAME_STATE);
        let spaces = RasterSpaces::of_spaces(&self.tree, stack.spaces.clone());
        let shares = WhatEverySpaceOfTreeShares::of(&self.tree);
        let shown = IntRect::new(0, rows.0, VIEWPORT.width, rows.1 - rows.0);
        let mut keys: HashMap<(CompositingIdentity, TileCoord), ContentHash> = HashMap::new();
        for (index, layer) in stack.layers().enumerate() {
            let layer_index = LayerIndex(index);
            let space = stack.space_of_layer(layer_index);
            if !matches!(layer.content, LayerContent::Painted(_)) {
                continue;
            }
            let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
            let geometry = RasterSpaceGeometry::new(&self.tree, &spaces, space, offsets, &shares);
            let raster_space = TileKeyingOfRasterSpace::new(&list_keying, &geometry);
            let mut tile_keys = raster_space.bind_layer(&stack, layer_index);
            let settings = LayerRasterSettings {
                raster_space_identity: stack.spaces[space.0].identity,
                clear_color: Color::TRANSPARENT,
                root_group_color: Color::TRANSPARENT,
                allows_lcd_text: false,
            };
            raster_space.key_shown_tiles(&mut tile_keys, &stack, settings.content_hash(), shown, shown);
            let placement = stack.placement_identity_of_layer(layer_index);
            for tile in tile_keys.tiles_within(shown) {
                let below = keys.get(&(placement, tile.coord)).copied();
                keys.insert(
                    (placement, tile.coord),
                    content_hash_composited_over(below, placement, tile.content_hash),
                );
            }
        }
        keys
    }

    /// The key of every painted tile of the document's space within page rows `rows`, as the list recorded for the
    /// window around `view` keys them with the page scrolled to `view`.
    fn tile_keys_at(&self, view: i32, rows: (i32, i32)) -> TileKeysOfPage {
        let list = self.recorded_for(window_around(view));
        let mut offsets = vec![FloatPoint::default(); self.tree.spatial_nodes.len()];
        offsets[self.document.spatial.0 as usize] = FloatPoint { x: 0.0, y: view as f32 };
        let stack = plan_layer_stack(&LayerStackInputs {
            list: &list,
            tree: &self.tree,
            scroll_offsets: &offsets,
            viewport_rect: VIEWPORT,
            scrollers_in_use: &self.scrollers_in_use(),
            still_canvases: &[],
        })
        .stack;
        let list_keying = TileKeyingOfList::new(&list, &self.tree, &stack, NO_FRAME_STATE);
        let spaces = RasterSpaces::of_spaces(&self.tree, stack.spaces.clone());
        let shares = WhatEverySpaceOfTreeShares::of(&self.tree);
        let shown = IntRect::new(0, rows.0, VIEWPORT.width, rows.1 - rows.0);
        let mut keys = HashMap::new();
        for (index, layer) in stack.layers().enumerate() {
            let layer_index = LayerIndex(index);
            let space = stack.space_of_layer(layer_index);
            if stack.spaces[space.0].anchor != self.document.spatial
                || !matches!(layer.content, LayerContent::Painted(_))
            {
                continue;
            }
            let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
            let geometry = RasterSpaceGeometry::new(&self.tree, &spaces, space, offsets, &shares);
            let raster_space = TileKeyingOfRasterSpace::new(&list_keying, &geometry);
            let mut tile_keys = raster_space.bind_layer(&stack, layer_index);
            let settings = LayerRasterSettings {
                raster_space_identity: stack.spaces[space.0].identity,
                clear_color: Color::TRANSPARENT,
                root_group_color: Color::TRANSPARENT,
                allows_lcd_text: false,
            };
            raster_space.key_shown_tiles(&mut tile_keys, &stack, settings.content_hash(), shown, shown);
            for tile in tile_keys.tiles_within(shown) {
                keys.insert((layer.identity, tile.coord), tile.content_hash);
            }
        }
        keys
    }
}

/// The page rows WebContent records around a view of the viewport's height: two viewports past each side.
fn window_around(view: i32) -> (i32, i32) {
    let margin = 2 * VIEWPORT.height;
    (view - margin, view + VIEWPORT.height + margin)
}

/// The keys of `after` that `before` lacks or holds with another hash, and the keys of `before` that `after` lacks.
fn keys_that_differ(before: &TileKeysOfPage, after: &TileKeysOfPage) -> Vec<(LayerIdentity, TileCoord)> {
    let mut differ: Vec<_> = after
        .iter()
        .filter(|(key, hash)| before.get(key) != Some(hash))
        .map(|(key, _)| *key)
        .collect();
    differ.extend(before.keys().filter(|key| !after.contains_key(key)));
    differ
}

// A page that did not change, recorded again as the view scrolls, keys every tile that both windows hold whole alike:
// its layers keep their names and its tiles their hashes. In run 5797 a page store found 65% of the rows it checked
// damaged on pages at rest. Code blocks that the window left above the view took a layer of the page's placement each
// with them, and the layers of the page below them were named by count, so each was named anew.
#[test]
fn a_page_that_did_not_change_keys_its_tiles_alike_wherever_its_list_was_recorded() {
    let page = PageWithCodeBlocks::every(700);
    // The views a wheel passes as it scrolls the page down, each recorded for a window placed around it, and a few
    // farther apart.
    let views: Vec<i32> = (0..10).map(|step| 1000 + step * 650).collect();
    let mut pairs: Vec<(i32, i32)> = views.windows(2).map(|pair| (pair[0], pair[1])).collect();
    pairs.extend([(1000, 1000), (1000, 2900), (4700, 3000), (2000, 6100)]);
    for (first, second) in pairs {
        let (window_a, window_b) = (window_around(first), window_around(second));
        // The rows both windows hold, past the tile at each edge, which a window holds only part of.
        let rows = (
            window_a.0.max(window_b.0) + TILE_HEIGHT_IN_DEVICE_PIXELS,
            window_a.1.min(window_b.1) - TILE_HEIGHT_IN_DEVICE_PIXELS,
        );
        if rows.0 >= rows.1 {
            continue;
        }
        let before = page.tile_keys_at(first, rows);
        let after = page.tile_keys_at(second, rows);
        assert!(
            !after.is_empty(),
            "views {first} and {second} share tiles in rows {rows:?}"
        );
        assert_eq!(
            keys_that_differ(&before, &after),
            vec![],
            "views {first} and {second} key the tiles of rows {rows:?} alike"
        );
    }
}

// The layers of a page's placement split around code blocks are named by what is before them, so the layer over a code
// block keeps its name when the blocks above it leave the window, and is told apart from the layers over other blocks.
#[test]
fn the_layer_over_a_code_block_keeps_its_name_when_the_blocks_above_leave_the_window() {
    let page = PageWithCodeBlocks::every(700);
    let rows_of_block = |block: IntRect| (block.y, block.bottom());
    let block = page.blocks[4].0;
    let identities_at = |view: i32| -> Vec<LayerIdentity> {
        let mut identities: Vec<_> = page
            .tile_keys_at(view, rows_of_block(block))
            .into_keys()
            .map(|(identity, _)| identity)
            .collect();
        identities.sort_by_key(|identity| format!("{identity:?}"));
        identities.dedup();
        identities
    };
    let near_the_top = identities_at(block.y - 2 * VIEWPORT.height);
    assert!(
        near_the_top.len() >= 2,
        "the block's rows hold the page's base and the layer over the block"
    );
    assert_eq!(identities_at(block.y + VIEWPORT.height), near_the_top);
}

/// The band hashes of the tile of the page's base layer at `coord`, as `list` keys them.
fn band_hashes_of_base_tile(
    tree: &VisualContextTree,
    list: &DisplayListStorage,
    coord: TileCoord,
) -> Option<[ContentHash; TILE_BANDS]> {
    let stack = plan_layer_stack(&LayerStackInputs {
        list,
        tree,
        scroll_offsets: &[],
        viewport_rect: VIEWPORT,
        scrollers_in_use: &tree.compositor_scroll_table().scrollers_a_wheel_can_scroll(),
        still_canvases: &[],
    })
    .stack;
    let list_keying = TileKeyingOfList::new(list, tree, &stack, NO_FRAME_STATE);
    let spaces = RasterSpaces::of_spaces(tree, stack.spaces.clone());
    let shares = WhatEverySpaceOfTreeShares::of(tree);
    let layer_index = stack.base_layer;
    let space = stack.space_of_layer(layer_index);
    let geometry = RasterSpaceGeometry::new(tree, &spaces, space, Arc::default(), &shares);
    let raster_space = TileKeyingOfRasterSpace::new(&list_keying, &geometry);
    let mut tile_keys = raster_space.bind_layer(&stack, layer_index);
    let shown = coord.cell_rect();
    raster_space.key_shown_tiles(&mut tile_keys, &stack, 0, shown, shown);
    tile_keys.tile(coord).expect("the base holds the tile").band_hashes
}

// A change in a few rows of a cell, as a link the pointer comes to rest on draws, changes the hashes of the bands it
// draws in and no other, so a page store keeps the other rows of the cell.
#[test]
fn a_change_in_a_few_rows_of_a_cell_changes_the_hash_of_the_bands_it_draws_in_only() {
    let page = PageWithCodeBlocks::every(4000);
    let list_with_link_of = |color: Color| {
        ListOfOneChunk::default()
            .with(fill(IntRect::new(0, 0, VIEWPORT.width, 600), PAGE), page.document)
            .with(fill(IntRect::new(40, 100, 300, 14), TEXT), page.document)
            .with(fill(IntRect::new(40, 200, 120, 14), color), page.document)
            .storage()
    };
    let coord = TileCoord::new(0, 0);
    let before = band_hashes_of_base_tile(&page.tree, &list_with_link_of(TEXT), coord).expect("bands are keyed");
    let after = band_hashes_of_base_tile(&page.tree, &list_with_link_of(GREEN), coord).expect("bands are keyed");
    let changed: Vec<usize> = (0..TILE_BANDS).filter(|&band| before[band] != after[band]).collect();
    // The link at rows 200 to 214, with a pixel of antialiasing, is in the band of rows 192 to 256.
    assert_eq!(changed, vec![3]);
    assert_eq!(
        rect_of_tile_band(coord, 3),
        IntRect::new(0, 192, TILE_WIDTH_IN_DEVICE_PIXELS, 64)
    );
}

// The layers of media of a page that did not change, an advertisement's frame and a canvas beside each code block and
// the scroll bars of the blocks in use, key alike in every list that holds them whole, whatever the view and the window:
// in run 5799 a page store found the rows of media changed in every check on Stack Overflow (`media=changed:16726`).
#[test]
fn the_media_of_a_page_that_did_not_change_key_alike_wherever_its_list_was_recorded() {
    let page = PageWithCodeBlocks::with_media_every(700);
    let views: Vec<i32> = (0..10).map(|step| 1000 + step * 650).collect();
    let mut pairs: Vec<(i32, i32)> = views.windows(2).map(|pair| (pair[0], pair[1])).collect();
    pairs.extend([(1000, 1000), (1000, 2900), (4700, 3000), (2000, 6100)]);
    let mut compared = 0;
    for (first, second) in pairs {
        let (window_a, window_b) = (window_around(first), window_around(second));
        let rows = (window_a.0.max(window_b.0), window_a.1.min(window_b.1));
        if rows.0 >= rows.1 {
            continue;
        }
        let before = page.media_keys_at(first, rows);
        let after = page.media_keys_at(second, rows);
        assert_eq!(
            before.keys().collect::<std::collections::HashSet<_>>(),
            after.keys().collect::<std::collections::HashSet<_>>(),
            "views {first} and {second} name the same media in rows {rows:?}"
        );
        for (identity, hash) in &after {
            assert_eq!(
                before.get(identity),
                Some(hash),
                "views {first} and {second} key {identity:?} alike"
            );
        }
        compared += after.len();
    }
    assert!(compared > 0, "the windows share media");
}

// Media that differ key apart: another canvas, a frame of another context, or the same one elsewhere.
#[test]
fn media_that_differ_key_apart() {
    let page = PageWithCodeBlocks::with_media_every(700);
    let keys = page.media_keys_at(1000, (0, PAGE_HEIGHT));
    let hashes: std::collections::HashSet<_> = keys.values().collect();
    assert!(keys.len() >= 4, "{keys:?}");
    assert_eq!(hashes.len(), keys.len(), "every medium keys apart: {keys:?}");
}

// What a page composites in each tile, folded over the layers of each placement as a page store folds it, is the same
// in every list that holds the tile whole, though the layers are not: an aside's note painted after each block, which
// every block's run shares a placement with, splits the page into layers that packing combines differently as blocks
// leave the window, and that are named by their neighbors. Keyed by layer names, those tiles were new (run 5799).
#[test]
fn what_a_page_composites_in_each_tile_keys_alike_however_its_layers_were_split() {
    let page = PageWithCodeBlocks::with_aside_every(700);
    let views: Vec<i32> = (0..10).map(|step| 1000 + step * 650).collect();
    let mut names_differed = false;
    for pair in views.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        let (window_a, window_b) = (window_around(first), window_around(second));
        let rows = (
            window_a.0.max(window_b.0) + TILE_HEIGHT_IN_DEVICE_PIXELS,
            window_a.1.min(window_b.1) - TILE_HEIGHT_IN_DEVICE_PIXELS,
        );
        if rows.0 >= rows.1 {
            continue;
        }
        names_differed |=
            !keys_that_differ(&page.tile_keys_at(first, rows), &page.tile_keys_at(second, rows)).is_empty();
        let (before, after) = (
            page.composited_keys_at(first, rows),
            page.composited_keys_at(second, rows),
        );
        assert!(!after.is_empty());
        assert_eq!(
            before, after,
            "views {first} and {second} composite the tiles of rows {rows:?} alike"
        );
    }
    assert!(
        names_differed,
        "the page splits its layers differently from window to window"
    );
}

// Different content in a tile composites to another key: a placement's layers folded in another order, or one of them
// with other content, never key alike.
#[test]
fn content_composited_otherwise_keys_apart() {
    let (a, b) = (CompositingIdentity(1), CompositingIdentity(2));
    let over = content_hash_composited_over;
    let one = over(None, a, 10);
    assert_ne!(over(Some(one), a, 20), over(Some(over(None, a, 20)), a, 10), "order");
    assert_ne!(over(Some(one), a, 20), over(Some(one), a, 21), "content");
    assert_ne!(over(None, a, 10), over(None, b, 10), "placement");
    assert_ne!(over(None, a, 10), over(Some(over(None, a, 0)), a, 10), "a layer below");
}

// A composited effect of a page that did not change, a faded advertisement's frame beside each code block, keeps its
// identity and its key in every list that holds it whole, and the tiles each placement composites inside and around it
// key alike: a page store finds a piece whose identity is new, or whose key changed, damaged (run 5802's Wikipedia
// checks found `effect=new:742` with `tile=new:17016` in the same rows).
#[test]
fn the_composited_effects_of_a_page_that_did_not_change_key_alike_wherever_its_list_was_recorded() {
    let page = PageWithCodeBlocks::with_faded_media_every(700);
    let views: Vec<i32> = (0..10).map(|step| 1000 + step * 650).collect();
    let mut pairs: Vec<(i32, i32)> = views.windows(2).map(|pair| (pair[0], pair[1])).collect();
    pairs.extend([(1000, 1000), (1000, 2900), (4700, 3000), (2000, 6100)]);
    let (mut effects_compared, mut tiles_compared) = (0, 0);
    for (first, second) in pairs {
        let (window_a, window_b) = (window_around(first), window_around(second));
        let rows = (
            window_a.0.max(window_b.0) + TILE_HEIGHT_IN_DEVICE_PIXELS,
            window_a.1.min(window_b.1) - TILE_HEIGHT_IN_DEVICE_PIXELS,
        );
        if rows.0 >= rows.1 {
            continue;
        }
        let (before, after) = (page.effect_keys_at(first, rows), page.effect_keys_at(second, rows));
        assert_eq!(
            before, after,
            "views {first} and {second} name and key the composited effects of rows {rows:?} alike"
        );
        effects_compared += after.len();
        let (before, after) = (
            page.composited_keys_at(first, rows),
            page.composited_keys_at(second, rows),
        );
        assert_eq!(
            before, after,
            "views {first} and {second} composite the tiles of rows {rows:?} alike"
        );
        tiles_compared += after.len();
    }
    assert!(effects_compared > 0, "the windows share composited effects");
    assert!(tiles_compared > 0, "the windows share tiles");
}

// Composited effects that differ key apart: the same fade over another frame is another effect, and so is another
// fade over the same frame.
#[test]
fn composited_effects_that_differ_key_apart() {
    let page = PageWithCodeBlocks::with_faded_media_every(700);
    let keys = page.effect_keys_at(1000, (0, PAGE_HEIGHT));
    // The list recorded around view 1000 holds the blocks of its window, three of them with their frames.
    assert!(keys.len() >= 3, "{keys:?}");
    let hashes: std::collections::HashSet<_> = keys.values().collect();
    assert_eq!(hashes.len(), keys.len(), "every effect keys apart: {keys:?}");
    // Another fade over the same frame: the same effects, by identity, each keyed apart from its other fade.
    let refaded = PageWithCodeBlocks::with_media_every_faded_to(700, 0.4).effect_keys_at(1000, (0, PAGE_HEIGHT));
    assert_eq!(
        refaded.keys().collect::<std::collections::HashSet<_>>(),
        keys.keys().collect::<std::collections::HashSet<_>>(),
        "a fade changes no identity"
    );
    for (identity, key) in &keys {
        assert_ne!(refaded[identity], *key, "fades 0.5 and 0.4 of {identity:?} key apart");
    }
}

// Run 5812: live content that moves within its space, as a frame inside a sticky box whose space is another's does, is
// reached as far as the clips fixed in that space let it show, which is a whole column of the page. Each of the
// advertisement's frames on Stack Overflow damaged and keyed all 3389 of those rows. Where it shows at the values the
// space is rastered at is where its drawn rect is, and that is what tells its damage and its keys.
#[test]
fn media_that_moves_within_its_space_is_told_where_it_shows_at_the_values_rastered() {
    use crate::display_list::test_fixtures::{box_sticking_to_top_of_document, tree_with_document_scroll};
    use crate::visual_context::SpatialData;
    let (mut tree, _, document) = tree_with_document_scroll();
    let outer = tree.append_spatial(
        SpatialData::Sticky(box_sticking_to_top_of_document(document.spatial, 100.0, 600.0)),
        document.spatial,
    );
    let inner = tree.append_spatial(
        SpatialData::Sticky(box_sticking_to_top_of_document(document.spatial, 300.0, 100.0)),
        outer,
    );
    let ad = ContextRef {
        spatial: inner,
        ..document
    };
    let list = ListOfOneChunk::default()
        .with(fill(IntRect::new(0, 0, 800, 2600), GREEN), document)
        .with(
            fill(IntRect::new(0, 100, 800, 600), GREEN),
            ContextRef {
                spatial: outer,
                ..document
            },
        )
        .with(nested_context(IntRect::new(20, 300, 120, 90), 7, ad), ad)
        .with(canvas(IntRect::new(200, 310, 60, 60), 8), ad);
    let storage = list.storage();
    let offsets = vec![FloatPoint::default(); tree.spatial_nodes.len()];
    let stack = plan_layer_stack(&LayerStackInputs {
        list: &storage,
        tree: &tree,
        scroll_offsets: &offsets,
        viewport_rect: VIEWPORT,
        scrollers_in_use: &[document.spatial],
        still_canvases: &[],
    })
    .stack;
    let list_keying = TileKeyingOfList::new(&storage, &tree, &stack, NO_FRAME_STATE);
    let spaces = RasterSpaces::of_spaces(&tree, stack.spaces.clone());
    let shares = WhatEverySpaceOfTreeShares::of(&tree);
    let (mut media_count, mut narrowed) = (0, 0);
    for (index, layer) in stack.layers().enumerate() {
        let Some(media) = layer.content.placed_media() else {
            continue;
        };
        let space = stack.space_of_layer(LayerIndex(index));
        let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
        let geometry = RasterSpaceGeometry::new(&tree, &spaces, space, offsets, &shares);
        let shown = TileKeyingOfRasterSpace::new(&list_keying, &geometry).reach_of_media_at_values(media);
        media_count += 1;
        assert!(
            !shown.is_empty() && layer.reach.contains_rect(shown),
            "shown {shown:?} within the reach {:?}",
            layer.reach
        );
        // The frame is 90 rows tall and the canvas 60, which the margin of a raster widens by a few rows.
        assert!(
            shown.height <= 100,
            "told where it shows: {shown:?} of {:?}",
            layer.reach
        );
        narrowed += usize::from(shown.height < layer.reach.height);
    }
    assert_eq!(media_count, 2, "the frame and the canvas are layers of media");
    assert_eq!(
        narrowed, 2,
        "media that moves within its space is reached farther than it shows"
    );
}

// A video in a turned box, or within a clip whose corners differ, is taken in whole, and so is each clip as far as it
// goes: where a repaint cuts what the rest hides of an edge, it draws other pixels along what shows of it.
#[test]
fn media_that_is_not_known_to_be_safe_to_cut_is_told_in_whole_as_are_its_clips() {
    use crate::display_list::test_fixtures::{transform, tree_with_document_scroll};
    let frame = IntRect::new(100, 100, 300, 200);
    let picture = IntRect::new(100, 100, 340, 240);
    let uneven = CornerRadii {
        top_left: CornerRadii::uniform(4).top_left,
        ..CornerRadii::uniform(16)
    };
    for (corner_radii, is_turned) in [
        (CornerRadii::default(), false),
        (CornerRadii::uniform(16), false),
        (uneven, false),
        (CornerRadii::default(), true),
    ] {
        let (mut tree, _, document) = tree_with_document_scroll();
        let mut context = document;
        if is_turned {
            let mut turn = transform(frame.to_float());
            let (sine, cosine) = 0.2_f32.sin_cos();
            turn.matrix = libgfx_rust::affine_to_matrix(AffineTransform {
                values: [cosine, sine, -sine, cosine, 0.0, 0.0],
            });
            context.spatial = tree.append_spatial(SpatialData::Transform(turn), document.spatial);
        }
        let clip = ClipData {
            rect: frame.to_float(),
            corner_radii,
            mode: ClipMode::Intersect,
        };
        context.clip = tree.append_clip(ClipNodeData::Rect(clip), context.clip, context.spatial);
        let storage = ListOfOneChunk::default()
            .with(fill(IntRect::new(0, 0, 800, 2600), GREEN), document)
            .with(canvas(picture, 1), context)
            .storage();
        let offsets = vec![FloatPoint::default(); tree.spatial_nodes.len()];
        let stack = plan_layer_stack(&LayerStackInputs {
            list: &storage,
            tree: &tree,
            scroll_offsets: &offsets,
            viewport_rect: VIEWPORT,
            scrollers_in_use: &[],
            still_canvases: &[],
        })
        .stack;
        let (index, media) = stack
            .layers()
            .enumerate()
            .find_map(|(index, layer)| Some((LayerIndex(index), layer.content.placed_media()?)))
            .expect("the canvas has a layer of its own");
        let list_keying = TileKeyingOfList::new(&storage, &tree, &stack, NO_FRAME_STATE);
        let spaces = RasterSpaces::of_spaces(&tree, stack.spaces.clone());
        let shares = WhatEverySpaceOfTreeShares::of(&tree);
        let space = stack.space_of_layer(index);
        let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
        let geometry = RasterSpaceGeometry::new(&tree, &spaces, space, offsets, &shares);
        let keying = TileKeyingOfRasterSpace::new(&list_keying, &geometry);
        let parts = keying.parts_of_media_never_to_cut(media, true);
        let takes_in = |rect: IntRect| parts.iter().any(|part| part.contains_rect(rect));
        if is_turned {
            // The picture's lower right corner lands past the clip, down to y = 366.
            assert!(takes_in(media.reach), "{parts:?}");
            assert!(parts.iter().any(|part| part.bottom() >= 366), "{parts:?}");
        } else if corner_radii == uneven {
            assert!(takes_in(frame), "{parts:?}");
        } else {
            // The picture can be scaled. Nothing of it shows past its clip.
            assert!(takes_in(media.reach), "{parts:?}");
            // With the pixels that antialiasing reaches.
            let around_frame = IntRect::new(96, 96, 308, 208);
            assert!(parts.iter().all(|&part| around_frame.contains_rect(part)), "{parts:?}");
            assert_eq!(parts.len(), if corner_radii.has_any_radius() { 5 } else { 1 });
        }
        // A frame that turns the space can cut nothing of it.
        assert!(!keying.parts_of_media_never_to_cut(media, false).is_empty());
    }
}

// Damage that cuts the thumb's rounded end takes in all of the end. The thumb's straight edges are as wherever it is cut.
#[test]
fn the_ends_of_a_scroll_bars_thumb_are_told_where_the_frame_shows_them() {
    use crate::display_list::test_fixtures::{scroll_bar, tree_with_document_scroller};
    let (tree, _, contexts) = tree_with_document_scroller(&[IntRect::new(100, 100, 300, 200)]);
    let (document, scroller) = (contexts[0], contexts[1]);
    let storage = ListOfOneChunk::default()
        .with(fill(IntRect::new(0, 0, 800, 2600), GREEN), document)
        .with(scroll_bar(scroller.spatial, IntRect::new(390, 100, 10, 200)), document)
        .storage();
    let offsets = vec![FloatPoint::default(); tree.spatial_nodes.len()];
    let stack = plan_layer_stack(&LayerStackInputs {
        list: &storage,
        tree: &tree,
        scroll_offsets: &offsets,
        viewport_rect: VIEWPORT,
        scrollers_in_use: &[],
        still_canvases: &[],
    })
    .stack;
    let (index, media) = stack
        .layers()
        .enumerate()
        .find_map(|(index, layer)| Some((LayerIndex(index), layer.content.placed_media()?)))
        .expect("the scroll bar has a layer of its own");
    let list_keying = TileKeyingOfList::new(&storage, &tree, &stack, NO_FRAME_STATE);
    let spaces = RasterSpaces::of_spaces(&tree, stack.spaces.clone());
    let shares = WhatEverySpaceOfTreeShares::of(&tree);
    let space = stack.space_of_layer(index);
    let offsets = raster_scroll_offsets(&stack.spaces, space, &offsets);
    let geometry = RasterSpaceGeometry::new(&tree, &spaces, space, offsets, &shares);
    let curves = TileKeyingOfRasterSpace::new(&list_keying, &geometry).parts_of_media_never_to_cut(media, true);
    // The thumb is 10 wide and 50 tall, from the top of its track.
    let thumb = IntRect::new(390, 100, 10, 50);
    for row in thumb.y..thumb.bottom() {
        let is_in_an_end = row < thumb.y + 5 || row >= thumb.bottom() - 5;
        for column in [thumb.x, thumb.right() - 1] {
            let is_told = curves
                .iter()
                .any(|curve| curve.contains_rect(IntRect::new(column, row, 1, 1)));
            assert!(is_told || !is_in_an_end, "row {row} is in an end: {curves:?}");
        }
        let is_far_from_both_ends = (thumb.y + 10..thumb.bottom() - 10).contains(&row);
        assert!(
            !is_far_from_both_ends || curves.iter().all(|curve| row < curve.y || row >= curve.bottom()),
            "row {row} is straight: {curves:?}"
        );
    }
}
