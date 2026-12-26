/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibWebView/BrowsingSession.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/IndexedDBStore.h>

namespace WebView {

IndexedDBRegistry& IndexedDBRegistry::the()
{
    static auto* registry = new IndexedDBRegistry;
    return *registry;
}

// NB: This runs where the backend works.
Web::IndexedDB::Backend& IndexedDBRegistry::StorageKeyBackend::open()
{
    if (backend)
        return *backend;
    auto* store = session_store;
    if (worker && store) {
        if (auto another = store->open_another(); another.is_error()) {
            warnln("Unable to open the IndexedDB databases of {}, which are kept in memory: {}", storage_key, another.error());
            store = nullptr;
        } else {
            own_store = another.release_value();
            store = own_store;
        }
    }
    backend = store ? make<Web::IndexedDB::Backend>(*store) : make<Web::IndexedDB::Backend>();
    return *backend;
}

void IndexedDBRegistry::StorageKeyBackend::account_for_memory()
{
    auto now = backend->usage(storage_key);
    auto before = exchange(bytes, now);
    auto all = memory_use->bytes.fetch_add(now - before) + now - before;
    auto of_others = all - min(all, now);
    auto limit = Web::IndexedDB::Backend::session_limit();
    backend->set_session_limit(limit - min(limit, of_others));
}

IndexedDBRegistry::StorageKeyBackend& IndexedDBRegistry::backend_for(BrowsingSession& session, String const& storage_key)
{
    auto& backends = *m_sessions.ensure(session.id(), [] { return make<SessionBackends>(); });
    if (auto backend = backends.by_storage_key.get(storage_key); backend.has_value()) {
        (*backend)->last_use = ++m_use_count;
        return **backend;
    }
    auto* store = session.indexed_db_store.ptr();
    if (store)
        close_backends_without_clients(backends);
    auto worker = store && session.storage_pool ? RefPtr { Database::Worker::create_in(*session.storage_pool) } : nullptr;
    if (worker)
        worker->set_name("IndexedDB"sv);
    auto backend = make<StorageKeyBackend>(storage_key, backends.memory_use, move(worker), store);
    backend->last_use = ++m_use_count;
    auto& result = *backend;
    backends.by_storage_key.set(storage_key, move(backend));
    return result;
}

// NB: A client's session made its backend when the client connected, and keeps it for as long as the client is there.
IndexedDBRegistry::StorageKeyBackend& IndexedDBRegistry::backend_of_client(Client const& client)
{
    return *m_sessions.get(client.session_id).value()->by_storage_key.get(client.storage_key).value();
}

void IndexedDBRegistry::close_backends_without_clients(SessionBackends& backends)
{
    while (true) {
        size_t count = 0;
        StorageKeyBackend* oldest = nullptr;
        for (auto& [storage_key, backend] : backends.by_storage_key) {
            if (backend->client_count > 0 || (backend->worker && !backend->worker->is_idle()))
                continue;
            ++count;
            if (!oldest || backend->last_use < oldest->last_use)
                oldest = backend;
        }
        if (count < open_backends_without_clients)
            return;
        auto storage_key = oldest->storage_key;
        auto closing = backends.by_storage_key.take(storage_key).release_value();
        // NB: Everything is written, so the databases can be opened again at once.
        auto* on_worker = closing.ptr();
        auto close = [on_worker]() -> ErrorOr<void> {
            on_worker->backend = nullptr;
            on_worker->own_store = nullptr;
            on_worker->memory_use->bytes.fetch_sub(on_worker->bytes);
            return {};
        };
        if (auto* worker = closing->worker.ptr())
            worker->run(0, move(close), [closing = move(closing)](ErrorOr<void>) { }, Database::Worker::Importance::Required);
        else
            MUST(close());
    }
}

template<typename Result>
void IndexedDBRegistry::with_backend(StorageKeyBackend& storage_key_backend, size_t bytes, Function<Result(Web::IndexedDB::Backend&)> steps, Function<void(Result)> on_complete)
{
    struct Outcome {
        Result result;
        Vector<Events> events;
    };
    // NB: This is never turned away: An agent waits for what comes of its requests.
    Database::compute_on<Outcome>(
        storage_key_backend.worker, bytes,
        [&storage_key_backend, steps = move(steps)]() mutable -> Outcome {
            auto& backend = storage_key_backend.open();
            storage_key_backend.account_for_memory();
            Outcome outcome { .result = steps(backend), .events = {} };
            storage_key_backend.account_for_memory();
            backend.take_events([&](u64 client_id, ReadonlyBytes bytes) {
                outcome.events.append({ client_id, MUST(ByteBuffer::copy(bytes)) });
            });
            return outcome;
        },
        [this, on_complete = move(on_complete)](ErrorOr<Outcome> result) mutable {
            auto outcome = result.release_value();
            deliver(move(outcome.events));
            on_complete(move(outcome.result));
        });
}

void IndexedDBRegistry::deliver(Vector<Events> events)
{
    for (auto& [client_id, bytes] : events) {
        auto client = m_clients.get(client_id);
        if (!client.has_value())
            continue;
        // NB: The backend handed these events over for good, so they can't be dropped: The client's requests would
        //     wait for them forever.
        client->owner->indexed_db_events(client_id, move(bytes));
    }
}

Optional<u64> IndexedDBRegistry::connect(BrowsingSession& session, String const& storage_key, IndexedDBClientOwner& owner)
{
    auto client_id = ++m_next_client_id;
    m_clients.set(client_id, { session.id(), storage_key, &owner });
    auto& backend = backend_for(session, storage_key);
    ++backend.client_count;
    with_backend<Empty>(
        backend, 0, [client_id, storage_key](auto& backend) {
            backend.connect_client(client_id, storage_key);
            return Empty {}; },
        [](Empty) { });
    return client_id;
}

bool IndexedDBRegistry::handle_request(IndexedDBClientOwner& owner, u64 client_id, ByteBuffer request)
{
    auto client = m_clients.get(client_id);
    // NB: A request can trail a client that its process just disconnected; only another process's client is a lie.
    if (!client.has_value())
        return true;
    if (client->owner != &owner)
        return false;
    with_backend<bool>(
        backend_of_client(*client), request.size(),
        [client_id, request = move(request)](auto& backend) { return backend.handle_request(client_id, request.bytes()); },
        [this, client_id](bool decoded) {
            if (decoded)
                return;
            if (auto client = m_clients.get(client_id); client.has_value())
                client->owner->indexed_db_request_was_malformed();
        });
    return true;
}

void IndexedDBRegistry::inspect(IndexedDBClientOwner& owner, u64 client_id, ByteBuffer inspection, Function<void(Optional<ByteBuffer>)> on_answer)
{
    auto client = m_clients.get(client_id);
    if (!client.has_value()) {
        on_answer(ByteBuffer {});
        return;
    }
    if (client->owner != &owner) {
        on_answer({});
        return;
    }
    with_backend<Optional<ByteBuffer>>(
        backend_of_client(*client), 0,
        [client_id, inspection = move(inspection)](auto& backend) { return backend.inspect(client_id, inspection.bytes()); },
        move(on_answer));
}

void IndexedDBRegistry::disconnect(IndexedDBClientOwner& owner, u64 client_id)
{
    auto client = m_clients.get(client_id);
    if (!client.has_value() || client->owner != &owner)
        return;
    // NB: The client is a reference into the table, so its backend is found before the entry goes.
    auto& backend = backend_of_client(*client);
    m_clients.remove(client_id);
    --backend.client_count;
    with_backend<Empty>(
        backend, 0, [client_id](auto& backend) {
            backend.disconnect_client(client_id);
            return Empty {}; },
        [](Empty) { });
}

void IndexedDBRegistry::remove_owner(IndexedDBClientOwner& owner)
{
    Vector<u64> client_ids;
    for (auto const& [client_id, client] : m_clients) {
        if (client.owner == &owner)
            client_ids.append(client_id);
    }
    for (auto client_id : client_ids)
        disconnect(owner, client_id);
}

void IndexedDBRegistry::remove_session(u64 session_id)
{
    m_clients.remove_all_matching([&](auto, auto const& client) { return client.session_id == session_id; });
    // NB: The workers are done with the backends, and with the session's store that goes next, once they finished.
    if (auto backends = m_sessions.get(session_id); backends.has_value()) {
        for (auto& [storage_key, backend] : (*backends)->by_storage_key) {
            if (backend->worker)
                backend->worker->finish();
        }
    }
    m_sessions.remove(session_id);
}

void IndexedDBRegistry::finish(BrowsingSession& session)
{
    auto backends = m_sessions.get(session.id());
    if (!backends.has_value())
        return;
    for (auto& [storage_key, backend] : (*backends)->by_storage_key) {
        if (backend->worker)
            backend->worker->finish();
    }
}

Database::Worker* IndexedDBRegistry::worker_for_testing(BrowsingSession& session, String const& storage_key)
{
    return backend_for(session, storage_key).worker;
}

size_t IndexedDBRegistry::backend_count_for_testing(BrowsingSession const& session) const
{
    auto backends = m_sessions.get(session.id());
    return backends.has_value() ? (*backends)->by_storage_key.size() : 0;
}

void IndexedDBRegistry::usage(BrowsingSession& session, String const& storage_key, Function<void(u64)> on_usage)
{
    with_backend<u64>(
        backend_for(session, storage_key), 0, [storage_key](auto& backend) { return backend.usage(storage_key); }, move(on_usage));
}

void IndexedDBRegistry::clear_site_data_since(BrowsingSession& session, UnixDateTime since)
{
    finish(session);
    Vector<String> storage_keys;
    if (session.indexed_db_store)
        storage_keys = session.indexed_db_store->storage_keys_written_since(since);
    if (auto backends = m_sessions.get(session.id()); backends.has_value()) {
        for (auto& [key, backend] : (*backends)->by_storage_key) {
            if (!backend->backend)
                continue;
            for (auto& storage_key : backend->backend->storage_keys_written_since(since)) {
                if (!storage_keys.contains_slow(storage_key))
                    storage_keys.append(move(storage_key));
            }
        }
    }
    clear_storage_keys(session, storage_keys);
}

void IndexedDBRegistry::clear_site_data_of(BrowsingSession& session, String const& storage_key)
{
    finish(session);
    clear_storage_keys(session, { &storage_key, 1 });
}

// NB: The workers have finished, so their backends and stores are this thread's for now.
void IndexedDBRegistry::clear_storage_keys(BrowsingSession& session, ReadonlySpan<String> storage_keys)
{
    Vector<Events> events;
    for (auto const& storage_key : storage_keys) {
        // NB: A key that no agent used yet has no backend, and only rows from earlier runs.
        StorageKeyBackend* loaded = nullptr;
        if (auto backends = m_sessions.get(session.id()); backends.has_value()) {
            if (auto backend = (*backends)->by_storage_key.get(storage_key); backend.has_value() && (*backend)->backend)
                loaded = *backend;
        }
        // NB: A failure keeps the databases and their rows, so that these still match.
        if (loaded) {
            auto was_cleared = loaded->backend->clear_storage_key(storage_key);
            loaded->account_for_memory();
            loaded->backend->take_events([&](u64 client_id, ReadonlyBytes bytes) {
                events.append({ client_id, MUST(ByteBuffer::copy(bytes)) });
            });
            if (!was_cleared) {
                warnln("Unable to delete the IndexedDB databases of {} from the profile; they stay", storage_key);
                continue;
            }
        }
        if (session.indexed_db_store)
            session.indexed_db_store->delete_storage_key(storage_key);
    }
    deliver(move(events));
}

}
