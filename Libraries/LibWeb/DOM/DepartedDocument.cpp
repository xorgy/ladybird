/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/NeverDestroyed.h>
#include <AK/Time.h>
#include <LibCore/Environment.h>
#include <LibCore/Platform/MemoryPressure.h>
#include <LibCore/Timer.h>
#include <LibGC/Weak.h>
#include <LibWeb/DOM/DepartedDocument.h>
#include <LibWeb/DOM/Document.h>

namespace Web::DOM {

// NB: The heap collects an abandoned page a second after it was left, and then takes apart in one go what is left of it.
static constexpr auto departed_document_longest_wait = AK::Duration::from_milliseconds(500);
static constexpr auto memory_look_interval = AK::Duration::from_milliseconds(50);
// How long the event loop waits for a piece, and how long it has to itself before the next one.
static constexpr auto piece_budget = AK::Duration::from_microseconds(1500);
static constexpr auto pause_between_pieces = AK::Duration::from_milliseconds(1);
static constexpr size_t rows_at_once = 64;

namespace {

struct Departed {
    GC::Weak<Document> document;
    RefPtr<Core::Timer> timer;
    MonotonicTime left_at { MonotonicTime::now_coarse() };
    StringView why;
    u32 rows { 0 };
    u32 rows_freed_before_paint { 0 };
    u32 pieces { 0 };
    i64 longest_piece_us { 0 };
    i64 in_pieces_us { 0 };
    bool next_page_painted { false };
};

}

static Departed& departed()
{
    static NeverDestroyed<Departed> departed;
    return *departed;
}

static bool writes_reports()
{
    static bool const is_wanted = Core::Environment::has("LIBWEB_LOAD_REPORT"sv);
    return is_wanted;
}

bool departed_documents_wait()
{
    static bool const wait = Core::Environment::get("LIBWEB_LEAVES_LATE"sv) != "0"sv;
    return wait;
}

static bool memory_is_short()
{
    return Core::Platform::system_memory_pressure() != Core::Platform::MemoryPressure::Normal;
}

static void write_report()
{
    auto const& departed = DOM::departed();
    if (writes_reports())
        warnln("LBLOAD LEFT ROWS={} BEFORE_PAINT={} WHY={} PIECES={} LONGEST_US={} SUM_US={} GONE_AFTER_MS={}", departed.rows, departed.rows_freed_before_paint, departed.why, departed.pieces, departed.longest_piece_us, departed.in_pieces_us, (MonotonicTime::now() - departed.left_at).to_milliseconds());
}

// Takes apart one piece, as long as `budget` allows, or all that is left without one. Answers whether anything is left.
static bool take_apart_piece(Document& document, Optional<AK::Duration> budget)
{
    auto& departed = DOM::departed();
    auto const began = MonotonicTime::now();
    auto const rows_before = document.departed_layout_rows();
    bool is_left = true;
    while (is_left && (!budget.has_value() || MonotonicTime::now() - began < *budget))
        is_left = document.take_apart_departed_layout(budget.has_value() ? rows_at_once : NumericLimits<size_t>::max());
    auto const took_us = (MonotonicTime::now() - began).to_microseconds();
    ++departed.pieces;
    departed.in_pieces_us += took_us;
    departed.longest_piece_us = max(departed.longest_piece_us, took_us);
    if (!departed.next_page_painted)
        departed.rows_freed_before_paint += rows_before - document.departed_layout_rows();
    return is_left;
}

static void forget()
{
    auto& departed = DOM::departed();
    if (departed.timer)
        departed.timer->stop();
    departed.document = nullptr;
}

static void take_apart_the_rest(StringView why)
{
    auto& departed = DOM::departed();
    auto document = departed.document.ptr();
    if (!document)
        return;
    if (departed.why.is_empty())
        departed.why = why;
    // NB: Taking the document apart reads its layout, which must not come back here.
    forget();
    take_apart_piece(*document, {});
    write_report();
}

static void on_timer()
{
    auto& departed = DOM::departed();
    auto document = departed.document.ptr();
    if (!document) {
        // The heap collected it, and its finalizer took apart what was left.
        departed.why = "collected"sv;
        write_report();
        forget();
        return;
    }
    if (memory_is_short()) {
        take_apart_the_rest("memory"sv);
        return;
    }
    if (departed.why.is_empty()) {
        if (MonotonicTime::now() - departed.left_at < departed_document_longest_wait) {
            departed.timer->restart(memory_look_interval);
            return;
        }
        departed.why = "nothing-painted"sv;
    }
    if (take_apart_piece(*document, piece_budget)) {
        departed.timer->restart(pause_between_pieces);
        return;
    }
    forget();
    write_report();
}

void document_departed(Document& document)
{
    take_apart_the_rest("next-departure"sv);
    auto& departed = DOM::departed();
    auto timer = move(departed.timer);
    departed = {};
    departed.timer = timer ? timer.release_nonnull() : Core::Timer::create_single_shot(memory_look_interval, [] { on_timer(); });
    departed.left_at = MonotonicTime::now();
    departed.document = document;
    departed.rows = document.departed_layout_rows();
    if (memory_is_short()) {
        take_apart_the_rest("memory"sv);
        return;
    }
    departed.timer->restart(memory_look_interval);
}

void document_painted_content(Document const& painted)
{
    auto& departed = DOM::departed();
    if (departed.next_page_painted || !departed.document || departed.document.ptr().ptr() == &painted)
        return;
    if (&departed.document->page() != &painted.page())
        return;
    departed.next_page_painted = true;
    if (!departed.why.is_empty())
        return;
    departed.why = "painted"sv;
    // NB: The rendering update that painted goes on to present its frame before the timer fires.
    departed.timer->restart(AK::Duration::zero());
}

void take_apart_departed_document_before_read(Document const& document)
{
    if (departed().document.ptr().ptr() == &document)
        take_apart_the_rest("read"sv);
}

void document_was_taken_apart_at_once(u32 rows, i64 microseconds)
{
    if (writes_reports())
        warnln("LBLOAD LEFT ROWS={} BEFORE_PAINT={} WHY=at-once PIECES=1 LONGEST_US={} SUM_US={} GONE_AFTER_MS=0", rows, rows, microseconds, microseconds);
}

}
