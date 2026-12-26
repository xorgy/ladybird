/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/AtomicRefCounted.h>
#include <AK/Function.h>
#include <AK/Optional.h>
#include <AK/RefPtr.h>
#include <AK/TemporaryChange.h>
#include <AK/Time.h>
#include <AK/WeakPtr.h>
#include <AK/Weakable.h>
#include <LibCore/Timer.h>
#include <LibDatabase/Database.h>
#include <LibDatabase/Worker.h>

namespace WebView {

static constexpr auto default_store_save_delay = AK::Duration::from_seconds(30);

// Saves the changes of a store that is kept in memory and whose items expire. What changed is written together a while
// later, by the worker, so that the event loop does not wait for the disk. The connection to the database then belongs to
// the worker. Without one, this writes where it is.
//
// The timer runs only until the changes are saved or the next item expires, so a store in which nothing happens wakes
// nobody and writes nothing.
template<typename Items>
class StoreSaver : public Weakable<StoreSaver<Items>> {
    AK_MAKE_NONCOPYABLE(StoreSaver);
    AK_MAKE_NONMOVABLE(StoreSaver);

public:
    AK_ALLOC_WITH_KMALLOC;

    struct Changes {
        Items items;
        // Whether rows that expired by now have to go. This includes those of items that were saved as expired.
        bool has_expired { false };
        UnixDateTime now;
    };

    struct Store {
        // Removes what expired from memory, and hands over what changed since.
        Function<Changes()> take_changes;
        // Takes back what could not be written, except where it changed again.
        Function<void(Items)> restore_changes;
        Function<Optional<UnixDateTime>()> next_expiry;
        // Runs within a transaction, on the worker.
        Function<ErrorOr<void>(Changes const&)> write;
    };

    StoreSaver(StringView name, Database::Database& database, Database::Worker* worker, Store store, AK::Duration delay = default_store_save_delay)
        : m_name(name)
        , m_database(database)
        , m_worker(worker)
        , m_store(move(store))
        , m_delay(delay)
    {
        schedule_for_next_expiry();
    }

    // The store has to call finish() first.
    ~StoreSaver() { VERIFY(m_is_finished); }

    void did_change()
    {
        // NB: Handing changes over may remove what expired, which goes along with them.
        if (m_is_taking)
            return;
        m_has_changes = true;
        schedule(m_delay);
    }

    // Does not leave what the user asked to be removed in the database until the next save, which a crash may prevent.
    void save_now()
    {
        if (m_is_finished)
            return;
        // NB: What is being written may still have what was removed, so this comes right after it.
        if (m_saving) {
            m_saves_again_at_once = true;
            return;
        }
        if (m_timer)
            m_timer->stop();
        save();
    }

    // Writes what is left, and waits for it.
    void finish()
    {
        m_is_finished = true;
        if (m_timer)
            m_timer->stop();
        if (m_worker)
            m_worker->finish();
        VERIFY(!m_saving);
        auto changes = take_changes();
        if (is_empty(changes))
            return;
        if (auto result = m_database->transaction([&] { return m_store.write(changes); }); result.is_error())
            warnln("Failed to save {}: {}", m_name, result.error());
    }

private:
    struct Saving : public AtomicRefCounted<Saving> {
        explicit Saving(Changes changes)
            : changes(move(changes))
        {
        }
        Changes changes;
    };

    static bool is_empty(Changes const& changes) { return changes.items.is_empty() && !changes.has_expired; }

    Changes take_changes()
    {
        TemporaryChange is_taking { m_is_taking, true };
        auto changes = m_store.take_changes();
        changes.has_expired |= exchange(m_has_expired, false);
        m_has_changes = false;
        return changes;
    }

    void schedule(AK::Duration delay)
    {
        if (m_saving || m_is_finished)
            return;
        auto fires_at = MonotonicTime::now() + delay;
        if (!m_timer)
            m_timer = Core::Timer::create_single_shot(delay, [this] { save(); });
        else if (m_timer->is_active() && m_fires_at <= fires_at)
            return;
        m_fires_at = fires_at;
        m_timer->restart(delay);
    }

    void schedule_for_next_expiry()
    {
        auto expiry = m_store.next_expiry();
        if (!expiry.has_value())
            return;
        // NB: A clock that is set makes this early or late, and a timer cannot wait for months.
        auto delay = *expiry - UnixDateTime::now() + AK::Duration::from_milliseconds(1);
        schedule(clamp(delay, m_delay, AK::Duration::from_seconds(7 * 24 * 60 * 60)));
    }

    void save()
    {
        auto changes = take_changes();
        if (is_empty(changes)) {
            schedule_for_next_expiry();
            return;
        }
        m_saving = adopt_ref(*new Saving(move(changes)));
        auto write = [this, saving = m_saving.ptr()] { return m_store.write(saving->changes); };
        if (!m_worker) {
            did_save(m_database->transaction(move(write)));
            return;
        }
        // NB: The items are small, and a size that is guessed is enough to bound them.
        m_worker->write(m_database, m_saving->changes.items.size() * 512, move(write), [weak_this = this->template make_weak_ptr<StoreSaver>()](ErrorOr<void> result) {
            if (weak_this)
                weak_this->did_save(move(result));
        });
    }

    void did_save(ErrorOr<void> result)
    {
        auto saving = move(m_saving);
        if (!saving)
            return;
        if (result.is_error()) {
            // The next save tries again.
            dbgln("Failed to save {}: {}", m_name, result.error());
            m_has_expired |= saving->changes.has_expired;
            m_has_changes = true;
            m_store.restore_changes(move(saving->changes.items));
        }
        if (exchange(m_saves_again_at_once, false))
            save_now();
        else if (m_has_changes)
            schedule(m_delay);
        else
            schedule_for_next_expiry();
    }

    StringView m_name;
    NonnullRefPtr<Database::Database> m_database;
    RefPtr<Database::Worker> m_worker;
    Store m_store;
    AK::Duration m_delay;

    RefPtr<Core::Timer> m_timer;
    MonotonicTime m_fires_at { MonotonicTime::now() };
    // What the worker writes now.
    RefPtr<Saving> m_saving;
    bool m_has_changes { false };
    bool m_is_taking { false };
    bool m_saves_again_at_once { false };
    bool m_has_expired { false };
    bool m_is_finished { false };
};

}
