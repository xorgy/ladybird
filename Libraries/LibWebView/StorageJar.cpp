/*
 * Copyright (c) 2025, Aliaksandr Kalenik <kalenik.aliaksandr@gmail.com>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/StdLibExtras.h>
#include <LibDatabase/Database.h>
#include <LibDatabase/Worker.h>
#include <LibWebView/StorageAreaRegistry.h>
#include <LibWebView/StorageJar.h>

using Web::StorageAPI::quota_for;
using Web::StorageAPI::storage_quota_size;

namespace WebView {

static constexpr u32 WEB_STORAGE_SCHEMA_BASELINE_VERSION = 2u;
static constexpr u32 WEB_STORAGE_ACCESS_SCHEMA_BASELINE_VERSION = 1u;

ErrorOr<Database::MigrationOutcome> StorageJar::migrate_schema(Database::Database& database, Database::MigrationMode mode)
{
    auto migrations = to_array<Database::Migration>({
        {
            .version = WEB_STORAGE_SCHEMA_BASELINE_VERSION,
            .sql = R"#(
                CREATE TABLE IF NOT EXISTS WebStorage (
                    storage_endpoint INTEGER,
                    storage_key TEXT,
                    bottle_key TEXT,
                    bottle_value TEXT,
                    last_access_time INTEGER,
                    PRIMARY KEY(storage_endpoint, storage_key, bottle_key)
                );
            )#"sv,
        },
    });

    if (auto outcome = TRY(database.migrate("WebStorage"sv, migrations, mode)); outcome != Database::MigrationOutcome::Success)
        return outcome;

    // When a page last loaded a bottle, whose items then all count as accessed. An item's own last_access_time is when it
    // was last set. Marking each item instead would write the whole bottle, megabytes for some sites, at every load.
    // NB: This is a store of its own, rather than a version of the other, so that a browser that does not know it can
    //     still use the database. It then takes the items for less recently used than they are.
    auto access_migrations = to_array<Database::Migration>({
        {
            .version = WEB_STORAGE_ACCESS_SCHEMA_BASELINE_VERSION,
            .sql = R"#(
                CREATE TABLE IF NOT EXISTS WebStorageAccess (
                    storage_endpoint INTEGER,
                    storage_key TEXT,
                    last_access_time INTEGER,
                    PRIMARY KEY(storage_endpoint, storage_key)
                );
            )#"sv,
        },
    });
    return database.migrate("WebStorageAccess"sv, access_migrations, mode);
}

static ErrorOr<StorageBottleContents> read_bottle(Database::Database& database, Database::StatementID get_items, StorageEndpointType storage_endpoint, String const& storage_key)
{
    StorageBottleContents bottle;

    TRY(database.try_execute_statement(
        get_items,
        [&](auto statement_id) -> ErrorOr<void> {
            StorageItem item { database.result_column<Utf16String>(statement_id, 0), database.result_column<Utf16String>(statement_id, 1) };
            bottle.usage += storage_quota_size(item.key) + storage_quota_size(item.value);
            bottle.items.append(move(item));
            return {};
        },
        to_underlying(storage_endpoint),
        storage_key));

    return bottle;
}

ErrorOr<NonnullOwnPtr<StorageJar>> StorageJar::create(Database::Database& database, Ownership ownership, Database::Worker* worker)
{
    Statements statements {};

    statements.get_item = TRY(database.prepare_statement("SELECT bottle_value FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ? AND bottle_key = ?;"sv));
    statements.set_item = TRY(database.prepare_statement("INSERT INTO WebStorage (storage_endpoint, storage_key, bottle_key, bottle_value, last_access_time) VALUES (?, ?, ?, ?, ?) "
                                                         "ON CONFLICT(storage_endpoint, storage_key, bottle_key) DO UPDATE SET bottle_value = excluded.bottle_value, last_access_time = excluded.last_access_time;"sv));
    statements.delete_item = TRY(database.prepare_statement("DELETE FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ? AND bottle_key = ?;"sv));
    statements.delete_items_accessed_since = TRY(database.prepare_statement("DELETE FROM WebStorage WHERE last_access_time >= ?1 "
                                                                            "OR (storage_endpoint, storage_key) IN (SELECT storage_endpoint, storage_key FROM WebStorageAccess WHERE last_access_time >= ?1);"sv));
    statements.bottles_accessed_since = TRY(database.prepare_statement("SELECT DISTINCT storage_endpoint, storage_key FROM WebStorage WHERE last_access_time >= ?1 "
                                                                       "OR (storage_endpoint, storage_key) IN (SELECT storage_endpoint, storage_key FROM WebStorageAccess WHERE last_access_time >= ?1);"sv));
    // NB: An empty bottle leaves no trace of its storage key.
    statements.mark_accessed = TRY(database.prepare_statement("INSERT INTO WebStorageAccess (last_access_time, storage_endpoint, storage_key) "
                                                              "SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM WebStorage WHERE storage_endpoint = ?2 AND storage_key = ?3) "
                                                              "ON CONFLICT(storage_endpoint, storage_key) DO UPDATE SET last_access_time = excluded.last_access_time;"sv));
    statements.forget_access = TRY(database.prepare_statement("DELETE FROM WebStorageAccess WHERE storage_endpoint = ? AND storage_key = ?;"sv));
    statements.forget_access_of_empty_bottle = TRY(database.prepare_statement("DELETE FROM WebStorageAccess WHERE storage_endpoint = ?1 AND storage_key = ?2 "
                                                                              "AND NOT EXISTS (SELECT 1 FROM WebStorage WHERE storage_endpoint = ?1 AND storage_key = ?2);"sv));
    statements.forget_access_of_empty_bottles = TRY(database.prepare_statement("DELETE FROM WebStorageAccess WHERE NOT EXISTS "
                                                                               "(SELECT 1 FROM WebStorage WHERE WebStorage.storage_endpoint = WebStorageAccess.storage_endpoint AND WebStorage.storage_key = WebStorageAccess.storage_key);"sv));
    statements.clear = TRY(database.prepare_statement("DELETE FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ?;"sv));
    statements.has_items = TRY(database.prepare_statement("SELECT 1 FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ? LIMIT 1;"sv));
    statements.get_items = TRY(database.prepare_statement("SELECT bottle_key, bottle_value FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ?;"sv));
    statements.calculate_size_excluding_bottle_key = TRY(database.prepare_statement("SELECT COALESCE(SUM(OCTET_LENGTH(bottle_key) + OCTET_LENGTH(bottle_value)), 0) FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ? AND bottle_key != ?;"sv));
    statements.calculate_size = TRY(database.prepare_statement("SELECT COALESCE(SUM(COALESCE(OCTET_LENGTH(bottle_key), 0) + COALESCE(OCTET_LENGTH(bottle_value), 0)), 0) FROM WebStorage WHERE storage_key = ?;"sv));
    statements.calculate_bottle_size = TRY(database.prepare_statement("SELECT COALESCE(SUM(COALESCE(OCTET_LENGTH(bottle_key), 0) + COALESCE(OCTET_LENGTH(bottle_value), 0)), 0) FROM WebStorage WHERE storage_endpoint = ? AND storage_key = ?;"sv));
    statements.estimate_storage_size_accessed_since = TRY(database.prepare_statement("SELECT COALESCE(SUM(COALESCE(OCTET_LENGTH(storage_key), 0) + COALESCE(OCTET_LENGTH(bottle_key), 0) + COALESCE(OCTET_LENGTH(bottle_value), 0)), 0) FROM WebStorage WHERE last_access_time >= ?1 "
                                                                                     "OR (storage_endpoint, storage_key) IN (SELECT storage_endpoint, storage_key FROM WebStorageAccess WHERE last_access_time >= ?1);"sv));

    statements.storage_keys_in_range = TRY(database.prepare_statement("SELECT DISTINCT storage_key FROM WebStorage WHERE storage_endpoint = ? AND storage_key >= ? AND storage_key < ?;"sv));

    return adopt_own(*new StorageJar { PersistedStorage { database, statements, ownership }, worker });
}

NonnullOwnPtr<StorageJar> StorageJar::create()
{
    return adopt_own(*new StorageJar { OptionalNone {}, nullptr });
}

StorageJar::StorageJar(Optional<PersistedStorage> persisted_storage, Database::Worker* worker)
    : m_persisted_storage(move(persisted_storage))
    , m_worker(m_persisted_storage.has_value() ? worker : nullptr)
{
}

StorageJar::~StorageJar()
{
    settle();
    StorageAreaRegistry::the().remove_areas_of({}, *this);
}

void StorageJar::notify(StorageChange const& change)
{
    // The registry hears of every change to every jar, by construction: nothing installed and nothing to forget.
    StorageAreaRegistry::the().did_change({}, *this, change);
    if (on_change)
        on_change(change);
}

void StorageJar::settle() const
{
    if (m_worker)
        m_worker->finish();
}

Optional<Utf16String> StorageJar::get_item(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& bottle_key)
{
    StorageLocation storage_location { storage_endpoint, storage_key, bottle_key };

    if (!m_persisted_storage.has_value())
        return m_transient_storage.get_item(storage_location);
    settle();
    auto item = m_persisted_storage->get_item(storage_location);
    if (item.is_error()) {
        m_persisted_storage->warn_of_failure("read"sv, item.error());
        return {};
    }
    return item.release_value();
}

ErrorOr<Vector<StorageItem>> StorageJar::get_all_items(StorageEndpointType storage_endpoint, String const& storage_key)
{
    return move(TRY(load_bottle(storage_endpoint, storage_key)).items);
}

ErrorOr<StorageBottleContents> StorageJar::load_bottle(StorageEndpointType storage_endpoint, String const& storage_key)
{
    if (!m_persisted_storage.has_value())
        return StorageBottleContents { m_transient_storage.get_items(storage_endpoint, storage_key), m_transient_storage.bottle_usage(storage_endpoint, storage_key) };
    settle();
    auto bottle = m_persisted_storage->load_bottle(storage_endpoint, storage_key);
    if (bottle.is_error())
        m_persisted_storage->warn_of_failure("read"sv, bottle.error());
    return bottle;
}

void StorageJar::load_bottle_later(StorageBottleLocation const& location, Function<void(ErrorOr<StorageBottleContents>)> on_load)
{
    if (!m_worker) {
        // NB: A bottle that cannot be read is unavailable, as one that the jar cannot resolve is, rather than empty.
        mark_accessed(location.storage_endpoint, location.storage_key);
        on_load(load_bottle(location.storage_endpoint, location.storage_key));
        return;
    }
    // NB: This goes to the other thread and back as a whole, so no two threads share it.
    struct Load {
        AK_ALLOC_WITH_KMALLOC;

        StorageBottleLocation location;
        Function<void(ErrorOr<StorageBottleContents>)> on_load;
        StorageBottleContents bottle {};
    };
    auto load = make<Load>(location, move(on_load));
    auto* on_worker = load.ptr();
    // NB: The page waits for an answer, so this is not turned away. The transaction of the access time starts only once the
    //     items are read, which may take long.
    m_worker->run(
        0,
        [storage = &*m_persisted_storage, on_worker]() -> ErrorOr<void> {
            auto const& [storage_endpoint, storage_key] = on_worker->location;
            auto bottle = storage->load_bottle(storage_endpoint, storage_key);
            if (bottle.is_error()) {
                storage->warn_of_failure("read"sv, bottle.error());
                return bottle.release_error();
            }
            on_worker->bottle = bottle.release_value();
            if (auto result = storage->mark_accessed(storage_endpoint, storage_key); result.is_error())
                storage->warn_of_failure("mark as accessed"sv, result.error());
            return {};
        },
        [load = move(load)](ErrorOr<void> result) mutable {
            if (result.is_error())
                load->on_load(result.release_error());
            else
                load->on_load(move(load->bottle));
        },
        Database::Worker::Importance::Required);
}

static StorageJar::WriteOutcome outcome_of_set(StorageLocation const& location, Utf16String value, Optional<Utf16String> old_value)
{
    // A write of the value already there changes nothing, so it is not reported.
    if (old_value == value)
        return {};
    return { .change = StorageChange { StorageChange::Type::Set, location.storage_endpoint, location.storage_key, location.bottle_key, move(old_value), move(value) } };
}

static StorageJar::WriteOutcome outcome_of_removal(StorageLocation const& location, Optional<Utf16String> old_value)
{
    if (!old_value.has_value())
        return {};
    return { .change = StorageChange { StorageChange::Type::Removed, location.storage_endpoint, location.storage_key, location.bottle_key, move(old_value), {} } };
}

static StorageJar::WriteOutcome outcome_of_clear(StorageBottleLocation const& location, bool had_items)
{
    if (!had_items)
        return {};
    return { .change = StorageChange { StorageChange::Type::Cleared, location.storage_endpoint, location.storage_key, {}, {}, {} } };
}

// A removal that the database could not take is refused as a set is. What it did until it failed is taken back first, so
// that the writer gets the items that stay.
template<typename Removal>
ErrorOr<StorageJar::WriteOutcome> StorageJar::PersistedStorage::remove(StorageBottleLocation const& bottle, Removal removal)
{
    TRY(database->execute_raw("SAVEPOINT Removal;"));
    auto outcome = removal();
    if (!outcome.is_error()) {
        TRY(database->execute_raw("RELEASE Removal;"));
        return outcome;
    }
    warnln("Unable to remove from the Web Storage of {}: {}", bottle.storage_key, outcome.error());
    // NB: A failure that ended the transaction of the worker as well fails the whole write.
    if (!database->is_in_transaction())
        return outcome;
    TRY(database->execute_raw("ROLLBACK TO Removal; RELEASE Removal;"));
    return WriteOutcome { .result = WriteOutcome::Result::Refused, .items = move(TRY(load_bottle(bottle.storage_endpoint, bottle.storage_key)).items) };
}

ErrorOr<StorageJar::WriteOutcome> StorageJar::PersistedStorage::write(StorageBottleLocation const& bottle, Write write)
{
    return write.visit(
        [&](SetItem& item) -> ErrorOr<WriteOutcome> {
            StorageLocation location { bottle.storage_endpoint, bottle.storage_key, move(item.key) };
            auto result = set_item(location, item.value);
            if (auto* old_value = result.get_pointer<Optional<Utf16String>>())
                return outcome_of_set(location, move(item.value), move(*old_value));
            // The writer takes these in place of what it has.
            return WriteOutcome { .result = WriteOutcome::Result::Refused, .items = move(TRY(load_bottle(bottle.storage_endpoint, bottle.storage_key)).items) };
        },
        [&](RemoveItem& item) -> ErrorOr<WriteOutcome> {
            StorageLocation location { bottle.storage_endpoint, bottle.storage_key, move(item.key) };
            return remove(bottle, [&]() -> ErrorOr<WriteOutcome> { return outcome_of_removal(location, TRY(take_item(location))); });
        },
        [&](ClearBottle) -> ErrorOr<WriteOutcome> {
            return remove(bottle, [&]() -> ErrorOr<WriteOutcome> { return outcome_of_clear(bottle, TRY(clear_if_not_empty(bottle.storage_endpoint, bottle.storage_key))); });
        });
}

namespace {

struct AtomicOutcome : public AtomicRefCounted<AtomicOutcome> {
    StorageJar::WriteOutcome value {};
};

}

void StorageJar::write_later(StorageBottleLocation const& location, Write write, Function<void(WriteOutcome)> on_written)
{
    if (!m_worker && m_persisted_storage.has_value()) {
        auto outcome = m_persisted_storage->write(location, move(write));
        if (outcome.is_error())
            warnln("Unable to write to the Web Storage of {}: {}", location.storage_key, outcome.error());
        on_written(outcome.is_error() ? WriteOutcome { .result = WriteOutcome::Result::Failed } : outcome.release_value());
        return;
    }
    if (!m_worker) {
        auto const& [storage_endpoint, storage_key] = location;
        auto outcome = write.visit(
            [&](SetItem& item) {
                StorageLocation storage_location { storage_endpoint, storage_key, move(item.key) };
                auto result = m_transient_storage.set_item(storage_location, item.value);
                if (auto* old_value = result.get_pointer<Optional<Utf16String>>())
                    return outcome_of_set(storage_location, move(item.value), move(*old_value));
                return WriteOutcome { .result = WriteOutcome::Result::Refused, .items = m_transient_storage.get_items(storage_endpoint, storage_key) };
            },
            [&](RemoveItem& item) {
                StorageLocation storage_location { storage_endpoint, storage_key, move(item.key) };
                auto old_value = m_transient_storage.get_item(storage_location);
                m_transient_storage.delete_item(storage_location);
                return outcome_of_removal(storage_location, move(old_value));
            },
            [&](ClearBottle) {
                auto had_items = m_transient_storage.has_items(storage_endpoint, storage_key);
                m_transient_storage.clear(storage_endpoint, storage_key);
                return outcome_of_clear(location, had_items);
            });
        on_written(move(outcome));
        return;
    }

    auto bytes = write.visit(
        [](SetItem const& item) { return (item.key.length_in_code_units() + item.value.length_in_code_units()) * sizeof(char16_t); },
        [](RemoveItem const& item) { return item.key.length_in_code_units() * sizeof(char16_t); },
        [](ClearBottle) -> size_t { return 0; });
    // NB: The outcome goes to the other thread and back, so no two threads share it.
    auto outcome = make_ref_counted<AtomicOutcome>();
    m_worker->write(
        m_persisted_storage->database, bytes,
        [storage = &*m_persisted_storage, location, write = move(write), outcome]() mutable -> ErrorOr<void> {
            outcome->value = TRY(storage->write(location, move(write)));
            return {};
        },
        [this, location, outcome, on_written = move(on_written)](ErrorOr<void> result) {
            if (result.is_error()) {
                warnln("Unable to write to the Web Storage of {}: {}", location.storage_key, result.error());
                // NB: What was counted in for the write may not be there.
                m_worker->run(
                    0, [storage = &*m_persisted_storage]() -> ErrorOr<void> {
                        storage->recent_usage.clear();
                        return {};
                    },
                    {}, Database::Worker::Importance::Required);
                outcome->value = { .result = WriteOutcome::Result::Failed };
            }
            on_written(move(outcome->value));
        });
}

StorageSetResult StorageJar::set_item(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& bottle_key, Utf16String const& bottle_value)
{
    StorageLocation storage_location { storage_endpoint, storage_key, bottle_key };

    settle();
    auto result = m_persisted_storage.has_value()
        ? m_persisted_storage->set_item(storage_location, bottle_value)
        : m_transient_storage.set_item(storage_location, bottle_value);

    // A refused write and a write of the value already there change nothing, so neither is reported.
    if (auto const* old_value = result.get_pointer<Optional<Utf16String>>(); old_value && *old_value != bottle_value)
        notify({ StorageChange::Type::Set, storage_endpoint, storage_key, bottle_key, *old_value, bottle_value });
    return result;
}

bool StorageJar::remove_item(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& key)
{
    StorageLocation storage_location { storage_endpoint, storage_key, key };
    Optional<Utf16String> old_value;
    if (m_persisted_storage.has_value()) {
        settle();
        auto removal = m_persisted_storage->take_item(storage_location);
        if (removal.is_error()) {
            warnln("Unable to remove an item of the Web Storage of {}: {}", storage_key, removal.error());
            return false;
        }
        old_value = removal.release_value();
    } else {
        old_value = m_transient_storage.get_item(storage_location);
        if (old_value.has_value())
            m_transient_storage.delete_item(storage_location);
    }

    if (old_value.has_value())
        notify({ StorageChange::Type::Removed, storage_endpoint, storage_key, key, move(old_value), {} });
    return true;
}

void StorageJar::remove_items_accessed_since(UnixDateTime since)
{
    Vector<StorageBottleLocation> affected_bottles;
    if (m_persisted_storage.has_value()) {
        settle();
        auto result = m_persisted_storage->delete_items_accessed_since(since);
        if (result.is_error())
            warnln("Unable to remove the Web Storage items accessed of late: {}", result.error());
        else
            affected_bottles = result.release_value();
    } else {
        affected_bottles = m_transient_storage.delete_items_accessed_since(since);
    }

    for (auto const& bottle : affected_bottles)
        notify({ StorageChange::Type::Reset, bottle.storage_endpoint, bottle.storage_key, {}, {}, {} });
}

bool StorageJar::clear_storage_key(StorageEndpointType storage_endpoint, String const& storage_key)
{
    auto had_items = true;
    if (m_persisted_storage.has_value()) {
        // NB: A clear that failed keeps the items and says so, so that nobody takes them for gone. Like every removal
        //     that failed, it is logged each time.
        settle();
        auto clear = m_persisted_storage->clear_if_not_empty(storage_endpoint, storage_key);
        if (clear.is_error()) {
            warnln("Unable to clear the Web Storage of {}: {}", storage_key, clear.error());
            return false;
        }
        had_items = clear.value();
    } else {
        had_items = m_transient_storage.has_items(storage_endpoint, storage_key);
        m_transient_storage.clear(storage_endpoint, storage_key);
    }

    if (had_items)
        notify({ StorageChange::Type::Cleared, storage_endpoint, storage_key, {}, {}, {} });
    return true;
}

void StorageJar::mark_accessed(StorageEndpointType storage_endpoint, String const& storage_key)
{
    if (!m_persisted_storage.has_value()) {
        m_transient_storage.mark_accessed(storage_endpoint, storage_key);
        return;
    }
    settle();
    // NB: The access time only decides what clearing recent data removes, so the items stay usable without it.
    if (auto result = m_persisted_storage->mark_accessed(storage_endpoint, storage_key); result.is_error())
        m_persisted_storage->warn_of_failure("mark as accessed"sv, result.error());
}

u64 StorageJar::usage(String const& storage_key)
{
    if (!m_persisted_storage.has_value())
        return m_transient_storage.usage(storage_key);
    settle();
    return usage_of_persisted_storage(storage_key);
}

u64 StorageJar::usage_of_persisted_storage(String const& storage_key)
{
    auto usage = m_persisted_storage->usage(storage_key);
    if (usage.is_error()) {
        m_persisted_storage->warn_of_failure("read"sv, usage.error());
        return 0;
    }
    return usage.value();
}

void StorageJar::usage_later(String const& storage_key, Function<void(u64)> on_usage)
{
    if (!m_worker) {
        on_usage(usage(storage_key));
        return;
    }
    Database::compute_on<u64>(
        m_worker, 0,
        [this, storage_key] { return usage_of_persisted_storage(storage_key); },
        [on_usage = move(on_usage)](ErrorOr<u64> usage) { on_usage(usage.is_error() ? 0 : usage.value()); });
}

void StorageJar::get_or_set_item_later(StorageEndpointType storage_endpoint, String const& storage_key, Utf16String const& bottle_key, Utf16String value_if_absent, Function<void(Optional<Utf16String>)> on_item)
{
    if (!m_worker) {
        mark_accessed(storage_endpoint, storage_key);
        auto item = get_item(storage_endpoint, storage_key, bottle_key);
        if (!item.has_value() && !set_item(storage_endpoint, storage_key, bottle_key, value_if_absent).has<StorageOperationError>())
            item = move(value_if_absent);
        on_item(move(item));
        return;
    }
    struct Outcome {
        Optional<Utf16String> item;
        bool was_set { false };
    };
    StorageLocation location { storage_endpoint, storage_key, bottle_key };
    Database::compute_on<Outcome>(
        m_worker, 0,
        [storage = &*m_persisted_storage, location, value_if_absent = move(value_if_absent)]() -> Outcome {
            if (auto result = storage->mark_accessed(location.storage_endpoint, location.storage_key); result.is_error())
                storage->warn_of_failure("mark as accessed"sv, result.error());
            auto item = storage->get_item(location);
            if (item.is_error()) {
                storage->warn_of_failure("read"sv, item.error());
                return {};
            }
            if (item.value().has_value())
                return { .item = item.release_value() };
            if (storage->set_item(location, value_if_absent).has<StorageOperationError>())
                return {};
            return { .item = value_if_absent, .was_set = true };
        },
        [this, location, on_item = move(on_item)](ErrorOr<Outcome> result) {
            // NB: Work that is required is never turned away.
            auto outcome = result.release_value();
            if (outcome.was_set)
                notify({ StorageChange::Type::Set, location.storage_endpoint, location.storage_key, location.bottle_key, {}, outcome.item });
            on_item(move(outcome.item));
        });
}

ErrorOr<u64> StorageJar::bottle_usage(StorageEndpointType storage_endpoint, String const& storage_key)
{
    if (!m_persisted_storage.has_value())
        return m_transient_storage.bottle_usage(storage_endpoint, storage_key);
    settle();
    auto usage = m_persisted_storage->bottle_usage(storage_endpoint, storage_key);
    if (usage.is_error())
        m_persisted_storage->warn_of_failure("read"sv, usage.error());
    return usage;
}

Requests::CacheSizes StorageJar::estimate_storage_size_accessed_since(UnixDateTime since) const
{
    if (!m_persisted_storage.has_value())
        return m_transient_storage.estimate_storage_size_accessed_since(since);
    settle();
    auto sizes = m_persisted_storage->estimate_storage_size_accessed_since(since);
    if (sizes.is_error()) {
        m_persisted_storage->warn_of_failure("read"sv, sizes.error());
        return {};
    }
    return sizes.value();
}

void StorageJar::clone_from(StorageJar const& other)
{
    VERIFY(!m_persisted_storage.has_value());
    VERIFY(!other.m_persisted_storage.has_value());
    m_transient_storage = other.m_transient_storage;
}

Optional<Utf16String> StorageJar::TransientStorage::get_item(StorageLocation const& key)
{
    auto bottle = m_bottles.get({ key.storage_endpoint, key.storage_key });
    if (!bottle.has_value())
        return {};

    if (auto entry = bottle->items.get(key.bottle_key); entry.has_value())
        return entry->value;

    return {};
}

Vector<StorageItem> StorageJar::TransientStorage::get_items(StorageEndpointType storage_endpoint, String const& storage_key)
{
    Vector<StorageItem> items;
    auto bottle = m_bottles.get({ storage_endpoint, storage_key });
    if (!bottle.has_value())
        return items;

    items.ensure_capacity(bottle->items.size());
    for (auto const& [bottle_key, entry] : bottle->items)
        items.unchecked_append({ bottle_key, entry.value });
    return items;
}

StorageSetResult StorageJar::TransientStorage::set_item(StorageLocation const& key, Utf16String const& value)
{
    auto& bottle = m_bottles.ensure({ key.storage_endpoint, key.storage_key });

    Optional<Utf16String> old_value;
    auto current_size = bottle.usage;

    if (auto entry = bottle.items.get(key.bottle_key); entry.has_value()) {
        old_value = entry->value;
        current_size -= entry->quota_size;
    }

    auto new_size = storage_quota_size(key.bottle_key) + storage_quota_size(value);
    if (auto quota = quota_for(key.storage_endpoint); quota.has_value() && current_size + new_size > *quota)
        return StorageOperationError::QuotaExceededError;

    bottle.items.set(key.bottle_key, { value, UnixDateTime::now(), new_size });
    bottle.usage = current_size + new_size;
    return old_value;
}

void StorageJar::TransientStorage::delete_item(StorageLocation const& key)
{
    auto bottle = m_bottles.get({ key.storage_endpoint, key.storage_key });
    if (!bottle.has_value())
        return;

    if (auto entry = bottle->items.take(key.bottle_key); entry.has_value())
        bottle->usage -= entry->quota_size;
}

Vector<StorageBottleLocation> StorageJar::TransientStorage::delete_items_accessed_since(UnixDateTime since)
{
    Vector<StorageBottleLocation> affected_bottles;
    for (auto& [location, bottle] : m_bottles) {
        auto removed = bottle.items.remove_all_matching([&](auto const&, auto const& entry) {
            if (entry.last_access_time < since)
                return false;
            bottle.usage -= entry.quota_size;
            return true;
        });
        if (removed)
            affected_bottles.append(location);
    }
    return affected_bottles;
}

void StorageJar::TransientStorage::mark_accessed(StorageEndpointType storage_endpoint, String const& storage_key)
{
    auto bottle = m_bottles.get({ storage_endpoint, storage_key });
    if (!bottle.has_value())
        return;

    auto now = UnixDateTime::now();
    for (auto& entry : bottle->items)
        entry.value.last_access_time = now;
}

u64 StorageJar::TransientStorage::bottle_usage(StorageEndpointType storage_endpoint, String const& storage_key)
{
    auto bottle = m_bottles.get({ storage_endpoint, storage_key });
    return bottle.has_value() ? bottle->usage : 0;
}

void StorageJar::TransientStorage::clear(StorageEndpointType storage_endpoint, String const& storage_key)
{
    m_bottles.remove({ storage_endpoint, storage_key });
}

bool StorageJar::TransientStorage::has_items(StorageEndpointType storage_endpoint, String const& storage_key)
{
    auto bottle = m_bottles.get({ storage_endpoint, storage_key });
    return bottle.has_value() && !bottle->items.is_empty();
}

Vector<String> StorageJar::storage_keys_in_range(String const& first, String const& end) const
{
    if (!m_persisted_storage.has_value())
        return {};
    settle();
    return m_persisted_storage->storage_keys_in_range(first, end);
}

Requests::CacheSizes StorageJar::TransientStorage::estimate_storage_size_accessed_since(UnixDateTime since) const
{
    Requests::CacheSizes sizes;

    for (auto const& [location, bottle] : m_bottles) {
        for (auto const& [bottle_key, entry] : bottle.items) {
            auto size = location.storage_key.byte_count() + entry.quota_size;
            sizes.total += size;

            if (entry.last_access_time >= since)
                sizes.since_requested_time += size;
        }
    }

    return sizes;
}

void StorageJar::PersistedStorage::warn_of_failure(StringView operation, Error const& error) const
{
    if (has_warned_of_failure)
        return;
    has_warned_of_failure = true;
    warnln("Web Storage was unable to {} in the profile's database, which may be read-only or full: {}", operation, error);
}

ErrorOr<Optional<Utf16String>> StorageJar::PersistedStorage::get_item(StorageLocation const& key)
{
    return get_encoded_item(key, key.bottle_key.to_utf8());
}

ErrorOr<Optional<Utf16String>> StorageJar::PersistedStorage::get_encoded_item(StorageLocation const& key, String const& encoded_key)
{
    Optional<Utf16String> result;

    TRY(database->try_execute_statement(
        statements.get_item,
        [&](auto statement_id) -> ErrorOr<void> {
            result = database->result_column<Utf16String>(statement_id, 0);
            return {};
        },
        to_underlying(key.storage_endpoint),
        key.storage_key,
        encoded_key));

    return result;
}

ErrorOr<StorageBottleContents> StorageJar::PersistedStorage::load_bottle(StorageEndpointType storage_endpoint, String const& storage_key)
{
    auto bottle = TRY(WebView::read_bottle(database, statements.get_items, storage_endpoint, storage_key));
    if (ownership == Ownership::Exclusive)
        recent_usage = Usage { { storage_endpoint, storage_key }, bottle.usage };
    return bottle;
}

StorageSetResult StorageJar::PersistedStorage::set_item(StorageLocation const& key, Utf16String const& value)
{
    auto result = [&]() -> ErrorOr<StorageSetResult> {
        // Bind the same WTF-8 bytes to lookup, quota and write statements.
        auto encoded_key = TRY(key.bottle_key.utf16_view().to_utf8());
        auto old_value = TRY(get_encoded_item(key, encoded_key));

        StorageBottleLocation location { key.storage_endpoint, key.storage_key };
        u64 current_size = 0;
        auto key_size = encoded_key.byte_count();
        auto cached = recent_usage.has_value() && recent_usage->location == location;
        if (cached) {
            auto replaced = old_value.has_value() ? key_size + storage_quota_size(*old_value) : 0;
            if (replaced <= recent_usage->bytes)
                current_size = recent_usage->bytes - replaced;
            else
                cached = false;
        }
        if (!cached) {
            TRY(database->try_execute_statement(
                statements.calculate_size_excluding_bottle_key,
                [&](auto statement_id) -> ErrorOr<void> {
                    current_size = database->result_column<i64>(statement_id, 0);
                    return {};
                },
                to_underlying(key.storage_endpoint),
                key.storage_key,
                encoded_key));
        }

        // Reject obviously oversized values before allocating their encoding.
        auto quota = quota_for(key.storage_endpoint);
        if (quota.has_value() && current_size + key_size + value.length_in_code_units() > *quota)
            return StorageSetResult { StorageOperationError::QuotaExceededError };
        auto encoded_value = TRY(value.utf16_view().to_utf8());
        auto new_size = key_size + encoded_value.byte_count();
        if (quota.has_value() && current_size + new_size > *quota)
            return StorageSetResult { StorageOperationError::QuotaExceededError };

        TRY(database->try_execute_statement(
            statements.set_item,
            {},
            to_underlying(key.storage_endpoint),
            key.storage_key,
            encoded_key,
            encoded_value,
            UnixDateTime::now()));

        if (ownership == Ownership::Exclusive)
            recent_usage = Usage { move(location), current_size + new_size };
        return StorageSetResult { move(old_value) };
    }();

    // NB: A value that cannot be stored is refused as one over the quota is, as other browsers do.
    if (result.is_error()) {
        recent_usage.clear();
        warn_of_failure("store an item"sv, result.error());
        return StorageOperationError::QuotaExceededError;
    }
    return result.release_value();
}

ErrorOr<void> StorageJar::PersistedStorage::delete_item(StorageLocation const& key)
{
    recent_usage.clear();
    TRY(database->try_execute_statement(
        statements.delete_item,
        {},
        to_underlying(key.storage_endpoint),
        key.storage_key,
        key.bottle_key));
    // NB: The item is gone, so a failure from here on is not one of the removal.
    if (auto result = database->try_execute_statement(statements.forget_access_of_empty_bottle, {}, to_underlying(key.storage_endpoint), key.storage_key); result.is_error())
        warn_of_failure("forget the last access"sv, result.error());
    return {};
}

ErrorOr<Vector<StorageBottleLocation>> StorageJar::PersistedStorage::delete_items_accessed_since(UnixDateTime since)
{
    recent_usage.clear();
    Vector<StorageBottleLocation> affected_bottles;

    TRY(database->try_execute_statement(
        statements.bottles_accessed_since,
        [&](auto statement_id) -> ErrorOr<void> {
            affected_bottles.append({ static_cast<StorageEndpointType>(database->result_column<i64>(statement_id, 0)), database->result_column<String>(statement_id, 1) });
            return {};
        },
        since));

    TRY(database->try_execute_statement(statements.delete_items_accessed_since, {}, since));
    if (auto result = database->try_execute_statement(statements.forget_access_of_empty_bottles, {}); result.is_error())
        warn_of_failure("forget the last access"sv, result.error());
    return affected_bottles;
}

ErrorOr<void> StorageJar::PersistedStorage::mark_accessed(StorageEndpointType storage_endpoint, String const& storage_key)
{
    return database->try_execute_statement(
        statements.mark_accessed,
        {},
        UnixDateTime::now(),
        to_underlying(storage_endpoint),
        storage_key);
}

ErrorOr<u64> StorageJar::PersistedStorage::bottle_usage(StorageEndpointType storage_endpoint, String const& storage_key)
{
    u64 current_size_in_bytes = 0;
    TRY(database->try_execute_statement(
        statements.calculate_bottle_size,
        [&](auto statement_id) -> ErrorOr<void> {
            current_size_in_bytes = static_cast<u64>(database->result_column<i64>(statement_id, 0));
            return {};
        },
        to_underlying(storage_endpoint),
        storage_key));
    if (ownership == Ownership::Exclusive)
        recent_usage = Usage { { storage_endpoint, storage_key }, current_size_in_bytes };
    return current_size_in_bytes;
}

ErrorOr<Optional<Utf16String>> StorageJar::PersistedStorage::take_item(StorageLocation const& location)
{
    auto value = TRY(get_item(location));
    if (value.has_value())
        TRY(delete_item(location));
    return value;
}

ErrorOr<bool> StorageJar::PersistedStorage::clear_if_not_empty(StorageEndpointType storage_endpoint, String const& storage_key)
{
    if (!TRY(has_items(storage_endpoint, storage_key)))
        return false;
    TRY(clear(storage_endpoint, storage_key));
    return true;
}

ErrorOr<void> StorageJar::PersistedStorage::clear(StorageEndpointType storage_endpoint, String const& storage_key)
{
    recent_usage.clear();
    // NB: Both or neither: items that stay have to be found by their last access, and no trace of the storage key is to
    //     outlive them. The worker has a transaction of its own around this.
    auto clear = [&]() -> ErrorOr<void> {
        TRY(database->try_execute_statement(statements.forget_access, {}, to_underlying(storage_endpoint), storage_key));
        return database->try_execute_statement(statements.clear, {}, to_underlying(storage_endpoint), storage_key);
    };
    return database->is_in_transaction() ? clear() : database->transaction(move(clear));
}

ErrorOr<bool> StorageJar::PersistedStorage::has_items(StorageEndpointType storage_endpoint, String const& storage_key)
{
    bool found = false;

    TRY(database->try_execute_statement(
        statements.has_items,
        [&](auto) -> ErrorOr<void> {
            found = true;
            return {};
        },
        to_underlying(storage_endpoint),
        storage_key));

    return found;
}

ErrorOr<u64> StorageJar::PersistedStorage::usage(String const& storage_key)
{
    u64 current_size_in_bytes = 0;
    TRY(database->try_execute_statement(
        statements.calculate_size,
        [&](auto statement_id) -> ErrorOr<void> {
            current_size_in_bytes = static_cast<u64>(database->result_column<i64>(statement_id, 0));
            return {};
        },
        storage_key));
    return current_size_in_bytes;
}

ErrorOr<Requests::CacheSizes> StorageJar::PersistedStorage::estimate_storage_size_accessed_since(UnixDateTime since) const
{
    Requests::CacheSizes sizes;

    TRY(database->try_execute_statement(
        statements.estimate_storage_size_accessed_since,
        [&](auto statement_id) -> ErrorOr<void> { sizes.since_requested_time = static_cast<u64>(database->result_column<i64>(statement_id, 0)); return {}; },
        since));

    TRY(database->try_execute_statement(
        statements.estimate_storage_size_accessed_since,
        [&](auto statement_id) -> ErrorOr<void> { sizes.total = static_cast<u64>(database->result_column<i64>(statement_id, 0)); return {}; },
        UnixDateTime::earliest()));

    return sizes;
}

u64 StorageJar::TransientStorage::usage(String const& storage_key)
{
    u64 current_size_in_bytes = 0;
    for (auto const& [location, bottle] : m_bottles) {
        if (location.storage_key == storage_key)
            current_size_in_bytes += bottle.usage;
    }
    return current_size_in_bytes;
}

Vector<String> StorageJar::PersistedStorage::storage_keys_in_range(String const& first, String const& end) const
{
    Vector<String> storage_keys;
    auto result = database->try_execute_statement(
        statements.storage_keys_in_range,
        [&](auto statement_id) -> ErrorOr<void> {
            storage_keys.append(database->result_column<String>(statement_id, 0));
            return {};
        },
        to_underlying(StorageEndpointType::LocalStorage), first, end);
    if (result.is_error())
        warnln("Unable to list the storage keys of Web Storage: {}", result.error());
    return storage_keys;
}

}
