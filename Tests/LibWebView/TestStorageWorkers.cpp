/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/QuickSort.h>
#include <AK/Time.h>
#include <LibCore/EventLoop.h>
#include <LibCore/File.h>
#include <LibCore/System.h>
#include <LibDatabase/Database.h>
#include <LibDatabase/Worker.h>
#include <LibFileSystem/FileSystem.h>
#include <LibTest/TemporaryDirectory.h>
#include <LibTest/TestCase.h>
#include <LibURL/Parser.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/IndexedDBStore.h>
#include <LibWebView/ServiceWorkerCaches.h>
#include <LibWebView/ServiceWorkerStore.h>
#include <LibWebView/StorageJar.h>
#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>

using namespace WebView;
using namespace Web::ServiceWorker;
using Database::Worker;

static ServiceWorkerPartition partition(StringView origin)
{
    return {
        .storage_key = { .origin = URL::Parser::basic_parse(origin).release_value().origin() },
        .top_level_site = {},
        .has_cross_site_ancestor = false,
    };
}

static NonnullRefPtr<Database::Database> open_database(Test::TemporaryDirectory const& directory, StringView name)
{
    auto database = MUST(Database::Database::create(directory.path().string(), name));
    MUST(database->set_busy_timeout(Worker::busy_timeout_in_milliseconds));
    return database;
}

namespace {

struct Owner final : public IndexedDBClientOwner {
    virtual void indexed_db_events(u64, ByteBuffer) override { }
    virtual void indexed_db_request_was_malformed() override { }
};

// The stores of an ordinary session, as Application opens them.
struct Profile {
    Profile()
        : local_storage_database(open_database(directory, "Ladybird"sv))
        , session(BrowsingSession::create(IsPrivate::No))
        , fast_worker(MUST(Worker::create()))
    {
        MUST(StorageJar::migrate_schema(local_storage_database));
        jar = MUST(StorageJar::create(local_storage_database, StorageJar::Ownership::Exclusive, fast_worker.ptr()));

        session->storage_pool = MUST(Database::WorkerPool::create());
        auto indexed_db = open_database(directory, "IndexedDB"sv);
        MUST(IndexedDBStore::migrate_schema(indexed_db));
        session->indexed_db_store = MUST(IndexedDBStore::create(indexed_db));

        auto service_workers = open_database(directory, "ServiceWorkers"sv);
        MUST(ServiceWorkerStore::migrate_schema(service_workers));
        cache_store = MUST(ServiceWorkerCacheStore::create(service_workers, LexicalPath::join(directory.path().string(), "ServiceWorkerFiles"sv).string()));
        caches.use_store(*cache_store, session->storage_pool);
    }

    ~Profile()
    {
        caches.finish();
        session = nullptr;
        jar = nullptr;
    }

    CacheStorageResult name(ServiceWorkerPartition const& partition, CacheStorageNameOperation operation, Utf16String cache_name)
    {
        Optional<CacheStorageResult> result;
        caches.perform(partition, client, { CacheStorageNameRequest { .operation = operation, .cache_name = move(cache_name) } }, [&](auto answer) { result = move(answer); });
        loop.spin_until([&] { return result.has_value(); });
        return result.release_value();
    }

    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "storage-workers"sv };
    NonnullRefPtr<Database::Database> local_storage_database;
    RefPtr<BrowsingSession> session;
    NonnullRefPtr<Worker> fast_worker;
    OwnPtr<StorageJar> jar;
    OwnPtr<ServiceWorkerCacheStore> cache_store;
    ServiceWorkerCaches caches;
    Web::HTML::EnvironmentId client { Web::HTML::EnvironmentId::generate() };
};

}

