/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <AK/Array.h>
#include <AK/ConditionVariable.h>
#include <AK/Mutex.h>
#include <AK/OwnPtr.h>
#include <AK/ScopeGuard.h>
#include <AK/Time.h>
#include <LibCore/EventLoop.h>
#include <LibCore/System.h>
#include <LibCore/Timer.h>
#include <LibDatabase/Database.h>
#include <LibDatabase/Worker.h>
#include <LibTest/TemporaryDirectory.h>
#include <LibTest/TestCase.h>
#include <pthread.h>
#include <unistd.h>

using DB = Database::Database;
using Database::Worker;

namespace {

NonnullRefPtr<DB> open(ByteString const& directory)
{
    auto database = MUST(DB::create(directory, "Test"sv, { .foreign_keys = DB::ForeignKeys::Yes }));
    MUST(database->set_busy_timeout(10'000));
    MUST(database->execute_raw(R"#(
        CREATE TABLE IF NOT EXISTS Numbers (number INTEGER PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS Halves (half INTEGER REFERENCES Numbers(number) DEFERRABLE INITIALLY DEFERRED);
    )#"));
    return database;
}

ErrorOr<void> insert(DB& database, int number)
{
    return database.execute_raw(ByteString::formatted("INSERT INTO Numbers VALUES ({});", number));
}

Vector<int> numbers(DB& database)
{
    Vector<int> numbers;
    auto statement = MUST(database.prepare_statement("SELECT number FROM Numbers ORDER BY number;"sv));
    database.execute_statement(statement, [&](auto statement_id) -> ErrorOr<void> {
        numbers.append(database.result_column<int>(statement_id, 0));
        return {};
    });
    return numbers;
}

// Holds the worker until it is let go.
class Gate {
public:
    void close(Worker& worker)
    {
        worker.run(0, [this]() -> ErrorOr<void> {
            MutexLocker locker { m_mutex };
            m_is_reached = true;
            m_changed.broadcast();
            m_changed.wait_while([this] { return !m_is_open; });
            return {};
        });
        MutexLocker locker { m_mutex };
        m_changed.wait_while([this] { return !m_is_reached; });
    }
    void open()
    {
        MutexLocker locker { m_mutex };
        m_is_open = true;
        m_changed.broadcast();
    }

private:
    Mutex m_mutex;
    ConditionVariable m_changed { m_mutex };
    bool m_is_reached { false };
    bool m_is_open { false };
};

}

TEST_CASE(work_sees_what_was_written_before_it)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "worker"sv };
    auto database = open(directory.path().string());
    auto worker = TRY_OR_FAIL(Worker::create());

    Vector<int> order;
    Vector<int> seen;
    for (int i = 0; i < 100; ++i) {
        worker->write(
            database, 0, [&, i] { return insert(database, i); },
            [&, i](ErrorOr<void> result) {
                EXPECT(!result.is_error());
                order.append(i);
            });
    }
    worker->run(
        0,
        [&]() -> ErrorOr<void> {
            seen = numbers(database);
            return {};
        },
        [&](ErrorOr<void>) { order.append(100); });
    loop.spin_until([&] { return order.size() == 101; });
    EXPECT_EQ(seen.size(), 100u);
    for (int i = 0; i <= 100; ++i)
        EXPECT_EQ(order[i], i);
}

TEST_CASE(events_are_handled_while_a_write_waits)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "worker"sv };
    auto database = open(directory.path().string());
    auto other = open(directory.path().string());
    auto worker = TRY_OR_FAIL(Worker::create());

    // Another connection writes for half a second, for which SQLite makes this write wait.
    TRY_OR_FAIL(other->execute_raw("BEGIN IMMEDIATE;"));
    bool is_written = false;
    worker->write(
        database, 0, [&] { return insert(database, 1); },
        [&](ErrorOr<void> result) {
            EXPECT(!result.is_error());
            is_written = true;
        });

    auto start = MonotonicTime::now();
    auto last = start;
    auto longest = AK::Duration::zero();
    size_t event_count = 0;
    RefPtr<Core::Timer> timer;
    timer = Core::Timer::create_repeating(AK::Duration::from_milliseconds(5), [&] {
        auto now = MonotonicTime::now();
        longest = max(longest, now - last);
        last = now;
        ++event_count;
        EXPECT(!is_written);
        if (now - start >= AK::Duration::from_milliseconds(500)) {
            timer->stop();
            MUST(other->execute_raw("COMMIT;"));
        }
    });
    timer->start();
    loop.spin_until([&] { return is_written; });
    EXPECT(event_count >= 20);
    EXPECT(longest < AK::Duration::from_milliseconds(250));
    EXPECT_EQ(numbers(other), (Vector<int> { 1 }));
}

