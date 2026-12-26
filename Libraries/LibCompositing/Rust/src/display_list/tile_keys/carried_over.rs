/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The tile keys of a layer of a new list, worked out from those of the same layer in the list before.
//!
//! A letter typed into a page changes one chunk of its display list. The chunks before and after it hold the same
//! records, which the same tree and geometry place where they were, so the tiles hold what they held of them, and an item
//! hashes as it did in the same cell. Only the chunks between the ones that stand are placed, binned and hashed. A tile
//! that held none of them and holds none now is shared with the keys of the list before.
//!
//! The keys are those a new binding of the layer comes to, whose tests compare the two over random lists
//! (`carried_over/tests.rs`). They are worked out from the keys of one list before and hold on to nothing else of it.

use super::{
    BackdropReadsOfLayer, ChunkHeldByLayer, ContentHash, ContentHashesNearArea, KeyedTile, LayerBoundToListAndGeometry,
    LayerTileKeys, RunsHeldOfChunks, TileKeyInputs, TileKeyingCounts, TileKeyingOfRasterSpace, TileReplayItem,
    bins_for_new_cells, rect_of_tile_band,
};
use crate::display_list::layers::{LayerContent, LayerIndex, LayerStack};
use crate::display_list::storage::DisplayListStorage;
use crate::display_list::tiles::with_tile_border;
use libgfx_rust::IntRect;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// The chunks a layer holds of a list that it held of the list before it: as many from the front of both, and as many
/// from the back.
#[derive(Clone, Copy)]
struct ChunksThatStand {
    at_front: u32,
    at_back: u32,
    count_before: u32,
    count: u32,
}

impl ChunksThatStand {
    fn changed_slots(self) -> Range<usize> {
        self.at_front as usize..(self.count - self.at_back) as usize
    }

    /// The items of a tile of the list before that are of chunks that changed, in the items' order, which is that of
    /// their slots.
    fn changed_items(self, items_before: &[TileReplayItem]) -> Range<usize> {
        let end_slot = self.count_before - self.at_back;
        items_before.partition_point(|item| item.slot.0 < self.at_front)
            ..items_before.partition_point(|item| item.slot.0 < end_slot)
    }

    fn slots_that_stand(self) -> impl Iterator<Item = usize> {
        let changed = self.changed_slots();
        (0..changed.start).chain(changed.end..self.count as usize)
    }

    fn moves_slots(self) -> bool {
        self.count != self.count_before
    }

    /// An item of the list before that is of a chunk after those that changed.
    fn item_after_changed_chunks(self, mut item: TileReplayItem) -> TileReplayItem {
        item.slot.0 = item.slot.0 + self.count - self.count_before;
        item
    }
}

impl RunsHeldOfChunks {
    fn holds_as(&self, position: usize, list: &DisplayListStorage, before: &ChunkHeldByLayer) -> bool {
        let (chunk_index, runs) = &self.by_chunk[position];
        let run_indices_before = before.placement.runs.iter().map(|run| run.run_index);
        list.chunk(*chunk_index).id == before.chunk_id
            && self.run_indices[runs.clone()].iter().copied().eq(run_indices_before)
    }
}

