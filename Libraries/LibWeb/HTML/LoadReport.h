/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibRequests/RequestTimingInfo.h>
#include <LibWeb/Forward.h>

namespace Web::HTML {

// Where the time of a page's load went, as lines in the log: `LBLOAD AT=paint|load|settled`, written as the page of a tab
// first shows content, as its load event has ended, and five seconds after that. N counts the loads of the process. The
// lines do not say what was visited: HOST is `-`, except where a test asked for names ("load-hosts", RendererTrial). Times
// are milliseconds from the start of the navigation (MS), of which the main thread had no document for the first DOC. From
// then on: CPU is the main thread's time on a processor, BUSY the time its loop did not turn, waits included, and STOPS
// counts the stretches of 50 ms and more in which it did not (STOPS_MS in all, WORST the longest, which began at WORST_AT).
// NET tells where DOC went, as four times from the start of the navigation: RequestServer began the transfer, had sent the
// request, had the answer's first byte, and its client had the headers. `-` is a time that is not known, as all are for a
// document from the cache. Between the second and the third lie the wire and the server.
// BY names the places, the most time first. Compare CPU with BUSY: what is missing slept.
void load_report_begin(DOM::Document&, Requests::TransferTimes const&);
void load_report_painted(DOM::Document&);
void load_report_loaded(DOM::Document&);

}
