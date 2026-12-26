/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Marking: from the roots, every cell of the heaps being collected that can be reached gets its mark bit set, and its
//! edges visited.
//!
//! The thread that collects marks alone at first. If cells are left after a few thousand, helper threads of the pool
//! join in as they get to run, each with a marker of its own: a cell's mark bit is set atomically, so the marker that
//! sets it is the one that visits its edges. Each marker keeps the cells it finds to itself, on a stack that costs no more
//! than memory, and sets some aside for the others whenever there are none set aside. A helper that finds none leaves,
//! and is invited again once there are more. So the thread that collects only ever waits for cells that a helper is
//! visiting. The cells that markers have yet to visit are kept as 32-bit compressed pointers.
//!
//! A cell's edges are visited through the visit_edges() of the type its block was created for, which gets the visitor
//! of the marker, which hands the cells it finds straight back to the marker. The cells of some blocks may only be
//! visited on the thread that collects, as C++ cells must, so helpers hand those to it.

use core::cell::{Cell, UnsafeCell};
use core::ffi::c_void;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use ak::long_wait::{LongWait, Site};
use crossbeam_deque::{Injector, Steal};

use crate::allocator::RememberedCells;
use crate::bitmap;
use crate::block::{BLOCK_SIZE, BlockDescriptor, CARD_SIZE, descriptor_table, heap_of_descriptor};
use crate::evacuation::{PinReason, RecordedSlot, RecordedSlots, SlotKind};
use crate::marker::{COMPRESSED_POINTER_SHIFT, CreateVisitor, DestroyVisitor, MarkRequest, MarkerLayout};
use crate::pool_invited::{Pool, PoolGuard};
use crate::rust_panic::abort_on_panic;

/// How many cells the thread that collects marks alone before it invites helpers, matching the default marker.
/// Small collections can still finish without waking the pool.
const CELLS_TO_MARK_BEFORE_HELPERS: usize = 4096;

/// How many helpers a collection invites as it hands out its work.
const HELPERS_TO_BEGIN_WITH: usize = 2;

/// How many times a marker that ran out of work looks for more before a helper leaves, or the owner parks.
const LOOKS_FOR_WORK_BEFORE_GIVING_UP: u32 = 128;

/// How many cells a marker visits between looks at whether another one could take some of its work.
const VISITS_BETWEEN_OFFERS: u32 = 64;

/// The most cells that a marker sets aside for others at once, and the fewest that it does so with.
const MOST_CELLS_PER_CHUNK: usize = 128;
// A short depth-first stack may still hold roots of large subtrees.
const FEWEST_CELLS_TO_SHARE: usize = 4;

/// How many times a marker finds that it has work to spare for each helper it invites, so that a collection gets as many as
/// it has work for: one that is almost done would wait for those that just came.
const OFFERS_PER_INVITATION: u32 = 16;

/// Where the thread that collects waits for helpers to finish what they took.
static WORK_SITE: Site = Site::new("gc-work");

type VisitEdges = unsafe extern "C" fn(cell: *mut c_void, visitor: *mut c_void);
type ExternalMemorySize = unsafe extern "C" fn(cell: *const c_void) -> usize;
type TracedOnOwnerThread = unsafe extern "C" fn(cell: *const c_void) -> bool;

/// A slice of a large storage cell. The cell and its slots stay put until all markers have stopped.
struct ValueRange {
    start: usize,
    count: usize,
}

/// What every marker of one collection shares.
struct Job<'a> {
    layout: MarkerLayout,
    descriptors: NonNull<BlockDescriptor>,
    heaps: &'a [*const c_void],
    markers: Vec<Marker>,
    /// Cells that markers set aside for whoever runs out of its own.
    shared_cells: Injector<Vec<u32>>,
    /// Dirty old cells are already marked. Dividing their bitmaps among the markers avoids pushing
    /// millions of them to the owner's stack and handing them to the other markers from there.
    remembered: Vec<RememberedCells>,
    next_remembered: AtomicUsize,
    /// Ranges of large arrays to trace independently, so that one marker does not enqueue millions of
    /// cells while all the others compete to steal them a few at a time.
    value_ranges: Injector<ValueRange>,
    minor: bool,
    /// The cells that only the thread that collects may visit the edges of.
    owner_queue: Injector<Vec<u32>>,
    pool: Option<&'static Pool>,
    /// The helpers that may hold cells: each counts from before it takes the first until it found no more.
    active_helpers: AtomicUsize,
    /// A bit for each helper that came.
    helpers_that_came: AtomicU64,
    /// What the owner parks on when only helpers have work, see Marker::wait_for_helpers(). It holds the lock from its
    /// last look for work until it waits, so that it misses no wake-up.
    parking: Mutex<()>,
    owner_wakeup: Condvar,
    owner_parked: AtomicBool,
    context: *mut c_void,
    create_visitor: CreateVisitor,
    destroy_visitor: DestroyVisitor,
}

// SAFETY: Each marker is only used by its own thread while it runs. The thread that collects reads all of them while no
//         helper has a cell to visit. The rest is either immutable or synchronized.
unsafe impl Sync for Job<'_> {}

/// One thread's marker. The first is the one of the thread that collects (the owner).
///
/// Marking reenters the marker: a cell's visit_edges() hands the cells it finds back to the marker that visits it. So
/// a marker is only ever used through shared references.
// Each marker writes its own fields for every cell it visits. The markers of a job sit next to each other, so start
// each on cache lines of its own.
#[repr(align(128))]
pub struct Marker {
    job: Cell<*const Job<'static>>,
    is_owner: bool,
    /// Whether other markers may set mark bits at the same time.
    shared: Cell<bool>,
    /// Verification must visit every slot immediately, even those on clean cards.
    verifying: Cell<bool>,
    /// The cells that this marker is to visit, unless it sets them aside for others.
    cells: CellStack,
    /// Cells that only the owner may visit. Once helpers mark too, the owner visits its own ones first: they are what only
    /// it can do, while the other markers take the rest. A helper keeps those it finds here until it hands them over.
    owner_only_cells: CellStack,
    visitor: Cell<*mut c_void>,
    /// How many more times this marker has work to spare before it invites a helper.
    offers_until_invitation: Cell<u32>,
    marked_cell_bytes: Box<[Count]>,
    marked_external_bytes: Box<[Count]>,
    /// Ephemerons whose key was not marked yet when they were visited.
    pending_ephemerons: UnsafeCell<Vec<PendingEphemeron>>,
    /// The slots that point into evacuated blocks, which a collection that moves cells rewrites.
    recorded_slots: UnsafeCell<RecordedSlots>,
}

