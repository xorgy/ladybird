/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Whether the plan and the tile keys of a list are the same worked out from those of the list before as worked out from
//! the list alone, over random pages whose lists change as pages change them.

use super::*;
use crate::display_list::builder::DisplayListBuilder;
use crate::display_list::commands::{
    CanvasId, CompositorContextId, ContextRef, DeclareMaskContent, DisplayListDataSpan, DrawScaledDecodedImageFrame,
    EffectNodeIndex, FillPath, FillRectWithRoundedCorners, ImageFrameResourceId, OptionalColor, OptionalFloatRect,
    SpatialNodeIndex, VideoSinkHandle,
};
use crate::display_list::layers::planning::InputsOfLayerPlan;
use crate::display_list::layers::{LayerIdentity, RasterSpace, RasterSpaceIndex};
use crate::display_list::placement::{
    RasterSpaceGeometry, RasterSpaceGeometrySnapshot, RasterSpaces, WhatEverySpaceOfTreeShares,
};
use crate::display_list::storage::ListChunk;
use crate::display_list::test_fixtures::{
    box_sticking_to_top_of_document, canvas, caret, effects, element_with_filter, fill, frosted_glass, nested_context,
    opacity_animation_of, scroll_bar, spinner_in, tree_with_document_scroller,
};
use crate::display_list::tile_keys::{FrameStateReadByReplay, LiveContentVersions, TileKeyingOfList};
use crate::visual_context::{ClipNodeData, EffectNodeData, MaskData, SpatialData, VisualContextTree};
use libgfx_rust::{
    Color, CompositingAndBlendingOperator, CornerRadii, CornerRadius, FloatPoint, FloatRect, ScalingMode,
};
use std::collections::HashMap;

const VIEW: IntRect = IntRect::new(0, 0, 1400, 1100);
const PAGE_HEIGHT: i32 = 2400;

struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) % bound as u64) as usize
    }

    fn within(&mut self, range: Range<i32>) -> i32 {
        range.start + self.below((range.end - range.start) as usize) as i32
    }

    fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }
}

/// What a frame shows of the live content of a page.
#[derive(Clone, Default)]
struct Versions(HashMap<u64, u64>);

impl LiveContentVersions for Versions {
    fn canvas_content_generation(&self, canvas: CanvasId) -> u64 {
        self.0.get(&canvas.0).copied().unwrap_or_default()
    }
    fn video_frame_id(&self, _: VideoSinkHandle) -> Option<u64> {
        None
    }
    fn image_frame_pixel_generation(&self, image: ImageFrameResourceId) -> Option<u64> {
        self.0.get(&image.0).copied()
    }
    fn image_frame_has_gain_map(&self, image: ImageFrameResourceId) -> bool {
        self.image_frame_pixel_generation(image)
            .is_some_and(|version| version % 2 == 1)
    }
    fn nested_context_frame_generation(&self, context: CompositorContextId) -> Option<u64> {
        self.0.get(&context.0).copied()
    }
}

/// A part of the page, which each list records as one chunk under the contexts it has among the page's.
#[derive(Clone)]
struct Part {
    contexts: Vec<ContextRef>,
    /// The mask whose content the part declares.
    declares: Option<EffectNodeIndex>,
    chunk: Arc<ListChunk>,
}

struct Page {
    tree: Arc<VisualContextTree>,
    document: ContextRef,
    scrollers_in_use: Arc<[SpatialNodeIndex]>,
    /// The scroller that is not always in use, and where the scrollers are, by node.
    scroller: SpatialNodeIndex,
    scroll_offsets: Vec<FloatPoint>,
    transforms_are_animated: bool,
    parts: Vec<Part>,
    versions: Versions,
}

