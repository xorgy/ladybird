/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/Mutex.h>
#include <AK/ScopeGuard.h>
#include <AK/Time.h>
#include <LibCore/System.h>
#include <LibDatabase/Database.h>
#include <LibTest/TemporaryDirectory.h>
#include <LibTest/TestCase.h>
#include <LibThreading/Thread.h>
#include <signal.h>
#include <sqlite3.h>
#include <sys/wait.h>
#include <unistd.h>

using DB = Database::Database;

static constexpr Array tables { "Items"sv, "Other"sv };

static void create_tables(DB& database)
{
    MUST(database.execute_raw("CREATE TABLE IF NOT EXISTS Items (id INTEGER PRIMARY KEY, value BLOB); CREATE TABLE IF NOT EXISTS Other (id INTEGER PRIMARY KEY, value BLOB);"));
}

static i64 count_rows(DB& database, StringView table)
{
    i64 count = 0;
    auto statement = MUST(database.prepare_statement(ByteString::formatted("SELECT COUNT(*) FROM {};", table)));
    MUST(database.try_execute_statement(statement, [&](auto statement_id) -> ErrorOr<void> {
        count = database.result_column<i64>(statement_id, 0);
        return {};
    }));
    return count;
}

// NB: This comes first, as it forks, which a process with threads had better not.
TEST_CASE(a_move_of_rows_that_is_killed_loses_none_and_is_finished_by_the_next)
{
    // Each time the process is killed a bit later, from before the move to after it.
    size_t in_old = 0;
    size_t in_new = 0;
    for (int step = 0; step < 60; ++step) {
        Test::TemporaryDirectory directory { "killed-move"sv };
        auto path = directory.path().string();
        {
            auto old_database = MUST(DB::create(path, "Old"sv));
            create_tables(old_database);
            for (int i = 0; i < 20; ++i)
                MUST(old_database->execute_raw("INSERT INTO Items (value) VALUES (zeroblob(100000)); INSERT INTO Other (value) VALUES (zeroblob(1000));"));
        }
        auto fds = MUST(Core::System::pipe2(O_CLOEXEC));
        auto child = fork();
        VERIFY(child >= 0);
        if (child == 0) {
            auto old_database = MUST(DB::create(path, "Old"sv));
            auto new_database = MUST(DB::create(path, "New"sv));
            create_tables(new_database);
            (void)Core::System::write(fds[1].fd(), "x"sv.bytes());
            MUST(new_database->take_rows_from(old_database, tables));
            _exit(0);
        }
        u8 byte = 0;
        MUST(Core::System::read(fds[0].fd(), { &byte, 1 }));
        usleep(step * 150);
        kill(child, SIGKILL);
        int status = 0;
        VERIFY(waitpid(child, &status, 0) == child);

        auto old_database = MUST(DB::create(path, "Old"sv));
        auto new_database = MUST(DB::create(path, "New"sv));
        (count_rows(new_database, "Items"sv) > 0 ? in_new : in_old)++;
        // Whatever the first one left, the next start has everything once, in the new database.
        MUST(new_database->take_rows_from(old_database, tables));
        EXPECT_EQ(count_rows(new_database, "Items"sv), 20);
        EXPECT_EQ(count_rows(new_database, "Other"sv), 20);
        EXPECT_EQ(count_rows(old_database, "Items"sv), 0);
        EXPECT_EQ(count_rows(old_database, "Other"sv), 0);
    }
    outln("Killed before the copy was there: {}, after it: {}", in_old, in_new);
}

TEST_CASE(opening_a_database_waits_for_a_lock_that_is_held)
{
    Test::TemporaryDirectory directory { "held-lock"sv };
    auto path = directory.path().string();
    // NB: The holder is not in WAL mode, so its lock stops readers too, as one does that restores a log.
    auto holder = TRY_OR_FAIL(DB::create(path, "Test"sv, { .journal_mode = DB::JournalMode::Delete }));
    create_tables(holder);
    TRY_OR_FAIL(holder->execute_raw("BEGIN EXCLUSIVE;"));
    auto thread = Threading::Thread::construct("Holder"sv, [&] {
        MUST(Core::System::sleep_ms(300));
        MUST(holder->execute_raw("COMMIT;"));
        return 0;
    });
    thread->start();
    auto opened = DB::create(path, "Test"sv, { .journal_mode = DB::JournalMode::Delete, .busy_timeout_in_milliseconds = 5000 });
    (void)thread->join();
    EXPECT(!opened.is_error());
}

TEST_CASE(a_lock_that_is_never_released_ends_the_wait_in_time)
{
    Test::TemporaryDirectory directory { "kept-lock"sv };
    auto path = directory.path().string();
    auto holder = TRY_OR_FAIL(DB::create(path, "Test"sv));
    create_tables(holder);
    auto other = TRY_OR_FAIL(DB::create(path, "Test"sv, { .busy_timeout_in_milliseconds = 200 }));
    TRY_OR_FAIL(holder->execute_raw("BEGIN IMMEDIATE;"));

    auto began = MonotonicTime::now();
    EXPECT(other->transaction([] { return ErrorOr<void> {}; }).is_error());
    auto waited = (MonotonicTime::now() - began).to_milliseconds();
    EXPECT(waited >= 200);
    EXPECT(waited < 5000);

    // Reads do not wait for a writer, and the next write works once the lock is free.
    EXPECT_EQ(count_rows(other, "Items"sv), 0);
    TRY_OR_FAIL(holder->execute_raw("COMMIT;"));
    EXPECT(!other->transaction([] { return ErrorOr<void> {}; }).is_error());
}

// A file system that tells which file is written and when the disk has it.
namespace {

struct File {
    sqlite3_file base;
    char name[32];
    // The real file follows.
    sqlite3_file* real() { return reinterpret_cast<sqlite3_file*>(this + 1); }
};

struct Event {
    bool is_sync { false };
    ByteString file;
};

}

