/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/EventLoop.h>
#include <LibCore/LoopStep.h>
#include <LibCore/Timer.h>
#include <LibTest/TestCase.h>
#include <semaphore>
#include <thread>

// Blocks the calling thread, as a page's main thread that waits for good is, while another thread looks at it.
static void block_while_another_thread(auto looks)
{
    std::binary_semaphore looked { 0 };
    std::thread other { [&] {
        looks();
        looked.release();
    } };
    looked.acquire();
    other.join();
}

TEST_CASE(a_blocked_loop_is_reported_from_another_thread_by_its_step)
{
    Core::EventLoop loop;
    Core::LoopStep::watch_current_thread();
    Core::LoopStep::set_report_delay_for_testing(AK::Duration::from_milliseconds(20));
    EXPECT(!Core::LoopStep::running().has_value());

    bool ran = false;
    loop.deferred_invoke([&] {
        block_while_another_thread([] {
            // It has not run for long yet.
            Core::LoopStep::report_if_long();
            EXPECT_EQ(Core::LoopStep::report_count(), 0u);
            std::this_thread::sleep_for(std::chrono::milliseconds(30));
            EXPECT_EQ(Core::LoopStep::running()->name, "deferred_invoke"sv);
            Core::LoopStep::report_if_long();
            // What arrives next has nothing new to say until the step took twice as long.
            Core::LoopStep::report_if_long();
            EXPECT_EQ(Core::LoopStep::report_count(), 1u);
        });
        {
            Core::LoopStep part { "Part"sv, Core::LoopStep::Kind::Part, 7 };
            block_while_another_thread([] {
                std::this_thread::sleep_for(std::chrono::milliseconds(30));
                auto step = Core::LoopStep::running();
                EXPECT_EQ(step->name, "Part"sv);
                EXPECT_EQ(step->detail, 7);
                Core::LoopStep::report_if_long();
                // The step around it wrote its last line as this one began.
                EXPECT_EQ(Core::LoopStep::report_count(), 3u);
            });
        }
        EXPECT_EQ(Core::LoopStep::running()->name, "deferred_invoke"sv);
        ran = true;
    });
    loop.spin_until([&] { return ran; });
    EXPECT(!Core::LoopStep::running().has_value());

    // An event that spins the loop, which then waits for its next event, is not stuck.
    bool spun = false;
    loop.deferred_invoke([&] {
        bool inner = false;
        loop.deferred_invoke([&] { inner = true; });
        loop.spin_until([&] { return inner; });
        EXPECT(!Core::LoopStep::running().has_value());
        spun = true;
    });
    loop.spin_until([&] { return spun; });
    auto timer = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(1), [&] {
        EXPECT_EQ(Core::LoopStep::running()->name, "Timer"sv);
        spun = false;
    });
    timer->start();
    loop.spin_until([&] { return !spun; });
}

TEST_CASE(a_report_names_the_site_and_measures_from_the_start_of_the_step)
{
    Core::EventLoop loop;
    Core::LoopStep::watch_current_thread();
    Core::LoopStep::set_report_delay_for_testing(AK::Duration::from_milliseconds(50));
    auto reports_before = Core::LoopStep::report_count();
    EXPECT(!Core::LoopStep::running_site().has_value());

    auto sleep = [](int milliseconds) { std::this_thread::sleep_for(std::chrono::milliseconds(milliseconds)); };
    bool ran = false;
    loop.deferred_invoke([&] {
        EXPECT_EQ(Core::LoopStep::sites_of_most_time(), "-"sv);
        {
            Core::LoopSite outer { "outer"sv };
            sleep(20);
            {
                Core::LoopSite inner { "inner"sv, 7 };
                sleep(40);
                block_while_another_thread([] {
                    auto site = Core::LoopStep::running_site();
                    EXPECT_EQ(site->name, "inner"sv);
                    EXPECT_EQ(site->detail, 7);
                    // Neither site alone took long, but the step did.
                    EXPECT(Core::LoopStep::running()->took.to_milliseconds() >= 60);
                    EXPECT_EQ(Core::LoopStep::running()->name, "deferred_invoke"sv);
                    // What the thread does at an inner site is not counted for the outer one.
                    auto most = Core::LoopStep::sites_of_most_time();
                    EXPECT(most.starts_with("inner:"sv));
                    EXPECT(most.contains(",outer:"sv));
                    Core::LoopStep::report_if_long();
                });
            }
            EXPECT_EQ(Core::LoopStep::running_site()->name, "outer"sv);

            // A step inside a site has the sites it enters itself, and no more.
            {
                Core::LoopStep part { "Part"sv, Core::LoopStep::Kind::Part };
                EXPECT(!Core::LoopStep::running_site().has_value());
                EXPECT_EQ(Core::LoopStep::sites_of_most_time(), "-"sv);
                // A site that is left without a word ends with its step.
                (void)Core::LoopSite::enter("forgotten"sv);
            }
            EXPECT_EQ(Core::LoopStep::running_site()->name, "outer"sv);
        }
        EXPECT(!Core::LoopStep::running_site().has_value());
        ran = true;
    });
    loop.spin_until([&] { return ran; });
    // One from the other thread, and one from this one as the step ended.
    EXPECT_EQ(Core::LoopStep::report_count(), reports_before + 2);
}

