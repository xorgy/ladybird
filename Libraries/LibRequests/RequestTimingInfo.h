/*
 * Copyright (c) 2025, Luke Wilde <luke@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibIPC/Forward.h>
#include <LibRequests/ALPNHttpVersion.h>

namespace Requests {

struct RequestTimingInfo {
    i64 domain_lookup_start_microseconds { 0 };
    i64 domain_lookup_end_microseconds { 0 };
    i64 connect_start_microseconds { 0 };
    i64 connect_end_microseconds { 0 };
    i64 secure_connect_start_microseconds { 0 };
    i64 request_start_microseconds { 0 };
    i64 request_end_microseconds { 0 };
    i64 response_start_microseconds { 0 };
    i64 response_end_microseconds { 0 };
    i64 encoded_body_size { 0 };
    ALPNHttpVersion http_version_alpn_identifier { ALPNHttpVersion::None };
};

// When a transfer did what, in nanoseconds of the clock that all processes share (MonotonicTime). 0 is not known.
struct TransferTimes {
    i64 started_at_nanoseconds { 0 };
    // RequestServer has handed the whole request to its socket.
    i64 sent_at_nanoseconds { 0 };
    // RequestServer has the first byte of the response.
    i64 first_byte_at_nanoseconds { 0 };
    // RequestServer's client has the response's headers. The client writes this one.
    i64 received_at_nanoseconds { 0 };
};

}

namespace IPC {

template<>
ErrorOr<void> encode(Encoder&, Requests::RequestTimingInfo const&);

template<>
ErrorOr<Requests::RequestTimingInfo> decode(Decoder&);

template<>
ErrorOr<void> encode(Encoder&, Requests::TransferTimes const&);

template<>
ErrorOr<Requests::TransferTimes> decode(Decoder&);

}