impl Page {
    fn random(random: &mut Random) -> Self {
        let scrollers = [IntRect::new(60, 300, 500, 400), IntRect::new(700, 900, 400, 300)];
        let (mut tree, viewport, contexts) = tree_with_document_scroller(&scrollers);
        let document = contexts[0];
        // The parts of a group follow each other in paint order, as what is inside an effect does.
        let mut groups = vec![vec![vec![document]]; 6];
        groups.push(vec![vec![viewport]]);
        for (&context, scrollport) in contexts[1..].iter().zip(scrollers) {
            let clip = tree.append_clip(
                ClipNodeData::rect_clip(scrollport.to_float()),
                document.clip,
                document.spatial,
            );
            groups.push(vec![vec![document, ContextRef { clip, ..context }, document]]);
        }
        if random.one_in(2) {
            let sticky = box_sticking_to_top_of_document(document.spatial, 200.0, 60.0);
            let spatial = tree.append_spatial(SpatialData::Sticky(sticky), document.spatial);
            groups.push(vec![vec![ContextRef { spatial, ..document }]]);
        }
        for _ in 0..random.below(3) {
            let rect = random_rect(random).to_float();
            let clip = tree.append_clip(ClipNodeData::rect_clip(rect), document.clip, document.spatial);
            groups.push(vec![vec![document, ContextRef { clip, ..document }]]);
        }
        let mut transforms_are_animated = false;
        if random.one_in(2) {
            let faded = effects(0.5, CompositingAndBlendingOperator::Normal);
            let faded = tree.append_effect_node_under(document, faded);
            if random.one_in(2) {
                tree.set_visual_animations(vec![opacity_animation_of(faded.effect, 0.0, 1.0)]);
            }
            let mut group = vec![vec![faded], vec![faded]];
            if random.one_in(2) {
                // What it reads is inside the group, whose tiles hold it.
                let glass = frosted_glass(&mut tree, faded, IntRect::new(100, 500, 600, 90));
                group.insert(1, vec![glass]);
            }
            groups.push(group);
        } else if random.one_in(4) {
            let bounds = FloatRect::new(300.0, 300.0, 80.0, 80.0);
            groups.push(vec![vec![spinner_in(&mut tree, document, bounds)]]);
            transforms_are_animated = true;
        }
        if random.one_in(4) {
            let blur = libgfx_rust::filter::Filter::blur(6.0, 6.0, None).serialize();
            let blurred = element_with_filter(&mut tree, document, Some(Arc::new(blur)));
            groups.push(vec![vec![blurred], vec![blurred]]);
        }
        if random.one_in(6) {
            groups.push(vec![vec![frosted_glass(
                &mut tree,
                document,
                IntRect::new(100, 500, 600, 90),
            )]]);
        }
        let mut declared = None;
        if random.one_in(4) {
            let mask = EffectNodeData::Mask(MaskData {
                rect: IntRect::new(200, 100, 500, 300),
                kind: libgfx_rust::MaskKind::Alpha,
                origin: crate::visual_context::MaskLayerOrigin::CssMaskLayers,
                masks_backdrop: false,
            });
            let masked = tree.append_effect_node_under(document, mask);
            groups.push(vec![vec![masked], vec![masked]]);
            declared = Some(masked.effect);
        }
        for index in (1..groups.len()).rev() {
            groups.swap(index, random.below(index + 1));
        }
        let scroll_offsets = vec![FloatPoint::default(); tree.spatial_nodes.len()];
        let mut page = Self {
            scrollers_in_use: match random.below(3) {
                0 => Arc::default(),
                1 => vec![contexts[1].spatial].into(),
                _ => vec![contexts[1].spatial, contexts[2].spatial].into(),
            },
            tree: Arc::new(tree),
            document,
            scroller: contexts[2].spatial,
            scroll_offsets,
            transforms_are_animated,
            parts: Vec::new(),
            versions: Versions::default(),
        };
        let part = |random: &mut Random, contexts: Vec<ContextRef>, declares| Part {
            chunk: random_chunk(random, &contexts, declares),
            contexts,
            declares,
        };
        if declared.is_some() {
            page.parts.push(part(random, vec![document], declared));
        }
        for contexts in groups.into_iter().flatten() {
            page.parts.push(part(random, contexts, None));
        }
        page
    }

    /// Changes the page as a key, a script or a frame of live content does.
    fn change(&mut self, random: &mut Random) {
        let position = random.below(self.parts.len());
        match random.below(10) {
            0..4 => {
                self.parts[position].chunk =
                    random_chunk(random, &self.parts[position].contexts, self.parts[position].declares);
            }
            4 => {
                for _ in 0..2 {
                    let position = random.below(self.parts.len());
                    self.parts[position].chunk =
                        random_chunk(random, &self.parts[position].contexts, self.parts[position].declares);
                }
            }
            5 => {
                let contexts = vec![self.document];
                let chunk = random_chunk(random, &contexts, None);
                let declares = None;
                self.parts.insert(
                    position,
                    Part {
                        contexts,
                        declares,
                        chunk,
                    },
                );
            }
            6 if self.parts.len() > 3 => {
                self.parts.remove(position);
            }
            7 if self.parts[position].contexts == [self.document] && self.parts[position].declares.is_none() => {
                self.parts.insert(position, self.parts[position].clone());
            }
            8 => *self.versions.0.entry(1 + random.below(4) as u64).or_default() += 1,
            _ => {}
        }
    }
}

