/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/Timer.h>
#include <UI/Qt/BackgroundSessionStore.h>

namespace Ladybird {

BackgroundSessionStore::BackgroundSessionStore(NonnullOwnPtr<SessionStore> store, Database::Worker* worker, AK::Duration flush_delay)
    : m_store(move(store))
    , m_worker(m_store->is_persistent() ? worker : nullptr)
    , m_flush_delay(flush_delay)
    , m_closed_units(m_store->recently_closed_units(NumericLimits<size_t>::max()))
    , m_told_closed_units_revision(m_store->closed_units_revision())
    , m_is_persistent(m_store->is_persistent())
    , m_consecutive_unclean_exits(m_store->consecutive_unclean_exits())
    , m_follows_restart(m_store->follows_restart())
    , m_launch_plan(m_store->take_launch_plan())
{
}

BackgroundSessionStore::~BackgroundSessionStore()
{
    on_closed_units_changed = nullptr;
    // NB: The store flushes itself as it goes, which is here once the worker is through with it.
    send_states(move(m_states));
    finish();
    if (m_flush_timer)
        m_flush_timer->stop();
}

template<typename Work, typename OnComplete>
void BackgroundSessionStore::run(Work work, OnComplete on_complete)
{
    // NB: The work and what it answers go to the other thread and back as a whole, so no two threads share them.
    struct Shared {
        AK_ALLOC_WITH_KMALLOC;

        Work work;
        OnComplete on_complete;
        Optional<InvokeResult<Work, SessionStore&>> answer {};
        Optional<Vector<RecentlyClosedSessionUnit>> closed_units {};
        bool is_dirty { false };
    };
    auto shared = make<Shared>(move(work), move(on_complete));
    auto* on_worker = shared.ptr();
    auto run = [this, on_worker]() -> ErrorOr<void> {
        on_worker->answer = on_worker->work(*m_store);
        if (auto revision = m_store->closed_units_revision(); revision != m_told_closed_units_revision) {
            m_told_closed_units_revision = revision;
            on_worker->closed_units = m_store->recently_closed_units(NumericLimits<size_t>::max());
        }
        on_worker->is_dirty = m_store->has_dirty_state();
        return {};
    };
    auto complete = [weak_this = make_weak_ptr<BackgroundSessionStore>(), shared = move(shared)](ErrorOr<void>) mutable {
        if (!weak_this)
            return;
        shared->on_complete(shared->answer.release_value());
        if (weak_this)
            weak_this->did_run(move(shared->closed_units), shared->is_dirty);
    };
    if (!m_worker) {
        MUST(run());
        complete({});
        return;
    }
    // NB: Nothing here is turned away: Each says something that later work depends on. The states of the tabs are what
    //     takes memory, of which one flush at a time is under way.
    m_worker->run(0, move(run), move(complete), Database::Worker::Importance::Required);
}

template<typename Work>
void BackgroundSessionStore::run(Work work)
{
    run([work = move(work)](SessionStore& store) mutable {
        work(store);
        return Empty {}; },
        [](Empty) { });
}

void BackgroundSessionStore::did_run(Optional<Vector<RecentlyClosedSessionUnit>> closed_units, bool is_dirty)
{
    // What could not be written is tried again.
    if (is_dirty)
        will_have_dirty_state();
    auto has_change = exchange(m_close_arrived, false) || closed_units.has_value();
    if (closed_units.has_value())
        m_closed_units = closed_units.release_value();
    if (has_change && on_closed_units_changed)
        on_closed_units_changed();
}

// NB: The timer runs only while there is something to write, so nothing wakes a browser in which nothing changes.
void BackgroundSessionStore::will_have_dirty_state()
{
    if (!m_is_persistent || m_is_flushing)
        return;
    if (!m_flush_timer)
        m_flush_timer = Core::Timer::create_single_shot(m_flush_delay, [this] { flush(); });
    if (!m_flush_timer->is_active())
        m_flush_timer->start();
}

void BackgroundSessionStore::send_states(States states)
{
    if (states.is_empty())
        return;
    run([states = move(states)](SessionStore& store) mutable {
        for (auto& [tab_id, state] : states)
            store.update_tab_state(move(state));
    });
}

void BackgroundSessionStore::send_state_of(SessionTabId tab_id)
{
    if (auto state = m_states.take(tab_id); state.has_value()) {
        run([state = state.release_value()](SessionStore& store) mutable {
            store.update_tab_state(move(state));
        });
    }
}

void BackgroundSessionStore::flush()
{
    // NB: What comes while a flush is under way waits for the next one, so a slow disk holds up no more than one.
    if (!m_is_persistent || m_is_flushing)
        return;
    if (m_flush_timer)
        m_flush_timer->stop();
    send_states(move(m_states));
    m_is_flushing = true;
    run(
        [](SessionStore& store) {
            store.flush_dirty_state();
            return store.has_dirty_state();
        },
        [this](bool is_dirty) {
            m_is_flushing = false;
            if (is_dirty || !m_states.is_empty())
                will_have_dirty_state();
        });
}

void BackgroundSessionStore::finish()
{
    if (m_worker)
        m_worker->finish();
}

ErrorOr<SessionWindowId> BackgroundSessionStore::window_opened()
{
    auto window_id = TRY(m_store->reserve_window_id());
    run([window_id](SessionStore& store) {
        if (auto result = store.window_opened(window_id); result.is_error())
            dbgln("Unable to register the new window with the session store: {}", result.error());
    });
    return window_id;
}

void BackgroundSessionStore::window_closing(SessionStore::WindowClosing closing)
{
    send_states(move(m_states));
    ++m_closes_on_their_way;
    run([closing = move(closing)](SessionStore& store) mutable {
        if (auto result = store.window_closing(move(closing)); result.is_error())
            dbgln("Unable to record the closing window in the session store: {}", result.error());
        return Empty {}; },
        [this](Empty) {
            --m_closes_on_their_way;
            m_close_arrived = true;
        });
}

void BackgroundSessionStore::window_activated(SessionWindowId window_id)
{
    run([window_id](SessionStore& store) { store.window_activated(window_id); });
}

void BackgroundSessionStore::window_geometry_changed(SessionWindowId window_id, SessionWindowGeometry geometry)
{
    run([window_id, geometry](SessionStore& store) { store.window_geometry_changed(window_id, geometry); });
}

ErrorOr<SessionTabId> BackgroundSessionStore::tab_opened(SessionStore::TabOpened opened, Optional<SessionStore::ReopenedTab> reopened)
{
    // NB: A tab's rows, which a tab that is reopened takes over with its ID, are only in a database.
    auto tab_id = reopened.has_value() && m_is_persistent ? reopened->tab_id : TRY(m_store->reserve_tab_id());
    run([tab_id, opened = move(opened), reopened = move(reopened)](SessionStore& store) mutable {
        if (auto result = store.tab_opened(move(opened), move(reopened), tab_id); result.is_error())
            dbgln("Unable to register the new tab with the session store: {}", result.error());
    });
    return tab_id;
}

void BackgroundSessionStore::update_tab_state(SessionStore::TabStateUpdate update)
{
    if (!m_worker) {
        m_store->update_tab_state(move(update));
        will_have_dirty_state();
        return;
    }
    m_states.set(update.tab_id, move(update));
    will_have_dirty_state();
}

void BackgroundSessionStore::tab_closed(SessionStore::TabClosed closed)
{
    send_state_of(closed.tab_id);
    ++m_closes_on_their_way;
    run([closed = move(closed)](SessionStore& store) mutable {
        if (auto result = store.tab_closed(move(closed)); result.is_error())
            dbgln("Unable to record the closed tab in the session store: {}", result.error());
        return Empty {}; },
        [this](Empty) {
            --m_closes_on_their_way;
            m_close_arrived = true;
        });
}

void BackgroundSessionStore::tab_detached(SessionTabId tab_id)
{
    m_states.remove(tab_id);
    run([tab_id](SessionStore& store) { store.tab_detached(tab_id); });
}

void BackgroundSessionStore::tab_moved(SessionStore::TabMoved moved)
{
    run([moved = move(moved)](SessionStore& store) mutable { store.tab_moved(move(moved)); });
}

void BackgroundSessionStore::tab_order_changed(SessionStore::TabOrderChanged changed)
{
    run([changed = move(changed)](SessionStore& store) mutable { store.tab_order_changed(move(changed)); });
}

void BackgroundSessionStore::tab_pinned_changed(SessionTabId tab_id, bool pinned)
{
    run([tab_id, pinned](SessionStore& store) {
        if (auto result = store.tab_pinned_changed(tab_id, pinned); result.is_error())
            dbgln("Unable to record the tab's pin in the session store: {}", result.error());
    });
}

void BackgroundSessionStore::active_tab_changed(SessionTabId tab_id)
{
    run([tab_id](SessionStore& store) { store.active_tab_changed(tab_id); });
}

void BackgroundSessionStore::application_quitting()
{
    send_states(move(m_states));
    run([](SessionStore& store) { store.application_quitting(); });
}

void BackgroundSessionStore::mark_clean_exit(SessionStore::AfterExit after_exit)
{
    send_states(move(m_states));
    run([after_exit](SessionStore& store) {
        store.flush_dirty_state();
        store.mark_clean_exit(after_exit);
    });
}

Vector<RecentlyClosedSessionUnit> BackgroundSessionStore::recently_closed_units(size_t limit) const
{
    Vector<RecentlyClosedSessionUnit> units;
    for (size_t i = 0; i < min(limit, m_closed_units.size()); ++i)
        units.append(m_closed_units[i]);
    return units;
}

void BackgroundSessionStore::take_closed_unit(Optional<SessionWindowId> unit_id, OnTaken on_taken)
{
    run([unit_id](SessionStore& store) { return unit_id.has_value() ? store.take_closed_unit(*unit_id) : store.take_most_recently_closed(); }, move(on_taken));
}

void BackgroundSessionStore::remove_entries_accessed_since(UnixDateTime since)
{
    run([since](SessionStore& store) {
        if (auto result = store.remove_entries_accessed_since(since); result.is_error())
            dbgln("Unable to remove closed session entries: {}", result.error());
    });
}

void BackgroundSessionStore::load_tab_history(SessionTabId tab_id, OnHistoryLoaded on_loaded)
{
    send_state_of(tab_id);
    run([tab_id](SessionStore& store) { return store.load_tab_history(tab_id); }, move(on_loaded));
}

Optional<WebView::SessionHistorySnapshot> BackgroundSessionStore::load_tab_history_now(SessionTabId tab_id)
{
    Optional<WebView::SessionHistorySnapshot> loaded;
    load_tab_history(tab_id, [&](auto history) { loaded = move(history); });
    finish();
    return loaded;
}

}
