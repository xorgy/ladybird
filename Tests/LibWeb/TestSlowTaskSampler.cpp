/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/Environment.h>
#include <LibCore/LoopStep.h>
#include <LibCore/System.h>
#include <LibJS/Runtime/GlobalObject.h>
#include <LibJS/Runtime/VM.h>
#include <LibJS/Script.h>
#include <LibTest/TestCase.h>
#include <LibWeb/HTML/EventLoop/SlowTaskSampler.h>

static ByteString script_that_runs_for(int milliseconds)
{
    return ByteString::formatted("function busy(until) {{ let n = 0; while (Date.now() < until) n = (n * 31 + 1) | 0; return n; }} busy(Date.now() + {});", milliseconds);
}

TEST_CASE(only_the_script_of_a_slow_task_is_sampled)
{
    MUST(Core::Environment::set("LIBWEB_SLOW_TASK_MS"sv, "200"sv, Core::Environment::Overwrite::Yes));
    auto vm = JS::VM::create();
    auto root_execution_context = JS::create_simple_execution_context<JS::GlobalObject>(*vm);
    auto run = [&](int milliseconds) {
        auto source = script_that_runs_for(milliseconds);
        auto source_text = Utf16String::from_utf8_without_validation(source.bytes());
        auto script = JS::Script::parse(source_text.utf16_view(), *root_execution_context->realm(), "https://example.com/slow.js?visit=1"sv);
        VERIFY(!script.is_error());
        EXPECT(!vm->run(script.value()).is_error());
    };
    auto run_in_a_task = [&](int milliseconds) {
        Core::LoopStep step { "HTML::Task"sv };
        run(milliseconds);
    };

    Core::LoopStep::watch_current_thread();
    Web::HTML::sample_slow_tasks();

    // Many short tasks, for longer than one may take.
    for (int i = 0; i < 30; ++i)
        run_in_a_task(20);
    EXPECT_EQ(vm->samples_taken(), 0u);

    // One slow task, out of an idle loop and after another one: at most 40 samples each, 20 ms apart.
    for (int i = 0; i < 2; ++i) {
        MUST(Core::System::sleep_ms(500));
        auto before = vm->samples_taken();
        run_in_a_task(600);
        auto samples = vm->samples_taken() - before;
        EXPECT(samples >= 5);
        EXPECT(samples <= 40);
    }
    auto before = vm->samples_taken();
    run_in_a_task(2000);
    EXPECT_EQ(vm->samples_taken() - before, 40u);

    // A slow task without script has nothing to tell, and leaves nothing behind for the script after it.
    before = vm->samples_taken();
    {
        Core::LoopStep step { "Timer"sv };
        MUST(Core::System::sleep_ms(500));
    }
    run_in_a_task(20);
    EXPECT_EQ(vm->samples_taken(), before);
}
