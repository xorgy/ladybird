/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/ConditionVariable.h>
#include <AK/Mutex.h>
#include <AK/NeverDestroyed.h>
#include <AK/Time.h>
#include <LibCore/Environment.h>
#include <LibCore/LoopStep.h>
#include <LibCore/System.h>
#include <LibJS/Runtime/VM.h>
#include <LibThreading/Thread.h>
#include <LibWeb/HTML/EventLoop/SlowTaskSampler.h>

namespace Web::HTML {

static constexpr size_t most_samples = 40;

// How long a task is not slow yet. LIBWEB_SLOW_TASK_MS names another time, to look into tasks that are shorter.
static AK::Duration slow()
{
    static auto const slow = AK::Duration::from_milliseconds(Core::Environment::get("LIBWEB_SLOW_TASK_MS"sv)
            .map([](auto value) { return value.template to_number<u32>().value_or(0); })
            .value_or(0));
    return slow.is_zero() ? AK::Duration::from_seconds(2) : slow;
}

static AK::Duration interval()
{
    return AK::Duration::from_milliseconds(clamp<i64>(slow().to_milliseconds() / 10, 1, 100));
}

namespace {

struct Sampler {
    Mutex mutex;
    ConditionVariable condition { mutex };
    bool is_awake { false };

    void wake()
    {
        MutexLocker locker { mutex };
        is_awake = true;
        condition.signal();
    }

    void sleep_until_a_step_begins()
    {
        if (!Core::LoopStep::park_watcher())
            return;
        MutexLocker locker { mutex };
        while (!is_awake)
            condition.wait();
        is_awake = false;
    }
};

}

static Sampler& sampler()
{
    static NeverDestroyed<Sampler> sampler;
    return *sampler;
}

static void sleep_for(AK::Duration duration)
{
    MUST(Core::System::sleep_ms(static_cast<u32>(duration.to_milliseconds() + 1)));
}

static bool is_still_running(u64 step_number)
{
    auto step = Core::LoopStep::running_step();
    return step.has_value() && step->number == step_number;
}

[[noreturn]] static void watch(JS::VM& vm)
{
    for (;;) {
        sampler().sleep_until_a_step_begins();
        auto step = Core::LoopStep::running_step();
        if (!step.has_value())
            continue;
        // NB: A loop that turns all the time wakes this thread once for each such interval.
        sleep_for(slow() - min(step->took, slow()));
        if (!is_still_running(step->number))
            continue;
        Core::LoopStep::mark_as_long(step->number);
        for (size_t i = 0; i < most_samples && is_still_running(step->number); ++i) {
            vm.request_sample();
            sleep_for(interval());
        }
        while (is_still_running(step->number))
            sleep_for(slow());
    }
}

void sample_slow_tasks()
{
    static JS::VM* s_vm = nullptr;
    VERIFY(!s_vm);
    s_vm = &JS::VM::the();
    Core::LoopStep::set_watcher({
        .wake = [] { sampler().wake(); },
        .ended = [](StringView name, i32 detail, AK::Duration took) {
            warnln("LBSLOW PID={} TASK={} DETAIL={} MS={}", Core::System::getpid(), name, detail, took.to_milliseconds());
            s_vm->end_sampling(); },
    });
    // NB: The VM lives as long as the process, and so does the thread.
    auto thread = Threading::Thread::construct("SlowTasks"sv, []() -> intptr_t { watch(*s_vm); });
    if (thread->try_start().is_error())
        return;
    thread->detach();
}

}