// NB: This comes first, as it forks, which a process with threads had better not.
// A Hub that is killed as it writes leaves a profile that opens, with everything it was told is stored.
TEST_CASE(databases_are_readable_after_the_process_was_killed_as_it_wrote)
{
    Test::TemporaryDirectory directory { "killed"sv };
    MUST(IndexedDBStore::migrate_schema(open_database(directory, "IndexedDB"sv)));
    auto fds = MUST(Core::System::pipe2(O_CLOEXEC));

    auto child = fork();
    VERIFY(child >= 0);
    if (child == 0) {
        auto store = MUST(IndexedDBStore::create(open_database(directory, "IndexedDB"sv)));
        ByteBuffer value = MUST(ByteBuffer::create_zeroed(200'000));
        for (u64 i = 0;; ++i) {
            store->begin_write("https://example.com"sv, "database"sv.bytes());
            store->put_metadata("shape"sv.bytes());
            store->put_record(1, { reinterpret_cast<u8 const*>(&i), sizeof(i) }, value, {});
            store->put_record(2, { reinterpret_cast<u8 const*>(&i), sizeof(i) }, value, {});
            if (!store->end_write(true))
                _exit(1);
            (void)Core::System::write(fds[1].fd(), { &i, sizeof(i) });
        }
    }
    fds[1] = {};
    u64 committed = 0;
    auto read_committed = [&] { return MUST(Core::System::read(fds[0].fd(), { &committed, sizeof(committed) })) == sizeof(committed); };
    while (committed < 20)
        VERIFY(read_committed());
    MUST(Core::System::sleep_ms(3));
    kill(child, SIGKILL);
    int status = 0;
    VERIFY(waitpid(child, &status, 0) == child);
    EXPECT(WIFSIGNALED(status));
    while (read_committed()) { }
    fds[0] = {};

    auto database = open_database(directory, "IndexedDB"sv);
    auto check = MUST(database->prepare_statement("PRAGMA integrity_check;"sv));
    MUST(database->try_execute_statement(check, [&](auto statement_id) -> ErrorOr<void> {
        EXPECT_EQ(database->result_column<String>(statement_id, 0), "ok"sv);
        return {};
    }));
    auto store = MUST(IndexedDBStore::create(database));
    size_t first_records = 0;
    size_t second_records = 0;
    EXPECT(store->load("https://example.com"sv, 1024, [](auto...) { }, [&](ReadonlyBytes, u64 object_store, ReadonlyBytes, Optional<ReadonlyBytes>, size_t value_length, ReadonlyBytes) {
        EXPECT_EQ(value_length, 200'000u);
        ++(object_store == 1 ? first_records : second_records); }));
    // A commit is there with both of its records, or with none.
    EXPECT_EQ(first_records, second_records);
    EXPECT(first_records >= committed + 1);
}

TEST_CASE(a_slow_cache_operation_holds_up_neither_local_storage_nor_indexed_db)
{
    Profile profile;
    auto& registry = IndexedDBRegistry::the();
    auto example = partition("https://example.com"sv);
    auto other = partition("https://other.example"sv);
    // The caches of the other site are open, so that what is measured of them is an answer.
    EXPECT(!profile.name(other, CacheStorageNameOperation::Has, "cache"_utf16).get<bool>());

    // An operation of the Cache API that takes 500 ms while it writes to the database.
    Atomic<bool> is_writing { false };
    Atomic<bool> is_done { false };
    auto slow_database = open_database(profile.directory, "ServiceWorkers"sv);
    profile.caches.worker_for_testing(example)->run(0, [&]() -> ErrorOr<void> {
        auto result = slow_database->transaction([&]() -> ErrorOr<void> {
            is_writing = true;
            return Core::System::sleep_ms(500);
        });
        is_done = true;
        return result;
    });
    while (!is_writing)
        MUST(Core::System::sleep_ms(1));

    auto spin_for = [&](auto start) {
        bool has_answer = false;
        auto began = MonotonicTime::now();
        start([&] { has_answer = true; });
        profile.loop.spin_until([&] { return has_answer; });
        return (MonotonicTime::now() - began).to_microseconds();
    };

    Vector<i64> local_storage_times;
    Vector<i64> indexed_db_times;
    Vector<i64> cache_read_times;
    Owner owner;
    size_t rounds = 0;
    for (; rounds < 20 && !is_done; ++rounds) {
        // What localStorage does for a page that waits: a write, and the load of a whole bottle after it.
        local_storage_times.append(spin_for([&](auto done) {
            StorageBottleLocation bottle { StorageEndpointType::LocalStorage, "https://other.example"_string };
            profile.jar->write_later(bottle, StorageJar::SetItem { Utf16String::number(rounds), "value"_utf16 }, [](auto outcome) {
                EXPECT(outcome.result == StorageJar::WriteOutcome::Result::Written);
            });
            profile.jar->load_bottle_later(bottle, [&, done](auto contents) {
                EXPECT_EQ(contents.value().items.size(), rounds + 1);
                done();
            });
        }));

        // The first use of IndexedDB by a site: its worker opens a connection, loads the rows and answers.
        indexed_db_times.append(spin_for([&](auto done) {
            auto storage_key = MUST(String::formatted("https://site{}.example", rounds));
            auto client = registry.connect(*profile.session, storage_key, owner).value();
            registry.usage(*profile.session, storage_key, [&, client, done](u64) {
                registry.disconnect(owner, client);
                done();
            });
        }));

        // A read of another site's caches.
        cache_read_times.append(spin_for([&](auto done) {
            profile.caches.usage(other, [done](u64) { done(); });
        }));
    }
    EXPECT(!is_done);
    EXPECT_EQ(rounds, 20u);
    // Each answer comes long before the operation is done, and the typical one within what a page would notice. A busy
    // machine may hold up a single one for longer than that.
    auto expect_answers = [](StringView what, Vector<i64>& times, i64 limit) {
        quick_sort(times);
        auto median = times[times.size() / 2];
        outln("{} during a cache operation of 500 ms: median {} us, slowest {} us of {}", what, median, times.last(), times.size());
        EXPECT(median < limit);
        EXPECT(times.last() < 200'000);
    };
    expect_answers("localStorage"sv, local_storage_times, 5'000);
    expect_answers("IndexedDB of another site"sv, indexed_db_times, 20'000);
    expect_answers("Caches of another site"sv, cache_read_times, 20'000);

    // Clearing data waits for the operation.
    profile.caches.remove_caches_written_since(UnixDateTime::epoch());
    EXPECT(is_done);
}

TEST_CASE(a_commit_of_indexed_db_holds_up_no_reads_and_no_local_storage)
{
    Profile profile;
    auto& registry = IndexedDBRegistry::the();
    Owner owner;
    auto client = registry.connect(*profile.session, "https://example.com"_string, owner).value();
    Atomic<bool> is_writing { false };
    Atomic<bool> is_done { false };
    auto slow_database = open_database(profile.directory, "IndexedDB"sv);
    registry.worker_for_testing(*profile.session, "https://example.com"_string)->run(0, [&]() -> ErrorOr<void> {
        auto result = slow_database->transaction([&]() -> ErrorOr<void> {
            is_writing = true;
            return Core::System::sleep_ms(500);
        });
        is_done = true;
        return result;
    });
    while (!is_writing)
        MUST(Core::System::sleep_ms(1));

    auto began = MonotonicTime::now();
    size_t answers = 0;
    registry.usage(*profile.session, "https://other.example"_string, [&](u64) { ++answers; });
    profile.jar->load_bottle_later({ StorageEndpointType::LocalStorage, "https://other.example"_string }, [&](auto) { ++answers; });
    profile.loop.spin_until([&] { return answers == 2; });
    EXPECT((MonotonicTime::now() - began).to_milliseconds() < 200);
    EXPECT(!is_done);
    // NB: The worker still uses the database of this function.
    registry.finish(*profile.session);
    EXPECT(is_done);
    registry.disconnect(owner, client);
}

TEST_CASE(caches_of_each_partition_keep_what_they_have)
{
    Profile profile;
    for (int i = 0; i < 30; ++i) {
        auto client = Web::HTML::EnvironmentId::generate();
        auto site = partition(MUST(String::formatted("https://site{}.example", i)));
        bool has_answer = false;
        profile.caches.perform(site, client, { CacheStorageNameRequest { .operation = CacheStorageNameOperation::Open, .cache_name = "cache"_utf16 } }, [&](auto result) {
            EXPECT(!result.template has<CacheStorageError>());
            has_answer = true;
        });
        profile.loop.spin_until([&] { return has_answer; });
        profile.caches.client_was_discarded(client);
        profile.caches.finish();
    }
    // Those without a client close again, and open with what the store has.
    EXPECT(profile.caches.open_partition_count_for_testing() <= 9u);
    EXPECT(profile.name(partition("https://site0.example"sv), CacheStorageNameOperation::Has, "cache"_utf16).get<bool>());
    EXPECT(!profile.name(partition("https://site0.example"sv), CacheStorageNameOperation::Has, "another"_utf16).get<bool>());

    // What is removed is removed from the open and the closed ones, and nothing else is.
    auto removed = partition("https://site1.example"sv);
    profile.caches.remove_caches_of_partitions_matching([&](auto const& candidate) { return candidate == removed; });
    EXPECT(!profile.name(removed, CacheStorageNameOperation::Has, "cache"_utf16).get<bool>());
    EXPECT(profile.name(partition("https://site2.example"sv), CacheStorageNameOperation::Has, "cache"_utf16).get<bool>());
}

TEST_CASE(rows_move_out_of_the_database_of_an_older_version_once)
{
    Test::TemporaryDirectory directory { "take-rows"sv };
    auto old_database = open_database(directory, "Ladybird"sv);
    auto new_database = open_database(directory, "IndexedDB"sv);
    MUST(IndexedDBStore::migrate_schema(old_database));
    MUST(IndexedDBStore::migrate_schema(new_database));
    auto old_store = MUST(IndexedDBStore::create(old_database));
    auto new_store = MUST(IndexedDBStore::create(new_database));
    auto write = [](auto& store, StringView value) {
        store.begin_write("https://example.com"sv, "database"sv.bytes());
        store.put_metadata("shape"sv.bytes());
        store.put_record(1, "key"sv.bytes(), value.bytes(), {});
        EXPECT(store.end_write(false));
    };
    auto values = [](auto& store) {
        Vector<ByteString> values;
        store.load("https://example.com"sv, 1024, [](auto...) { }, [&](ReadonlyBytes, u64, ReadonlyBytes, Optional<ReadonlyBytes> value, size_t, ReadonlyBytes) { values.append(ByteString { *value }); });
        return values;
    };
    static constexpr Array tables { "IndexedDBDatabases"sv, "IndexedDBRecords"sv };

    write(*old_store, "first"sv);
    TRY_OR_FAIL(new_database->take_rows_from(old_database, tables));
    EXPECT_EQ(values(*new_store), (Vector<ByteString> { "first" }));
    EXPECT(values(*old_store).is_empty());

    // What an older version writes later does not replace what is newer.
    write(*old_store, "stale"sv);
    TRY_OR_FAIL(new_database->take_rows_from(old_database, tables));
    EXPECT_EQ(values(*new_store), (Vector<ByteString> { "first" }));
    EXPECT(values(*old_store).is_empty());
}

TEST_CASE(a_session_whose_stores_are_locked_opens_and_has_them_the_next_time)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "locked-start"sv };
    auto path = directory.path().string();
    // The profile of an older version, which has everything in one database.
    auto browsing_database = open_database(directory, "Ladybird"sv);
    MUST(IndexedDBStore::migrate_schema(browsing_database));
    MUST(ServiceWorkerStore::migrate_schema(browsing_database));
    {
        auto store = MUST(IndexedDBStore::create(browsing_database));
        store->begin_write("https://example.com"sv, "database"sv.bytes());
        store->put_metadata("shape"sv.bytes());
        store->put_record(1, "key"sv.bytes(), "value"sv.bytes(), {});
        EXPECT(store->end_write(false));
    }
    auto example = partition("https://example.com"sv);
    {
        auto store = MUST(ServiceWorkerCacheStore::create(browsing_database, LexicalPath::join(path, "ServiceWorkers"sv).string()));
        ServiceWorkerCacheStorage storage;
        storage.load_stored_caches(*store);
        (void)storage.perform(example, Web::HTML::EnvironmentId::generate(), { CacheStorageNameRequest { .operation = CacheStorageNameOperation::Open, .cache_name = "cache"_utf16 } });
    }

    auto open_session = [&](i32 busy_timeout_in_milliseconds) {
        auto session = BrowsingSession::create(IsPrivate::No);
        session->storage_pool = MUST(Database::WorkerPool::create());
        session->open_site_stores(path, browsing_database, busy_timeout_in_milliseconds);
        return session;
    };

    {
        // Another process holds the locks for longer than the browser waits.
        auto indexed_db = open_database(directory, "IndexedDB"sv);
        auto service_workers = open_database(directory, "ServiceWorkers"sv);
        MUST(indexed_db->execute_raw("BEGIN IMMEDIATE;"));
        MUST(service_workers->execute_raw("BEGIN IMMEDIATE;"));
        auto session = open_session(100);
        EXPECT(!session->indexed_db_store);
        EXPECT(!session->service_worker_store);
        EXPECT(!session->service_worker_reader);
        EXPECT(!session->service_worker_cache_store);

        // The session keeps things in memory, and nothing of the profile was touched.
        Owner owner;
        auto client = IndexedDBRegistry::the().connect(*session, "https://example.com"_string, owner);
        EXPECT(client.has_value());
        IndexedDBRegistry::the().disconnect(owner, *client);
        MUST(indexed_db->execute_raw("ROLLBACK;"));
        MUST(service_workers->execute_raw("ROLLBACK;"));
    }

    auto session = open_session(1000);
    EXPECT(session->indexed_db_store);
    EXPECT(session->service_worker_store);
    EXPECT(session->service_worker_cache_store);
    size_t records = 0;
    EXPECT(session->indexed_db_store->load("https://example.com"sv, 1024, [](auto...) { }, [&](auto...) { ++records; }));
    EXPECT_EQ(records, 1u);
    EXPECT_EQ(MUST(session->service_worker_cache_store->load_caches()).caches.size(), 1u);
}
