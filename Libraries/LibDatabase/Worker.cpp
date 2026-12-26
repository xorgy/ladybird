/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/EventLoop.h>
#include <LibDatabase/LoopWork.h>
#include <LibDatabase/Worker.h>

namespace Database {

// What one transaction takes at most, so that a long queue loses little to a commit that fails.
static constexpr size_t transaction_bytes = 4 * MiB;
// What a job costs beyond what it says that it keeps.
static constexpr size_t job_bytes = 256;

static thread_local Atomic<char const*>* s_work_of_worker = nullptr;

char const* note_work_of_worker(char const* name)
{
    return s_work_of_worker ? s_work_of_worker->exchange(name) : nullptr;
}

// A thread that looks at the workers that have something to do, at most once in each period, and sleeps for as long as none
// has. It takes no part in their work, so it can tell of a thread that is stuck, and of an event loop that is.
class WorkerWatch {
public:
    static WorkerWatch& the()
    {
        // NB: This never goes, as its thread does not either.
        static auto* watch = new WorkerWatch;
        return *watch;
    }

    void add(NonnullRefPtr<Worker::Queue> queue)
    {
        MutexLocker locker { m_mutex };
        if (!m_has_thread) {
            auto thread = Threading::Thread::construct("Storage watch"sv, [this]() -> intptr_t {
                run();
                return 0;
            });
            // NB: Without a thread, the next worker tries again. Only the lines in the journal are missing until then.
            if (!thread->try_start().is_error()) {
                thread->detach();
                m_has_thread = true;
            }
        }
        m_watched.append({ move(queue) });
        if (m_watched.size() == 1)
            m_wake.signal();
    }

    void set_report(AK::Duration report_after, Function<void(StringView)> report)
    {
        MutexLocker locker { m_mutex };
        m_report_after = report_after;
        m_report = move(report);
        m_wake.signal();
    }

private:
    struct Watched {
        NonnullRefPtr<Worker::Queue> queue;
        // What was waited for when it was last told of, and for how long it is waited before that is told again.
        MonotonicTime since { MonotonicTime::now_coarse() };
        AK::Duration next_report {};
    };

    WorkerWatch() = default;

    void run()
    {
        MutexLocker locker { m_mutex };
        while (true) {
            if (m_watched.is_empty())
                m_wake.wait();
            else
                (void)m_wake.wait_for(m_report_after);
            auto now = MonotonicTime::now();
            m_watched.remove_all_matching([&](auto& watched) { return !look_at(watched, now); });
        }
    }

    // False if there is nothing left to wait for.
    bool look_at(Watched& watched, MonotonicTime now)
    {
        auto& queue = *watched.queue;
        StringView stage;
        auto since = now;
        size_t jobs = 0;
        {
            MutexLocker queue_locker { queue.mutex };
            jobs = queue.jobs.size();
            if (queue.finished_count < queue.posted_count) {
                since = queue.since;
                stage = queue.is_running ? "running"sv : "queued"sv;
            }
            MutexLocker completions_locker { queue.completions->mutex };
            if (!queue.completions->jobs.is_empty() && (stage.is_empty() || queue.completions->waiting_since < since)) {
                since = queue.completions->waiting_since;
                stage = "delivering"sv;
                jobs = queue.completions->jobs.size();
            }
            if (stage.is_empty()) {
                queue.is_watched = false;
                return false;
            }
        }
        if (watched.since != since) {
            watched.since = since;
            watched.next_report = m_report_after;
        }
        auto waited = now - since;
        if (waited < max(watched.next_report, m_report_after))
            return true;
        watched.next_report = waited + waited;

        // NB: The name of what runs may be the next one's already, which is as good.
        auto const* name = queue.name.load();
        auto const* doing = queue.doing.load();
        auto line = ByteString::formatted("LBDB WAIT worker={} stage={} in={} ms={} jobs={} n={}", StringView { name, strlen(name) }, stage,
            doing ? StringView { doing, strlen(doing) } : "-"sv, waited.to_milliseconds(), jobs, ++m_report_count);
        if (m_report)
            m_report(line);
        else
            warnln("{}", line);
        return true;
    }

