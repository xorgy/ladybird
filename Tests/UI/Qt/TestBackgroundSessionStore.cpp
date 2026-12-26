/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/EventLoop.h>
#include <LibCore/Timer.h>
#include <LibDatabase/Database.h>
#include <LibTest/TemporaryDirectory.h>
#include <LibTest/TestCase.h>
#include <LibThreading/Thread.h>
#include <LibURL/Parser.h>
#include <UI/Qt/BackgroundSessionStore.h>
#include <signal.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

using namespace Ladybird;
using DB = Database::Database;
using IsActive = SessionStore::IsActive;

namespace {

URL::URL url(StringView url) { return URL::Parser::basic_parse(url).release_value(); }

WebView::SessionHistorySnapshot history_of(StringView address)
{
    Web::HTML::SessionHistoryEntryDescriptor entry;
    entry.url = url(address);
    entry.document_state.id = { 1, 1 };
    entry.document_state.ever_populated = true;
    entry.classic_history_api_state = Web::HTML::StorageSerializationRecord { MUST(ByteBuffer::copy("a"sv.bytes())) };
    entry.navigation_api_state = Web::HTML::StorageSerializationRecord { MUST(ByteBuffer::copy("b"sv.bytes())) };
    entry.directive_state_id = { 2, 1 };
    return { .entries = { entry }, .used_steps = { 0 }, .current_used_step_index = 0, .document_states_holding_local_file_content = {} };
}

NonnullRefPtr<DB> open(Test::TemporaryDirectory const& directory)
{
    auto database = MUST(DB::create(directory.path().string(), "Sessions"sv, { .foreign_keys = DB::ForeignKeys::Yes }));
    MUST(database->set_busy_timeout(10'000));
    EXPECT_EQ(MUST(SessionStore::migrate_schema(*database)), Database::MigrationOutcome::Success);
    return database;
}

i64 count(DB& database, StringView what)
{
    i64 count = -1;
    auto statement = MUST(database.prepare_statement(ByteString::formatted("SELECT COUNT(*) FROM {};", what)));
    database.execute_statement(statement, [&](auto statement_id) -> ErrorOr<void> {
        count = database.result_column<i64>(statement_id, 0);
        return {};
    });
    return count;
}

struct Browser {
    explicit Browser(Test::TemporaryDirectory const& directory, SessionLaunchPolicy policy = SessionLaunchPolicy::Everything, AK::Duration flush_delay = AK::Duration::from_milliseconds(20))
        : database(open(directory))
        , worker(MUST(Database::Worker::create()))
        , store(MUST(SessionStore::create(*database, policy)), worker.ptr(), flush_delay)
    {
    }

    SessionTabId open_tab(SessionWindowId window, StringView address)
    {
        auto tab = MUST(store.tab_opened({ .window_id = window, .initial_url = url("about:blank"sv), .insertion_index = {}, .is_active = IsActive::Yes }));
        visit(tab, address);
        return tab;
    }
    void visit(SessionTabId tab, StringView address) { store.update_tab_state({ .tab_id = tab, .history = history_of(address), .url = url(address) }); }

    NonnullRefPtr<DB> database;
    NonnullRefPtr<Database::Worker> worker;
    BackgroundSessionStore store;
};

}

TEST_CASE(input_is_handled_while_a_flush_waits)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "sessions"sv };
    Browser browser { directory };
    auto other = open(directory);
    auto window = MUST(browser.store.window_opened());
    auto tab = browser.open_tab(window, "https://a.example/"sv);
    browser.store.finish();

    // Another connection writes for half a second, for which SQLite makes the flush wait.
    TRY_OR_FAIL(other->execute_raw("BEGIN IMMEDIATE;"));
    auto start = MonotonicTime::now();
    auto last = start;
    auto longest = AK::Duration::zero();
    size_t key_count = 0;
    bool is_done = false;
    RefPtr<Core::Timer> keys;
    keys = Core::Timer::create_repeating(AK::Duration::from_milliseconds(5), [&] {
        auto now = MonotonicTime::now();
        longest = max(longest, now - last);
        last = now;
        ++key_count;
        // Each of these wrote to the database before the page saw the next key.
        browser.visit(tab, "https://b.example/"sv);
        browser.store.tab_order_changed({ .window_id = window, .ordered_tabs = { tab } });
        if (key_count % 10 == 0)
            browser.store.tab_closed({ .tab_id = browser.open_tab(window, "https://c.example/"sv), .closed_at = UnixDateTime::now() });
        if (now - start < AK::Duration::from_milliseconds(500))
            return;
        keys->stop();
        MUST(other->execute_raw("COMMIT;"));
        browser.store.load_tab_history(tab, [&](auto history) {
            EXPECT_EQ(history->entries.first().url, url("https://b.example/"sv));
            is_done = true;
        });
    });
    keys->start();
    loop.spin_until([&] { return is_done; });
    EXPECT(key_count >= 20);
    EXPECT(longest < AK::Duration::from_milliseconds(250));
    EXPECT_EQ(browser.store.recently_closed_units(100).size(), key_count / 10);
}