/// A count that one marker updates for every cell it marks. The owner allocates every marker's counts together, so
/// each one needs cache lines of its own, or the markers would keep taking the same line from each other.
#[repr(align(128))]
struct Count(Cell<usize>);

/// An ephemeron whose key was not marked yet when it was visited, with compressed addresses.
#[derive(Clone, Copy)]
struct PendingEphemeron {
    key: u32,
    value: u32,
    /// Whether marking the value pins it, see Marker::visit_ephemeron().
    pins_value: bool,
}

/// Cells that one marker has yet to visit, the last one first. Only its thread uses it, so that a cell on its way through
/// costs no atomic operation: with one or two for each cell, several markers took as long as one does.
#[derive(Default)]
struct CellStack {
    cells: UnsafeCell<Vec<u32>>,
    /// How many cells at the bottom were taken by take_oldest().
    taken: Cell<usize>,
}

impl CellStack {
    // SAFETY: Here and below, no reference to the cells outlives a function, and none of them calls back.
    #[inline(always)]
    fn push(&self, cell: u32) {
        unsafe { &mut *self.cells.get() }.push(cell);
    }

    fn push_all(&self, cells: &[u32]) {
        unsafe { &mut *self.cells.get() }.extend_from_slice(cells);
    }

    #[inline(always)]
    fn pop(&self) -> Option<u32> {
        let cells = unsafe { &mut *self.cells.get() };
        if cells.len() == self.taken.get() {
            cells.clear();
            self.taken.set(0);
            return None;
        }
        cells.pop()
    }

    fn len(&self) -> usize {
        unsafe { &*self.cells.get() }.len() - self.taken.get()
    }

    /// Takes the cells that were there for the longest, which tend to lead to the most others.
    fn take_oldest(&self, count: usize) -> Vec<u32> {
        let cells = unsafe { &mut *self.cells.get() };
        let start = self.taken.get();
        let oldest = cells[start..start + count].to_vec();
        if start + count == cells.len() {
            cells.clear();
            self.taken.set(0);
        } else {
            self.taken.set(start + count);
        }
        oldest
    }
}

impl Job<'_> {
    #[inline(always)]
    fn compress(&self, address: usize) -> u32 {
        ((address - self.layout.heap_region_base) >> COMPRESSED_POINTER_SHIFT) as u32
    }

    #[inline(always)]
    fn decompress(&self, compressed: u32) -> usize {
        self.layout.heap_region_base + ((compressed as usize) << COMPRESSED_POINTER_SHIFT)
    }

    /// The descriptor of the block of a cell of the heaps being collected.
    #[inline(always)]
    fn descriptor(&self, address: usize) -> &BlockDescriptor {
        self.descriptor_in_domain(address)
            .expect("the cell is in a heap being collected")
            .1
    }

    /// The index among the heaps being collected of the heap of the block that `address` is in, and the block's
    /// descriptor, if it is one of them. Only then is the descriptor borrowed, as the descriptor of a block of another
    /// heap may change meanwhile, see heap_of_descriptor().
    #[inline(always)]
    fn descriptor_in_domain(&self, address: usize) -> Option<(usize, &BlockDescriptor)> {
        let index = (address - self.layout.heap_region_base) / BLOCK_SIZE;
        // SAFETY: Every cell is in a block of the region, whose descriptor is in the table.
        let descriptor = unsafe { self.descriptors.add(index) };
        // SAFETY: As above.
        let heap = unsafe { heap_of_descriptor(descriptor.as_ptr()) }.cast_const();
        let heap_index = if self.heaps.len() == 1 {
            (self.heaps[0] == heap).then_some(0)
        } else {
            self.heaps.iter().position(|&candidate| candidate == heap)
        }?;
        // SAFETY: The block belongs to a heap being collected, which is stopped, so nothing changes its descriptor but
        //         the mark bits, which are atomic.
        Some((heap_index, unsafe { descriptor.as_ref() }))
    }

    /// Whether `address` is in the heap region, and so in a cell, since the collector only records slots in cells.
    #[inline(always)]
    fn is_in_heap_region(&self, address: usize) -> bool {
        (address.wrapping_sub(self.layout.heap_region_base) as u64) <= self.layout.value_offset_mask
    }
}

