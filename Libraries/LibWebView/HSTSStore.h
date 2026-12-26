/*
 * Copyright (c) 2026, Luke Wilde <luke@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/OwnPtr.h>
#include <AK/String.h>
#include <AK/Time.h>
#include <LibDatabase/Forward.h>
#include <LibHTTP/HSTS/ParsedHSTSPolicy.h>
#include <LibWebView/Forward.h>
#include <LibWebView/StoreSaver.h>

namespace WebView {

class WEBVIEW_API HSTSStore {
public:
    AK_ALLOC_WITH_KMALLOC;

    static ErrorOr<Database::MigrationOutcome> migrate_schema(Database::Database&, Database::MigrationMode = Database::MigrationMode::Apply);

    // With a worker, the store writes there, and the connection belongs to it from here on.
    static ErrorOr<NonnullOwnPtr<HSTSStore>> create(Database::Database&, Database::Worker* = nullptr, AK::Duration save_delay = default_store_save_delay);
    static NonnullOwnPtr<HSTSStore> create();

    ~HSTSStore();

    // https://www.rfc-editor.org/rfc/rfc6797#section-8.1
    void store_policy(String const& domain, HTTP::HSTS::ParsedHSTSPolicy const& policy);

    // https://www.rfc-editor.org/rfc/rfc6797#section-8.2
    bool is_known_hsts_host(StringView domain);

    void remove_policies_observed_since(UnixDateTime since);

private:
    struct StoredPolicy {
        UnixDateTime expiry;
        bool include_sub_domains { false };
        UnixDateTime last_observed_time;
    };

    struct Statements {
        Database::StatementID insert_policy { 0 };
        Database::StatementID delete_expired { 0 };
        Database::StatementID select_all_policies { 0 };
    };

    class WEBVIEW_API TransientStorage {
    public:
        using Policies = HashMap<String, StoredPolicy>;

        void set_policies(Policies);
        void set_policy(String const& domain, StoredPolicy const& policy);
        Optional<StoredPolicy const&> get_policy(StringView domain) const;
        void update_last_observed_time(StringView domain);

        UnixDateTime purge_expired_policies();
        void remove_policies_observed_since(UnixDateTime since);

        StoreSaver<Policies>::Changes take_changes();
        bool has_changes() const { return m_has_expired_policies || !m_dirty_policies.is_empty(); }
        Optional<UnixDateTime> next_expiry() const;
        // Called when there is something to save.
        Function<void()> on_dirty;
        void restore_dirty_policy(String const& domain, StoredPolicy const& policy);

    private:
        Policies m_policies;
        Policies m_dirty_policies;
        // Whether policies expired that the database may still have.
        bool m_has_expired_policies { false };
    };

    struct WEBVIEW_API PersistedStorage {
        ErrorOr<void> insert_policy(String const& domain, StoredPolicy const& policy);
        ErrorOr<void> save(StoreSaver<TransientStorage::Policies>::Changes const&);
        TransientStorage::Policies select_all_policies();

        NonnullRefPtr<Database::Database> database;
        Statements statements;
        OwnPtr<StoreSaver<TransientStorage::Policies>> saver {};
    };

    HSTSStore(Optional<PersistedStorage>, Database::Worker*, AK::Duration save_delay);

    AK_MAKE_NONCOPYABLE(HSTSStore);
    AK_MAKE_NONMOVABLE(HSTSStore);

    Optional<PersistedStorage> m_persisted_storage;
    TransientStorage m_transient_storage;
};

}
