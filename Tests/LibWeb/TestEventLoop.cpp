/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Math.h>
#include <AK/NumericLimits.h>
#include <LibTest/TestCase.h>
#include <LibWeb/Bindings/MainThreadVM.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/EventLoop/PressRendering.h>
#include <LibWeb/HTML/EventLoop/RenderingSchedulerCounters.h>
#include <LibWeb/HTML/Scripting/Environments.h>
#include <LibWeb/HTML/Window.h>
#include <LibWeb/Platform/FontPlugin.h>

TEST_CASE(nested_pause_handles_keep_the_event_loop_paused)
{
    Web::Platform::FontPlugin::install(false);

    auto* window = &Web::Bindings::create_a_window_for_testing();
    URL::URL url;
    auto document = Web::DOM::Document::create(window->relevant_settings_object().page(), *window, url);
    document->set_window(*window);
    window->set_associated_document(document);
    auto& event_loop = Web::HTML::main_thread_event_loop();

    {
        auto outer_pause = event_loop.pause();
        EXPECT(event_loop.execution_paused());

        {
            auto inner_pause = event_loop.pause();
            EXPECT(event_loop.execution_paused());
        }

        EXPECT(event_loop.execution_paused());
    }

    EXPECT(!event_loop.execution_paused());
}

TEST_CASE(rendering_scheduler_duration_preserves_truncation)
{
    for (auto duration : { 0.0, 0.0005, 0.0015, 1.2349, 2.5, 1000.1234 })
        EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(duration), static_cast<u64>(duration * 1000.0));
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(0.0005), 0u);
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(0.0015), 1u);
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(1.2349), 1234u);
}

TEST_CASE(rendering_scheduler_duration_rejects_invalid_intervals)
{
    for (auto duration : { -0.0, -0.0005, -1.0, AK::NaN<double>, AK::Infinity<double>, -AK::Infinity<double>, NumericLimits<double>::max() })
        EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(duration), 0u);
}

TEST_CASE(rendering_scheduler_duration_checks_the_unsigned_boundary)
{
    constexpr double boundary_ms = 0x1p64 / 1000.0;
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(boundary_ms), 0u);
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(nextafter(boundary_ms, AK::Infinity<double>)), 0u);
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(nextafter(boundary_ms, 0.0)), 0xfffffffffffff000ULL);
    EXPECT_EQ(Web::HTML::rendering_scheduler_duration_microseconds(0x1p63 / 1000.0), 0x8000000000000000ULL);
}

using Web::HTML::PressRendering;
static constexpr double refresh = 16;

TEST_CASE(press_grants_its_page_a_rendering_opportunity_once_dispatched)
{
    PressRendering press;
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 100, .frame_interval = refresh }), PressRendering::Outcome::TakenIn);

    EXPECT(press.press_was_queued());
    EXPECT(!press.press_was_queued());
    EXPECT(press.holds_requests());
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 100, .frame_interval = refresh }), PressRendering::Outcome::GrantItself);
    EXPECT(!press.holds_requests());

    // An update that began before the task took the press in.
    EXPECT(press.press_was_queued());
    press.rendering_update_began();
    EXPECT(!press.holds_requests());
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 100, .frame_interval = refresh }), PressRendering::Outcome::TakenIn);
}

TEST_CASE(press_grants_its_page_at_most_one_rendering_opportunity_per_refresh)
{
    PressRendering press;
    auto outcome_at = [&](double now) {
        press.press_was_queued();
        auto outcome = press.input_events_were_dispatched({ .now = now, .frame_interval = refresh });
        if (outcome == PressRendering::Outcome::GrantItself)
            press.did_grant_itself_an_opportunity(now);
        return outcome;
    };
    EXPECT_EQ(outcome_at(100), PressRendering::Outcome::GrantItself);
    EXPECT_EQ(outcome_at(107), PressRendering::Outcome::AskCompositor);
    // The tick before the opportunity belongs to the refresh the page has rendered for. The next one begins another.
    EXPECT(!press.display_tick_arrived(95));
    EXPECT_EQ(outcome_at(108), PressRendering::Outcome::AskCompositor);
    EXPECT(press.display_tick_arrived(111));
    EXPECT_EQ(outcome_at(112), PressRendering::Outcome::GrantItself);
    // Where no tick comes, as while nothing asks for one, the frame interval tells two refreshes apart.
    EXPECT_EQ(outcome_at(112 + refresh), PressRendering::Outcome::GrantItself);
}

TEST_CASE(press_leaves_pages_that_cannot_render_now_to_the_compositor)
{
    PressRendering press;
    press.press_was_queued();
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 100, .frame_interval = refresh, .hidden = true }), PressRendering::Outcome::AskCompositor);
    // The handler has yet to return: what it wrote shows no sooner than any other change would.
    press.press_was_queued();
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 100, .frame_interval = refresh, .dispatch_spins = true }), PressRendering::Outcome::AskCompositor);
    // An opportunity of the compositor's that came first serves the press.
    press.press_was_queued();
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 100, .frame_interval = refresh, .has_granted_opportunity = true }), PressRendering::Outcome::RenderGranted);
    // An opportunity that was of no use does not count.
    press.press_was_queued();
    EXPECT_EQ(press.input_events_were_dispatched({ .now = 101, .frame_interval = refresh }), PressRendering::Outcome::GrantItself);
}