TEST_CASE(work_that_fails_takes_back_only_its_own_changes)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "worker"sv };
    auto database = open(directory.path().string());
    auto worker = TRY_OR_FAIL(Worker::create());

    Gate gate;
    gate.close(*worker);
    Vector<bool> failed;
    auto post = [&](int number, bool fails) {
        worker->write(
            database, 0,
            [&, number, fails]() -> ErrorOr<void> {
                TRY(insert(database, number));
                if (fails)
                    return Error::from_string_literal("Failed");
                return {};
            },
            [&](ErrorOr<void> result) { failed.append(result.is_error()); });
    };
    post(1, false);
    post(2, true);
    post(3, false);
    // The number is there already.
    post(1, false);
    gate.open();
    loop.spin_until([&] { return failed.size() == 4; });
    EXPECT_EQ(failed, (Vector<bool> { false, true, false, true }));
    EXPECT_EQ(numbers(database), (Vector<int> { 1, 3 }));
}

TEST_CASE(a_commit_that_fails_fails_all_that_it_would_have_written)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "worker"sv };
    auto database = open(directory.path().string());
    auto worker = TRY_OR_FAIL(Worker::create());

    Gate gate;
    gate.close(*worker);
    Vector<bool> failed;
    auto on_complete = [&] { return [&](ErrorOr<void> result) { failed.append(result.is_error()); }; };
    worker->write(database, 0, [&] { return insert(database, 1); }, on_complete());
    // SQLite looks for the number that this refers to as it commits.
    worker->write(database, 0, [&] { return database->execute_raw("INSERT INTO Halves VALUES (77);"); }, on_complete());
    gate.open();
    loop.spin_until([&] { return failed.size() == 2; });
    EXPECT_EQ(failed, (Vector<bool> { true, true }));
    EXPECT(numbers(database).is_empty());

    // Work that ends the transaction itself, as a full disk does, takes back what came before it, but not what follows.
    Gate second_gate;
    second_gate.close(*worker);
    failed.clear();
    worker->write(database, 0, [&] { return insert(database, 1); }, on_complete());
    worker->write(
        database, 0, [&]() -> ErrorOr<void> {
            TRY(database->execute_raw("ROLLBACK;"));
            return Error::from_string_literal("Failed");
        },
        on_complete());
    worker->write(database, 0, [&] { return insert(database, 3); }, on_complete());
    second_gate.open();
    loop.spin_until([&] { return failed.size() == 3; });
    EXPECT_EQ(failed, (Vector<bool> { true, true, false }));
    EXPECT_EQ(numbers(database), (Vector<int> { 3 }));
}

