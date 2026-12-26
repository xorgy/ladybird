/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/HashMap.h>
#include <AK/HashTable.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/Optional.h>
#include <AK/String.h>
#include <AK/WeakPtr.h>
#include <AK/Weakable.h>
#include <LibDatabase/Forward.h>
#include <LibWebView/Export.h>

namespace WebView {

class WEBVIEW_API FaviconStore {
    AK_MAKE_NONCOPYABLE(FaviconStore);
    AK_MAKE_NONMOVABLE(FaviconStore);

public:
    AK_ALLOC_WITH_KMALLOC;

    static constexpr size_t MAXIMUM_FAVICON_BYTE_COUNT = 1uz * MiB;

    static ErrorOr<Database::MigrationOutcome> migrate_schema(Database::Database&, Database::MigrationMode = Database::MigrationMode::Apply);

    static ErrorOr<NonnullOwnPtr<FaviconStore>> create(Database::Database&);
    // A store that writes on the worker, over a connection that belongs to it. The worker has to outlive the store.
    static ErrorOr<NonnullOwnPtr<FaviconStore>> create(Database::Database& reader, Database::Database& writer, Database::Worker&);
    static NonnullOwnPtr<FaviconStore> create();

    ~FaviconStore();

    Optional<String> add_favicon(ByteBuffer favicon_png);
    Optional<ByteBuffer> favicon_png(StringView favicon_hash);
    void remove_unreferenced_favicons(HashTable<String> const& referenced_hashes);

private:
    struct Statements {
        Database::StatementID insert_favicon { 0 };
        Database::StatementID select_favicon { 0 };
        Database::StatementID select_hashes { 0 };
        Database::StatementID delete_favicon { 0 };
    };

    class StorageImpl {
    public:
        AK_ALLOC_WITH_KMALLOC;

        virtual ~StorageImpl() = default;

        virtual bool add_favicon(String const& hash, ByteBuffer favicon_png) = 0;
        virtual Optional<ByteBuffer> favicon_png(StringView hash) = 0;
        virtual void remove_unreferenced_favicons(HashTable<String> const& referenced_hashes) = 0;
    };

    class TransientStorage final : public StorageImpl {
    public:
        virtual bool add_favicon(String const& hash, ByteBuffer favicon_png) override;
        virtual Optional<ByteBuffer> favicon_png(StringView hash) override;
        virtual void remove_unreferenced_favicons(HashTable<String> const& referenced_hashes) override;

    private:
        HashMap<String, ByteBuffer> m_favicons;
    };

    class PersistedStorage final : public StorageImpl {
    public:
        PersistedStorage(Database::Database&, Statements);
        virtual ~PersistedStorage() override;

        virtual bool add_favicon(String const& hash, ByteBuffer favicon_png) override;
        virtual Optional<ByteBuffer> favicon_png(StringView hash) override;
        virtual void remove_unreferenced_favicons(HashTable<String> const& referenced_hashes) override;

    private:
        NonnullRefPtr<Database::Database> m_database;
        Statements m_statements;
    };

    class BackgroundStorage final : public StorageImpl
        , public Weakable<BackgroundStorage> {
    public:
        BackgroundStorage(NonnullOwnPtr<StorageImpl> reader, NonnullRefPtr<Database::Database>, NonnullOwnPtr<StorageImpl> writer, Database::Worker&);
        virtual ~BackgroundStorage() override;

        virtual bool add_favicon(String const& hash, ByteBuffer favicon_png) override;
        virtual Optional<ByteBuffer> favicon_png(StringView hash) override;
        virtual void remove_unreferenced_favicons(HashTable<String> const& referenced_hashes) override;

    private:
        NonnullOwnPtr<StorageImpl> m_reader;
        NonnullRefPtr<Database::Database> m_database;
        NonnullOwnPtr<StorageImpl> m_writer;
        Database::Worker& m_worker;
        // What the reader may not see yet.
        HashMap<String, ByteBuffer> m_favicons_on_their_way;
        // What is stored already, so that a page that loads again wakes no other thread for its favicon.
        HashTable<String> m_stored_favicons;
        size_t m_removals_on_their_way { 0 };
    };

    explicit FaviconStore(NonnullOwnPtr<StorageImpl>);

    NonnullOwnPtr<StorageImpl> m_storage;
};

}
