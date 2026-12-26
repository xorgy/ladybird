/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteString.h>
#include <AK/HashMap.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/OwnPtr.h>
#include <AK/RefCounted.h>
#include <AK/RefPtr.h>
#include <AK/Time.h>
#include <AK/Types.h>
#include <AK/Vector.h>
#include <AK/Weakable.h>
#include <LibDatabase/Worker.h>
#include <LibRequests/CertificateError.h>
#include <LibWebView/AuthenticationStore.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>

namespace Web::Fetch::Engine {

class FetchExecutor;

}

namespace WebView {

enum class IsPrivate : u8 {
    No,
    Yes,
};

// A private session stops accepting new views when its last view and content process go away.
// Downloads already in progress may still need its RequestServers and cookies to finish.
class WEBVIEW_API BrowsingSession
    : public RefCounted<BrowsingSession>
    , public Weakable<BrowsingSession> {
public:
    static NonnullRefPtr<BrowsingSession> create(IsPrivate);
    ~BrowsingSession();

    IsPrivate is_private() const { return m_is_private; }

    void add_browsing_owner() { ++m_browsing_owners; }
    void remove_browsing_owner();
    bool may_start_download() const;
    bool browsing_has_ended() const { return m_browsing_has_ended; }

    // Opens what sites keep in the IndexedDB databases and caches of the profile, and moves there what an older version
    // left in the browsing database. Stores that do not open leave the session without them, so it keeps that in memory.
    void open_site_stores(ByteString const& directory, Database::Database& browsing_database, i32 busy_timeout_in_milliseconds = Database::Worker::busy_timeout_in_milliseconds);

    // No two sessions of the application share an ID.
    u64 id() const { return m_id; }

    // NB: Null for the ordinary session until Application fills these in during startup.
    OwnPtr<CookieJar> cookie_jar;
    OwnPtr<StorageJar> storage_jar;
    OwnPtr<IndexedDBStore> indexed_db_store;
    OwnPtr<BlobURLStore> blob_url_store;
    // NB: Null if the store could not be created, which leaves the session without an origin private file system.
    OwnPtr<FileSystemStore> file_system_store;
    OwnPtr<HSTSStore> hsts_store;
    AuthenticationStore authentication_store;
    // NB: Where the service worker registry was given a worker, that uses this store from then on, and nothing else may. The
    //     reader is over a connection of the event loop's own, for the scripts of a service worker that starts.
    OwnPtr<ServiceWorkerStore> service_worker_store;
    OwnPtr<ServiceWorkerStore> service_worker_reader;
    // NB: The session's caches have stores of their own over the same rows where there is a pool. This one is for all of
    //     them at once, while those are idle.
    OwnPtr<ServiceWorkerCacheStore> service_worker_cache_store;
    // The threads for what each site keeps, none where that is not kept or is only read by the event loop.
    RefPtr<Database::WorkerPool> storage_pool;
    OwnPtr<PermissionManager> permission_manager;
    RefPtr<Web::Fetch::Engine::FetchExecutor> fetch_executor;

    struct CertificateException {
        ByteString host;
        u16 port { 0 };
        ByteString fingerprint;
        // Trust covers only the errors the user reviewed.
        Requests::CertificateError errors { Requests::CertificateError::None };
        // RequestServer's description of unnamed errors.
        ByteString error_details;

        bool operator==(CertificateException const&) const = default;
    };

    // Keep recent rejections until their warnings arrive, so users can only trust certificates actually presented.
    struct RejectedCertificate {
        CertificateException certificate;
        MonotonicTime rejected_at;
    };
    HashMap<ByteString, Vector<RejectedCertificate>> rejected_certificates;

    // Every RequestServer of the session accepts these, including those launched after the user trusted them.
    Vector<CertificateException> trusted_certificates;
    NonnullOwnPtr<ServiceWorkerRegistry> service_worker_registry;

private:
    explicit BrowsingSession(IsPrivate);

    ErrorOr<void> open_indexed_db_store(ByteString const& directory, Database::Database& browsing_database, i32 busy_timeout_in_milliseconds);
    ErrorOr<void> open_service_worker_stores(ByteString const& directory, Database::Database& browsing_database, i32 busy_timeout_in_milliseconds);

    size_t m_browsing_owners { 0 };
    bool m_browsing_has_ended { false };
    u64 m_id { 0 };
    IsPrivate m_is_private { IsPrivate::No };
};

}