TEST_CASE(a_tab_closed_at_once_is_reopened_with_its_newest_history)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "sessions"sv };
    Browser browser { directory };
    auto window = MUST(browser.store.window_opened());
    auto tab = browser.open_tab(window, "https://a.example/"sv);
    browser.open_tab(window, "https://other.example/"sv);
    browser.visit(tab, "https://newest.example/"sv);

    size_t change_count = 0;
    browser.store.on_closed_units_changed = [&] { ++change_count; };
    EXPECT(!browser.store.has_closed_units());
    browser.store.tab_closed({ .tab_id = tab, .closed_at = UnixDateTime::now() });
    EXPECT(browser.store.has_closed_units());

    Optional<ClosedSessionUnit> taken;
    bool is_taken = false;
    browser.store.take_closed_unit({}, [&](auto unit) {
        taken = MUST(move(unit));
        is_taken = true;
    });
    loop.spin_until([&] { return is_taken; });
    VERIFY(taken.has_value());
    EXPECT_EQ(taken->tabs.size(), 1u);
    EXPECT_EQ(taken->tabs.first().active_url, url("https://newest.example/"sv));
    EXPECT_EQ(taken->tabs.first().history->entries.first().url, url("https://newest.example/"sv));

    auto reopened = MUST(browser.store.tab_opened({ .window_id = window, .initial_url = taken->tabs.first().active_url, .insertion_index = {}, .is_active = IsActive::No },
        SessionStore::ReopenedTab { .unit_id = taken->id, .tab_id = *taken->tabs.first().tab_id, .active_url = taken->tabs.first().active_url, .current_used_step_index = 0 }));
    EXPECT_EQ(reopened, tab);
    loop.spin_until([&] { return !browser.store.has_closed_units(); });
    EXPECT_EQ(change_count, 2u);

    // One that is not worth keeping leaves nothing to reopen.
    browser.store.tab_closed({ .tab_id = browser.open_tab(window, "about:newtab"sv), .closed_at = UnixDateTime::now() });
    EXPECT(browser.store.has_closed_units());
    loop.spin_until([&] { return !browser.store.has_closed_units(); });
    EXPECT_EQ(change_count, 3u);
}

TEST_CASE(nothing_is_written_when_nothing_changed)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "sessions"sv };
    Browser browser { directory, SessionLaunchPolicy::Everything, AK::Duration::from_milliseconds(1) };
    auto window = MUST(browser.store.window_opened());
    auto tab = browser.open_tab(window, "https://a.example/"sv);
    auto pass = [&](int milliseconds) {
        bool is_over = false;
        auto timer = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(milliseconds), [&] { is_over = true; });
        timer->start();
        loop.spin_until([&] { return is_over; });
    };
    pass(50);
    browser.store.finish();

    auto log = ByteString::formatted("{}/Sessions.db-wal", directory.path());
    auto fingerprint = [&] {
        struct stat stat;
        VERIFY(::stat(log.characters(), &stat) == 0);
        return ByteString::formatted("{} {} {}", stat.st_size, stat.st_mtim.tv_sec, stat.st_mtim.tv_nsec);
    };
    auto before = fingerprint();
    for (int i = 0; i < 10; ++i) {
        // Pages say this again and again, and so does the window.
        browser.visit(tab, "https://a.example/"sv);
        browser.store.active_tab_changed(tab);
        browser.store.tab_order_changed({ .window_id = window, .ordered_tabs = { tab } });
        pass(5);
    }
    browser.store.finish();
    EXPECT_EQ(fingerprint(), before);

    browser.visit(tab, "https://b.example/"sv);
    pass(50);
    browser.store.finish();
    EXPECT_NE(fingerprint(), before);
}

TEST_CASE(a_flush_that_fails_is_tried_again)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "sessions"sv };
    Browser browser { directory };
    auto window = MUST(browser.store.window_opened());
    auto tab = browser.open_tab(window, "https://a.example/"sv);
    auto closing_tab = browser.open_tab(window, "https://c.example/"sv);
    browser.store.flush();
    browser.store.finish();

    auto other = open(directory);
    TRY_OR_FAIL(other->execute_raw("CREATE TRIGGER Fail BEFORE UPDATE ON SessionTabs BEGIN SELECT RAISE(ABORT, 'full'); END;"));
    browser.visit(tab, "https://b.example/"sv);
    browser.store.tab_closed({ .tab_id = closing_tab, .closed_at = UnixDateTime::now() });
    browser.store.flush();
    browser.store.finish();
    EXPECT_EQ(count(other, "SessionEntries WHERE url = 'https://b.example/'"sv), 0);

    TRY_OR_FAIL(other->execute_raw("DROP TRIGGER Fail;"));
    loop.spin_until([&] { return !browser.store.recently_closed_units(1).is_empty(); });
    browser.store.finish();
    EXPECT_EQ(count(other, "SessionEntries WHERE url = 'https://b.example/'"sv), 1);
    EXPECT_EQ(browser.store.recently_closed_units(1).first().active_url, url("https://c.example/"sv));
}