fn random_rect(random: &mut Random) -> IntRect {
    let (width, height) = match random.below(4) {
        0 => (random.within(200..1300), random.within(1..60)),
        1 => (random.within(1..80), random.within(100..900)),
        _ => (random.within(1..300), random.within(1..200)),
    };
    IntRect::new(random.within(-20..1300), random.within(-20..PAGE_HEIGHT), width, height)
}

fn random_chunk(random: &mut Random, contexts: &[ContextRef], declares: Option<EffectNodeIndex>) -> Arc<ListChunk> {
    let mut builder = DisplayListBuilder::new();
    if let Some(mask) = declares {
        let rect = random_rect(random);
        let declaration = builder.begin_group::<DeclareMaskContent>(Vec::new());
        builder.append(&fill(rect, Color::from_rgb(0, 0, 0)), &[], contexts[0]);
        let content = builder.group_content_span(&declaration);
        let declared = DeclareMaskContent {
            rect,
            effect: mask,
            content,
        };
        builder.finish_group(declaration, &declared, contexts[0]);
    }
    for &context in contexts {
        for _ in 0..1 + random.below(4) {
            let rect = random_rect(random);
            let alpha = if random.one_in(3) { 128 } else { 255 };
            let color = Color::from_rgb(random.below(4) as u8 * 60, 90, 30).with_alpha(alpha);
            let id = 1 + random.below(4) as u64;
            match random.below(16) {
                0 => builder.append(&canvas(rect, id), &[], context),
                1 => builder.append(&nested_context(rect, id, context), &[], context),
                2 => builder.append(&caret(IntRect::new(rect.x, rect.y, 1, 20)), &[], context),
                3 => builder.append(&scroll_bar(SpatialNodeIndex(1), rect), &[], context),
                4 => builder.append(
                    &DrawScaledDecodedImageFrame {
                        dst_rect: rect.to_float(),
                        src_rect: OptionalFloatRect::default(),
                        frame_id: ImageFrameResourceId(id),
                        scaling_mode: ScalingMode::NearestNeighbor,
                        compositing_and_blending_operator: CompositingAndBlendingOperator::Normal,
                        isolated_backdrop_color: OptionalColor::default(),
                        apply_force_dark: false,
                        force_dark_as_fill: false,
                    },
                    &[],
                    context,
                ),
                5..8 => builder.append(
                    &FillRectWithRoundedCorners {
                        rect,
                        color,
                        corner_radii: CornerRadii {
                            top_left: CornerRadius {
                                horizontal_radius: 6,
                                vertical_radius: 6,
                            },
                            ..CornerRadii::default()
                        },
                        background_color_animation_effect: EffectNodeIndex::NONE,
                    },
                    &[],
                    context,
                ),
                8..12 => builder.append(
                    &FillPath {
                        path_bounding_rect: rect.to_float(),
                        path_data: DisplayListDataSpan::default(),
                        opacity: 1.0,
                        paint_kind: Default::default(),
                        color,
                        paint_style: Default::default(),
                        winding_rule: Default::default(),
                        should_anti_alias: Default::default(),
                    },
                    &[random.below(256) as u8; 40],
                    context,
                ),
                _ => builder.append(&fill(rect, color), &[], context),
            }
        }
    }
    Arc::new(ListChunk::copied(builder.bytes(), builder.command_runs(), 0))
}

fn geometry_of<'a>(
    tree: &'a VisualContextTree,
    spaces: &[RasterSpace],
    space: RasterSpaceIndex,
    scroll_offsets: &[FloatPoint],
) -> RasterSpaceGeometry<'a> {
    let spaces = RasterSpaces::of_spaces(tree, spaces.to_vec());
    let shared = WhatEverySpaceOfTreeShares::of(tree);
    RasterSpaceGeometry::new(tree, &spaces, space, scroll_offsets.into(), &shared)
}

/// What a frame leaves for the next list: its plan and the geometry and keys of its layers.
struct Frame {
    inputs: InputsOfLayerPlan,
    tree: Arc<VisualContextTree>,
    scroll_offsets: Vec<FloatPoint>,
    spaces: Vec<RasterSpace>,
    geometries: Vec<Arc<RasterSpaceGeometrySnapshot>>,
    keys: Vec<(LayerIdentity, LayerTileKeys)>,
}

