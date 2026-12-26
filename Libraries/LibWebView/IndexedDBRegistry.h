/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Atomic.h>
#include <AK/AtomicRefCounted.h>
#include <AK/ByteBuffer.h>
#include <AK/HashMap.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/Optional.h>
#include <AK/OwnPtr.h>
#include <AK/String.h>
#include <AK/Time.h>
#include <AK/kmalloc.h>
#include <LibDatabase/Worker.h>
#include <LibWebCommon/IndexedDB/Backend.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>
#include <LibWebView/IndexedDBStore.h>

namespace WebView {

class WEBVIEW_API IndexedDBClientOwner {
public:
    virtual ~IndexedDBClientOwner() = default;

    virtual void indexed_db_events(u64 client_id, ByteBuffer events) = 0;
    // A request that IndexedDBRegistry::handle_request() took turned out not to decode.
    virtual void indexed_db_request_was_malformed() = 0;
};

// Each storage key has a backend. Where a session keeps its databases, each of them works on a worker of its own, over a
// connection of its own, so that what a page waits for, such as a commit that has to reach the disk, holds up neither the
// event loop nor what another site reads. SQLite has the commits of all sites take turns.
//
// Hub binds clients to storage keys derived from their environments; agents can't choose a storage key.
class WEBVIEW_API IndexedDBRegistry {
public:
    AK_ALLOC_WITH_KMALLOC;

    static IndexedDBRegistry& the();

    Optional<u64> connect(BrowsingSession&, String const& storage_key, IndexedDBClientOwner&);

    // Returns false for a request to another process's client, which marks the process that sent it as misbehaving. The
    // owner hears later of one that doesn't decode.
    bool handle_request(IndexedDBClientOwner&, u64 client_id, ByteBuffer request);

    // Answers what the developer tools ask of a client's databases, with none for a question that is for another process's
    // client, or doesn't decode.
    void inspect(IndexedDBClientOwner&, u64 client_id, ByteBuffer inspection, Function<void(Optional<ByteBuffer>)> on_answer);

    void disconnect(IndexedDBClientOwner&, u64 client_id);
    void remove_owner(IndexedDBClientOwner&);
    void remove_session(u64 session_id);

    // These wait for all workers of the session, so they are for what the user asks for.
    void clear_site_data_since(BrowsingSession&, UnixDateTime);
    void clear_site_data_of(BrowsingSession&, String const& storage_key);
    // Waits until every request is done, which leaves the session's store to this thread until the next one.
    void finish(BrowsingSession&);
    // The worker of a storage key, whose backend this makes if there is none yet.
    Database::Worker* worker_for_testing(BrowsingSession&, String const& storage_key);
    size_t backend_count_for_testing(BrowsingSession const&) const;

    void usage(BrowsingSession&, String const& storage_key, Function<void(u64)> on_usage);

private:
    IndexedDBRegistry() = default;

    struct Client {
        u64 session_id { 0 };
        String storage_key;
        IndexedDBClientOwner* owner { nullptr };
    };

    struct Events {
        u64 client_id { 0 };
        ByteBuffer bytes;
    };

    // What the backends of a session take in memory together, which its limit is for.
    struct MemoryUse : public AtomicRefCounted<MemoryUse> {
        Atomic<u64> bytes { 0 };
    };

    // NB: Where there is a worker, only it touches the store and the backend, unless it has finished.
    struct StorageKeyBackend {
        AK_ALLOC_WITH_KMALLOC;

        String storage_key;
        NonnullRefPtr<MemoryUse> memory_use;
        // None where the event loop does the work.
        RefPtr<Database::Worker> worker;
        // The session's, which another is opened after for a worker.
        IndexedDBStore* session_store { nullptr };
        OwnPtr<IndexedDBStore> own_store {};
        OwnPtr<Web::IndexedDB::Backend> backend {};
        u64 bytes { 0 };

        // These belong to the event loop.
        size_t client_count { 0 };
        u64 last_use { 0 };

        Web::IndexedDB::Backend& open();
        void account_for_memory();
    };

    struct SessionBackends {
        AK_ALLOC_WITH_KMALLOC;

        NonnullRefPtr<MemoryUse> memory_use { adopt_ref(*new MemoryUse) };
        HashMap<String, NonnullOwnPtr<StorageKeyBackend>> by_storage_key {};
    };

    // Of the backends whose databases are kept, only this many stay without a client: each takes a connection and all
    // records of its storage key.
    static constexpr size_t open_backends_without_clients = 8;

    StorageKeyBackend& backend_for(BrowsingSession&, String const& storage_key);
    StorageKeyBackend& backend_of_client(Client const&);
    void close_backends_without_clients(SessionBackends&);

    // Has the backend do something, and delivers the events that come of it, before `on_complete` is told the result.
    template<typename Result>
    void with_backend(StorageKeyBackend&, size_t bytes, Function<Result(Web::IndexedDB::Backend&)>, Function<void(Result)> on_complete);
    void deliver(Vector<Events>);
    void clear_storage_keys(BrowsingSession&, ReadonlySpan<String> storage_keys);

    HashMap<u64, NonnullOwnPtr<SessionBackends>> m_sessions;
    HashMap<u64, Client> m_clients;
    u64 m_use_count { 0 };
    u64 m_next_client_id { 0 };
};

}