impl Marker {
    fn job(&self) -> &Job<'static> {
        // SAFETY: The job outlives its markers' use.
        unsafe { &*self.job.get() }
    }

    /// Sets the mark bit of the cell at `address` if it is in one of the heaps being collected, and queues the cell if
    /// that was news, which this returns. This is a visit by value, which pins the cell if its block is evacuated.
    #[inline(always)]
    fn mark(&self, address: usize) -> bool {
        self.mark_pinned(address, PinReason::Edge)
    }

    #[inline(always)]
    fn mark_pinned(&self, address: usize, reason: PinReason) -> bool {
        let job = self.job();
        let Some((_, descriptor)) = job.descriptor_in_domain(address) else {
            return false;
        };
        if let Some(evacuation) = descriptor.evacuation() {
            evacuation.pin(descriptor, address, reason);
        }
        self.mark_in(descriptor, address)
    }

    /// Marks the cell at `address`, which a slot at `slot` points to. If the cell's block is evacuated, the slot is
    /// recorded, so that it can be rewritten once the cell moves, or the cell pinned if the slot is not in a cell. A
    /// cell that is pinned already, as roots are before marking starts, stays where it is, so its slots are left out.
    #[inline(always)]
    fn mark_through_slot(&self, slot: RecordedSlot, address: usize) {
        self.mark_through_slot_of::<false>(slot, address);
    }

    /// Like mark_through_slot(), and if `SLOT_IS_OWNED`, the slot is recorded even outside the heap region, as it is in
    /// memory that a live cell owns and that stays where it is until the collection is over (see visit_owned_values()).
    #[inline(always)]
    fn mark_through_slot_of<const SLOT_IS_OWNED: bool>(&self, slot: RecordedSlot, address: usize) {
        let job = self.job();
        let Some((_, descriptor)) = job.descriptor_in_domain(address) else {
            return;
        };
        if let Some(evacuation) = descriptor.evacuation()
            && !evacuation.is_pinned(descriptor, address)
        {
            if SLOT_IS_OWNED || job.is_in_heap_region(slot.address()) {
                // SAFETY: Only this marker's thread touches its recorded slots while it marks.
                unsafe { &mut *self.recorded_slots.get() }.push(slot);
            } else {
                evacuation.pin(descriptor, address, PinReason::Edge);
            }
        }
        self.mark_in(descriptor, address);
    }

    /// Pins the cell at `address` without marking it, for a weak reference that the collector cannot update.
    fn pin(&self, address: usize) {
        let job = self.job();
        let Some((_, descriptor)) = job.descriptor_in_domain(address) else {
            return;
        };
        if let Some(evacuation) = descriptor.evacuation() {
            evacuation.pin(descriptor, address, PinReason::Edge);
        }
    }

    /// Records a slot that points into the cell that holds it, if that cell's block is evacuated.
    fn visit_self_pointer(&self, slot: *const usize) {
        let job = self.job();
        if !job.is_in_heap_region(slot.addr()) {
            return;
        }
        if let Some((_, descriptor)) = job.descriptor_in_domain(slot.addr())
            && descriptor.evacuation().is_some()
        {
            // SAFETY: Only this marker's thread touches its recorded slots while it marks.
            unsafe { &mut *self.recorded_slots.get() }.push(RecordedSlot::new(slot.cast(), SlotKind::SelfPointer));
        }
    }

    #[inline(always)]
    fn mark_in(&self, descriptor: &BlockDescriptor, address: usize) -> bool {
        let job = self.job();
        let newly_marked = if self.shared.get() {
            descriptor.mark(address)
        } else {
            descriptor.mark_exclusive(address)
        };
        if newly_marked {
            // NB: The cell's edges are visited soon, as the queue is a stack.
            #[cfg(target_arch = "x86_64")]
            // SAFETY: Prefetching has no effect on memory.
            unsafe {
                core::arch::x86_64::_mm_prefetch(address as *const i8, core::arch::x86_64::_MM_HINT_T0);
            }
            let compressed = job.compress(address);
            if descriptor.traced_on_owner_thread_only && self.shared.get() {
                self.owner_only_cells.push(compressed);
            } else {
                self.cells.push(compressed);
            }
        }
        newly_marked
    }

    /// Marks the cells of the values in `values`, which are slots.
    #[inline(always)]
    fn visit_values(&self, values: &[u64]) {
        const VALUES_PER_RANGE: usize = 2048;
        if values.len() >= 2 * VALUES_PER_RANGE && !self.verifying.get() {
            let job = self.job();
            let start = values.as_ptr().addr();
            if job.is_in_heap_region(start)
                && let Some((_, descriptor)) = job.descriptor_in_domain(start)
                && descriptor.is_value_storage
            {
                // NB: An array this large has its own blocks. If it is old, remember_values() already
                //     traced every dirty card, even when some other store made the owner dirty too.
                if job.minor && !descriptor.has_young_cells {
                    return;
                }
                if job.markers.len() > 1 {
                    let (first, rest) = values.split_at(VALUES_PER_RANGE);
                    for range in rest.chunks(VALUES_PER_RANGE) {
                        job.value_ranges.push(ValueRange {
                            start: range.as_ptr().addr(),
                            count: range.len(),
                        });
                    }
                    if self.shared.get() {
                        self.offer_work();
                    }
                    return self.visit_value_range(first);
                }
                return self.visit_value_range(values);
            }
        }
        self.visit_values_of::<false>(values);
    }

    /// Skip numbers at the start of a large array or one of its ranges. Once we find a cell, trace the rest as usual.
    fn visit_value_range(&self, mut values: &[u64]) {
        let pattern = self.job().layout.value_is_cell_pattern;
        while let Some((group, tail)) = values.split_first_chunk::<32>() {
            // OPTIMIZATION: Testing all the tags without short-circuiting lets the compiler vectorize the loop.
            if group
                .iter()
                .fold(false, |found, bits| found | (bits & pattern == pattern))
            {
                break;
            }
            values = tail;
        }
        self.visit_values_of::<false>(values);
    }

    /// Values on a dirty card of an old storage cell. Every slot was initialized, but a slot beyond the length
    /// its owner uses may still contain the address of a cell that died. Only follow it if it is still allocated.
    fn visit_remembered_values(&self, values: &[u64]) {
        let job = self.job();
        let layout = &job.layout;
        for &bits in values {
            if bits & layout.value_is_cell_pattern != layout.value_is_cell_pattern {
                continue;
            }
            let address = layout.heap_region_base + (bits & layout.value_offset_mask) as usize;
            // NB: Blocks are type-isolated, so a cell start stays a cell start even if the block was reused.
            if let Some((_, descriptor)) = job.descriptor_in_domain(address)
                && bitmap::get(&descriptor.allocated, descriptor.cell_index(address).0)
            {
                self.mark_in(descriptor, address);
            }
        }
    }

    /// Marks the cells of the values in `values`, which are slots in memory outside the heap region that the cell
    /// being visited owns, and that nothing frees, moves or writes until the collection is over. A collection rewrites
    /// them where they are, like slots in cells, rather than pinning their cells.
    #[inline(always)]
    fn visit_owned_values(&self, values: &[u64]) {
        self.visit_values_of::<true>(values);
    }

    #[inline(always)]
    fn visit_values_of<const SLOTS_ARE_OWNED: bool>(&self, values: &[u64]) {
        let layout = &self.job().layout;
        for value in values {
            let bits = *value;
            if bits & layout.value_is_cell_pattern == layout.value_is_cell_pattern {
                self.mark_through_slot_of::<SLOTS_ARE_OWNED>(
                    RecordedSlot::new(core::ptr::from_ref(value).cast(), SlotKind::Value),
                    layout.heap_region_base + (bits & layout.value_offset_mask) as usize,
                );
            }
        }
    }

    /// Marks the cell a compressed pointer at `slot` points to, if it is not null.
    #[inline(always)]
    fn visit_member(&self, slot: *const u32) {
        self.visit_member_of::<false>(slot);
    }

    #[inline(always)]
    fn visit_member_of<const SLOT_IS_OWNED: bool>(&self, slot: *const u32) {
        // SAFETY: The caller passes a live slot.
        let compressed = unsafe { slot.read() };
        if compressed != 0 {
            let address = self.job().decompress(compressed);
            self.mark_through_slot_of::<SLOT_IS_OWNED>(RecordedSlot::new(slot.cast(), SlotKind::Member), address);
        }
    }

    /// Marks the cell that the pointer at `slot` points to, if it is not null, as a slot in memory that the cell being
    /// visited owns, which the collector can update.
    fn visit_owned_cell_pointer(&self, slot: *const usize) {
        // SAFETY: The caller passes a live slot.
        let address = unsafe { slot.read() };
        if address != 0 {
            // NB: A pointer to the start of a cell is an interior pointer at offset 0.
            self.mark_through_slot_of::<true>(RecordedSlot::new(slot.cast(), SlotKind::InteriorPointer), address);
        }
    }

    /// Marks `value` once `key` is marked. If `pins`, the key and the value stay where they are, as their holder visits
    /// them by value. Otherwise the holder hands their slots to the collection once marking is done (see
    /// rust_gc_evacuation_record_slot()), and only cells pinned by others stay where they are.
    fn visit_ephemeron(&self, key: usize, value: usize, pins: bool) {
        let job = self.job();
        if pins {
            self.pin(key);
        }
        // NB: Keys outside the heaps being collected are never marked here, so their values stay reachable.
        if job
            .descriptor_in_domain(key)
            .is_none_or(|(_, descriptor)| descriptor.is_marked(key))
        {
            self.mark_value_of_ephemeron(value, pins);
            return;
        }
        // SAFETY: Only this marker's thread touches its pending ephemerons while it marks.
        unsafe { &mut *self.pending_ephemerons.get() }.push(PendingEphemeron {
            key: job.compress(key),
            value: job.compress(value),
            pins_value: pins,
        });
    }

    /// Marks the value of an ephemeron whose key is marked, and returns whether that was news.
    fn mark_value_of_ephemeron(&self, value: usize, pins: bool) -> bool {
        if pins {
            return self.mark(value);
        }
        let job = self.job();
        let Some((_, descriptor)) = job.descriptor_in_domain(value) else {
            return false;
        };
        self.mark_in(descriptor, value)
    }

    #[inline(always)]
    fn find_work<const SHARED: bool>(&self) -> Option<u32> {
        debug_assert_eq!(SHARED, self.shared.get());
        // Owner-only cells go to the other stack until helpers join the collection.
        if SHARED
            && self.is_owner
            && let Some(cell) = self.owner_only_cells.pop()
        {
            return Some(cell);
        }
        if let Some(cell) = self.cells.pop() {
            return Some(cell);
        }
        self.find_work_elsewhere::<SHARED>()
    }

    /// Finds work for this marker, which has no cells left.
    #[cold]
    fn find_work_elsewhere<const SHARED: bool>(&self) -> Option<u32> {
        let job = self.job();
        loop {
            let mut retry = false;
            if SHARED && self.is_owner {
                match job.owner_queue.steal() {
                    Steal::Success(cells) => {
                        self.owner_only_cells.push_all(&cells);
                        return self.owner_only_cells.pop();
                    }
                    Steal::Retry => retry = true,
                    Steal::Empty => {}
                }
            }
            match job.value_ranges.steal() {
                Steal::Success(range) => {
                    // SAFETY: Only visit_values() publishes these ranges, and only from a large storage
                    //         cell that stays alive and unchanged through the end of marking.
                    let start = core::ptr::with_exposed_provenance::<u64>(range.start);
                    self.visit_value_range(unsafe { ak::slice_from_raw_parts(start, range.count) });
                    if SHARED
                        && self.is_owner
                        && let Some(cell) = self.owner_only_cells.pop()
                    {
                        return Some(cell);
                    }
                    if let Some(cell) = self.cells.pop() {
                        return Some(cell);
                    }
                    continue;
                }
                Steal::Retry => retry = true,
                Steal::Empty => {}
            }
            if SHARED {
                match job.shared_cells.steal() {
                    Steal::Success(cells) => {
                        self.cells.push_all(&cells);
                        return self.cells.pop();
                    }
                    Steal::Retry => retry = true,
                    Steal::Empty => {}
                }
            }
            if !retry {
                return None;
            }
        }
    }

    /// Whether there is work for this marker that no other one keeps to itself.
    fn has_visible_work(&self) -> bool {
        let job = self.job();
        (self.is_owner && !job.owner_queue.is_empty()) || !job.value_ranges.is_empty() || !job.shared_cells.is_empty()
    }

    /// Visits the edges of a marked cell, and counts the cell and the memory it owns outside the heap.
    // OPTIMIZATION: Every marked cell takes this path, which a call per cell would make slower.
    #[inline(always)]
    fn visit_edges_of(&self, compressed: u32) {
        let job = self.job();
        let layout = &job.layout;
        let address = job.decompress(compressed);
        let (heap_index, descriptor) = job
            .descriptor_in_domain(address)
            .expect("only cells of the heaps being collected are marked");
        if !self.is_owner && descriptor.traced_on_owner_thread_only {
            self.owner_only_cells.push(compressed);
            return;
        }
        // NB: Cell addresses are in the heap region, whose provenance rust_gc_heap_region_init() exposed.
        let cell = core::ptr::with_exposed_provenance_mut::<c_void>(address);
        // SAFETY: The cell is in a block of a heap being collected, which no thread changes meanwhile.
        if unsafe { cell.cast::<u8>().add(layout.cell_state_offset as usize).read() } != layout.cell_state_live {
            return;
        }
        let type_info = descriptor.type_info.cast::<u8>();
        if !self.is_owner {
            // SAFETY: The type info of a block outlives it, and the layout says where the function is.
            let traced_on_owner_thread = unsafe {
                type_info
                    .add(layout.type_info_traced_on_owner_thread_offset as usize)
                    .cast::<Option<TracedOnOwnerThread>>()
                    .read()
            };
            // SAFETY: The cell is a live cell of the type whose function this is, which only reads it.
            if traced_on_owner_thread.is_some_and(|traced_on_owner_thread| unsafe { traced_on_owner_thread(cell) }) {
                self.owner_only_cells.push(compressed);
                return;
            }
        }
        let marked_cell_bytes = &self.marked_cell_bytes[heap_index].0;
        marked_cell_bytes
            .set(marked_cell_bytes.get() + descriptor.accounted_cell_size(layout.block_cells_offset as usize));
        // SAFETY: The type info of a block outlives it, and the layout says where its functions are.
        let (external_memory_size, visit_edges) = unsafe {
            (
                type_info
                    .add(layout.type_info_external_memory_size_offset as usize)
                    .cast::<Option<ExternalMemorySize>>()
                    .read(),
                type_info
                    .add(layout.type_info_visit_edges_offset as usize)
                    .cast::<VisitEdges>()
                    .read(),
            )
        };
        if !self.verifying.get()
            && let Some(external_memory_size) = external_memory_size
        {
            // SAFETY: The cell is a live cell of the type whose function this is.
            let size = unsafe { external_memory_size(cell) };
            if descriptor.cache_external_memory_size && size != 0 {
                // NB: Clean old cells skip the callback altogether. Keep one total per card, even where
                //     several markers are tracing its cells in parallel.
                let _ = descriptor.external_bytes()[(cell.addr() & (BLOCK_SIZE - 1)) / CARD_SIZE].fetch_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |old| Some(old.saturating_add(size)),
                );
            }
            let marked_external_bytes = &self.marked_external_bytes[heap_index].0;
            marked_external_bytes.set(marked_external_bytes.get().saturating_add(size));
        }
        // SAFETY: The cell is a live cell of the type whose function this is, which may be visited on this thread, and
        //         the visitor is this marker's.
        unsafe { visit_edges(cell, self.visitor.get()) };
    }

    fn visit_remembered_cells(&self) {
        let job = self.job();
        const BATCH_SIZE: usize = 16;
        // NB: Whoever finds that no batch is left also sees that the helpers that took one are active.
        while job.next_remembered.load(Ordering::Acquire) < job.remembered.len() {
            let start = job.next_remembered.fetch_add(BATCH_SIZE, Ordering::AcqRel);
            if start >= job.remembered.len() {
                break;
            }
            let end = (start + BATCH_SIZE).min(job.remembered.len());
            for cells in &job.remembered[start..end] {
                cells.visit(|address| self.visit_edges_of(job.compress(address)));
            }
            if self.shared.get() {
                self.offer_work();
            }
        }
    }

    /// Visits the edges of at most `limit` cells, on this thread alone, and returns whether no cell was left.
    fn drain_alone(&self, mut limit: usize) -> bool {
        while limit != 0 {
            let Some(cell) = self.find_work::<false>() else {
                return true;
            };
            self.visit_edges_of(cell);
            limit -= 1;
        }
        self.cells.len() == 0 && self.job().value_ranges.is_empty()
    }

    /// Visits edges as long as this marker finds cells.
    fn visit_what_it_finds(&self) {
        let mut visits = 0u32;
        while let Some(cell) = self.find_work::<true>() {
            self.visit_edges_of(cell);
            visits += 1;
            if visits == VISITS_BETWEEN_OFFERS {
                visits = 0;
                self.offer_work();
            }
        }
    }

    /// Looks a few times whether there is work for this marker, which ran out of it.
    fn finds_work_soon(&self) -> bool {
        (0..LOOKS_FOR_WORK_BEFORE_GIVING_UP).any(|_| {
            core::hint::spin_loop();
            self.has_visible_work()
        })
    }

    /// Marks as the owner while helpers come and go, until no cell is left.
    fn mark_with_helpers(&self) {
        self.visit_remembered_cells();
        loop {
            self.visit_what_it_finds();
            if !self.finds_work_soon() && !self.wait_for_helpers() && !self.mark_values_of_reached_ephemerons() {
                return;
            }
        }
    }

    /// Marks as a helper that came, until it finds no more cells.
    fn help(&self, index: usize) {
        let job = self.job();
        job.active_helpers.fetch_add(1, Ordering::SeqCst);
        job.helpers_that_came.fetch_or(1 << index, Ordering::Relaxed);
        self.shared.set(true);
        self.create_visitor();
        self.visit_remembered_cells();
        loop {
            self.visit_what_it_finds();
            // NB: This also hands over the last cells that this marker found for the owner.
            self.offer_work();
            if !self.finds_work_soon() {
                break;
            }
        }
        self.destroy_visitor();
        // NB: This marker saw that no queue has cells for helpers after it queued its last ones, so whoever took those
        //     is active. The owner may have parked to wait for this.
        job.active_helpers.fetch_sub(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if job.owner_parked.load(Ordering::Relaxed) {
            let _guard = lock(&job.parking);
            job.owner_wakeup.notify_one();
        }
    }

    /// Whether no cell is left anywhere, for the owner, once it ran out of work.
    fn everything_is_visited(&self) -> bool {
        // NB: The order matters. Where no helper is active, all that one can have left are cells for the owner. And one
        //     that came just now finds no cell to take, as the owner has none.
        !self.has_visible_work() && self.job().active_helpers.load(Ordering::SeqCst) == 0 && !self.has_visible_work()
    }

    /// Waits as the owner, which ran out of work, until there is some and returns true, or until no cell is left and
    /// returns false.
    fn wait_for_helpers(&self) -> bool {
        let job = self.job();
        if self.everything_is_visited() {
            return false;
        }
        let mut guard = lock(&job.parking);
        job.owner_parked.store(true, Ordering::SeqCst);
        // NB: A helper stores its cells, and that it is no longer active, before it looks at whether the owner parked, and
        //     the owner says that it parked before it looks for those, so that one of them sees what the other did.
        fence(Ordering::SeqCst);
        let mut long_wait = LongWait::new(&WORK_SITE);
        let found_work = loop {
            if self.everything_is_visited() {
                break false;
            }
            if self.has_visible_work() {
                break true;
            }
            guard = long_wait.wait(&job.owner_wakeup, guard, |()| {
                format!("ACTIVE={}", job.active_helpers.load(Ordering::SeqCst))
            });
            fence(Ordering::SeqCst);
        };
        job.owner_parked.store(false, Ordering::SeqCst);
        drop(guard);
        found_work
    }

    /// Sets some cells aside for other markers if there are none, and hands the owner those that only it may visit. Invites
    /// another helper if there is work to spare, and wakes the owner if it parked while there is some for it.
    fn offer_work(&self) {
        let job = self.job();
        if self.is_owner {
            while let Steal::Success(cells) = job.owner_queue.steal() {
                self.owner_only_cells.push_all(&cells);
            }
        } else if self.owner_only_cells.len() != 0 {
            job.owner_queue
                .push(self.owner_only_cells.take_oldest(self.owner_only_cells.len()));
        }
        let cells = self.cells.len();
        if cells >= FEWEST_CELLS_TO_SHARE && job.shared_cells.is_empty() {
            job.shared_cells
                .push(self.cells.take_oldest((cells / 2).min(MOST_CELLS_PER_CHUNK)));
        }
        let has_work_to_spare = !job.shared_cells.is_empty() || !job.value_ranges.is_empty();
        if has_work_to_spare
            && let Some(pool) = job.pool
            && pool.has_uninvited_helpers()
        {
            let offers = self.offers_until_invitation.get() - 1;
            if offers == 0 {
                self.offers_until_invitation.set(OFFERS_PER_INVITATION);
                pool.invite(1);
            } else {
                self.offers_until_invitation.set(offers);
            }
        }
        fence(Ordering::SeqCst);
        if job.owner_parked.load(Ordering::Relaxed) && (has_work_to_spare || !job.owner_queue.is_empty()) {
            let _guard = lock(&job.parking);
            job.owner_wakeup.notify_one();
        }
    }

    /// Marks the values of the pending ephemerons of every marker whose key was marked since, into this marker, which
    /// must be the owner's, once no cell is left. Returns whether that marked any.
    fn mark_values_of_reached_ephemerons(&self) -> bool {
        let job = self.job();
        // NB: The first value marked is a cell that a helper may take, which then adds to the ephemerons of its marker. So
        //     take those of all markers before.
        let mut pending = Vec::new();
        for marker in &job.markers {
            // SAFETY: No helper touches its ephemerons unless it visits a cell, and there is none.
            pending.append(unsafe { &mut *marker.pending_ephemerons.get() });
        }
        let mut marked_a_value = false;
        pending.retain(|ephemeron| {
            let key = job.decompress(ephemeron.key);
            if !job.descriptor(key).is_marked(key) {
                return true;
            }
            marked_a_value |= self.mark_value_of_ephemeron(job.decompress(ephemeron.value), ephemeron.pins_value);
            false
        });
        // SAFETY: Marking a value visits nothing, so this marker has no ephemerons yet that this could drop.
        unsafe { *self.pending_ephemerons.get() = pending };
        marked_a_value
    }

    fn create_visitor(&self) {
        let job = self.job();
        // SAFETY: The marker outlives its visitor.
        let visitor = unsafe { (job.create_visitor)(job.context, core::ptr::from_ref(self).cast_mut().cast()) };
        self.visitor.set(visitor);
    }

    fn destroy_visitor(&self) {
        let job = self.job();
        // SAFETY: The visitor was created for this marker, which is done with it.
        unsafe { (job.destroy_visitor)(job.context, self.visitor.get()) };
    }
}

