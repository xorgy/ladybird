/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/HashMap.h>
#include <AK/Weakable.h>
#include <LibCore/Forward.h>
#include <LibDatabase/Worker.h>
#include <UI/Qt/SessionStore.h>

namespace Ladybird {

// A session store that keeps the event loop from waiting for the disk. What the frontend tells of runs on the worker, in
// order, and what it asks for comes back to a callback on the event loop. A store that keeps its sessions in memory needs
// no worker, and then everything here happens at once.
//
// The newest state of each tab waits here, where no thread has to be woken for it, until it is flushed or something else
// that happens to the tab depends on it.
class BackgroundSessionStore : public Weakable<BackgroundSessionStore> {
    AK_MAKE_NONCOPYABLE(BackgroundSessionStore);
    AK_MAKE_NONMOVABLE(BackgroundSessionStore);

public:
    AK_ALLOC_WITH_KMALLOC;

    static constexpr auto default_flush_delay = AK::Duration::from_seconds(30);

    // The worker has to outlive this.
    explicit BackgroundSessionStore(NonnullOwnPtr<SessionStore>, Database::Worker* = nullptr, AK::Duration flush_delay = default_flush_delay);
    // Waits for everything that was told, and then flushes the rest.
    ~BackgroundSessionStore();

    ErrorOr<SessionWindowId> window_opened();
    void window_closing(SessionStore::WindowClosing);
    void window_activated(SessionWindowId);
    void window_geometry_changed(SessionWindowId, SessionWindowGeometry);
    ErrorOr<SessionTabId> tab_opened(SessionStore::TabOpened, Optional<SessionStore::ReopenedTab> = {});
    void update_tab_state(SessionStore::TabStateUpdate);
    void tab_closed(SessionStore::TabClosed);
    void tab_detached(SessionTabId);
    void tab_moved(SessionStore::TabMoved);
    void tab_order_changed(SessionStore::TabOrderChanged);
    void tab_pinned_changed(SessionTabId, bool pinned);
    void active_tab_changed(SessionTabId);
    void application_quitting();
    // What was told before is written before this is.
    void mark_clean_exit(SessionStore::AfterExit = SessionStore::AfterExit::KeepEverything);

    // The closed units as of what the worker did so far, most recently closed first. on_closed_units_changed tells when
    // they change.
    Vector<RecentlyClosedSessionUnit> recently_closed_units(size_t limit) const;
    // Also says so of a tab or window whose close is on its way.
    bool has_closed_units() const { return m_closes_on_their_way > 0 || !m_closed_units.is_empty(); }
    Function<void()> on_closed_units_changed;

    using OnTaken = Function<void(ErrorOr<Optional<ClosedSessionUnit>>)>;
    // Takes the unit, or else the one that closed most recently.
    void take_closed_unit(Optional<SessionWindowId>, OnTaken);
    void remove_entries_accessed_since(UnixDateTime);

    using OnHistoryLoaded = Function<void(Optional<WebView::SessionHistorySnapshot>)>;
    void load_tab_history(SessionTabId, OnHistoryLoaded);
    // Holds up the event loop, so it is only for a process that starts.
    Optional<WebView::SessionHistorySnapshot> load_tab_history_now(SessionTabId);

    void flush();
    // Waits until everything told so far is written. This holds up the event loop, so it is only for a process that ends.
    void finish();

    // These stand from the start.
    u32 consecutive_unclean_exits() const { return m_consecutive_unclean_exits; }
    bool follows_restart() const { return m_follows_restart; }
    bool is_persistent() const { return m_is_persistent; }
    Vector<RestoredSessionWindow> take_launch_plan() { return move(m_launch_plan); }

private:
    using States = HashMap<SessionTabId, SessionStore::TabStateUpdate>;

    // Runs on the worker, and then calls the other on the event loop with what it answered.
    template<typename Work, typename OnComplete>
    void run(Work, OnComplete);
    template<typename Work>
    void run(Work);
    void did_run(Optional<Vector<RecentlyClosedSessionUnit>> closed_units, bool is_dirty);

    void send_states(States);
    void send_state_of(SessionTabId);
    void will_have_dirty_state();

    NonnullOwnPtr<SessionStore> m_store;
    Database::Worker* m_worker { nullptr };

    States m_states;
    AK::Duration m_flush_delay;
    RefPtr<Core::Timer> m_flush_timer;
    bool m_is_flushing { false };

    size_t m_closes_on_their_way { 0 };
    bool m_close_arrived { false };
    Vector<RecentlyClosedSessionUnit> m_closed_units;
    // Only the worker uses this.
    u64 m_told_closed_units_revision { 0 };

    bool const m_is_persistent;
    u32 const m_consecutive_unclean_exits;
    bool const m_follows_restart;
    Vector<RestoredSessionWindow> m_launch_plan;
};

}