impl TileKeyingOfRasterSpace<'_> {
    /// The layer bound to the list and the geometry with the tiles that `shown_rect` shows keyed, as `bind_layer` and
    /// `key_shown_tiles` give them, worked out from the keys of the layer in an earlier list where they were keyed under
    /// the same tree and geometry.
    pub fn bind_and_key_layer_after(
        &self,
        earlier: Option<&LayerTileKeys>,
        stack: &LayerStack,
        layer_index: LayerIndex,
        raster_settings_hash: ContentHash,
        shown_rect: IntRect,
        kept_rect: IntRect,
    ) -> (LayerTileKeys, TileKeyingCounts) {
        let in_full = || {
            let mut keys = self.bind_layer(stack, layer_index);
            let counts = self.key_shown_tiles(&mut keys, stack, raster_settings_hash, shown_rect, kept_rect);
            (keys, counts)
        };
        let carried_over = earlier
            .and_then(|earlier| self.keys_carried_over(earlier, stack, layer_index, raster_settings_hash, shown_rect));
        if cfg!(debug_assertions)
            && let Some((keys, _)) = &carried_over
        {
            keys.assert_matches_fresh_keys(&in_full().0, shown_rect);
        }
        carried_over.unwrap_or_else(in_full)
    }

    fn keys_carried_over(
        &self,
        earlier: &LayerTileKeys,
        stack: &LayerStack,
        layer_index: LayerIndex,
        raster_settings_hash: ContentHash,
        shown_rect: IntRect,
    ) -> Option<(LayerTileKeys, TileKeyingCounts)> {
        let LayerContent::Painted(runs) = stack.layer(layer_index).content else {
            unreachable!("only painted layers are bound to tiles");
        };
        // What a tile holds of the chunks that stand can depend on the others through a depth sort of planes, a backdrop
        // filter, whose reads extend what is below it, and the content of a mask, which any chunk can declare.
        if stack.one_layer_list_cannot_tell_which_records_show_in_tile()
            || earlier.bound_layer.replays_every_record_into_every_tile
            || self.list.tree_sorts_planes_by_depth
            || !earlier.bound_layer.backdrop_reads.is_empty()
            || earlier.bound_layer.list_declares_masks
            || !self.list.display_list.summary().mask_declarations.is_empty()
            || earlier.is_base_layer != (stack.base_layer == layer_index)
            || !Arc::ptr_eq(&earlier.geometry, self.geometry.snapshot())
        {
            return None;
        }
        let values_before = earlier.values_of_frame_tiles_were_keyed_with?;
        let runs_held = self.runs_held_of_chunks(runs);
        let (held_chunks, stand) = self.held_chunks_after(&earlier.bound_layer.held_chunks, &runs_held);
        let backdrop_reads = self.backdrop_reads_of_held_runs(stack, layer_index, &held_chunks);
        if !backdrop_reads.is_empty() {
            return None;
        }
        let mut keys = self.keys_of_bound_layer(
            stack,
            layer_index,
            self.bound_layer_of_held_chunks(held_chunks, BackdropReadsOfLayer::new(Vec::new())),
        );
        let bound_layer = &*keys.bound_layer.clone();
        let values_of_frame = self.values_of_frame_read_by_tiles(stack, layer_index, bound_layer, raster_settings_hash);
        // The frame state is left to the items that read it, whose hashes are worked out again.
        if (TileKeyInputs {
            frame_state_hash: values_of_frame.frame_state_hash,
            ..values_before
        }) != values_of_frame
        {
            return None;
        }
        let some_item_reads_frame_state = stand.slots_that_stand().any(|slot| {
            bound_layer.held_chunks[slot]
                .placement
                .reads_frame_state_hashed_for_the_list
        });

        let mut cells = BTreeMap::new();
        let bins = bins_for_new_cells(
            &mut cells,
            &mut keys.cells_looked_at,
            bound_layer,
            keys.is_base_layer,
            shown_rect,
        );
        // Every item that can reach a cell with an entry before was binned into it. The other cells are binned anew.
        let (mut bins_carried_over, mut new_bins): (Vec<_>, Vec<_>) = bins
            .into_iter()
            .partition(|(coord, _)| earlier.cells.contains_key(coord));
        self.bin_new_cells(
            bound_layer,
            stack,
            layer_index,
            stand.changed_slots(),
            &mut bins_carried_over,
        );
        let all_slots = 0..bound_layer.held_chunks.len();
        self.bin_new_cells(bound_layer, stack, layer_index, all_slots, &mut new_bins);

        let mut counts = TileKeyingCounts::default();
        keys.values_of_frame_tiles_were_keyed_with = Some(values_of_frame);
        let no_whole_list_hash = OnceCell::new();
        for (coord, tile) in new_bins {
            let tile = tile.map(|mut tile| {
                self.key_tile(bound_layer, &mut tile, &values_of_frame, &no_whole_list_hash);
                counts.tiles_keyed += 1;
                counts.cells_binned += 1;
                Arc::new(tile)
            });
            cells.insert(coord, tile);
        }
        for (coord, changed) in bins_carried_over {
            let tile = match (earlier.cells[&coord].as_ref(), changed) {
                (Some(before), changed) => {
                    let tile =
                        self.tile_carried_over(earlier, before, &keys, stand, changed, some_item_reads_frame_state);
                    counts.tiles_keyed += usize::from(tile.as_ref().is_some_and(|tile| !Arc::ptr_eq(tile, before)));
                    tile
                }
                (None, changed) => changed.map(|mut tile| {
                    self.key_tile(bound_layer, &mut tile, &values_of_frame, &no_whole_list_hash);
                    counts.tiles_keyed += 1;
                    Arc::new(tile)
                }),
            };
            cells.insert(coord, tile);
        }
        keys.cells = cells;
        Some((keys, counts))
    }

    /// The tile of `keys` at the cell of `before`, of the keys of the list before, with what `changed` holds of the
    /// chunks that changed in place of what `before` held of them.
    fn tile_carried_over(
        &self,
        earlier: &LayerTileKeys,
        before: &Arc<KeyedTile>,
        keys: &LayerTileKeys,
        stand: ChunksThatStand,
        changed: Option<KeyedTile>,
        some_item_reads_frame_state: bool,
    ) -> Option<Arc<KeyedTile>> {
        let bound_layer = &*keys.bound_layer;
        let coord = before.coord;
        let items_before = &before.replay_items_in_paint_order;
        let changed_before = stand.changed_items(items_before);
        let changed_items = changed.map_or_else(Vec::new, |changed| changed.replay_items_in_paint_order);
        let item_now = |index: usize| match index {
            index if index < changed_before.start => items_before[index],
            index => stand.item_after_changed_chunks(items_before[index]),
        };
        let mut near_area = ContentHashesNearArea::of_cell(coord, before.raster_margin_in_device_pixels);

        // What a frame shows of live content changes without the records that draw it.
        let mut hashes_before = Cow::Borrowed(&before.hash_of_each_replay_item);
        if some_item_reads_frame_state {
            for index in (0..changed_before.start).chain(changed_before.end..items_before.len()) {
                let item = item_now(index);
                if self.replay_item_reads_frame_state(bound_layer, item) {
                    let hash = self.hash_of_replay_item(bound_layer, item, near_area.as_mut());
                    if hash != hashes_before[index] {
                        hashes_before.to_mut()[index] = hash;
                    }
                }
            }
        }
        let frame_state_stands = matches!(hashes_before, Cow::Borrowed(_));

        if changed_before.is_empty() && changed_items.is_empty() && frame_state_stands {
            let items_stand = !stand.moves_slots() || changed_before.end == items_before.len();
            if items_stand && before.layer_index == keys.layer {
                return Some(before.clone());
            }
            let mut tile = KeyedTile::clone(before);
            tile.layer_index = keys.layer;
            for item in &mut tile.replay_items_in_paint_order[changed_before.end..] {
                *item = stand.item_after_changed_chunks(*item);
            }
            return Some(Arc::new(tile));
        }

        let count = items_before.len() - changed_before.len() + changed_items.len();
        if count == 0 && !keys.is_base_layer {
            return None;
        }
        let bands_that_stand = before.band_hashes.filter(|_| frame_state_stands).map(|hashes| {
            let reaches_of_changed = || {
                let before = items_before[changed_before.clone()].iter().map(|item| {
                    earlier
                        .bound_layer
                        .placed_range_and_reach(item.slot, item.range_index)
                        .1
                });
                let now = changed_items
                    .iter()
                    .map(|item| bound_layer.placed_range_and_reach(item.slot, item.range_index).1);
                before.chain(now)
            };
            std::array::from_fn(|band| {
                let rows = with_tile_border(rect_of_tile_band(coord, band));
                (!reaches_of_changed().any(|reach| reach.touches(rows))).then_some(hashes[band])
            })
        });
        let mut items = Vec::with_capacity(count);
        let mut hashes = Vec::with_capacity(count);
        items.extend_from_slice(&items_before[..changed_before.start]);
        hashes.extend_from_slice(&hashes_before[..changed_before.start]);
        for &item in &changed_items {
            items.push(item);
            hashes.push(self.hash_of_replay_item(bound_layer, item, near_area.as_mut()));
        }
        items.extend((changed_before.end..items_before.len()).map(item_now));
        hashes.extend_from_slice(&hashes_before[changed_before.end..]);
        let mut tile = KeyedTile {
            layer_index: keys.layer,
            coord,
            content_hash: 0,
            draws_image_with_gain_map: false,
            raster_margin_in_device_pixels: before.raster_margin_in_device_pixels,
            content_bounds: items.iter().fold(IntRect::default(), |bounds, item| {
                let (_, reach) = bound_layer.placed_range_and_reach(item.slot, item.range_index);
                bounds.united(reach.part_of(coord.cell_rect()))
            }),
            band_hashes: None,
            replay_items_in_paint_order: items,
            hash_of_each_replay_item: hashes,
            known_coverage: Default::default(),
        };
        let values_of_frame = keys
            .values_of_frame_tiles_were_keyed_with
            .as_ref()
            .expect("the tiles are keyed with the values of the frame");
        self.fold_hashes_of_replay_items(
            bound_layer,
            &mut tile,
            values_of_frame,
            &OnceCell::new(),
            bands_that_stand,
        );
        Some(Arc::new(tile))
    }

    fn replay_item_reads_frame_state(&self, bound_layer: &LayerBoundToListAndGeometry, item: TileReplayItem) -> bool {
        let held_chunk = bound_layer.held_chunk(item.slot);
        let range = bound_layer.placed_record_range(item.slot, item.range_index);
        held_chunk.placement.reads_frame_state_hashed_for_the_list
            && self
                .list
                .display_list
                .chunk(held_chunk.chunk_index)
                .record_table()
                .records_in(range.first_record_index..range.end_record_index)
                .iter()
                .any(|record| record.frame_state_read_flags != 0)
    }

    /// The chunks of `runs_held` with their placements, which those that stand from `before` keep.
    fn held_chunks_after(
        &self,
        before: &[ChunkHeldByLayer],
        runs_held: &RunsHeldOfChunks,
    ) -> (Vec<ChunkHeldByLayer>, ChunksThatStand) {
        let list = self.list.display_list;
        let (count_before, count) = (before.len(), runs_held.by_chunk.len());
        let most = count_before.min(count);
        let at_front = (0..most)
            .take_while(|&position| runs_held.holds_as(position, list, &before[position]))
            .count();
        let at_back = (1..=most - at_front)
            .take_while(|&back| runs_held.holds_as(count - back, list, &before[count_before - back]))
            .count();
        let stand = ChunksThatStand {
            at_front: at_front as u32,
            at_back: at_back as u32,
            count_before: count_before as u32,
            count: count as u32,
        };
        let held_chunks = runs_held
            .by_chunk
            .iter()
            .enumerate()
            .map(|(position, (chunk_index, runs))| {
                if stand.changed_slots().contains(&position) {
                    return self.held_chunk_with_its_placement(*chunk_index, &runs_held.run_indices[runs.clone()]);
                }
                let before = if position < at_front {
                    &before[position]
                } else {
                    &before[position + count_before - count]
                };
                ChunkHeldByLayer {
                    chunk_index: *chunk_index,
                    ..before.clone()
                }
            })
            .collect();
        (held_chunks, stand)
    }
}