/// What a helper of the pool runs each time it comes.
///
/// # Safety
///
/// `data` must be a live Job, and `index` a marker of it that runs nowhere else.
unsafe fn help_marking(data: *const (), index: usize) {
    // SAFETY: The caller passes a live job.
    let job = unsafe { &*data.cast::<Job<'static>>() };
    abort_on_panic(|| job.markers[index].help(index));
}

/// Marks the cell a visitor visits, which must be the start of a cell.
///
/// # Safety
///
/// `marker` must be the marker the visitor was created for, on its thread, and `cell` a cell.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_cell(marker: *mut Marker, cell: *const c_void) {
    // SAFETY: The caller passes a live marker.
    unsafe { &*marker }.mark(cell.addr());
}

/// Marks the cells of the NaN-boxed values a visitor visits.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), with `count` values at `values`.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_values(marker: *mut Marker, values: *const u64, count: usize) {
    // SAFETY: The caller passes a live marker and count values.
    unsafe { &*marker }.visit_values(unsafe { ak::slice_from_raw_parts(values, count) });
}

/// Marks the cells of the NaN-boxed values a visitor visits in memory that the cell being visited owns outside the heap
/// region, as slots the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_values(), and the values must be in memory that the cell being visited owns, which
/// nothing frees, moves or writes until the collection is over: no finalizer, destructor or sweep callback touches it.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_owned_values(marker: *mut Marker, values: *const u64, count: usize) {
    // SAFETY: The caller passes a live marker and count values.
    unsafe { &*marker }.visit_owned_values(unsafe { ak::slice_from_raw_parts(values, count) });
}

