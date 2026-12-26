/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Optional.h>

namespace Web::HTML {

// How a page gets the rendering update that shows a button or key press. The page asks the compositor for no rendering
// opportunity while the press waits for the task that dispatches it: it grants itself one as the dispatch ends, and the
// update runs next. The compositor's answer would only come after what the press's handlers queued, such as a timer with
// no delay, which can run for longer than the update does.
//
// A page grants itself at most one opportunity per display refresh, so it never renders for presses more often than the
// display shows. A display tick from before such an opportunity is no opportunity for another update: the page has
// rendered for that refresh already.
//
// All times are in milliseconds of the unsafe shared clock.
class PressRendering {
public:
    // What becomes of a press once the task that dispatches queued input events has ended, or has begun to spin the
    // event loop.
    enum class Outcome {
        // A rendering update took the press in, and nothing waits for the task.
        TakenIn,
        // The page has an opportunity already, whose update shows the press.
        RenderGranted,
        // The page grants itself an opportunity now.
        GrantItself,
        // The page waits for the compositor's next opportunity, as it does for any other change.
        AskCompositor,
    };

    struct AfterDispatch {
        double now { 0 };
        double frame_interval { 0 };
        // Whether the press's handler has yet to return: it spins the event loop.
        bool dispatch_spins { false };
        bool has_granted_opportunity { false };
        // Whether the page shows nothing: The compositor keeps its request until the page shows again.
        bool hidden { false };
    };

    // Answers whether no other press waits for the task yet.
    bool press_was_queued()
    {
        auto is_first = !m_press_awaits_dispatch;
        m_press_awaits_dispatch = true;
        return is_first;
    }

    // Whether the page's requests for an opportunity wait for the end of a press's dispatch.
    bool holds_requests() const { return m_press_awaits_dispatch; }

    // A rendering update takes in every input event queued so far.
    void rendering_update_began() { m_press_awaits_dispatch = false; }

    Outcome input_events_were_dispatched(AfterDispatch const& after)
    {
        if (!m_press_awaits_dispatch)
            return Outcome::TakenIn;
        m_press_awaits_dispatch = false;
        // A page never shows a press before its handler has returned but where the handler spins the event loop, which
        // renders whenever it would for any change.
        if (after.dispatch_spins)
            return Outcome::AskCompositor;
        if (after.has_granted_opportunity)
            return Outcome::RenderGranted;
        if (after.hidden || granted_itself_one_this_refresh(after.now, after.frame_interval))
            return Outcome::AskCompositor;
        return Outcome::GrantItself;
    }

    void did_grant_itself_an_opportunity(double now)
    {
        m_last_opportunity = now;
        m_refresh_has_opportunity = true;
    }

    // A display tick arrived. Answers whether it is an opportunity for an update: one the page has not rendered for.
    bool display_tick_arrived(double tick)
    {
        if (m_last_opportunity.has_value() && tick <= *m_last_opportunity)
            return false;
        m_refresh_has_opportunity = false;
        return true;
    }

private:
    // NB: Without a tick to tell, a refresh lasts at least the frame interval, so two opportunities that far apart are
    //     never in the same one.
    bool granted_itself_one_this_refresh(double now, double frame_interval) const
    {
        return m_refresh_has_opportunity && now - *m_last_opportunity < frame_interval;
    }

    bool m_press_awaits_dispatch { false };
    // Whether no tick has come since the last opportunity the page granted itself.
    bool m_refresh_has_opportunity { false };
    Optional<double> m_last_opportunity;
};

}
