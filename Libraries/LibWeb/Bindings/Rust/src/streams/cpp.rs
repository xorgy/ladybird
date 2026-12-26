/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The cells of LibWeb's C++ code that streams hold: the algorithms that C++ sets a stream up with, and the read
//! requests that C++ reads a stream with, which are defined in Streams/ReadableStream.cpp.

use core::ffi::c_void;
use core::ptr::NonNull;

use libjs_rust::api::{Gc, Trace, TypedArrayBase, TypedArrayKind, Value};

use crate::bindings::conversions::BufferSource;
use crate::bindings::cpp_cell::{CppCell, LentCppCell, cpp_class};
use crate::bindings::promise::promise_from_abi;
use crate::bindings::world::StoredPromise;
use crate::fetch::infrastructure::http::responses::ImmutableBytes;
use crate::webidl::dom_exception::AnyDOMException;

unsafe extern "C" {
    /// Calls a GC::Function<GC::Ref<WebIDL::Promise>()>.
    fn web_streams_call_promise_algorithm(function: *mut c_void) -> *mut c_void;

    /// A new ByteBuffer with a copy of the bytes, which the chunk steps of a Streams::ReadRequest take over.
    fn web_streams_copy_bytes(bytes: ak::Span<'_, u8>) -> *mut c_void;

    /// Performs the chunk steps of a Streams::ReadRequest, given a ByteBuffer that it takes over, or null for a chunk
    /// that is not a Uint8Array object.
    fn web_streams_read_request_chunk_steps(read_request: *mut c_void, bytes: *mut c_void);

    /// Performs the close steps of a Streams::ReadRequest.
    fn web_streams_read_request_close_steps(read_request: *mut c_void);

    /// Performs the error steps of a Streams::ReadRequest.
    fn web_streams_read_request_error_steps(read_request: *mut c_void, error: StreamError);

    /// Calls a GC::Function<void(Core::ImmutableBytes)> with the bytes of a new Core::ImmutableBytes, which it takes over.
    fn web_streams_call_bytes_steps(function: *mut c_void, bytes: *mut c_void);

    /// A new Core::ImmutableBytes with a copy of the bytes.
    fn web_streams_shared_bytes_create(bytes: ak::Span<'_, u8>) -> *mut c_void;

    /// A new Core::ImmutableBytes that shares the storage of another.
    fn web_streams_shared_bytes_clone(bytes: *const c_void) -> *mut c_void;

    fn web_streams_shared_bytes_delete(bytes: *mut c_void);

    /// The length of the bytes of a Core::ImmutableBytes, and where they are.
    fn web_streams_shared_bytes_view(bytes: *const c_void, data: *mut *const u8) -> usize;

    /// Core::ImmutableBytes::append_if_adjacent().
    fn web_streams_shared_bytes_append_if_adjacent(bytes: *mut c_void, other: *const c_void) -> bool;

    /// Core::ImmutableBytes::holder_count().
    fn web_streams_shared_bytes_holder_count(bytes: *const c_void) -> usize;

    /// Calls a GC::Function<void(Streams::StreamError)>.
    fn web_streams_call_failure_steps(function: *mut c_void, error: StreamError);

    /// Calls a GC::Function<void()>.
    fn web_streams_call_steps(function: *mut c_void);
}

/// Bytes that nothing writes to any more, which C++ and Rust share: a Core::ImmutableBytes.
pub(crate) struct SharedBytes {
    bytes: NonNull<c_void>,
    data: *const u8,
    length: usize,
}

impl SharedBytes {
    /// # Safety
    /// This is a new Core::ImmutableBytes, which nothing else deletes.
    unsafe fn adopt(bytes: *mut c_void) -> Self {
        let bytes = NonNull::new(bytes).expect("C++ gives new bytes");
        let mut data = core::ptr::null();
        // SAFETY: These are live Core::ImmutableBytes, by the contract above.
        let length = unsafe { web_streams_shared_bytes_view(bytes.as_ptr(), &raw mut data) };
        Self { bytes, data, length }
    }

    /// The bytes that C++ lends for a call.
    pub(crate) fn share(bytes: &ImmutableBytes) -> Self {
        // SAFETY: The bytes are live, and the clone is new.
        unsafe { Self::adopt(web_streams_shared_bytes_clone(core::ptr::from_ref(bytes).cast())) }
    }

    pub(crate) fn copy_of(bytes: &[u8]) -> Self {
        // SAFETY: C++ copies the bytes into a new Core::ImmutableBytes.
        unsafe { Self::adopt(web_streams_shared_bytes_create(ak::Span::new(bytes))) }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        if self.length == 0 {
            return &[];
        }
        // SAFETY: The storage of a Core::ImmutableBytes stays where it is, unchanged, for as long as one holds it.
        unsafe { core::slice::from_raw_parts(self.data, self.length) }
    }

    /// This holder's share of the storage, which others may hold too, like the HTTP memory cache.
    pub(crate) fn external_memory_size(&self) -> usize {
        // SAFETY: This is a live Core::ImmutableBytes.
        self.length / unsafe { web_streams_shared_bytes_holder_count(self.bytes.as_ptr()) }.max(1)
    }

    /// Grows this by `other`, if that comes right after it in the same storage.
    pub(crate) fn append_if_adjacent(&mut self, other: &Self) -> bool {
        // SAFETY: Both are live Core::ImmutableBytes, and nothing else refers to this one.
        if !unsafe { web_streams_shared_bytes_append_if_adjacent(self.bytes.as_ptr(), other.bytes.as_ptr()) } {
            return false;
        }
        self.length += other.length;
        true
    }

    fn into_raw(self) -> *mut c_void {
        core::mem::ManuallyDrop::new(self).bytes.as_ptr()
    }
}

impl Clone for SharedBytes {
    fn clone(&self) -> Self {
        // SAFETY: This is a live Core::ImmutableBytes, and the clone is new.
        unsafe { Self::adopt(web_streams_shared_bytes_clone(self.bytes.as_ptr())) }
    }
}

impl Drop for SharedBytes {
    fn drop(&mut self) {
        // SAFETY: This is a live Core::ImmutableBytes that nothing else deletes, and its storage is counted atomically.
        unsafe { web_streams_shared_bytes_delete(self.bytes.as_ptr()) };
    }
}

/// A promise-returning algorithm with no arguments that C++ set a stream up with, a pullAlgorithm or a flushAlgorithm.
#[derive(Clone, Trace)]
pub(crate) struct CppPromiseAlgorithm(CppCell);

impl CppPromiseAlgorithm {
    pub(crate) fn from_lent(cell: &LentCppCell<cpp_class::PromiseAlgorithm>) -> Self {
        Self(CppCell::from_lent(cell))
    }

    pub(crate) fn call(&self) -> StoredPromise {
        // SAFETY: The cell is a live GC::Function<GC::Ref<WebIDL::Promise>()>, which returns a live promise.
        StoredPromise::from(unsafe { promise_from_abi(web_streams_call_promise_algorithm(self.0.as_ptr())) })
    }
}

/// A read request of LibWeb's C++ code, https://streams.spec.whatwg.org/#read-request
#[derive(Clone, Trace)]
pub(crate) struct CppReadRequest(CppCell);

impl CppReadRequest {
    pub(crate) fn from_lent(cell: &LentCppCell<cpp_class::ReadRequest>) -> Self {
        Self(CppCell::from_lent(cell))
    }

    pub(crate) fn chunk_steps(&self, chunk: Value) {
        let bytes = match uint8_array(chunk) {
            // SAFETY: Copying the bytes neither runs script nor allocates a cell.
            Some(array) => unsafe {
                BufferSource::TypedArray(array).with_bytes(|bytes| web_streams_copy_bytes(ak::Span::new(bytes)))
            },
            None => core::ptr::null_mut(),
        };
        // SAFETY: The cell is a live Streams::ReadRequest, and the bytes are a new ByteBuffer or null.
        unsafe { web_streams_read_request_chunk_steps(self.0.as_ptr(), bytes) };
    }

    /// The chunk steps, given what would be the bytes of a new Uint8Array.
    pub(crate) fn shared_bytes_steps(&self, bytes: &SharedBytes) {
        // SAFETY: The cell is a live Streams::ReadRequest, which takes over the new ByteBuffer.
        unsafe {
            web_streams_read_request_chunk_steps(
                self.0.as_ptr(),
                web_streams_copy_bytes(ak::Span::new(bytes.as_slice())),
            );
        }
    }

    pub(crate) fn close_steps(&self) {
        // SAFETY: The cell is a live Streams::ReadRequest.
        unsafe { web_streams_read_request_close_steps(self.0.as_ptr()) };
    }

    pub(crate) fn error_steps(&self, error: Value) {
        // SAFETY: The cell is a live Streams::ReadRequest.
        unsafe { web_streams_read_request_error_steps(self.0.as_ptr(), StreamError::of(error)) };
    }
}

/// Steps of LibWeb's C++ code that take a byte sequence.
#[derive(Clone, Trace)]
pub(crate) struct CppBytesSteps(CppCell);

impl CppBytesSteps {
    pub(crate) fn from_lent(cell: &LentCppCell<cpp_class::BytesSteps>) -> Self {
        Self(CppCell::from_lent(cell))
    }

    pub(crate) fn call(&self, bytes: SharedBytes) {
        // SAFETY: The cell is a live GC::Function<void(Core::ImmutableBytes)>, which takes over the bytes.
        unsafe { web_streams_call_bytes_steps(self.0.as_ptr(), bytes.into_raw()) };
    }
}

/// The failureSteps of reading all bytes that LibWeb's C++ code gives, which take what C++ learns of the error.
#[derive(Clone, Trace)]
pub(crate) struct CppFailureSteps(CppCell);

impl CppFailureSteps {
    pub(crate) fn from_lent(cell: &LentCppCell<cpp_class::FailureSteps>) -> Self {
        Self(CppCell::from_lent(cell))
    }

    pub(crate) fn call(&self, error: Value) {
        // SAFETY: The cell is a live GC::Function<void(Streams::StreamError)>.
        unsafe { web_streams_call_failure_steps(self.0.as_ptr(), StreamError::of(error)) };
    }
}

/// What LibWeb's C++ code learns of the error that a stream errored with, a Streams::StreamError.
#[repr(u8)]
#[derive(Clone, Copy)]
enum StreamError {
    AbortError = 0,
    Other = 1,
}

impl StreamError {
    fn of(error: Value) -> Self {
        let is_abort_error =
            AnyDOMException::of_value(error).is_some_and(|exception| *exception.name_string() == "AbortError");
        if is_abort_error { Self::AbortError } else { Self::Other }
    }
}

/// The chunk, if it is a Uint8Array object.
fn uint8_array(chunk: Value) -> Option<Gc<TypedArrayBase>> {
    if !chunk.is_object() {
        return None;
    }
    chunk
        .as_object()
        .downcast::<TypedArrayBase>()
        .filter(|typed_array| typed_array.kind() == TypedArrayKind::Uint8Array)
}

/// Steps of LibWeb's C++ code that take nothing.
#[derive(Clone, Trace)]
pub(crate) struct CppSteps(CppCell);

impl CppSteps {
    pub(crate) fn from_lent(cell: &LentCppCell<cpp_class::Steps>) -> Self {
        Self(CppCell::from_lent(cell))
    }

    /// # Safety
    ///
    /// `cell` must be a live GC::Function<void()>.
    pub(crate) unsafe fn from_raw(cell: NonNull<c_void>) -> Self {
        // SAFETY: Guaranteed by the caller.
        Self(unsafe { CppCell::from_raw(cell.as_ptr()) })
    }

    pub(crate) fn call(&self) {
        // SAFETY: The cell is a live GC::Function<void()>.
        unsafe { web_streams_call_steps(self.0.as_ptr()) };
    }
}