TEST_CASE(work_beyond_the_capacity_is_turned_away)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "worker"sv };
    auto database = open(directory.path().string());
    auto worker = TRY_OR_FAIL(Worker::create(10'000));

    // Work of any size runs if nothing waits.
    worker->write(database, 50'000, [&] { return insert(database, 1); });
    worker->finish();

    Gate gate;
    gate.close(*worker);
    worker->write(database, 6'000, [&] { return insert(database, 2); });
    Optional<bool> is_refused;
    size_t earlier_count = 0;
    worker->run(0, [] { return ErrorOr<void> {}; }, [&](auto) { ++earlier_count; });
    worker->write(database, 6'000, [&] { return insert(database, 3); }, [&](auto result) {
        is_refused = result.is_error();
        // It is told in its turn.
        EXPECT_EQ(earlier_count, 1u); });
    worker->write(database, 6'000, [&] { return insert(database, 4); }, {}, Worker::Importance::Required);
    gate.open();
    worker->finish();
    worker->write(database, 6'000, [&] { return insert(database, 5); });
    worker->finish();
    EXPECT_EQ(numbers(database), (Vector<int> { 1, 2, 4, 5 }));
    EXPECT_EQ(is_refused, true);
}

TEST_CASE(a_worker_that_ends_runs_what_waits)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "worker"sv };
    auto database = open(directory.path().string());
    auto other = open(directory.path().string());
    RefPtr<Worker> worker = TRY_OR_FAIL(Worker::create());

    TRY_OR_FAIL(other->execute_raw("BEGIN IMMEDIATE;"));
    for (int i = 0; i < 10; ++i)
        worker->write(database, 0, [&, i] { return insert(database, i); });
    auto releaser = Threading::Thread::construct("Releaser"sv, [&] {
        usleep(100'000);
        MUST(other->execute_raw("COMMIT;"));
        return 0;
    });
    releaser->start();
    worker = nullptr;
    EXPECT_EQ(numbers(database).size(), 10u);
    (void)releaser->join();
}

TEST_CASE(finish_waits_for_work_that_completions_post)
{
    Core::EventLoop loop;
    auto worker = TRY_OR_FAIL(Worker::create());

    // The event loop uses what belongs to the worker once finish() returned, so nothing may still run there.
    int value = 0;
    int told = 0;
    auto increase = [&]() -> ErrorOr<void> {
        usleep(20'000);
        ++value;
        return {};
    };
    worker->run(0, [&] { return increase(); }, [&](auto) { worker->run(0, [&] { return increase(); }, [&](auto) { worker->run(0, [&] { return increase(); }, [&](auto) { ++told; }); }); });
    worker->finish();
    EXPECT_EQ(value, 3);
    EXPECT_EQ(told, 1);
}

TEST_CASE(nobody_hears_from_a_worker_that_is_gone)
{
    Core::EventLoop loop;
    RefPtr<Worker> worker = TRY_OR_FAIL(Worker::create());

    bool did_run = false;
    bool is_told = false;
    worker->run(
        0,
        [&]() -> ErrorOr<void> {
            did_run = true;
            return {};
        },
        [&](auto) { is_told = true; });
    worker = nullptr;
    EXPECT(did_run);
    loop.pump(Core::EventLoop::WaitMode::PollForEvents);
    EXPECT(!is_told);
}

TEST_CASE(what_the_worker_computes_comes_back_in_order)
{
    Core::EventLoop loop;
    auto worker = TRY_OR_FAIL(Worker::create());
    Gate gate;
    gate.close(*worker);

    auto const event_loop_thread = pthread_self();
    Vector<int> results;
    for (int i = 0; i < 3; ++i) {
        Database::compute_on<int>(
            worker.ptr(), 0,
            [i, event_loop_thread] {
                EXPECT(pthread_self() != event_loop_thread);
                return i * 10;
            },
            [&](ErrorOr<int> result) { results.append(result.value()); });
    }
    EXPECT(results.is_empty());
    gate.open();
    worker->finish();
    EXPECT_EQ(results, (Vector<int> { 0, 10, 20 }));

    // Without a worker, the caller has the result as this returns.
    Database::compute_on<int>(nullptr, 0, [] { return 30; }, [&](ErrorOr<int> result) { results.append(result.value()); });
    EXPECT_EQ(results.last(), 30);

    // Work that is turned away says so.
    Gate other_gate;
    auto small = TRY_OR_FAIL(Worker::create(100));
    other_gate.close(*small);
    bool failed = false;
    auto on_complete = [&](ErrorOr<int> result) { failed = result.is_error(); };
    small->run(1000, []() -> ErrorOr<void> { return {}; }, {}, Worker::Importance::Required);
    Database::compute_on<int>(small.ptr(), 1000, [] { return 1; }, move(on_complete), Worker::Importance::Refusable);
    other_gate.open();
    small->finish();
    EXPECT(failed);
}

TEST_CASE(workers_of_a_pool_do_not_wait_for_each_other)
{
    Core::EventLoop loop;
    auto pool = TRY_OR_FAIL(Database::WorkerPool::create(3));
    auto slow = Worker::create_in(*pool);
    Gate gate;
    gate.close(*slow);

    // The work of each worker runs in order, whichever thread has it.
    Vector<NonnullRefPtr<Worker>> workers;
    for (int i = 0; i < 20; ++i)
        workers.append(Worker::create_in(*pool));
    Array<Vector<int>, 20> order;
    for (int round = 0; round < 50; ++round) {
        for (int i = 0; i < 20; ++i)
            workers[i]->run(0, [&order, i, round]() -> ErrorOr<void> { order[i].append(round); return {}; }, {});
    }
    for (int i = 0; i < 20; ++i) {
        workers[i]->finish();
        EXPECT_EQ(order[i].size(), 50u);
        for (int round = 0; round < 50; ++round)
            EXPECT_EQ(order[i][round], round);
        EXPECT(workers[i]->is_idle());
    }
    EXPECT(!slow->is_idle());

    // A worker that goes away has run everything, and the pool may go first.
    bool ran = false;
    slow->run(0, [&]() -> ErrorOr<void> { ran = true; return {}; }, {});
    pool = TRY_OR_FAIL(Database::WorkerPool::create(1));
    gate.open();
    {
        auto going = move(slow);
    }
    EXPECT(ran);
}

TEST_CASE(commits_leave_a_long_log_to_another_connection)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "checkpoints"sv };
    auto database = TRY_OR_FAIL(Database::Database::create(directory.path().string(), "Test"sv));
    auto other = TRY_OR_FAIL(Database::Database::create(directory.path().string(), "Test"sv));
    TRY_OR_FAIL(database->execute_raw("CREATE TABLE Blobs (value BLOB);"));
    size_t calls = 0;
    database->leave_checkpoints_to([&] { ++calls; });
    auto path = directory.path().append("Test.db"sv).string();
    auto size_before = TRY_OR_FAIL(Core::System::stat(path)).st_size;
    for (int i = 0; i < 8; ++i)
        TRY_OR_FAIL(database->execute_raw("INSERT INTO Blobs VALUES (zeroblob(1000000));"));
    EXPECT(calls >= 3u);
    EXPECT(calls < 8u);
    EXPECT_EQ(TRY_OR_FAIL(Core::System::stat(path)).st_size, size_before);

    TRY_OR_FAIL(other->checkpoint());
    EXPECT(TRY_OR_FAIL(Core::System::stat(path)).st_size > 8'000'000);
    calls = 0;
    TRY_OR_FAIL(database->execute_raw("INSERT INTO Blobs VALUES (zeroblob(10));"));
    EXPECT_EQ(calls, 0u);
}

TEST_CASE(what_waits_for_long_is_named)
{
    Core::EventLoop loop;
    Mutex mutex;
    Vector<ByteString> lines;
    Worker::set_report_for_testing(AK::Duration::from_milliseconds(20), [&](StringView line) {
        MutexLocker locker { mutex };
        lines.append(line);
    });
    ScopeGuard restore = [] { Worker::set_report_for_testing(Worker::report_after, {}); };
    auto wait_for_line = [&](StringView part) {
        auto deadline = MonotonicTime::now() + AK::Duration::from_seconds(10);
        while (MonotonicTime::now() < deadline) {
            {
                MutexLocker locker { mutex };
                if (any_of(lines, [&](auto const& line) { return line.contains(part); }))
                    return true;
            }
            MUST(Core::System::sleep_ms(1));
        }
        return false;
    };

    auto pool = TRY_OR_FAIL(Database::WorkerPool::create(1));
    auto running = Worker::create_in(*pool);
    running->set_name("first"sv);
    auto queued = Worker::create_in(*pool);
    queued->set_name("second"sv);
    Test::TemporaryDirectory directory { "named-waits"sv };
    auto database = TRY_OR_FAIL(DB::create(directory.path().string(), "Test"sv));
    auto holder = TRY_OR_FAIL(DB::create(directory.path().string(), "Test"sv));
    TRY_OR_FAIL(database->set_busy_timeout(10'000));

    // One waits for a lock, and the other for the only thread, which the first has.
    TRY_OR_FAIL(holder->execute_raw("BEGIN IMMEDIATE;"));
    running->write(database, 0, []() -> ErrorOr<void> { return {}; });
    bool is_told = false;
    queued->run(0, []() -> ErrorOr<void> { return {}; }, [&](ErrorOr<void>) { is_told = true; });
    EXPECT(wait_for_line("worker=first stage=running in=Database::wait_for_lock"sv));
    EXPECT(wait_for_line("worker=second stage=queued"sv));
    TRY_OR_FAIL(holder->execute_raw("COMMIT;"));

    // Both have run then, and this thread does not come to what it is to be told.
    EXPECT(wait_for_line("worker=second stage=delivering"sv));
    EXPECT(!is_told);
    queued->finish();
    running->finish();
    EXPECT(is_told);

    // Nothing is told of workers at rest.
    MUST(Core::System::sleep_ms(50));
    size_t count = 0;
    {
        MutexLocker locker { mutex };
        count = lines.size();
    }
    MUST(Core::System::sleep_ms(200));
    MutexLocker locker { mutex };
    EXPECT_EQ(lines.size(), count);
}

// A thread of a pool goes once it was idle for a while. Work that comes just then must not be left with it.
TEST_CASE(work_that_comes_as_a_thread_goes_is_done)
{
    Core::EventLoop loop;
    auto pool = TRY_OR_FAIL(Database::WorkerPool::create(4, AK::Duration::from_milliseconds(1)));
    Vector<NonnullRefPtr<Worker>> workers;
    for (int i = 0; i < 4; ++i)
        workers.append(Worker::create_in(*pool));
    size_t completed = 0;
    for (int round = 0; round < 1000; ++round) {
        for (auto& worker : workers)
            worker->run(0, []() -> ErrorOr<void> { return {}; }, [&](ErrorOr<void>) { ++completed; });
        auto deadline = MonotonicTime::now() + AK::Duration::from_seconds(20);
        while (completed < 4u * (round + 1)) {
            if (MonotonicTime::now() > deadline) {
                FAIL("Work was lost");
                return;
            }
            loop.pump(Core::EventLoop::WaitMode::PollForEvents);
        }
        // Around when a thread has waited for as long as it does.
        usleep(900 + (round % 21) * 10);
    }
}