TEST_CASE(a_browser_that_quits_while_the_disk_is_slow_saves_all_and_then_says_so)
{
    Core::EventLoop loop;
    Test::TemporaryDirectory directory { "sessions"sv };
    {
        Browser browser { directory };
        auto other = open(directory);
        auto window = MUST(browser.store.window_opened());
        auto tab = browser.open_tab(window, "https://a.example/"sv);
        browser.store.finish();
        TRY_OR_FAIL(other->execute_raw("BEGIN IMMEDIATE;"));
        browser.visit(tab, "https://last.example/"sv);
        browser.store.flush();
        browser.visit(tab, "https://very-last.example/"sv);
        browser.store.application_quitting();
        browser.store.window_closing({ .window_id = window, .active_tab_index = 0, .closed_at = UnixDateTime::now() });
        browser.store.mark_clean_exit();
        auto releaser = Threading::Thread::construct("Releaser"sv, [&] {
            usleep(100'000);
            MUST(other->execute_raw("COMMIT;"));
            return 0;
        });
        releaser->start();
        browser.store.finish();
        (void)releaser->join();
    }
    Browser browser { directory };
    EXPECT_EQ(browser.store.consecutive_unclean_exits(), 0u);
    auto plan = browser.store.take_launch_plan();
    EXPECT_EQ(plan.size(), 1u);
    EXPECT_EQ(plan.first().tabs.first().url, url("https://very-last.example/"sv));
    EXPECT_EQ(browser.store.load_tab_history_now(plan.first().tabs.first().tab_id)->entries.first().url, url("https://very-last.example/"sv));
}

// Kills browsers that never stop writing, at any moment, and starts the next one from what they left.
TEST_CASE(a_browser_that_is_killed_comes_back)
{
    for (int run = 0; run < 100; ++run) {
        Test::TemporaryDirectory directory { "sessions"sv };
        int pipe[2];
        VERIFY(::pipe(pipe) == 0);
        auto child = fork();
        VERIFY(child >= 0);
        if (child == 0) {
            Core::EventLoop loop;
            Browser browser { directory, SessionLaunchPolicy::Everything, AK::Duration::from_seconds(1000) };
            auto window = MUST(browser.store.window_opened());
            auto tab = browser.open_tab(window, "https://a.example/0"sv);
            for (u32 i = 1;; ++i) {
                browser.visit(tab, ByteString::formatted("https://a.example/{}", i));
                browser.store.tab_closed({ .tab_id = browser.open_tab(window, "https://closed.example/"sv), .closed_at = UnixDateTime::now() });
                browser.store.flush();
                browser.store.finish();
                loop.pump(Core::EventLoop::WaitMode::PollForEvents);
                // This one is written.
                VERIFY(write(pipe[1], &i, sizeof(i)) == sizeof(i));
            }
        }
        close(pipe[1]);
        u32 written = 0;
        VERIFY(read(pipe[0], &written, sizeof(written)) == sizeof(written));
        usleep(run * 71);
        kill(child, SIGKILL);
        waitpid(child, nullptr, 0);
        while (read(pipe[0], &written, sizeof(written)) == sizeof(written)) { }
        close(pipe[0]);

        Core::EventLoop loop;
        Browser browser { directory };
        EXPECT_EQ(browser.store.consecutive_unclean_exits(), 1u);
        auto plan = browser.store.take_launch_plan();
        EXPECT_EQ(plan.size(), 1u);
        if (plan.is_empty())
            continue;
        auto const& tab = plan.first().tabs.first();
        auto history = browser.store.load_tab_history_now(tab.tab_id);
        VERIFY(history.has_value());
        EXPECT_EQ(history->entries.first().url, tab.url);
        auto number = tab.url.serialize().bytes_as_string_view().substring_view("https://a.example/"sv.length()).to_number<u32>().value();
        if (number != written && number != written + 1)
            FAIL(ByteString::formatted("Wrote {}, but {} came back", written, number));
        EXPECT(browser.store.recently_closed_units(100).size() >= min(written, 25u));
        EXPECT_EQ(count(browser.database, "pragma_integrity_check WHERE integrity_check = 'ok'"sv), 1);
    }
}

TEST_CASE(a_store_in_memory_answers_at_once)
{
    Core::EventLoop loop;
    BackgroundSessionStore store { SessionStore::create() };
    auto window = MUST(store.window_opened());
    auto tab = MUST(store.tab_opened({ .window_id = window, .initial_url = url("https://a.example/"sv), .insertion_index = {}, .is_active = IsActive::Yes }));
    store.update_tab_state({ .tab_id = tab, .history = history_of("https://b.example/"sv), .url = url("https://b.example/"sv) });
    store.tab_closed({ .tab_id = tab, .closed_at = UnixDateTime::now() });
    EXPECT_EQ(store.recently_closed_units(5).size(), 1u);
    bool is_taken = false;
    store.take_closed_unit({}, [&](auto unit) {
        EXPECT_EQ(MUST(move(unit))->tabs.first().active_url, url("https://b.example/"sv));
        is_taken = true;
    });
    EXPECT(is_taken);
    EXPECT(!store.has_closed_units());
}