TEST_CASE(threads_that_are_not_watched_say_nothing)
{
    std::thread { [] {
        Core::LoopStep step { "Other"sv };
        Core::LoopSite site { "Other"sv };
        EXPECT(!Core::LoopStep::running().has_value());
        EXPECT(!Core::LoopStep::running_site().has_value());
    } }.join();
}

// NB: This one comes last, as a loop whose long turns are reported stays so.
TEST_CASE(long_turns_are_named_by_what_took_the_most_of_them)
{
    Core::EventLoop loop;
    Core::LoopStep::watch_current_thread();
    Core::LoopStep::report_long_turns("test"sv);
    Vector<ByteString> lines;
    Core::LoopStep::set_long_turn_writer_for_testing([&](StringView line) { lines.append(line); });

    auto sleep = [](int milliseconds) { std::this_thread::sleep_for(std::chrono::milliseconds(milliseconds)); };
    auto turn = [&](auto const& work) {
        bool ran = false;
        loop.deferred_invoke([&] {
            work();
            ran = true;
        });
        loop.spin_until([&] { return ran; });
    };

    turn([&] { sleep(2); });
    EXPECT(lines.is_empty());

    // Of the messages of one batch, the line names the one that held the loop, with the place where it did.
    auto batch = [&] {
        {
            Core::LoopStep message { "Short"sv, Core::LoopStep::Kind::Part };
        }
        Core::LoopStep message { "Long"sv, Core::LoopStep::Kind::Part, 3 };
        Core::LoopSite site { "disk"sv };
        sleep(25);
    };
    turn(batch);
    EXPECT_EQ(lines.size(), 1u);
    EXPECT(lines[0].starts_with("LBLAT LOOP TURN role=test step=Long n=1 detail=3 us=2"sv));
    EXPECT(lines[0].contains(" sites=disk:2"sv));

    // A name that keeps coming up is written at powers of two, which hides no other name.
    for (int i = 0; i < 4; ++i)
        turn(batch);
    EXPECT_EQ(lines.size(), 3u);
    EXPECT(lines[2].contains(" step=Long n=4 "sv));
    turn([&] {
        Core::LoopStep message { "Late"sv, Core::LoopStep::Kind::Part };
        sleep(20);
    });
    EXPECT_EQ(lines.size(), 4u);
    EXPECT(lines[3].contains(" step=Late n=1 "sv));

    // Many short steps make a long turn, too.
    turn([&] {
        for (int i = 0; i < 10; ++i) {
            Core::LoopStep message { "Many"sv, Core::LoopStep::Kind::Part };
            sleep(3);
        }
    });
    EXPECT_EQ(lines.size(), 5u);

    // An event that waits by spinning the loop holds up nothing.
    turn([&] {
        bool fired = false;
        auto timer = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(40), [&] { fired = true; });
        timer->start();
        loop.spin_until([&] { return fired; });
    });
    EXPECT_EQ(lines.size(), 5u);
    Core::LoopStep::set_long_turn_writer_for_testing([](StringView) { });
}