/// Marks the cell that the compressed pointer at `slot` points to, if it is not null, as a slot the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `slot` must hold a compressed cell pointer or 0.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_member(marker: *mut Marker, slot: *const u32) {
    // SAFETY: The caller passes a live marker and slot.
    unsafe { &*marker }.visit_member(slot);
}

/// Marks the cell that the compressed pointer at `slot` points to, if it is not null, as a slot in memory that the cell
/// being visited owns outside the heap region, which the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_member(), and the slot must be in memory that the cell being visited owns, which nothing
/// frees, moves or writes until the collection is over: no finalizer, destructor or sweep callback touches it.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_owned_member(marker: *mut Marker, slot: *const u32) {
    // SAFETY: The caller passes a live marker and slot.
    unsafe { &*marker }.visit_member_of::<true>(slot);
}

/// Marks the cell that the pointer at `slot` points to, if it is not null, as a slot in memory that the cell being
/// visited owns outside the heap region, which the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_owned_member(), and `slot` must hold a pointer to the start of a cell, or null.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_owned_cell_pointer(marker: *mut Marker, slot: *const usize) {
    // SAFETY: The caller passes a live marker and slot.
    unsafe { &*marker }.visit_owned_cell_pointer(slot);
}

/// Marks `cell`, which the pointer at `slot` points into, as a slot the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `slot` must hold a pointer into `cell`, past its start.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_interior_pointer(
    marker: *mut Marker,
    slot: *const usize,
    cell: *const c_void,
) {
    // SAFETY: The caller passes a live marker.
    unsafe { &*marker }.mark_through_slot(RecordedSlot::new(slot.cast(), SlotKind::InteriorPointer), cell.addr());
}

