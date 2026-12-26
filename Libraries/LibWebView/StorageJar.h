/*
 * Copyright (c) 2025, Aliaksandr Kalenik <kalenik.aliaksandr@gmail.com>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Badge.h>
#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/OwnPtr.h>
#include <AK/RefPtr.h>
#include <AK/String.h>
#include <AK/Time.h>
#include <AK/Traits.h>
#include <AK/Utf16String.h>
#include <LibDatabase/Forward.h>
#include <LibRequests/CacheSizes.h>
#include <LibWebCommon/StorageAPI/StorageEndpoint.h>
#include <LibWebCommon/WebView/StorageSetResult.h>
#include <LibWebView/Forward.h>

namespace WebView {

using StorageEndpointType = Web::StorageAPI::StorageEndpointType;

struct StorageLocation {
    bool operator==(StorageLocation const&) const = default;

    StorageEndpointType storage_endpoint;
    String storage_key;
    Utf16String bottle_key;
};

struct StorageBottleLocation {
    bool operator==(StorageBottleLocation const&) const = default;

    StorageEndpointType storage_endpoint;
    String storage_key;
};

// One change the jar applied, reported to whoever mirrors the bottle it happened in. Set and Removed name the key and
// carry the value it had before (and, for Set, after). Cleared names only the bottle. Reset says the bottle's content
// changed in a way too costly to enumerate key by key, so a mirror has to reload it.
struct StorageChange {
    enum class Type : u8 {
        Set,
        Removed,
        Cleared,
        Reset,
    };

    Type type;
    StorageEndpointType storage_endpoint;
    String storage_key;
    Optional<Utf16String> key;
    Optional<Utf16String> old_value;
    Optional<Utf16String> new_value;
};

struct StorageItem {
    Utf16String key;
    Utf16String value;
};

struct StorageBottleContents {
    Vector<StorageItem> items;
    // The bytes that the items contribute toward the quota of the bottle.
    u64 usage { 0 };
};

class WEBVIEW_API StorageJar {
    AK_MAKE_NONCOPYABLE(StorageJar);
    AK_MAKE_NONMOVABLE(StorageJar);

public:
    AK_ALLOC_WITH_KMALLOC;

    static ErrorOr<Database::MigrationOutcome> migrate_schema(Database::Database&, Database::MigrationMode = Database::MigrationMode::Apply);

    enum class Ownership { Shared,
        Exclusive };
    // With a worker, the operations that end in "later" run there, and the connection belongs to it from here on. The others
    // then wait for those, so they are for what is rare.
    static ErrorOr<NonnullOwnPtr<StorageJar>> create(Database::Database&, Ownership = Ownership::Shared, Database::Worker* = nullptr);
    static NonnullOwnPtr<StorageJar> create();

    ~StorageJar();

    // Called after every change this jar applies, whoever asked for it, after the StorageAreaRegistry has heard of
    // it. The registry is told directly, so nothing here can be unhooked by mistake.
    Function<void(StorageChange const&)> on_change;

    Optional<Utf16String> get_item(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& bottle_key);
    // NB: An error is never taken for an empty bottle, as a mirror that took it for one would lose what is kept.
    ErrorOr<Vector<StorageItem>> get_all_items(StorageEndpointType storage_endpoint, String const& storage_key);
    // As get_all_items() and bottle_usage(), but reads the bottle once.
    ErrorOr<StorageBottleContents> load_bottle(StorageEndpointType storage_endpoint, String const& storage_key);
    // Loads the bottle and marks it accessed. What is given back is as of all writes that were reported before it, and of
    // none that is reported after it.
    void load_bottle_later(StorageBottleLocation const&, Function<void(ErrorOr<StorageBottleContents>)> on_load);

    struct SetItem {
        Utf16String key;
        Utf16String value;
    };
    struct RemoveItem {
        Utf16String key;
    };
    struct ClearBottle { };
    using Write = Variant<SetItem, RemoveItem, ClearBottle>;
    struct WriteOutcome {
        enum class Result {
            Written,
            Refused,
            Failed,
        };
        Result result { Result::Written };
        // How the bottle changed, if it did. The caller has to report() it.
        Optional<StorageChange> change {};
        // What the bottle holds, if the write was refused.
        Vector<StorageItem> items {};
    };
    void write_later(StorageBottleLocation const&, Write, Function<void(WriteOutcome)> on_written);
    void report(Badge<StorageAreaRegistry>, StorageChange const& change) { notify(change); }

    StorageSetResult set_item(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& bottle_key, Utf16String const& bottle_value);
    // Returns false if the item could not be removed from the database, which then keeps it.
    bool remove_item(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& key);
    void remove_items_accessed_since(UnixDateTime);
    // Returns false if the items could not be removed from the database, which then keeps them.
    bool clear_storage_key(StorageEndpointType storage_endpoint, String const& storage_key);
    // The storage keys from the first up to the end, but not the end, that have local storage items kept on disk.
    Vector<String> storage_keys_in_range(String const& first, String const& end) const;
    // Reads don't reach the jar once a process mirrors a bottle, so a mirror marks the bottle accessed when it loads it.
    void mark_accessed(StorageEndpointType storage_endpoint, String const& storage_key);
    u64 usage(String const& storage_key);
    void usage_later(String const& storage_key, Function<void(u64)> on_usage);
    // Marks the bottle accessed and gives the item of it, which is the value given here if there was none. None if there
    // was none and it could not be written either.
    void get_or_set_item_later(StorageEndpointType, String const& storage_key, Utf16String const& bottle_key, Utf16String value_if_absent, Function<void(Optional<Utf16String>)> on_item);
    ErrorOr<u64> bottle_usage(StorageEndpointType storage_endpoint, String const& storage_key);
    Requests::CacheSizes estimate_storage_size_accessed_since(UnixDateTime since) const;

    void clone_from(StorageJar const&);

private:
    struct Statements {
        Database::StatementID get_item { 0 };
        Database::StatementID set_item { 0 };
        Database::StatementID delete_item { 0 };
        Database::StatementID delete_items_accessed_since { 0 };
        Database::StatementID bottles_accessed_since { 0 };
        Database::StatementID mark_accessed { 0 };
        Database::StatementID forget_access { 0 };
        Database::StatementID forget_access_of_empty_bottle { 0 };
        Database::StatementID forget_access_of_empty_bottles { 0 };
        Database::StatementID clear { 0 };
        Database::StatementID has_items { 0 };
        Database::StatementID get_items { 0 };
        Database::StatementID calculate_size_excluding_bottle_key { 0 };
        Database::StatementID calculate_size { 0 };
        Database::StatementID calculate_bottle_size { 0 };
        Database::StatementID estimate_storage_size_accessed_since { 0 };
        Database::StatementID storage_keys_in_range { 0 };
    };

    class TransientStorage {
    public:
        Optional<Utf16String> get_item(StorageLocation const& key);
        Vector<StorageItem> get_items(StorageEndpointType storage_endpoint, String const& storage_key);
        StorageSetResult set_item(StorageLocation const& key, Utf16String const& value);
        void delete_item(StorageLocation const& key);
        // Returns the bottles that lost at least one item.
        Vector<StorageBottleLocation> delete_items_accessed_since(UnixDateTime);
        void clear(StorageEndpointType storage_endpoint, String const& storage_key);
        bool has_items(StorageEndpointType storage_endpoint, String const& storage_key);
        void mark_accessed(StorageEndpointType storage_endpoint, String const& storage_key);
        u64 usage(String const& storage_key);
        u64 bottle_usage(StorageEndpointType storage_endpoint, String const& storage_key);
        Requests::CacheSizes estimate_storage_size_accessed_since(UnixDateTime since) const;

    private:
        struct Entry {
            Utf16String value;
            UnixDateTime last_access_time;
            // Bytes this entry contributes toward its storage key's quota: Its bottle key plus its value.
            u64 quota_size { 0 };
        };

        struct Bottle {
            HashMap<Utf16String, Entry> items;
            // The sum of the quota sizes of the items, so a set need not add them up again.
            u64 usage { 0 };
        };

        HashMap<StorageBottleLocation, Bottle> m_bottles;
    };

    // NB: A database that cannot be written, as a read-only or full one, makes the operations fail rather than stop
    //     the process. Reads give what is there.
    struct PersistedStorage {
        ErrorOr<WriteOutcome> write(StorageBottleLocation const&, Write);
        template<typename Removal>
        ErrorOr<WriteOutcome> remove(StorageBottleLocation const&, Removal);
        ErrorOr<Optional<Utf16String>> get_encoded_item(StorageLocation const&, String const& encoded_key);
        ErrorOr<Optional<Utf16String>> get_item(StorageLocation const& key);
        ErrorOr<StorageBottleContents> load_bottle(StorageEndpointType storage_endpoint, String const& storage_key);
        StorageSetResult set_item(StorageLocation const& key, Utf16String const& value);
        ErrorOr<void> delete_item(StorageLocation const& key);
        // Returns the bottles that lost at least one item.
        ErrorOr<Vector<StorageBottleLocation>> delete_items_accessed_since(UnixDateTime);
        // Answers what the item was, if there was one.
        ErrorOr<Optional<Utf16String>> take_item(StorageLocation const&);
        // Answers whether there was anything to clear.
        ErrorOr<bool> clear_if_not_empty(StorageEndpointType, String const& storage_key);
        ErrorOr<void> clear(StorageEndpointType storage_endpoint, String const& storage_key);
        ErrorOr<bool> has_items(StorageEndpointType storage_endpoint, String const& storage_key);
        ErrorOr<void> mark_accessed(StorageEndpointType storage_endpoint, String const& storage_key);
        ErrorOr<u64> usage(String const& storage_key);
        ErrorOr<u64> bottle_usage(StorageEndpointType storage_endpoint, String const& storage_key);
        ErrorOr<Requests::CacheSizes> estimate_storage_size_accessed_since(UnixDateTime since) const;
        Vector<String> storage_keys_in_range(String const& first, String const& end) const;

        // Warns of the first failure only, so that a page that keeps writing does not flood the log.
        void warn_of_failure(StringView operation, Error const&) const;

        NonnullRefPtr<Database::Database> database;
        Statements statements;
        Ownership ownership;
        // Retain one byte count, never the contents of the bottle. Only
        // the exclusive owner observes every mutation of this database.
        struct Usage {
            StorageBottleLocation location;
            u64 bytes;
        };
        Optional<Usage> recent_usage {};
        mutable bool has_warned_of_failure { false };
    };

    StorageJar(Optional<PersistedStorage>, Database::Worker*);

    void notify(StorageChange const&);
    // Has the worker finish what it was told of this jar, so that this thread can use the database.
    void settle() const;
    u64 usage_of_persisted_storage(String const& storage_key);

    Optional<PersistedStorage> m_persisted_storage;
    TransientStorage m_transient_storage;
    // NB: A session may live for longer than the application, whose worker this is.
    RefPtr<Database::Worker> m_worker;
};

}

template<>
struct AK::Traits<WebView::StorageBottleLocation> : public AK::DefaultTraits<WebView::StorageBottleLocation> {
    static unsigned hash(WebView::StorageBottleLocation const& key)
    {
        return pair_int_hash(to_underlying(key.storage_endpoint), key.storage_key.hash());
    }
};
