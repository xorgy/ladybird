/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Format.h>
#include <LibCore/Environment.h>
#include <LibCore/LoopStep.h>
#include <LibCore/System.h>
#include <LibCore/Timer.h>
#include <LibGC/Weak.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/HTML/LoadReport.h>
#include <LibWeb/HighResolutionTime/TimeOrigin.h>

namespace Web::HTML {

static constexpr auto settled_after = AK::Duration::from_seconds(5);

// The process reports one document at a time, the last one that began.
struct Reported {
    GC::Weak<DOM::Document> document;
    // Which load of the process it is, from 1.
    u64 number { 0 };
    i64 began_at_ns { 0 };
    double document_made_after_ms { 0 };
    Requests::TransferTimes transfer_times;
    bool painted { false };
    RefPtr<Core::Timer> timer;
};

static Reported& reported()
{
    static NeverDestroyed<Reported> reported;
    return *reported;
}

static void write(StringView at)
{
    auto const& reported = HTML::reported();
    auto document = reported.document.ptr();
    if (!document)
        return;
    auto ledger = Core::LoopStep::read_ledger();
    // NB: Another document began, in a page that this process shows as well.
    if (ledger.began_at_ns != reported.began_at_ns)
        return;
    // NB: What a person visits is not for the log. A test that opens pages of its own choice asks for their names.
    static bool const names_hosts = Core::Environment::has("LIBWEB_LOAD_REPORT_HOSTS"sv);
    auto host = names_hosts ? document->url().serialized_host() : "-"sv;
    auto after_navigation = [&](i64 time_ns) {
        return static_cast<i64>(reported.document_made_after_ms) + (time_ns - reported.began_at_ns) / 1'000'000;
    };
    auto const& times = reported.transfer_times;
    auto network_time = [&](i64 time_ns) {
        return time_ns ? String::number(after_navigation(time_ns)) : "-"_string;
    };
    warnln("LBLOAD AT={} PID={} N={} HOST={} MS={} DOC={} CPU={} BUSY={} STOPS={} STOPS_MS={} WORST={} WORST_AT={} WORST_IN={} NET={}/{}/{}/{} BY={}", at, Core::System::getpid(), reported.number,
        host.substring_view(0, min<size_t>(host.length(), 40)),
        after_navigation(MonotonicTime::now().nanoseconds()), static_cast<i64>(reported.document_made_after_ms),
        ledger.cpu_time_ns / 1'000'000, ledger.in_steps_ns / 1'000'000, ledger.stops, ledger.in_stops_ns / 1'000'000,
        ledger.longest_stop_ns / 1'000'000, ledger.stops ? after_navigation(ledger.longest_stop_began_at_ns) : 0,
        ledger.stops ? ledger.longest_stop.view() : "-"sv,
        network_time(times.started_at_nanoseconds), network_time(times.sent_at_nanoseconds), network_time(times.first_byte_at_nanoseconds), network_time(times.received_at_nanoseconds),
        ledger.by_place);
}

void load_report_begin(DOM::Document& document, Requests::TransferTimes const& transfer_times)
{
    // A look into a build for development.
    static bool const is_wanted = Core::Environment::has("LIBWEB_LOAD_REPORT"sv);
    if (!is_wanted)
        return;
    auto& reported = HTML::reported();
    if (reported.timer)
        reported.timer->stop();
    Core::LoopStep::start_ledger();
    reported = {
        .document = document,
        .number = reported.number + 1,
        .began_at_ns = Core::LoopStep::read_ledger().began_at_ns,
        .document_made_after_ms = HighResolutionTime::unsafe_shared_current_time() - document.load_timing_info().navigation_start_time,
        .transfer_times = transfer_times,
        .painted = false,
        .timer = {},
    };
}

void load_report_painted(DOM::Document& document)
{
    auto& reported = HTML::reported();
    if (reported.painted || reported.document.ptr().ptr() != &document || !document.has_reported_first_contentful_paint())
        return;
    reported.painted = true;
    write("paint"sv);
}

void load_report_loaded(DOM::Document& document)
{
    auto& reported = HTML::reported();
    if (reported.document.ptr().ptr() != &document)
        return;
    write("load"sv);
    reported.timer = Core::Timer::create_single_shot(settled_after, [] { write("settled"sv); });
    reported.timer->start();
}

}