/// Notes that the pointer at `slot` points into the cell that holds the slot, which keeps it right if that cell moves.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `slot` must be in a cell being visited, and point into it, up to one past
/// its end.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_self_pointer(marker: *mut Marker, slot: *const usize) {
    // SAFETY: The caller passes a live marker.
    unsafe { &*marker }.visit_self_pointer(slot);
}

/// Keeps `cell` from moving, without marking it, for a weak reference the collector cannot update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell().
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_pin_cell(marker: *mut Marker, cell: *const c_void) {
    // SAFETY: The caller passes a live marker.
    unsafe { &*marker }.pin(cell.addr());
}

/// Marks a cell that is reachable only while `key` is, such as a WeakMap entry's value, once the key is marked. Both
/// stay where they are, as their holder visits them by value.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `key` and `value` must be cells.
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_ephemeron(marker: *mut Marker, key: *const c_void, value: *const c_void) {
    // SAFETY: The caller passes a live marker.
    unsafe { &*marker }.visit_ephemeron(key.addr(), value.addr(), true);
}

/// Like rust_gc_marker_visit_ephemeron(), for a holder that keeps neither cell from moving: once marking is done, and
/// before cells move, it hands the slots of the key and the value of each entry that survived to the collection.
///
/// # Safety
///
/// As for rust_gc_marker_visit_ephemeron().
#[inline(always)]
pub unsafe extern "C" fn rust_gc_marker_visit_ephemeron_without_pinning(
    marker: *mut Marker,
    key: *const c_void,
    value: *const c_void,
) {
    // SAFETY: The caller passes a live marker.
    unsafe { &*marker }.visit_ephemeron(key.addr(), value.addr(), false);
}

