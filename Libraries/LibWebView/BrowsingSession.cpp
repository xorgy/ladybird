/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/LexicalPath.h>
#include <LibCore/System.h>
#include <LibDatabase/Database.h>
#include <LibFetch/Fetch/Engine/FetchExecutor.h>
#include <LibFileSystem/FileSystem.h>
#include <LibWebView/Application.h>
#include <LibWebView/BlobURLStore.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/CookieJar.h>
#include <LibWebView/FileSystemStore.h>
#include <LibWebView/HSTSStore.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/IndexedDBStore.h>
#include <LibWebView/PermissionManager.h>
#include <LibWebView/RequestServerManager.h>
#include <LibWebView/ServiceWorkerCacheStore.h>
#include <LibWebView/ServiceWorkerRegistry.h>
#include <LibWebView/ServiceWorkerStore.h>
#include <LibWebView/StorageJar.h>

namespace WebView {

static u64 s_next_id { 1 };

BrowsingSession::BrowsingSession(IsPrivate is_private)
    : service_worker_registry(make<ServiceWorkerRegistry>(*this))
    , m_id(s_next_id++)
    , m_is_private(is_private)
{
}

bool BrowsingSession::may_start_download() const
{
    // A reset can replace the session before the old windows finish closing.
    return m_is_private == IsPrivate::No || Application::private_session_if_open().ptr() == this;
}

void BrowsingSession::remove_browsing_owner()
{
    VERIFY(m_browsing_owners);
    if (--m_browsing_owners || m_is_private == IsPrivate::No || !Application::is_initialized())
        return;

    m_browsing_has_ended = true;
    Application::the().private_browsing_did_end(*this);
}

BrowsingSession::~BrowsingSession()
{
    if (m_is_private == IsPrivate::Yes && Application::is_initialized()) {
        RequestServerManager::the().retire_session(*this);
        if (!m_browsing_has_ended)
            Application::the().private_browsing_did_end(*this);
    }
    if (fetch_executor)
        fetch_executor->shutdown();
    IndexedDBRegistry::the().remove_session(m_id);
}

NonnullRefPtr<BrowsingSession> BrowsingSession::create(IsPrivate is_private)
{
    auto session = adopt_ref(*new BrowsingSession(is_private));

    if (is_private == IsPrivate::Yes) {
        session->cookie_jar = CookieJar::create(IsPrivate::Yes);
        session->storage_jar = StorageJar::create();
        session->blob_url_store = make<BlobURLStore>();
        if (auto store = FileSystemStore::create_temporary(); store.is_error())
            warnln("Unable to create a file system store for a private session: {}", store.error());
        else
            session->file_system_store = store.release_value();
        session->hsts_store = HSTSStore::create();
    }

    return session;
}

void BrowsingSession::open_site_stores(ByteString const& directory, Database::Database& browsing_database, i32 busy_timeout_in_milliseconds)
{
    // NB: A browser whose stores do not open, such as for a lock that another process holds, still starts. What they have
    //     stays as it is, and is there again the next time.
    if (auto result = open_indexed_db_store(directory, browsing_database, busy_timeout_in_milliseconds); result.is_error())
        warnln("Unable to open the stored IndexedDB databases, so those of this session will not be kept: {}", result.error());
    if (auto result = open_service_worker_stores(directory, browsing_database, busy_timeout_in_milliseconds); result.is_error())
        warnln("Unable to open the stored service workers, so the registrations and caches of this session will not be kept: {}", result.error());
}

// Moves the rows that the browsing database has of a store that has a database of its own now, unless a newer version left
// them. An older version that runs on the profile again finds its tables empty, and what it leaves there is deleted.
static ErrorOr<void> take_rows_from_browsing_database(Database::Database& new_database, Database::Database& browsing_database, ReadonlySpan<StringView> tables, ErrorOr<Database::MigrationOutcome> (*migrate_schema)(Database::Database&, Database::MigrationMode))
{
    if (!TRY(browsing_database.table_exists(tables.first())))
        return {};
    if (TRY(migrate_schema(browsing_database, Database::MigrationMode::Apply)) != Database::MigrationOutcome::Success)
        return {};
    return new_database.take_rows_from(browsing_database, tables);
}

ErrorOr<void> BrowsingSession::open_indexed_db_store(ByteString const& directory, Database::Database& browsing_database, i32 busy_timeout_in_milliseconds)
{
    auto database = TRY(Database::Database::create(directory, "IndexedDB"sv, { .busy_timeout_in_milliseconds = busy_timeout_in_milliseconds }));
    if (TRY(IndexedDBStore::migrate_schema(database)) != Database::MigrationOutcome::Success) {
        warnln("The IndexedDB databases were created by a newer Ladybird version, so those of this session will not be kept");
        return {};
    }
    static constexpr Array tables { "IndexedDBDatabases"sv, "IndexedDBRecords"sv };
    TRY(take_rows_from_browsing_database(database, browsing_database, tables, IndexedDBStore::migrate_schema));
    indexed_db_store = TRY(IndexedDBStore::create(database));
    return {};
}

ErrorOr<void> BrowsingSession::open_service_worker_stores(ByteString const& directory, Database::Database& browsing_database, i32 busy_timeout_in_milliseconds)
{
    auto database = TRY(Database::Database::create(directory, "ServiceWorkers"sv, { .busy_timeout_in_milliseconds = busy_timeout_in_milliseconds }));
    if (TRY(ServiceWorkerStore::migrate_schema(database)) != Database::MigrationOutcome::Success) {
        warnln("The service workers were created by a newer Ladybird version, so the registrations and caches of this session will not be kept");
        return {};
    }

    // NB: The bodies move with the rows. An older version deletes every body that its own rows do not name.
    auto file_directory = LexicalPath::join(directory, "ServiceWorkerFiles"sv).string();
    auto directory_of_older_versions = LexicalPath::join(directory, "ServiceWorkers"sv).string();
    if (FileSystem::exists(directory_of_older_versions)) {
        if (!FileSystem::exists(file_directory))
            TRY(Core::System::rename(directory_of_older_versions, file_directory));
        else
            (void)FileSystem::remove(directory_of_older_versions, FileSystem::RecursionMode::Allowed);
    }
    static constexpr Array tables { "ServiceWorkerRegistrations"sv, "ServiceWorkers"sv, "ServiceWorkerScriptResources"sv, "ServiceWorkerCaches"sv, "ServiceWorkerCacheItems"sv };
    TRY(take_rows_from_browsing_database(database, browsing_database, tables, ServiceWorkerStore::migrate_schema));

    // NB: Everything that can fail comes before the session has any of it.
    auto cache_store = TRY(ServiceWorkerCacheStore::create(database, file_directory));
    auto store = TRY(ServiceWorkerStore::create(database, file_directory));
    OwnPtr<ServiceWorkerStore> store_of_worker;
    if (storage_pool) {
        // NB: The registrations are written by a worker, over a connection that is not the one of all caches.
        auto worker_database = TRY(Database::Database::create(directory, "ServiceWorkers"sv, { .busy_timeout_in_milliseconds = busy_timeout_in_milliseconds }));
        store_of_worker = TRY(ServiceWorkerStore::create(worker_database, file_directory));
    }

    service_worker_cache_store = move(cache_store);
    service_worker_store = move(store);
    service_worker_registry->load_stored_registrations();
    if (store_of_worker) {
        service_worker_reader = service_worker_store.release_nonnull();
        service_worker_store = move(store_of_worker);
        auto worker = Database::Worker::create_in(*storage_pool);
        worker->set_name("service worker registrations"sv);
        service_worker_registry->set_storage_worker(move(worker));
    }
    service_worker_registry->load_stored_caches();
    return {};
}

}
