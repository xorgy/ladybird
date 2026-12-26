/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibWeb/Forward.h>

namespace Web::DOM {

// The layout tree, the layout memos and the presented rows of the page that was navigated away from are dead data. Taking
// them apart before the next page shows anything only delays it, so they wait until it has painted, and go in pieces the
// event loop runs input and rendering updates between. What of the document still acts (scripts, timers, media, sockets,
// the frame in flight, the clock lanes) has ended before a document departs.
//
// The wait has an end: at most one document waits, and it goes at once as the next one departs, as memory is short and as
// anything reads its layout, and in pieces from departed_document_longest_wait on where nothing paints. If the document
// is collected first, its finalizer takes apart what is left.
//
// Each departure is one line in the log, beside those of LoadReport.h: LBLOAD LEFT, with the rows of the tree (ROWS),
// how many of them were freed before the next page painted (BEFORE_PAINT), what began it (WHY), the pieces, the longest
// of them, and how long after the departure the last row was gone.

// Whether departed documents wait. LIBWEB_LEAVES_LATE=0 has them taken apart as they are destroyed.
bool departed_documents_wait();

// Takes over the destroyed `document`. The caller has ended what of it still acts.
void document_departed(Document&);
// The page that `document` belongs to has painted content.
void document_painted_content(Document const&);
// Takes apart what is left of `document`, if it waits, before its layout is read.
void take_apart_departed_document_before_read(Document const&);
// Notes a document that did not wait, whose `rows` rows took `microseconds` to take apart.
void document_was_taken_apart_at_once(u32 rows, i64 microseconds);

}
