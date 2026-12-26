/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteString.h>
#include <AK/Function.h>
#include <AK/Noncopyable.h>
#include <AK/Optional.h>
#include <AK/StringView.h>
#include <AK/Time.h>
#include <LibCore/Export.h>

namespace Core {

// What the event loop of one thread of the process, the watched one, is running now, for other threads to read. A thread
// that receives something for the watched one so finds out that it has not turned its loop for long, and what it is in.
// A step costs a thread that is not watched one load, and the watched one two looks at the clock.
class CORE_API LoopStep {
    AK_MAKE_NONCOPYABLE(LoopStep);
    AK_MAKE_NONMOVABLE(LoopStep);

public:
    enum class Kind : u8 {
        // An event that the loop dispatches. Where another event dispatched it, by spinning the loop, that one waits for
        // the loop to go on turning afterwards.
        Event,
        // A named part of an event.
        Part,
    };

    // The name must be a string literal.
    explicit LoopStep(StringView name, Kind kind = Kind::Event, i32 detail = 0)
        : m_kind(kind)
    {
        if (is_watched_thread())
            begin(name, detail);
    }

    ~LoopStep()
    {
        if (m_began)
            end();
    }

    static void watch_current_thread();

    struct Running {
        StringView name;
        i32 detail { 0 };
        AK::Duration took;
    };
    static Optional<Running> running();
    // The innermost site of the watched thread.
    static Optional<Running> running_site();
    // The three sites the step running now spent the most time at, as `name:milliseconds` each, or `-` for none.
    static ByteString sites_of_most_time();

    // Writes a line if the step running now took long, and once more each time it took twice as long. The line names the
    // site the thread is at (IN) and the sites the step spent the most time at (MOST). A step so reported writes a last
    // line as it ends, or as another step begins in it, which also tells how much of the time the thread ran rather
    // than slept (CPU_MS of OF_MS). Any thread may call this.
    static void report_if_long();
    // Has a thread of the caller look after steps that run long. `wake` is called by the watched thread as a step begins
    // while that thread is parked, and `ended` as a step ends that it marked as long. Both must be quick.
    struct Watcher {
        void (*wake)();
        void (*ended)(StringView name, i32 detail, AK::Duration took);
    };
    static void set_watcher(Watcher);
    // For the watcher's thread: parks it, unless a step is running, and tells whether it is parked now.
    static bool park_watcher();
    struct RunningStep {
        u64 number { 0 };
        AK::Duration took;
    };
    static Optional<RunningStep> running_step();
    static void mark_as_long(u64 step_number);

    // What the watched thread did since start_ledger(): a page's load, told by cause. Only the watched thread may call
    // these. A stop is a stretch in which the loop did not turn, and so answered nothing.
    static constexpr auto shortest_stop = AK::Duration::from_milliseconds(50);
    struct Ledger {
        i64 began_at_ns { 0 };
        // The thread's time on a processor, and what the steps took, waits inside them included.
        i64 cpu_time_ns { 0 };
        i64 in_steps_ns { 0 };
        u64 stops { 0 };
        i64 in_stops_ns { 0 };
        i64 longest_stop_ns { 0 };
        i64 longest_stop_began_at_ns { 0 };
        ByteString longest_stop {};
        // `name:milliseconds` for each site, and for each step outside of its sites, the most time first.
        ByteString by_place {};
    };
    static void start_ledger();
    static Ledger read_ledger();

    static u64 report_count();
    static void set_report_delay_for_testing(AK::Duration);

    // Has the watched thread write a line for each turn of its loop that took longer than a frame, named by the step that
    // took the most of it: how long that step took itself, without the ones in it, the whole turn, and the sites of the
    // step. For each name, only the lines at powers of two of their count are written, so a name that comes up late still
    // does. The role tells the process apart.
    static void report_long_turns(StringView role);
    static constexpr auto longest_quiet_turn = AK::Duration::from_microseconds(16'667);
    static void set_long_turn_writer_for_testing(Function<void(StringView)>);

private:
    friend class LoopSite;
    static bool is_watched_thread();
    void begin(StringView name, i32 detail);
    void end();
    static void report_end(i64 now);
    static void count_run_in_ledger(i64 now);

    // One turn of the loop, from an event it dispatches to that event's end. Another event dispatched inside, by spinning
    // the loop, is a turn of its own, after which that of the outer event starts over.
    struct Turn {
        i64 began_at_ns { 0 };
        char const* longest_step { nullptr };
        i32 longest_step_detail { 0 };
        i64 longest_step_ns { 0 };
        ByteString sites {};
    };
    static Turn& current_turn();
    static LoopStep* s_innermost;
    void begin_in_turn(StringView name, i32 detail, i64 now);
    void end_in_turn(i64 now);
    static void report_turn(i64 now);

    Kind m_kind;
    bool m_began { false };
    char const* m_outer_name { nullptr };
    i32 m_outer_detail { 0 };
    size_t m_outer_site_depth { 0 };

    // These are only for a loop whose turns are reported.
    LoopStep* m_outer_step { nullptr };
    char const* m_name { nullptr };
    i32 m_detail { 0 };
    i64 m_began_at_ns { 0 };
    i64 m_inner_steps_ns { 0 };
    bool m_is_in_turn { false };
    bool m_starts_turn { false };
};

// A place inside a step where the watched thread may spend long, whether it computes or waits there: the step's report
// names it. Unlike a step, a site does not restart the time the step around it is measured from. Sites nest, and the time
// at an inner one does not count for the outer one. For work of microseconds and up: it takes two looks at the clock.
class CORE_API LoopSite {
    AK_MAKE_NONCOPYABLE(LoopSite);
    AK_MAKE_NONMOVABLE(LoopSite);

public:
    // The name must be a string literal without spaces.
    explicit LoopSite(StringView name, i32 detail = 0)
        : m_entered(enter(name, detail))
    {
    }

    ~LoopSite()
    {
        if (m_entered)
            leave();
    }

    // For callers that have no C++ scope. A true answer asks for a leave().
    static bool enter(StringView name, i32 detail = 0);
    static void leave();

private:
    bool m_entered { false };
};

}