    Mutex m_mutex;
    ConditionVariable m_wake { m_mutex };
    Vector<Watched> m_watched;
    AK::Duration m_report_after { Worker::report_after };
    Function<void(StringView)> m_report;
    bool m_has_thread { false };
    u64 m_report_count { 0 };
};

void Worker::watch(NonnullRefPtr<Queue> queue)
{
    WorkerWatch::the().add(move(queue));
}

void Worker::set_report_for_testing(AK::Duration report_after, Function<void(StringView)> report)
{
    WorkerWatch::the().set_report(report_after, move(report));
}

void Worker::set_name(StringView name)
{
    m_queue->name = name.characters_without_null_termination();
}

ErrorOr<NonnullRefPtr<Worker>> Worker::create(size_t capacity_in_bytes)
{
    auto worker = TRY(adopt_nonnull_ref_or_enomem(new (nothrow) Worker(capacity_in_bytes, nullptr)));
    worker->m_thread = Threading::Thread::construct("Storage"sv, [queue = worker->m_queue]() -> intptr_t {
        while (true) {
            {
                MutexLocker locker { queue->mutex };
                queue->posted.wait_while([&] { return !queue->is_stopping && queue->jobs.is_empty(); });
                if (queue->jobs.is_empty())
                    return 0;
            }
            queue->run_batch();
        }
    });
    TRY(worker->m_thread->try_start());
    return worker;
}

NonnullRefPtr<Worker> Worker::create_in(WorkerPool& pool, size_t capacity_in_bytes)
{
    return adopt_ref(*new Worker(capacity_in_bytes, pool));
}

Worker::Queue::Queue(size_t capacity_in_bytes)
    : event_loop(Core::EventLoop::current_weak())
    , completions(adopt_ref(*new Completions))
    , capacity_in_bytes(capacity_in_bytes)
{
}

Worker::Worker(size_t capacity_in_bytes, RefPtr<WorkerPool> pool)
    : m_queue(adopt_ref(*new Queue(capacity_in_bytes)))
    , m_pool(move(pool))
{
}

Worker::~Worker()
{
    if (m_pool) {
        MutexLocker locker { m_queue->mutex };
        m_queue->finished.wait_while([&] { return m_queue->finished_count < m_queue->posted_count; });
    } else {
        {
            MutexLocker locker { m_queue->mutex };
            m_queue->is_stopping = true;
            m_queue->posted.signal();
        }
        if (m_thread && m_thread->needs_to_be_joined())
            (void)m_thread->join();
    }

    // NB: What the event loop did not come to yet may name what is gone by then.
    Vector<Job> dropped;
    MutexLocker locker { m_queue->completions->mutex };
    swap(dropped, m_queue->completions->jobs);
}

void Worker::write(Database& database, size_t bytes, Work work, OnComplete on_complete, Importance importance)
{
    post({ .database = &database, .bytes = bytes, .work = move(work), .on_complete = move(on_complete) }, importance);
}

void Worker::run(size_t bytes, Work work, OnComplete on_complete, Importance importance)
{
    post({ .database = nullptr, .bytes = bytes, .work = move(work), .on_complete = move(on_complete) }, importance);
}

void Worker::post(Job job, Importance importance)
{
    job.bytes += job_bytes;

    auto& queue = *m_queue;
    bool needs_watch = false;
    bool needs_thread = false;
    {
        MutexLocker locker { queue.mutex };
        if (importance == Importance::Refusable && queue.waiting_bytes > 0 && queue.waiting_bytes + job.bytes > queue.capacity_in_bytes) {
            if (is_power_of_two(++queue.refused_count))
                warnln("Database worker is full: N={} BYTES={} WAITING={}", queue.refused_count, job.bytes, queue.waiting_bytes);
            job = { .work = {}, .on_complete = move(job.on_complete), .result = Error::from_string_literal("Too much waits to be written") };
        }
        queue.waiting_bytes += job.bytes;
        if (queue.finished_count == queue.posted_count)
            queue.since = MonotonicTime::now();
        ++queue.posted_count;
        queue.jobs.append(move(job));
        needs_watch = !exchange(queue.is_watched, true);
        if (m_pool)
            needs_thread = !exchange(queue.is_with_pool, true);
        else
            queue.posted.signal();
    }
    if (needs_thread)
        m_pool->submit(m_queue);
    if (needs_watch)
        watch(m_queue);
}

void Worker::finish()
{
    LoopWork work { "Database::Worker::finish"sv };
    auto& queue = *m_queue;
    while (true) {
        u64 count = 0;
        {
            MutexLocker locker { queue.mutex };
            count = queue.posted_count;
            queue.finished.wait_while([&] { return queue.finished_count < count; });
        }
        queue.completions->deliver();

        MutexLocker locker { queue.mutex };
        if (queue.posted_count == count)
            return;
    }
}

bool Worker::is_idle() const
{
    MutexLocker locker { m_queue->mutex };
    return m_queue->finished_count == m_queue->posted_count;
}

void Worker::Completions::deliver()
{
    // NB: A completion function may wait for other work itself, which must not overtake what is left here.
    while (true) {
        Optional<Job> job;
        {
            MutexLocker locker { mutex };
            if (jobs.is_empty())
                return;
            job = jobs.take_first();
            waiting_since = MonotonicTime::now();
        }
        job->on_complete(move(job->result));
    }
}

void Worker::Queue::run_batch()
{
    Vector<Job> batch;
    {
        MutexLocker locker { mutex };
        is_running = true;
        since = MonotonicTime::now();
        size_t count = 1;
        size_t bytes = jobs.first().bytes;
        if (auto const* database = jobs.first().database) {
            while (count < jobs.size() && jobs[count].database == database && bytes + jobs[count].bytes <= transaction_bytes)
                bytes += jobs[count++].bytes;
        }
        if (count == jobs.size()) {
            batch = move(jobs);
        } else {
            batch.ensure_capacity(count);
            for (size_t i = 0; i < count; ++i)
                batch.unchecked_append(move(jobs[i]));
            jobs.remove(0, count);
        }
    }

    s_work_of_worker = &doing;
    if (auto* database = batch.first().database)
        run_writes(*database, batch);
    else if (batch.first().work)
        batch.first().result = batch.first().work();

    size_t bytes = 0;
    auto count = batch.size();
    for (auto& job : batch) {
        bytes += job.bytes;
        if (job.work && job.result.is_error() && is_power_of_two(++failed_count))
            warnln("Database work failed: N={}: {}", failed_count, job.result.error());
        // NB: What the work kept goes before its bytes are free for others.
        job.work = nullptr;
    }
    batch.remove_all_matching([](auto const& job) { return !job.on_complete; });
    if (!batch.is_empty()) {
        // NB: The event loop is told once of what it did not come to yet.
        bool is_first;
        {
            MutexLocker locker { completions->mutex };
            is_first = completions->jobs.is_empty();
            if (is_first)
                completions->waiting_since = MonotonicTime::now();
            completions->jobs.extend(move(batch));
        }
        if (is_first)
            event_loop->deferred_invoke([completions = completions] { completions->deliver(); });
    }

    // NB: This includes what was dropped with the work, such as a connection that closes.
    s_work_of_worker = nullptr;
    doing = nullptr;

    MutexLocker locker { mutex };
    is_running = false;
    since = MonotonicTime::now();
    waiting_bytes -= bytes;
    finished_count += count;
    finished.broadcast();
}

ErrorOr<NonnullRefPtr<WorkerPool>> WorkerPool::create(size_t maximum_thread_count, AK::Duration idle_thread_lifetime)
{
    VERIFY(maximum_thread_count > 0);
    auto pool = TRY(adopt_nonnull_ref_or_enomem(new (nothrow) WorkerPool(maximum_thread_count, idle_thread_lifetime)));
    // NB: The first thread stays, so that there is always one, even where the process cannot start more.
    TRY(pool->start_thread());
    return pool;
}

WorkerPool::WorkerPool(size_t maximum_thread_count, AK::Duration idle_thread_lifetime)
    : m_state(adopt_ref(*new State(maximum_thread_count, idle_thread_lifetime)))
{
}

WorkerPool::~WorkerPool()
{
    // NB: Every worker holds on to the pool until its work ran, so the threads have none left.
    MutexLocker locker { m_state->mutex };
    m_state->is_stopping = true;
    m_state->has_work.broadcast();
}

ErrorOr<void> WorkerPool::start_thread()
{
    {
        MutexLocker locker { m_state->mutex };
        ++m_state->thread_count;
    }
    auto thread = Threading::Thread::construct("Storage pool"sv, [state = m_state]() -> intptr_t {
        state->thread_main();
        return 0;
    });
    if (auto result = thread->try_start(); result.is_error()) {
        MutexLocker locker { m_state->mutex };
        --m_state->thread_count;
        return result.release_error();
    }
    thread->detach();
    return {};
}

void WorkerPool::submit(NonnullRefPtr<Worker::Queue> queue)
{
    bool needs_thread = false;
    {
        MutexLocker locker { m_state->mutex };
        m_state->ready.append(move(queue));
        needs_thread = m_state->ready.size() > m_state->idle_thread_count && m_state->thread_count < m_state->maximum_thread_count;
        m_state->has_work.signal();
    }
    // NB: Without another thread, the ones there are come to it in turn.
    if (needs_thread)
        (void)start_thread();
}

void WorkerPool::State::thread_main()
{
    MutexLocker locker { mutex };
    while (true) {
        while (ready.is_empty()) {
            if (is_stopping) {
                --thread_count;
                return;
            }
            ++idle_thread_count;
            auto was_woken = has_work.wait_for(idle_thread_lifetime);
            --idle_thread_count;
            if (!was_woken && ready.is_empty() && thread_count > 1) {
                --thread_count;
                return;
            }
        }
        auto queue = ready.take_first();
        locker.unlock();

        queue->run_batch();
        // NB: Whatever else waits has its turn first.
        bool has_more = false;
        {
            MutexLocker queue_locker { queue->mutex };
            has_more = !queue->jobs.is_empty();
            queue->is_with_pool = has_more;
        }

        locker.lock();
        if (has_more)
            ready.append(move(queue));
    }
}

void Worker::run_writes(Database& database, Vector<Job>& jobs)
{
    if (jobs.size() == 1) {
        jobs.first().result = database.transaction([&] { return jobs.first().work(); });
        return;
    }

    // The jobs from the start of the transaction on, which its commit decides.
    size_t start = 0;
    auto fail = [&](size_t end, Error const& error) {
        for (; start < end; ++start) {
            if (!jobs[start].result.is_error())
                jobs[start].result = Error::copy(error);
        }
    };
    while (start < jobs.size()) {
        auto end = start;
        auto result = database.transaction([&]() -> ErrorOr<void> {
            for (; end < jobs.size(); ++end) {
                auto& job = jobs[end];
                job.result = [&]() -> ErrorOr<void> {
                    TRY(database.execute_raw("SAVEPOINT Job;"));
                    TRY(job.work());
                    return database.execute_raw("RELEASE Job;");
                }();
                if (!job.result.is_error())
                    continue;
                // NB: Some failures, such as a full disk, end the whole transaction, and so take back earlier work too.
                if (!database.is_in_transaction()) {
                    auto error = Error::copy(job.result.error());
                    ++end;
                    return error;
                }
                if (auto taken_back = database.execute_raw("ROLLBACK TO Job; RELEASE Job;"); taken_back.is_error()) {
                    ++end;
                    return taken_back;
                }
            }
            return {};
        });
        // NB: A transaction that did not even begin fails for all of them, rather than waiting for a lock once for each.
        if (result.is_error())
            fail(end == start ? jobs.size() : end, result.error());
        start = max(start, end);
    }
}

}
