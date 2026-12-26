/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/Atomic.h>
#include <AK/BuiltinWrappers.h>
#include <AK/Format.h>
#include <AK/InsertionSort.h>
#include <AK/NeverDestroyed.h>
#include <AK/StringBuilder.h>
#include <LibCore/LoopStep.h>
#include <LibCore/System.h>
#include <string.h>
#include <time.h>

namespace Core {

static thread_local bool s_is_watched_thread = false;

// NB: Written by the watched thread, but for the time of the next report. A reader can pair the name of one step with the
//     start of the next, which is short then and so not reported.
static Atomic<char const*> s_name { nullptr };
static Atomic<i32> s_detail { 0 };
static Atomic<i64> s_began_at_ns { 0 };
static Atomic<i64> s_next_report_at_ns { 0 };
static Atomic<i64> s_report_delay_ns { 900'000'000 };
static Atomic<u64> s_reports { 0 };

// The step's number, which its reported number is set to once a line was written about it.
static Atomic<u64> s_step { 0 };
static Atomic<u64> s_reported_step { 0 };

static Atomic<bool> s_watcher_is_parked { false };
static LoopStep::Watcher s_watcher {};
static Atomic<u64> s_long_step { 0 };

// The sites the watched thread is at, innermost last. Only it touches the stack. A step that begins at a site puts an
// entry without a name on it.
struct Site {
    char const* name { nullptr };
    i32 detail { 0 };
    i64 entered_at_ns { 0 };
};
static constexpr size_t max_site_depth = 32;
static Array<Site, max_site_depth> s_site_stack;
static size_t s_site_depth = 0;

// The innermost of them for readers, and since when its time has not been counted yet.
static Atomic<char const*> s_site_name { nullptr };
static Atomic<i32> s_site_detail { 0 };
static Atomic<i64> s_site_entered_at_ns { 0 };
static Atomic<i64> s_site_counted_until_ns { 0 };

// The time spent at each site in the step of that number.
struct SiteTime {
    Atomic<char const*> name { nullptr };
    Atomic<i64> nanoseconds { 0 };
    Atomic<u64> step { 0 };
};
static Array<SiteTime, 24> s_site_times;

// How long the thread had run on a processor at some time before the step running now, at most this long before it.
static constexpr i64 cpu_time_sample_interval_ns = 250'000'000;
static i64 s_cpu_time_ns = 0;
static i64 s_cpu_time_read_at_ns = 0;

static bool s_reports_long_turns = false;
static StringView s_role;
static Function<void(StringView)>& long_turn_writer()
{
    static NeverDestroyed<Function<void(StringView)>> writer { [](StringView line) { warnln("{}", line); } };
    return *writer;
}

// How many long turns each step was the longest of. A name that finds no room counts for the last entry.
struct LongTurns {
    char const* name { nullptr };
    u64 count { 0 };
};
static Array<LongTurns, 128> s_long_turns;

LoopStep::Turn& LoopStep::current_turn()
{
    static NeverDestroyed<Turn> turn;
    return *turn;
}
LoopStep* LoopStep::s_innermost = nullptr;

// How many reports are all written. Past these, only those at powers of two are.
static constexpr u64 reports_written = 16;

bool LoopStep::is_watched_thread()
{
    return s_is_watched_thread;
}

void LoopStep::watch_current_thread()
{
    s_is_watched_thread = true;
}

static i64 cpu_time_of_current_thread()
{
#if defined(CLOCK_THREAD_CPUTIME_ID)
    timespec time {};
    if (::clock_gettime(CLOCK_THREAD_CPUTIME_ID, &time) == 0)
        return static_cast<i64>(time.tv_sec) * 1'000'000'000 + time.tv_nsec;
#endif
    return 0;
}

// The ledger of a page's load. Only the watched thread touches it.
struct LedgerPlace {
    char const* name { nullptr };
    i64 nanoseconds { 0 };
    u64 runs { 0 };
};
static Array<LedgerPlace, 48> s_ledger_places;
static LoopStep::Ledger& ledger()
{
    static NeverDestroyed<LoopStep::Ledger> ledger;
    return *ledger;
}

// NB: The last entry takes what finds no other.
static void count_in_ledger(char const* name, i64 spent, u64 runs)
{
    if (ledger().began_at_ns == 0)
        return;
    for (auto& place : s_ledger_places) {
        if (!place.name || &place == &s_ledger_places.last())
            place.name = &place == &s_ledger_places.last() ? "others" : name;
        else if (place.name != name)
            continue;
        place.nanoseconds += spent;
        place.runs += runs;
        return;
    }
}

static void count_time_at_site(i64 now, u64 runs = 0)
{
    auto const* name = s_site_name.load(AK::memory_order_relaxed);
    if (!name) {
        if (auto const* step_name = s_name.load(AK::memory_order_relaxed); step_name && s_began_at_ns.load(AK::memory_order_relaxed) != 0)
            count_in_ledger(step_name, now - s_site_counted_until_ns.load(AK::memory_order_relaxed), 0);
        return;
    }
    count_in_ledger(name, now - s_site_counted_until_ns.load(AK::memory_order_relaxed), runs);
    auto spent = now - s_site_counted_until_ns.load(AK::memory_order_relaxed);
    auto step = s_step.load(AK::memory_order_relaxed);
    // NB: The entries of this step come before all others. What finds no room is not counted.
    for (auto& entry : s_site_times) {
        if (entry.step.load(AK::memory_order_relaxed) != step) {
            entry.name.store(name, AK::memory_order_relaxed);
            entry.nanoseconds.store(spent, AK::memory_order_relaxed);
            entry.step.store(step, AK::memory_order_release);
            return;
        }
        if (entry.name.load(AK::memory_order_relaxed) == name) {
            entry.nanoseconds.store(entry.nanoseconds.load(AK::memory_order_relaxed) + spent, AK::memory_order_relaxed);
            return;
        }
    }
}

static void publish_innermost_site(i64 now)
{
    auto site = s_site_depth > 0 && s_site_depth <= max_site_depth ? s_site_stack[s_site_depth - 1] : Site {};
    s_site_name.store(nullptr, AK::memory_order_release);
    s_site_detail.store(site.detail, AK::memory_order_relaxed);
    s_site_entered_at_ns.store(site.entered_at_ns, AK::memory_order_relaxed);
    s_site_counted_until_ns.store(now, AK::memory_order_relaxed);
    s_site_name.store(site.name, AK::memory_order_release);
}

static void push_site(char const* name, i32 detail, i64 now)
{
    count_time_at_site(now);
    if (s_site_depth < max_site_depth)
        s_site_stack[s_site_depth] = { name, detail, now };
    ++s_site_depth;
    publish_innermost_site(now);
}

static void leave_sites_until(size_t depth, i64 now)
{
    count_time_at_site(now, 1);
    s_site_depth = depth;
    publish_innermost_site(now);
}

bool LoopSite::enter(StringView name, i32 detail)
{
    if (!LoopStep::is_watched_thread())
        return false;
    push_site(name.characters_without_null_termination(), detail, MonotonicTime::now().nanoseconds());
    return true;
}

void LoopSite::leave()
{
    leave_sites_until(s_site_depth - 1, MonotonicTime::now().nanoseconds());
}

static void start_from(i64 now)
{
    if (now - s_cpu_time_read_at_ns >= cpu_time_sample_interval_ns) {
        s_cpu_time_ns = cpu_time_of_current_thread();
        s_cpu_time_read_at_ns = now;
    }
    s_step.store(s_step.load(AK::memory_order_relaxed) + 1, AK::memory_order_relaxed);
    s_next_report_at_ns.store(now + s_report_delay_ns.load(AK::memory_order_relaxed), AK::memory_order_relaxed);
    s_began_at_ns.store(now, AK::memory_order_release);
    // NB: Either the watcher sees this step as it parks, or this sees it parked.
    AK::atomic_thread_fence(AK::memory_order_seq_cst);
    if (s_watcher_is_parked.load(AK::memory_order_relaxed) && s_watcher_is_parked.exchange(false))
        s_watcher.wake();
}

void LoopStep::set_watcher(Watcher watcher)
{
    s_watcher = watcher;
}

bool LoopStep::park_watcher()
{
    s_watcher_is_parked.store(true);
    AK::atomic_thread_fence(AK::memory_order_seq_cst);
    // NB: The watched thread may have taken it back already, and wakes the watcher then.
    if (running_step().has_value() && s_watcher_is_parked.exchange(false))
        return false;
    return true;
}

Optional<LoopStep::RunningStep> LoopStep::running_step()
{
    auto step = s_step.load(AK::memory_order_relaxed);
    auto began_at = s_began_at_ns.load(AK::memory_order_acquire);
    if (began_at == 0)
        return {};
    // NB: A step that began in between has a later start, so this takes it for a short one of the number before.
    return RunningStep { step, AK::Duration::from_nanoseconds(MonotonicTime::now().nanoseconds() - began_at) };
}

void LoopStep::mark_as_long(u64 step_number)
{
    s_long_step.store(step_number, AK::memory_order_release);
}

void LoopStep::begin(StringView name, i32 detail)
{
    m_began = true;
    m_outer_name = s_name.load(AK::memory_order_relaxed);
    m_outer_detail = s_detail.load(AK::memory_order_relaxed);
    auto now = MonotonicTime::now().nanoseconds();
    report_end(now);
    if (s_reports_long_turns)
        begin_in_turn(name, detail, now);
    m_outer_site_depth = s_site_depth;
    push_site(nullptr, 0, now);
    s_began_at_ns.store(0, AK::memory_order_release);
    s_name.store(name.characters_without_null_termination(), AK::memory_order_release);
    s_detail.store(detail, AK::memory_order_relaxed);
    start_from(now);
}

void LoopStep::end()
{
    auto now = MonotonicTime::now().nanoseconds();
    report_end(now);
    if (m_is_in_turn)
        end_in_turn(now);
    leave_sites_until(m_outer_site_depth, now);
    s_began_at_ns.store(0, AK::memory_order_release);
    s_name.store(m_outer_name, AK::memory_order_release);
    s_detail.store(m_outer_detail, AK::memory_order_relaxed);
    if (m_kind == Kind::Part && m_outer_name)
        start_from(now);
}

ByteString LoopStep::sites_of_most_time()
{
    auto step = s_step.load(AK::memory_order_relaxed);
    auto now = MonotonicTime::now().nanoseconds();
    struct Entry {
        char const* name { nullptr };
        i64 nanoseconds { 0 };
    };
    Array<Entry, s_site_times.size() + 1> entries;
    size_t count = 0;
    for (auto const& entry : s_site_times) {
        if (entry.step.load(AK::memory_order_acquire) != step)
            break;
        entries[count++] = { entry.name.load(AK::memory_order_relaxed), entry.nanoseconds.load(AK::memory_order_relaxed) };
    }
    if (auto const* name = s_site_name.load(AK::memory_order_acquire)) {
        auto spent = now - s_site_counted_until_ns.load(AK::memory_order_relaxed);
        size_t index = 0;
        while (index < count && entries[index].name != name)
            ++index;
        if (index == count)
            entries[count++] = { name, 0 };
        entries[index].nanoseconds += spent;
    }
    StringBuilder builder;
    for (size_t written = 0; written < 3; ++written) {
        Entry* most = nullptr;
        for (auto& entry : entries.span().trim(count)) {
            if (entry.nanoseconds >= 1'000'000 && (!most || entry.nanoseconds > most->nanoseconds))
                most = &entry;
        }
        if (!most)
            break;
        builder.appendff("{}{}:{}", written ? ","sv : ""sv, StringView { most->name, strlen(most->name) }, most->nanoseconds / 1'000'000);
        most->nanoseconds = 0;
    }
    return builder.is_empty() ? ByteString { "-"sv } : builder.to_byte_string();
}

static Optional<u64> next_report_to_write()
{
    auto count = s_reports.fetch_add(1) + 1;
    if (count > reports_written && !is_power_of_two(count))
        return {};
    return count;
}

// Called by the watched thread, before anything of the step is overwritten.
void LoopStep::report_end(i64 now)
{
    count_run_in_ledger(now);
    auto step = s_step.load(AK::memory_order_relaxed);
    auto began_at = s_began_at_ns.load(AK::memory_order_relaxed);
    if (began_at != 0 && s_long_step.load(AK::memory_order_acquire) == step) {
        auto const* name = s_name.load(AK::memory_order_relaxed);
        s_long_step.store(0, AK::memory_order_relaxed);
        s_watcher.ended({ name, strlen(name) }, s_detail.load(AK::memory_order_relaxed), AK::Duration::from_nanoseconds(now - began_at));
    }
    if (began_at == 0 || s_reported_step.load(AK::memory_order_acquire) != step)
        return;
    auto count = next_report_to_write();
    if (!count.has_value())
        return;
    auto const* name = s_name.load(AK::memory_order_relaxed);
    warnln("LBIPC UNANSWERED C={} PID={} WAIT=main FOR={} DETAIL={} MS={} ENDED=1 MOST={} CPU_MS={} OF_MS={}", *count, System::getpid(),
        StringView { name, strlen(name) }, s_detail.load(AK::memory_order_relaxed), (now - began_at) / 1'000'000, sites_of_most_time(),
        (cpu_time_of_current_thread() - s_cpu_time_ns) / 1'000'000, (now - s_cpu_time_read_at_ns) / 1'000'000);
}

void LoopStep::count_run_in_ledger(i64 now)
{
    auto& ledger = Core::ledger();
    auto began_at = max(s_began_at_ns.load(AK::memory_order_relaxed), ledger.began_at_ns);
    if (ledger.began_at_ns == 0 || s_began_at_ns.load(AK::memory_order_relaxed) == 0)
        return;
    auto took = now - began_at;
    ledger.in_steps_ns += took;
    if (took < shortest_stop.to_nanoseconds())
        return;
    ++ledger.stops;
    ledger.in_stops_ns += took;
    if (took <= ledger.longest_stop_ns)
        return;
    auto const* name = s_name.load(AK::memory_order_relaxed);
    ledger.longest_stop_ns = took;
    ledger.longest_stop_began_at_ns = began_at;
    ledger.longest_stop = ByteString::formatted("{}/{}/{}", StringView { name, name ? strlen(name) : 0 }, s_detail.load(AK::memory_order_relaxed), sites_of_most_time());
}

void LoopStep::start_ledger()
{
    VERIFY(is_watched_thread());
    s_ledger_places.fill({});
    ledger() = Ledger { .began_at_ns = MonotonicTime::now().nanoseconds(), .cpu_time_ns = cpu_time_of_current_thread() };
}

LoopStep::Ledger LoopStep::read_ledger()
{
    VERIFY(is_watched_thread());
    auto now = MonotonicTime::now().nanoseconds();
    auto read = ledger();
    read.cpu_time_ns = cpu_time_of_current_thread() - read.cpu_time_ns;
    // NB: The step that asks is counted as it ends, and so is missing here.
    count_time_at_site(now);
    s_site_counted_until_ns.store(now, AK::memory_order_relaxed);
    auto places = s_ledger_places;
    insertion_sort(places, [](auto const& a, auto const& b) { return a.nanoseconds > b.nanoseconds; });
    StringBuilder builder;
    for (auto const& place : places) {
        if (!place.name || place.nanoseconds < 1'000'000)
            break;
        builder.appendff("{}{}:{}", builder.is_empty() ? ""sv : ","sv, StringView { place.name, strlen(place.name) }, place.nanoseconds / 1'000'000);
        if (place.runs != 0)
            builder.appendff("x{}", place.runs);
    }
    read.by_place = builder.is_empty() ? ByteString { "-"sv } : builder.to_byte_string();
    return read;
}

Optional<LoopStep::Running> LoopStep::running()
{
    auto began_at = s_began_at_ns.load(AK::memory_order_acquire);
    if (began_at == 0)
        return {};
    auto const* name = s_name.load(AK::memory_order_acquire);
    if (!name)
        return {};
    auto took = MonotonicTime::now().nanoseconds() - began_at;
    return Running { { name, strlen(name) }, s_detail.load(AK::memory_order_relaxed), AK::Duration::from_nanoseconds(took) };
}

Optional<LoopStep::Running> LoopStep::running_site()
{
    auto const* name = s_site_name.load(AK::memory_order_acquire);
    if (!name)
        return {};
    auto took = MonotonicTime::now().nanoseconds() - s_site_entered_at_ns.load(AK::memory_order_relaxed);
    return Running { { name, strlen(name) }, s_site_detail.load(AK::memory_order_relaxed), AK::Duration::from_nanoseconds(took) };
}

void LoopStep::report_if_long()
{
    if (s_began_at_ns.load(AK::memory_order_relaxed) == 0)
        return;
    auto step = running();
    if (!step.has_value())
        return;
    auto report_at = s_next_report_at_ns.load(AK::memory_order_relaxed);
    auto now = MonotonicTime::now().nanoseconds();
    if (now < report_at || step->took.to_nanoseconds() < s_report_delay_ns.load(AK::memory_order_relaxed))
        return;
    if (!s_next_report_at_ns.compare_exchange_strong(report_at, now + step->took.to_nanoseconds()))
        return;
    s_reported_step.store(s_step.load(AK::memory_order_relaxed), AK::memory_order_release);
    auto count = next_report_to_write();
    if (!count.has_value())
        return;
    auto site = running_site();
    warnln("LBIPC UNANSWERED C={} PID={} WAIT=main FOR={} DETAIL={} MS={} IN={} IN_DETAIL={} IN_MS={} MOST={}", *count, System::getpid(), step->name, step->detail, step->took.to_milliseconds(),
        site.has_value() ? site->name : "-"sv, site.has_value() ? site->detail : 0, site.has_value() ? site->took.to_milliseconds() : 0,
        sites_of_most_time());
}

void LoopStep::begin_in_turn(StringView name, i32 detail, i64 now)
{
    m_is_in_turn = true;
    m_name = name.characters_without_null_termination();
    m_detail = detail;
    m_began_at_ns = now;
    m_outer_step = exchange(s_innermost, this);
    m_starts_turn = !m_outer_step || m_kind == Kind::Event;
    if (m_starts_turn)
        current_turn() = Turn { .began_at_ns = now };
}

void LoopStep::end_in_turn(i64 now)
{
    auto& turn = current_turn();
    auto took = now - m_began_at_ns;
    // NB: Where the turn started over inside this step, only what came after that is this turn's.
    auto took_itself = min(took - m_inner_steps_ns, now - turn.began_at_ns);
    if (took_itself > turn.longest_step_ns) {
        turn.longest_step = m_name;
        turn.longest_step_detail = m_detail;
        turn.longest_step_ns = took_itself;
        turn.sites = took_itself > longest_quiet_turn.to_nanoseconds() ? sites_of_most_time() : ByteString {};
    }
    s_innermost = m_outer_step;
    if (m_outer_step)
        m_outer_step->m_inner_steps_ns += took;
    if (!m_starts_turn)
        return;
    report_turn(now);
    turn = Turn { .began_at_ns = now };
}

void LoopStep::report_turn(i64 now)
{
    auto const& turn = current_turn();
    auto took = now - turn.began_at_ns;
    if (took <= longest_quiet_turn.to_nanoseconds() || !turn.longest_step)
        return;
    LongTurns* entry = nullptr;
    for (auto& candidate : s_long_turns) {
        entry = &candidate;
        if (!candidate.name)
            candidate.name = turn.longest_step;
        if (candidate.name == turn.longest_step)
            break;
    }
    if (!is_power_of_two(++entry->count))
        return;
    long_turn_writer()(ByteString::formatted("LBLAT LOOP TURN role={} step={} n={} detail={} us={} turn_us={} at_ms={} sites={}", s_role,
        StringView { turn.longest_step, strlen(turn.longest_step) }, entry->count, turn.longest_step_detail, turn.longest_step_ns / 1000, took / 1000,
        turn.began_at_ns / 1'000'000, turn.sites.is_empty() ? "-"sv : turn.sites.view()));
}

void LoopStep::report_long_turns(StringView role)
{
    VERIFY(is_watched_thread());
    s_role = role;
    s_reports_long_turns = true;
}

void LoopStep::set_long_turn_writer_for_testing(Function<void(StringView)> writer)
{
    long_turn_writer() = move(writer);
}

u64 LoopStep::report_count()
{
    return s_reports.load();
}

void LoopStep::set_report_delay_for_testing(AK::Duration delay)
{
    s_report_delay_ns.store(delay.to_nanoseconds());
}

}
