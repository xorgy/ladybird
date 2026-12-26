/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! PROBE: which of two markers a process has, so that one boot compares them: marker.rs, which wakes all its helpers for
//! a collection and waits for them, or marker_invited.rs, which invites them as it finds work for them
//! (LIBGC_MARKER_INVITES=1). One of the two goes once they are judged, and this with it.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

use crate::marker::{self, MarkRequest, Marker};
use crate::marker_invited;

static INVITES: AtomicBool = AtomicBool::new(false);

#[inline(always)]
fn invites() -> bool {
    INVITES.load(Ordering::Relaxed)
}

fn choose() -> bool {
    static CHOSEN: Once = Once::new();
    CHOSEN.call_once(|| {
        INVITES.store(
            std::env::var("LIBGC_MARKER_INVITES").is_ok_and(|value| value.trim() == "1"),
            Ordering::Relaxed,
        );
    });
    invites()
}

/// Marks the cell a visitor visits, which must be the start of a cell.
///
/// # Safety
///
/// `marker` must be the marker the visitor was created for, on its thread, and `cell` a cell.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_cell(marker: *mut Marker, cell: *const c_void) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_cell(marker.cast(), cell) }
    } else {
        unsafe { marker::rust_gc_marker_visit_cell(marker, cell) }
    }
}

/// Marks the cells of the NaN-boxed values a visitor visits.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), with `count` values at `values`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_values(marker: *mut Marker, values: *const u64, count: usize) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_values(marker.cast(), values, count) }
    } else {
        unsafe { marker::rust_gc_marker_visit_values(marker, values, count) }
    }
}

/// Marks the cells of the NaN-boxed values a visitor visits in memory that the cell being visited owns outside the heap
/// region, as slots the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_values(), and the values must be in memory that the cell being visited owns, which
/// nothing frees, moves or writes until the collection is over: no finalizer, destructor or sweep callback touches it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_owned_values(marker: *mut Marker, values: *const u64, count: usize) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_owned_values(marker.cast(), values, count) }
    } else {
        unsafe { marker::rust_gc_marker_visit_owned_values(marker, values, count) }
    }
}

/// Marks the cell that the compressed pointer at `slot` points to, if it is not null, as a slot the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `slot` must hold a compressed cell pointer or 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_member(marker: *mut Marker, slot: *const u32) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_member(marker.cast(), slot) }
    } else {
        unsafe { marker::rust_gc_marker_visit_member(marker, slot) }
    }
}

/// Marks the cell that the compressed pointer at `slot` points to, if it is not null, as a slot in memory that the cell
/// being visited owns outside the heap region, which the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_member(), and the slot must be in memory that the cell being visited owns, which nothing
/// frees, moves or writes until the collection is over: no finalizer, destructor or sweep callback touches it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_owned_member(marker: *mut Marker, slot: *const u32) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_owned_member(marker.cast(), slot) }
    } else {
        unsafe { marker::rust_gc_marker_visit_owned_member(marker, slot) }
    }
}

/// Marks the cell that the pointer at `slot` points to, if it is not null, as a slot in memory that the cell being
/// visited owns outside the heap region, which the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_owned_member(), and `slot` must hold a pointer to the start of a cell, or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_owned_cell_pointer(marker: *mut Marker, slot: *const usize) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_owned_cell_pointer(marker.cast(), slot) }
    } else {
        unsafe { marker::rust_gc_marker_visit_owned_cell_pointer(marker, slot) }
    }
}

/// Marks `cell`, which the pointer at `slot` points into, as a slot the collector can update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `slot` must hold a pointer into `cell`, past its start.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_interior_pointer(
    marker: *mut Marker,
    slot: *const usize,
    cell: *const c_void,
) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_interior_pointer(marker.cast(), slot, cell) }
    } else {
        unsafe { marker::rust_gc_marker_visit_interior_pointer(marker, slot, cell) }
    }
}

/// Notes that the pointer at `slot` points into the cell that holds the slot, which keeps it right if that cell moves.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `slot` must be in a cell being visited, and point into it, up to one past
/// its end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_self_pointer(marker: *mut Marker, slot: *const usize) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_self_pointer(marker.cast(), slot) }
    } else {
        unsafe { marker::rust_gc_marker_visit_self_pointer(marker, slot) }
    }
}

/// Keeps `cell` from moving, without marking it, for a weak reference the collector cannot update.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell().
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_pin_cell(marker: *mut Marker, cell: *const c_void) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_pin_cell(marker.cast(), cell) }
    } else {
        unsafe { marker::rust_gc_marker_pin_cell(marker, cell) }
    }
}

/// Marks a cell that is reachable only while `key` is, such as a WeakMap entry's value, once the key is marked. Both
/// stay where they are, as their holder visits them by value.
///
/// # Safety
///
/// As for rust_gc_marker_visit_cell(), and `key` and `value` must be cells.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_ephemeron(marker: *mut Marker, key: *const c_void, value: *const c_void) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_ephemeron(marker.cast(), key, value) }
    } else {
        unsafe { marker::rust_gc_marker_visit_ephemeron(marker, key, value) }
    }
}

/// Like rust_gc_marker_visit_ephemeron(), for a holder that keeps neither cell from moving: once marking is done, and
/// before cells move, it hands the slots of the key and the value of each entry that survived to the collection.
///
/// # Safety
///
/// As for rust_gc_marker_visit_ephemeron().
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_visit_ephemeron_without_pinning(
    marker: *mut Marker,
    key: *const c_void,
    value: *const c_void,
) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if invites() {
        unsafe { marker_invited::rust_gc_marker_visit_ephemeron_without_pinning(marker.cast(), key, value) }
    } else {
        unsafe { marker::rust_gc_marker_visit_ephemeron_without_pinning(marker, key, value) }
    }
}

/// Has the threads that help mark give back the memory they no longer use, see Pool::release_unused_memory().
#[unsafe(no_mangle)]
pub extern "C" fn rust_gc_marker_release_unused_helper_memory() {
    if invites() {
        marker_invited::rust_gc_marker_release_unused_helper_memory()
    } else {
        marker::rust_gc_marker_release_unused_helper_memory()
    }
}

/// Marks every cell of the heaps that the roots reach, and adds up the bytes they take.
///
/// # Safety
///
/// The request must be valid as its fields describe. Nothing else may use the heaps until this returns.
/// The first collection decides which marker it is, for as long as the process lives.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gc_marker_mark(request: *mut MarkRequest) {
    // SAFETY: The caller promises it, and a marker is only ever made by the collection that chose its kind.
    if choose() {
        unsafe { marker_invited::rust_gc_marker_mark(request) }
    } else {
        unsafe { marker::rust_gc_marker_mark(request) }
    }
}
