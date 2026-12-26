/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Takes where a plan placed the runs of the list before for the runs a new list holds in the same chunks.
//!
//! Where a run is placed, before the runs are packed into layers, is told by the run and by what the plan reads besides
//! the list. A plan that reads the same places the runs of a chunk where the plan before did, so a letter typed into a
//! page places the runs of one chunk.

use super::*;
use crate::display_list::chunks::ChunkId;
use crate::display_list::commands::DisplayListCommandRun;
use std::ops::Range;

/// Where the runs of a list were placed before they were packed.
pub(in super::super) struct RunsPlaced {
    /// Placing read the filters of effects around the runs.
    read_filters_around: bool,
    /// Each chunk with the count of the runs up to its end.
    chunks: Vec<(ChunkId, usize)>,
    runs: Vec<PlacedRun>,
}

impl ListBeingPlaced<'_> {
    /// The runs of the list, each in the deepest space that rasters it. Of `before`, the runs of the list before under
    /// the same inputs, those of the chunks that both lists hold at their front and at their back are taken as they are.
    pub(super) fn place_runs(
        &self,
        swept: &[Option<IntRect>],
        before: Option<&RunsPlaced>,
    ) -> (Vec<PlacedRun>, Option<RunsPlaced>) {
        let list = self.list;
        let place = |runs: &mut Vec<PlacedRun>, chunks: Range<usize>| {
            for chunk in &list.chunks()[chunks] {
                for run in chunk.runs() {
                    runs.push(self.place_run(runs.len(), run, swept));
                }
            }
        };
        let mut runs = Vec::with_capacity(list.run_count());
        let chunk_count = list.chunks().len();
        // Whether a space the compositor animates holds a run is told by every run in it.
        if self.some_space_is_animated {
            place(&mut runs, 0..chunk_count);
            return (runs, None);
        }
        let read_filters_around = self.filter_inputs.is_some();
        match before.filter(|before| before.read_filters_around == read_filters_around) {
            Some(before) => {
                let count_before = before.chunks.len();
                let most = count_before.min(chunk_count);
                let stands = |position: usize, before_position: usize| {
                    list.chunks()[position].id == before.chunks[before_position].0
                };
                let at_front = (0..most).take_while(|&position| stands(position, position)).count();
                let at_back = (1..=most - at_front)
                    .take_while(|&back| stands(chunk_count - back, count_before - back))
                    .count();
                let runs_at_front = at_front.checked_sub(1).map_or(0, |last| before.chunks[last].1);
                runs.extend_from_slice(&before.runs[..runs_at_front]);
                place(&mut runs, at_front..chunk_count - at_back);
                let last_changed = (count_before - at_back).checked_sub(1);
                let first_run_at_back = last_changed.map_or(0, |last| before.chunks[last].1);
                runs.extend_from_slice(&before.runs[first_run_at_back..]);
                debug_assert!(
                    list.runs()
                        .enumerate()
                        .map(|(index, run)| self.place_run(index, run, swept))
                        .eq(runs.iter().cloned()),
                    "a run is placed where the plan before placed it"
                );
            }
            None => place(&mut runs, 0..chunk_count),
        }
        let mut run_count = 0;
        let placed = RunsPlaced {
            read_filters_around,
            chunks: list
                .chunks()
                .iter()
                .map(|chunk| {
                    run_count += chunk.runs().len();
                    (chunk.id, run_count)
                })
                .collect(),
            runs: runs.clone(),
        };
        (runs, Some(placed))
    }

    fn place_run(&self, index: usize, run: &DisplayListCommandRun, swept: &[Option<IntRect>]) -> PlacedRun {
        let spaces = self.tables.spaces();
        let mut space = self.tables.deepest_space_of(run.context.spatial);
        if is_animated_space(&spaces[space.0]) && swept[space.0].is_none() {
            space = spaces[space.0].parent_index;
        }
        self.place_run_at_or_above(index, run, space)
    }
}