#[derive(Debug, Default)]
struct Counts {
    shared: usize,
    keyed: usize,
    layers_carried_over: usize,
    layers_in_full: usize,
}

impl TileKeyingOfRasterSpace<'_> {
    fn assert_same_keys(&self, keys: &LayerTileKeys, full: &LayerTileKeys) {
        keys.assert_matches_fresh_keys(full, IntRect::new(-100_000, -100_000, 200_000, 200_000));
        assert_eq!(keys.cells, full.cells);
        assert_eq!(keys.cells_looked_at, full.cells_looked_at);
        assert_eq!(keys.is_base_layer, full.is_base_layer);
        assert_eq!(keys.bound_layer.held_chunks.len(), full.bound_layer.held_chunks.len());
        for (held, held_in_full) in keys.bound_layer.held_chunks.iter().zip(&full.bound_layer.held_chunks) {
            assert_eq!(held.chunk_index, held_in_full.chunk_index);
            // A chunk keeps its latest placements alone, and can have been placed anew.
            let placement_of = |held: &ChunkHeldByLayer| {
                (
                    held.placement.placement_inputs_hash(),
                    format!("{:?}", held.placement.record_ranges),
                )
            };
            assert_eq!(placement_of(held), placement_of(held_in_full));
            assert_eq!(held.reach_of_held_records, held_in_full.reach_of_held_records);
        }
        for tile in keys.cells.values().flatten() {
            let tile_in_full = full.tile(tile.coord).expect("compared above");
            assert_eq!(
                keys.record_spans_of_tiles([&**tile]),
                full.record_spans_of_tiles([tile_in_full])
            );
            let coverage =
                |keys, tile: &KeyedTile| self.coverage_of_tile(keys, tile, tile.coord.cell_rect(), Color::TRANSPARENT);
            assert_eq!(coverage(keys, tile), coverage(full, tile_in_full));
        }
    }
}

fn show(
    page: &Page,
    before: Option<&Frame>,
    tree: Arc<VisualContextTree>,
    shown: IntRect,
    counts: &mut Counts,
) -> Frame {
    let list = DisplayListStorage::of_chunks(page.parts.iter().map(|part| part.chunk.clone()).collect()).unwrap();
    let inputs_after = |earlier: Option<&InputsOfLayerPlan>| {
        let scrollers = page.scrollers_in_use.clone();
        InputsOfLayerPlan::new_after(
            earlier,
            list.clone(),
            page.tree.clone(),
            scrollers,
            &page.scroll_offsets,
            VIEW,
        )
    };
    let inputs = inputs_after(before.map(|before| &before.inputs));
    let planned = inputs.plan();
    assert!(
        planned == inputs_after(None).plan(),
        "the plan is that of the list alone"
    );
    let stack = planned.stack;

    // A frame keeps the geometry of the frame before where nothing moved, through samples that move nothing too.
    let kept = before.filter(|before| {
        before.spaces == stack.spaces
            && Arc::ptr_eq(before.inputs.tree(), inputs.tree())
            && (Arc::ptr_eq(&before.tree, &tree) || !page.transforms_are_animated)
            && before.scroll_offsets == page.scroll_offsets
    });
    let mut raster_offsets = page.scroll_offsets.clone();
    for space in &stack.spaces {
        raster_offsets[space.anchor.0 as usize] = FloatPoint::default();
    }
    let geometries: Vec<_> = (0..stack.spaces.len())
        .map(|space| match kept {
            Some(before) => before.geometries[space].geometry_for_tree(&tree),
            None => geometry_of(&tree, &stack.spaces, RasterSpaceIndex(space), &raster_offsets),
        })
        .collect();
    let frame_state = FrameStateReadByReplay {
        scrollbars: &[],
        time_ns: 0,
        live_content: &page.versions,
    };
    let keying = TileKeyingOfList::new(&list, &tree, &stack, frame_state);
    let mut keys_of_layers = Vec::new();
    for (index, layer) in stack.layers().enumerate() {
        if !matches!(layer.content, LayerContent::Painted(_)) {
            continue;
        }
        let index = LayerIndex(index);
        let space = TileKeyingOfRasterSpace::new(&keying, &geometries[stack.space_of_layer(index).0]);
        let earlier = before
            .and_then(|before| before.keys.iter().find(|(identity, _)| *identity == layer.identity))
            .map(|(_, keys)| keys);
        let (keys, _) = space.bind_and_key_layer_after(earlier, &stack, index, 7, shown, shown);
        let (in_full, _) = space.bind_and_key_layer_after(None, &stack, index, 7, shown, shown);
        space.assert_same_keys(&keys, &in_full);
        if earlier.is_some_and(|earlier| space.keys_carried_over(earlier, &stack, index, 7, shown).is_some()) {
            counts.layers_carried_over += 1;
        } else {
            counts.layers_in_full += 1;
        }
        for tile in keys.cells.values().flatten() {
            let before = earlier.and_then(|earlier| earlier.cells.get(&tile.coord)?.as_ref());
            if before.is_some_and(|before| Arc::ptr_eq(before, tile)) {
                counts.shared += 1;
            } else {
                counts.keyed += 1;
            }
        }
        keys_of_layers.push((layer.identity, keys));
    }
    let geometries = geometries.iter().map(|geometry| geometry.snapshot().clone()).collect();
    Frame {
        inputs,
        tree: tree.clone(),
        scroll_offsets: page.scroll_offsets.clone(),
        spaces: stack.spaces.clone(),
        geometries,
        keys: keys_of_layers,
    }
}

