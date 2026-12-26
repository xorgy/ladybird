/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <LibFetch/ServiceWorker/FetchEventTypes.h>
#include <LibWebView/ServiceWorkerCaches.h>

namespace WebView {

using namespace Web::ServiceWorker;

ServiceWorkerCaches::~ServiceWorkerCaches()
{
    finish();
}

void ServiceWorkerCaches::use_store(ServiceWorkerCacheStore& store, RefPtr<Database::WorkerPool> pool)
{
    VERIFY(!m_store);
    m_store = &store;
    m_pool = move(pool);
    if (!m_pool) {
        m_storage.load_stored_caches(store);
        return;
    }
    // NB: This has the numbers in use counted, and removes the lists without a name before any partition is open, which
    //     may have some that its clients still use.
    ServiceWorkerCacheStorage everything { m_numbers };
    everything.load_stored_caches(store);
}

ServiceWorkerCaches::Partition& ServiceWorkerCaches::partition_for(ServiceWorkerPartition const& key)
{
    VERIFY(m_pool);
    ++m_use_count;
    for (auto& partition : m_partitions) {
        if (partition->partition == key) {
            partition->last_use = m_use_count;
            return *partition;
        }
    }
    close_partitions_without_clients();
    m_partitions.append(make<Partition>(key, Database::Worker::create_in(*m_pool), ServiceWorkerCacheStorage { m_numbers }));
    m_partitions.last()->worker->set_name("Cache API"sv);
    m_partitions.last()->last_use = m_use_count;
    return *m_partitions.last();
}

// NB: This runs on the partition's worker, or once that has finished.
ServiceWorkerCacheStorage& ServiceWorkerCaches::open(Partition& partition, ServiceWorkerCacheStore const& store)
{
    if (partition.is_open)
        return partition.storage;
    partition.is_open = true;
    if (auto own_store = store.open_another(); own_store.is_error()) {
        warnln("Unable to open the stored caches of a site, which keeps its caches in memory: {}", own_store.error());
    } else {
        partition.store = own_store.release_value();
        partition.storage.load_stored_caches_of(*partition.store, [&](ServiceWorkerPartition const& candidate) { return candidate == partition.partition; });
    }
    return partition.storage;
}

void ServiceWorkerCaches::close_partitions_without_clients()
{
    while (true) {
        size_t count = 0;
        Optional<size_t> oldest;
        for (size_t i = 0; i < m_partitions.size(); ++i) {
            auto const& partition = *m_partitions[i];
            if (!partition.clients.is_empty() || !partition.worker->is_idle())
                continue;
            ++count;
            if (!oldest.has_value() || partition.last_use < m_partitions[*oldest]->last_use)
                oldest = i;
        }
        if (count < open_partitions_without_clients)
            return;
        // NB: Everything is written, so the partition can be opened again at once. The worker frees what it had, and goes as
        //     this thread hears of it.
        auto partition = m_partitions.take(*oldest);
        auto* on_worker = partition.ptr();
        partition->worker->run(
            0,
            [on_worker]() -> ErrorOr<void> {
                on_worker->storage = ServiceWorkerCacheStorage {};
                on_worker->store = nullptr;
                return {};
            },
            [partition = move(partition)](ErrorOr<void>) { }, Database::Worker::Importance::Required);
    }
}

// What a request keeps in memory until it is done. Only one that writes responses has much.
static size_t size_of_bodies(CacheStorageRequest const& request)
{
    auto const* batch = request.operation.get_pointer<CacheBatchRequest>();
    if (!batch)
        return 0;
    size_t size = 0;
    for (auto const& operation : batch->operations) {
        if (operation.response.has_value() && operation.response->body.has_value())
            size += operation.response->body->size();
    }
    return size;
}

void ServiceWorkerCaches::perform(ServiceWorkerPartition const& key, Web::HTML::EnvironmentId const& client, CacheStorageRequest request, Function<void(CacheStorageResult)> on_result)
{
    if (!m_pool) {
        on_result(m_storage.perform(key, client, request));
        return;
    }
    auto& partition = partition_for(key);
    if (!partition.clients.contains_slow(client))
        partition.clients.append(client);
    auto size = size_of_bodies(request);
    Database::compute_on<CacheStorageResult>(
        partition.worker, size,
        [&partition, &store = *m_store, client, request = move(request)] {
            return open(partition, store).perform(partition.partition, client, request);
        },
        [on_result = move(on_result)](ErrorOr<CacheStorageResult> result) {
            // NB: More waits to be written than there is memory for, which is as good as a full disk to the site.
            on_result(result.is_error() ? CacheStorageResult { CacheStorageError::QuotaExceededError } : result.release_value());
        },
        size ? Database::Worker::Importance::Refusable : Database::Worker::Importance::Required);
}

void ServiceWorkerCaches::client_was_discarded(Web::HTML::EnvironmentId const& client)
{
    if (!m_pool) {
        m_storage.client_was_discarded(client);
        return;
    }
    for (auto& partition : m_partitions) {
        if (!partition->clients.remove_first_matching([&](auto const& candidate) { return candidate == client; }))
            continue;
        partition->worker->run(
            0, [&partition = *partition, client]() -> ErrorOr<void> {
                partition.storage.client_was_discarded(client);
                return {};
            },
            {}, Database::Worker::Importance::Required);
    }
}

void ServiceWorkerCaches::client_released_cache_objects(Web::HTML::EnvironmentId const& client, Vector<CacheId> caches)
{
    if (!m_pool) {
        m_storage.client_released_cache_objects(client, caches);
        return;
    }
    // NB: A cache that a partition does not have is passed over there.
    for (auto& partition : m_partitions) {
        if (!partition->clients.contains_slow(client))
            continue;
        partition->worker->run(
            0, [&partition = *partition, client, caches]() -> ErrorOr<void> {
                partition.storage.client_released_cache_objects(client, caches);
                return {};
            },
            {}, Database::Worker::Importance::Required);
    }
}

void ServiceWorkerCaches::usage(ServiceWorkerPartition const& key, Function<void(u64)> on_usage)
{
    if (!m_pool) {
        on_usage(m_storage.usage(key));
        return;
    }
    auto& partition = partition_for(key);
    Database::compute_on<u64>(
        partition.worker, 0,
        [&partition, &store = *m_store] { return open(partition, store).usage(partition.partition); },
        [on_usage = move(on_usage)](ErrorOr<u64> usage) { on_usage(usage.is_error() ? 0 : usage.value()); });
}

void ServiceWorkerCaches::remove_from_all(Function<void(ServiceWorkerCacheStorage&)> const& remove)
{
    if (!m_pool) {
        remove(m_storage);
        return;
    }
    finish();
    for (auto& partition : m_partitions) {
        if (partition->is_open)
            remove(partition->storage);
    }
    ServiceWorkerCacheStorage rest { m_numbers };
    rest.load_stored_caches_of(*m_store, [&](ServiceWorkerPartition const& candidate) {
        return !any_of(m_partitions, [&](auto const& partition) { return partition->is_open && partition->partition == candidate; });
    });
    remove(rest);
}

void ServiceWorkerCaches::remove_caches_of_partitions_matching(Function<bool(ServiceWorkerPartition const&)> const& matches)
{
    remove_from_all([&](auto& storage) { storage.remove_caches_of_partitions_matching(matches); });
}

void ServiceWorkerCaches::remove_caches_written_since(UnixDateTime since)
{
    remove_from_all([&](auto& storage) { storage.remove_caches_written_since(since); });
}

void ServiceWorkerCaches::reload_stored_caches_for_testing(Function<bool(ServiceWorkerPartition const&)> const& matches)
{
    if (!m_pool) {
        m_storage.reload_stored_caches_for_testing(matches);
        return;
    }
    finish();
    for (auto& partition : m_partitions) {
        if (partition->is_open)
            partition->storage.reload_stored_caches_for_testing(matches);
    }
}

Database::Worker* ServiceWorkerCaches::worker_for_testing(ServiceWorkerPartition const& key)
{
    return m_pool ? partition_for(key).worker.ptr() : nullptr;
}

void ServiceWorkerCaches::finish()
{
    for (auto& partition : m_partitions)
        partition->worker->finish();
}

}