static sqlite3_vfs* s_real_vfs;
static Vector<Event>* s_events;

static File& as_file(sqlite3_file* file) { return *reinterpret_cast<File*>(file); }

static sqlite3_io_methods const s_methods {
    .iVersion = 2,
    .xClose = [](sqlite3_file* file) { return as_file(file).real()->pMethods->xClose(as_file(file).real()); },
    .xRead = [](sqlite3_file* file, void* data, int size, sqlite3_int64 offset) { return as_file(file).real()->pMethods->xRead(as_file(file).real(), data, size, offset); },
    .xWrite = [](sqlite3_file* file, void const* data, int size, sqlite3_int64 offset) {
        s_events->append({ false, as_file(file).name });
        return as_file(file).real()->pMethods->xWrite(as_file(file).real(), data, size, offset); },
    .xTruncate = [](sqlite3_file* file, sqlite3_int64 size) { return as_file(file).real()->pMethods->xTruncate(as_file(file).real(), size); },
    .xSync = [](sqlite3_file* file, int flags) {
        s_events->append({ true, as_file(file).name });
        return as_file(file).real()->pMethods->xSync(as_file(file).real(), flags); },
    .xFileSize = [](sqlite3_file* file, sqlite3_int64* size) { return as_file(file).real()->pMethods->xFileSize(as_file(file).real(), size); },
    .xLock = [](sqlite3_file* file, int lock) { return as_file(file).real()->pMethods->xLock(as_file(file).real(), lock); },
    .xUnlock = [](sqlite3_file* file, int lock) { return as_file(file).real()->pMethods->xUnlock(as_file(file).real(), lock); },
    .xCheckReservedLock = [](sqlite3_file* file, int* result) { return as_file(file).real()->pMethods->xCheckReservedLock(as_file(file).real(), result); },
    .xFileControl = [](sqlite3_file* file, int operation, void* argument) { return as_file(file).real()->pMethods->xFileControl(as_file(file).real(), operation, argument); },
    .xSectorSize = [](sqlite3_file* file) { return as_file(file).real()->pMethods->xSectorSize(as_file(file).real()); },
    .xDeviceCharacteristics = [](sqlite3_file* file) { return as_file(file).real()->pMethods->xDeviceCharacteristics(as_file(file).real()); },
    .xShmMap = [](sqlite3_file* file, int region, int size, int extend, void volatile** memory) { return as_file(file).real()->pMethods->xShmMap(as_file(file).real(), region, size, extend, memory); },
    .xShmLock = [](sqlite3_file* file, int offset, int count, int flags) { return as_file(file).real()->pMethods->xShmLock(as_file(file).real(), offset, count, flags); },
    .xShmBarrier = [](sqlite3_file* file) { as_file(file).real()->pMethods->xShmBarrier(as_file(file).real()); },
    .xShmUnmap = [](sqlite3_file* file, int remove) { return as_file(file).real()->pMethods->xShmUnmap(as_file(file).real(), remove); },
    .xFetch = nullptr,
    .xUnfetch = nullptr,
};

TEST_CASE(the_disk_has_the_copied_rows_before_the_old_ones_go)
{
    Vector<Event> events;
    s_events = &events;
    s_real_vfs = sqlite3_vfs_find(nullptr);
    auto vfs = *s_real_vfs;
    vfs.zName = "telling";
    vfs.szOsFile = static_cast<int>(sizeof(File)) + s_real_vfs->szOsFile;
    vfs.xOpen = [](sqlite3_vfs*, char const* path, sqlite3_file* file, int flags, int* out_flags) {
        auto& ours = as_file(file);
        ours.base.pMethods = nullptr;
        auto name = path ? LexicalPath::basename(path) : ByteString { "temporary" };
        (void)name.view().copy_characters_to_buffer(ours.name, sizeof(ours.name));
        auto result = s_real_vfs->xOpen(s_real_vfs, path, ours.real(), flags, out_flags);
        if (result == SQLITE_OK)
            ours.base.pMethods = &s_methods;
        return result;
    };
    VERIFY(sqlite3_vfs_register(&vfs, 1) == SQLITE_OK);
    ScopeGuard restore = [&] {
        sqlite3_vfs_unregister(&vfs);
        sqlite3_vfs_register(s_real_vfs, 1);
    };

    Test::TemporaryDirectory directory { "order"sv };
    auto old_database = TRY_OR_FAIL(DB::create(directory.path().string(), "Old"sv));
    auto new_database = TRY_OR_FAIL(DB::create(directory.path().string(), "New"sv));
    create_tables(old_database);
    create_tables(new_database);
    TRY_OR_FAIL(old_database->execute_raw("INSERT INTO Items (value) VALUES (zeroblob(5000));"));
    events.clear();
    TRY_OR_FAIL(new_database->take_rows_from(old_database, tables));

    // The copy, then the disk, and only then the deletion.
    Optional<size_t> last_copy;
    Optional<size_t> synced;
    Optional<size_t> deletion;
    for (size_t i = 0; i < events.size(); ++i) {
        auto const& event = events[i];
        if (event.file == "New.db-wal"sv && !event.is_sync)
            last_copy = i;
        else if (event.file == "New.db-wal"sv)
            synced = i;
        else if (event.file == "Old.db-wal"sv && !event.is_sync && !deletion.has_value())
            deletion = i;
    }
    EXPECT(last_copy.has_value() && deletion.has_value());
    EXPECT(synced.has_value());
    if (synced.has_value() && last_copy.has_value() && deletion.has_value()) {
        EXPECT(*synced > *last_copy);
        EXPECT(*deletion > *synced);
    }
}