#[test]
fn a_list_planned_and_keyed_after_the_one_before_is_as_planned_and_keyed_alone() {
    let mut counts = Counts::default();
    // Without optimization, each comparison takes ten times as long.
    let pages = if cfg!(debug_assertions) { 200 } else { 1500 };
    for seed in 0..pages {
        let mut random = Random(seed);
        let mut page = Page::random(&mut random);
        let mut tree = page.tree.clone();
        let mut shown = VIEW;
        let mut before = None;
        for _ in 0..25 {
            before = Some(show(&page, before.as_ref(), tree.clone(), shown, &mut counts));
            page.change(&mut random);
            if random.one_in(12) {
                shown.y = random.within(0..900);
            }
            if random.one_in(12) {
                // A sample of the animations, or a tree of the same content that came with the list.
                tree = Arc::new(
                    page.tree
                        .with_visual_animation_samples(random.below(900) as i64 * 1_000_000),
                );
            }
            if random.one_in(12) {
                page.scroll_offsets[page.scroller.0 as usize].y = random.within(0..200) as f32;
            }
            if random.one_in(30) {
                page.tree = Arc::new((*page.tree).clone());
                tree = page.tree.clone();
            }
        }
    }
    // Enough of the layers and of the tiles stood for the comparison to tell something.
    assert!(2 * counts.layers_carried_over > counts.layers_in_full, "{counts:?}");
    assert!(2 * counts.shared > counts.keyed, "{counts:?}");
}

// The rows of a page of text, whose lines are cut into a chunk every 480 px, with a letter typed into one of them.
#[test]
fn a_typed_letter_places_one_chunk_and_keys_the_tiles_its_line_reaches() {
    let (tree, _, contexts) = tree_with_document_scroller(&[]);
    let document = contexts[0];
    let line = |line: i32, letters: i32| {
        fill(
            IntRect::new(20, 24 * line + 2, 40 + 9 * letters, 18),
            Color::from_rgb(1, 2, 3),
        )
    };
    let chunk = |index: i32, letters: i32| {
        let mut builder = DisplayListBuilder::new();
        for row in 20 * index..20 * (index + 1) {
            builder.append(&line(row, if row == 5 { letters } else { 30 }), &[], document);
        }
        Arc::new(ListChunk::copied(builder.bytes(), builder.command_runs(), 0))
    };
    let mut page = Page {
        tree: Arc::new(tree),
        document,
        scrollers_in_use: Arc::default(),
        scroller: document.spatial,
        scroll_offsets: Vec::new(),
        transforms_are_animated: false,
        parts: (0..5)
            .map(|index| Part {
                contexts: vec![document],
                declares: None,
                chunk: chunk(index, 3),
            })
            .collect(),
        versions: Versions::default(),
    };
    page.scroll_offsets = vec![FloatPoint::default(); page.tree.spatial_nodes.len()];
    let first = show(&page, None, page.tree.clone(), VIEW, &mut Counts::default());
    page.parts[0].chunk = chunk(0, 4);
    let mut counts = Counts::default();
    show(&page, Some(&first), page.tree.clone(), VIEW, &mut counts);
    // The view shows two columns and three rows of tiles, and line 5 reaches the first of them.
    assert_eq!((counts.keyed, counts.shared), (1, 5), "{counts:?}");
    assert_eq!((counts.layers_carried_over, counts.layers_in_full), (1, 0));
}