/// Has the threads that help mark give back the memory they no longer use, see Pool::release_unused_memory().
pub extern "C" fn rust_gc_marker_release_unused_helper_memory() {
    abort_on_panic(|| {
        if let Some(pool) = Pool::the() {
            pool.release_unused_memory();
        }
    });
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks every cell of the heaps that the roots reach, and adds up the bytes they take.
///
/// # Safety
///
/// The request must be valid as its fields describe. Nothing else may use the heaps until this returns.
pub unsafe extern "C" fn rust_gc_marker_mark(request: *mut MarkRequest) {
    abort_on_panic(|| {
        // SAFETY: The caller passes a valid request.
        let request = unsafe { &mut *request };
        // SAFETY: The caller passes heap_count heaps.
        let heaps = unsafe { ak::slice_from_raw_parts(request.heaps, request.heap_count) };
        // SAFETY: The caller passes root_count roots.
        let roots = unsafe { ak::slice_from_raw_parts(request.roots, request.root_count) };
        mark(request, heaps, roots);
    });
}

fn mark(request: &mut MarkRequest, heaps: &[*const c_void], roots: &[*const c_void]) {
    let pool = if request.parallel { Pool::the() } else { None };
    let marker_count = pool.map_or(0, Pool::helper_count) + 1;
    // NB: Save the remembered cells before setting a single mark bit. The marks still distinguish old cells
    //     from young cells in the same block. Neither the roots nor the values on dirty cards may change that yet.
    // SAFETY: The caller passes the allocators of the stopped heap, which outlive marking.
    let allocators =
        unsafe { ak::slice_from_raw_parts(request.remembered_allocators, request.remembered_allocator_count) };
    let mut remembered = Vec::new();
    let mut remembered_count = 0;
    let mut cached_external_bytes = 0usize;
    request.remembered_cell_bytes = 0;
    for &allocator in allocators {
        // SAFETY: As above. Nothing changes the allocators during marking.
        let allocator = unsafe { &*allocator };
        let bytes = allocator.remember_cells::<false>(|cells| {
            remembered_count += cells.cell_count();
            remembered.push(cells);
        });
        request.remembered_cell_bytes += bytes.cells;
        cached_external_bytes = cached_external_bytes.saturating_add(bytes.external);
    }

    let mut job = Job {
        layout: request.layout,
        descriptors: descriptor_table(),
        heaps,
        markers: Vec::with_capacity(marker_count),
        shared_cells: Injector::new(),
        remembered,
        next_remembered: AtomicUsize::new(0),
        value_ranges: Injector::new(),
        minor: !allocators.is_empty(),
        owner_queue: Injector::new(),
        pool,
        active_helpers: AtomicUsize::new(0),
        helpers_that_came: AtomicU64::new(0),
        parking: Mutex::new(()),
        owner_wakeup: Condvar::new(),
        owner_parked: AtomicBool::new(false),
        context: request.context,
        create_visitor: request.create_visitor,
        destroy_visitor: request.destroy_visitor,
    };
    for index in 0..marker_count {
        job.markers.push(Marker {
            job: Cell::new(core::ptr::null()),
            is_owner: index == 0,
            verifying: Cell::new(false),
            shared: Cell::new(false),
            cells: CellStack::default(),
            owner_only_cells: CellStack::default(),
            visitor: Cell::new(core::ptr::null_mut()),
            offers_until_invitation: Cell::new(OFFERS_PER_INVITATION),
            marked_cell_bytes: (0..heaps.len()).map(|_| Count(Cell::new(0))).collect(),
            marked_external_bytes: (0..heaps.len()).map(|_| Count(Cell::new(0))).collect(),
            pending_ephemerons: UnsafeCell::new(Vec::new()),
            recorded_slots: UnsafeCell::new(RecordedSlots::default()),
        });
    }
    // NB: The job lives on this stack until every marker is done with it, so the markers may point at it as if it lived
    //     forever.
    let job_pointer = (&raw const job).cast::<Job<'static>>();
    for marker in &job.markers {
        marker.job.set(job_pointer);
    }
    // SAFETY: See job_pointer.
    let job = unsafe { &*job_pointer };
    let owner = &job.markers[0];
    owner.create_visitor();
    for &allocator in allocators {
        // SAFETY: As above.
        unsafe { &*allocator }.remember_values(|values| owner.visit_remembered_values(values));
    }
    for &root in roots {
        owner.mark_pinned(root.addr(), PinReason::Root);
    }

    // NB: Collections that mark few cells are done before helpers could have started.
    let mut threads_used = 1;
    let mut done_alone = false;
    if remembered_count < CELLS_TO_MARK_BEFORE_HELPERS {
        owner.visit_remembered_cells();
        done_alone = owner.drain_alone(CELLS_TO_MARK_BEFORE_HELPERS - remembered_count);
    }
    let helpers: Option<PoolGuard> = if done_alone {
        None
    } else {
        pool.and_then(Pool::try_acquire)
    };
    match helpers {
        Some(helpers) => {
            owner.shared.set(true);
            owner.offer_work();
            // SAFETY: help_marking() takes the job and the index of a helper's marker, which runs nowhere else.
            unsafe {
                helpers.run(help_marking, job_pointer.cast(), HELPERS_TO_BEGIN_WITH, || {
                    owner.mark_with_helpers();
                });
            };
            threads_used += job.helpers_that_came.load(Ordering::Relaxed).count_ones() as usize;
        }
        None => {
            // NB: Another heap may be using the helpers, so this one marks alone.
            owner.visit_remembered_cells();
            loop {
                if !done_alone {
                    owner.drain_alone(usize::MAX);
                }
                if !owner.mark_values_of_reached_ephemerons() {
                    break;
                }
                done_alone = false;
            }
        }
    }
    for heap_index in 0..heaps.len() {
        let mut cell_bytes = 0usize;
        // Only a minor collection, which always collects one heap, can skip old cells.
        debug_assert!(heaps.len() == 1 || cached_external_bytes == 0);
        let mut external_bytes = cached_external_bytes;
        for marker in &job.markers {
            cell_bytes += marker.marked_cell_bytes[heap_index].0.get();
            external_bytes = external_bytes.saturating_add(marker.marked_external_bytes[heap_index].0.get());
        }
        // SAFETY: The caller passes arrays of heap_count entries.
        unsafe {
            request.marked_cell_bytes.add(heap_index).write(cell_bytes);
            request.marked_external_bytes.add(heap_index).write(external_bytes);
        }
    }
    request.threads_used = threads_used;

    if let Some(report) = request.report_missing_edge {
        // NB: Check every marked cell, even one that is always traced. It may own value storage that was
        //     only traced on dirty cards. A missing barrier leaves an unmarked target, so visiting its source
        //     queues it now. Use the actual marker to preserve the semantics of ephemerons and weak edges.
        owner.verifying.set(true);
        owner.shared.set(false);
        for &allocator in allocators {
            // SAFETY: As above. All helpers have stopped.
            let allocator = unsafe { &*allocator };
            allocator.remember_cells::<true>(|cells| {
                cells.visit(|address| {
                    owner.visit_edges_of(job.compress(address));
                    if let Some(target) = owner.cells.pop() {
                        // SAFETY: Both cells are still allocated, as sweeping has not started yet.
                        unsafe { report(address as *const c_void, job.decompress(target) as *const c_void) };
                    }
                });
            });
        }
    }
    owner.destroy_visitor();

    // SAFETY: The caller passes null or a live evacuation set, which nothing else uses meanwhile.
    if let Some(evacuation) = unsafe { request.evacuation.as_mut() } {
        for marker in &job.markers {
            // SAFETY: Every marker is done.
            evacuation.add_recorded_slots(core::mem::take(unsafe { &mut *marker.recorded_slots.get() }));
        }
    }
}
