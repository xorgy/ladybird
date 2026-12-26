/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/OwnPtr.h>
#include <AK/Vector.h>
#include <LibDatabase/Worker.h>
#include <LibWebView/Export.h>
#include <LibWebView/ServiceWorkerCacheStorage.h>
#include <LibWebView/ServiceWorkerCacheStore.h>

namespace WebView {

// The caches of a browsing session as the browser's event loop uses them. Where they are kept in files, each partition
// has a worker with a connection of its own, so that what one site does with its caches waits for that of no other site,
// and holds up nothing else. The operations of a partition run in order.
class WEBVIEW_API ServiceWorkerCaches {
    AK_MAKE_NONCOPYABLE(ServiceWorkerCaches);
    AK_MAKE_NONMOVABLE(ServiceWorkerCaches);

public:
    ServiceWorkerCaches() = default;
    ~ServiceWorkerCaches();

    // Takes up what the store has. Without a pool, everything runs on the event loop from here on, over this store.
    void use_store(ServiceWorkerCacheStore&, RefPtr<Database::WorkerPool>);

    void perform(ServiceWorkerPartition const&, Web::HTML::EnvironmentId const& client, Web::ServiceWorker::CacheStorageRequest, Function<void(Web::ServiceWorker::CacheStorageResult)> on_result);
    void client_was_discarded(Web::HTML::EnvironmentId const& client);
    void client_released_cache_objects(Web::HTML::EnvironmentId const& client, Vector<Web::ServiceWorker::CacheId>);
    void usage(ServiceWorkerPartition const&, Function<void(u64)> on_usage);

    // These wait for all workers, so they are for what the user asks for.
    void remove_caches_of_partitions_matching(Function<bool(ServiceWorkerPartition const&)> const& matches);
    void remove_caches_written_since(UnixDateTime);
    void reload_stored_caches_for_testing(Function<bool(ServiceWorkerPartition const&)> const& matches);
    // Waits until every operation is done, which leaves the store to this thread until the next one.
    void finish();

    // The worker of a partition, which this makes if there is none yet.
    Database::Worker* worker_for_testing(ServiceWorkerPartition const&);
    size_t open_partition_count_for_testing() const { return m_partitions.size(); }

private:
    // NB: Only the worker touches the store and the storage, unless it has finished.
    struct Partition {
        AK_ALLOC_WITH_KMALLOC;

        ServiceWorkerPartition partition;
        NonnullRefPtr<Database::Worker> worker;
        ServiceWorkerCacheStorage storage;
        OwnPtr<ServiceWorkerCacheStore> store {};
        bool is_open { false };

        // The clients that used the partition's caches and are still there. This belongs to the event loop.
        Vector<Web::HTML::EnvironmentId> clients {};
        u64 last_use { 0 };
    };

    // What closes only once more partitions than this have no client: each takes a connection and what it has loaded.
    static constexpr size_t open_partitions_without_clients = 8;

    Partition& partition_for(ServiceWorkerPartition const&);
    static ServiceWorkerCacheStorage& open(Partition&, ServiceWorkerCacheStore const& store);
    void close_partitions_without_clients();
    // Removes from the storages of open partitions, and from what the store has of the others. All workers have finished.
    void remove_from_all(Function<void(ServiceWorkerCacheStorage&)> const& remove);

    ServiceWorkerCacheStore* m_store { nullptr };
    RefPtr<Database::WorkerPool> m_pool;
    NonnullRefPtr<ServiceWorkerCacheStorage::Numbers> m_numbers { adopt_ref(*new ServiceWorkerCacheStorage::Numbers) };
    Vector<NonnullOwnPtr<Partition>> m_partitions;
    u64 m_use_count { 0 };

    // All partitions, where there is no pool.
    ServiceWorkerCacheStorage m_storage { m_numbers };
};

}
