/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Atomic.h>
#include <AK/AtomicRefCounted.h>
#include <AK/ConditionVariable.h>
#include <AK/Error.h>
#include <AK/Function.h>
#include <AK/Mutex.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/StringView.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <LibCore/EventLoop.h>
#include <LibDatabase/Database.h>
#include <LibDatabase/Forward.h>
#include <LibThreading/Thread.h>

namespace Database {

class WorkerPool;

// Where a process waits for its databases, so that its event loop never does. Workers do not wait for each other, but for
// SQLite: One connection at a time writes to a database, so work that must not wait for slow writes needs a database that
// has none. Each worker needs connections of its own.
//
// Work runs in the order it was posted, so whatever reads sees every write posted before it. A connection that work uses
// belongs to this thread from the first such work on: The event loop must not use it again before finish() returned.
//
// What a completion function is given is final: A write that succeeded is committed. It runs on the event loop that made
// the worker, or as finish() waits there, and always after those of all earlier work.
class DATABASE_API Worker : public AtomicRefCounted<Worker> {
    AK_MAKE_NONCOPYABLE(Worker);
    AK_MAKE_NONMOVABLE(Worker);

public:
    AK_ALLOC_WITH_KMALLOC;

    using Work = Function<ErrorOr<void>()>;
    using OnComplete = Function<void(ErrorOr<void>)>;

    static constexpr size_t default_capacity_in_bytes = 64 * MiB;
    // How long a connection that belongs to the worker should wait for other writers, which holds up nothing else.
    static constexpr i32 busy_timeout_in_milliseconds = 5000;

    // A worker with a thread of its own.
    static ErrorOr<NonnullRefPtr<Worker>> create(size_t capacity_in_bytes = default_capacity_in_bytes);
    // A worker that has a thread of the pool only while it has work. What waits for the disk there holds up no other worker.
    static NonnullRefPtr<Worker> create_in(WorkerPool&, size_t capacity_in_bytes = default_capacity_in_bytes);
    // Runs everything that was posted first. Nobody hears of its completion any more. The thread must not do this, so no
    // work holds on to the worker.
    ~Worker();

    enum class Importance {
        // Turned away when work that keeps more bytes than the worker's capacity waits already. Its completion function
        // then gets an error in its turn.
        Refusable,
        // For work that keeps few bytes or that nothing could try again.
        Required,
    };

    // Runs work that writes to the database, within a transaction that the worker opens. Everything that waits for the
    // same database shares one transaction, with one commit. Work that fails takes back only its own changes. The bytes
    // are those that the work keeps in memory until it ran.
    void write(Database&, size_t bytes, Work, OnComplete = {}, Importance = Importance::Refusable);
    // Runs work that reads or that opens its own transactions.
    void run(size_t bytes, Work, OnComplete = {}, Importance = Importance::Refusable);

    // Waits until everything posted ran, and calls its completion functions. That includes what those post, so the event
    // loop may then use the databases itself, until it posts again. This holds up the event loop, so it is for a process
    // that starts or ends, and for what is rare.
    void finish();

    // Whether everything that was posted ran.
    bool is_idle() const;

    // What the journal calls the worker, where its work waits for long. This is a static string.
    void set_name(StringView);

    // Nothing here waits without an end that is known, or a line in the journal: Work that waits for a thread, that runs,
    // or whose completion function waits for the event loop for this long is named, and again each time that doubles.
    static constexpr AK::Duration report_after = AK::Duration::from_seconds(5);
    static void set_report_for_testing(AK::Duration report_after, Function<void(StringView)>);

private:
    friend class WorkerPool;
    friend class WorkerWatch;

    struct Job {
        Database* database { nullptr };
        size_t bytes { 0 };
        Work work;
        OnComplete on_complete;
        ErrorOr<void> result {};
    };

    // What ran, and still has to say so. The event loop may hold this for longer than there is a worker.
    struct Completions : public AtomicRefCounted<Completions> {
        Mutex mutex;
        Vector<Job> jobs;
        // Since when the first of them waits.
        MonotonicTime waiting_since { MonotonicTime::now_coarse() };

        void deliver();
    };

    // What the worker's thread uses, which can still be at the end of a turn as the worker goes away.
    struct Queue : public AtomicRefCounted<Queue> {
        explicit Queue(size_t capacity_in_bytes);

        // Runs what goes into one transaction, or one other job, of what waits. There has to be some.
        void run_batch();

        NonnullRefPtr<Core::WeakEventLoopReference> event_loop;
        NonnullRefPtr<Completions> completions;
        size_t const capacity_in_bytes;

        Mutex mutex;
        ConditionVariable posted { mutex };
        ConditionVariable finished { mutex };
        bool is_stopping { false };
        // Whether a thread of the pool has it, or is about to.
        bool is_with_pool { false };
        Vector<Job> jobs;
        size_t waiting_bytes { 0 };
        u64 posted_count { 0 };
        u64 finished_count { 0 };
        u64 refused_count { 0 };
        // Only the thread uses this.
        u64 failed_count { 0 };

        // For the watch.
        Atomic<char const*> name { "worker" };
        Atomic<char const*> doing { nullptr };
        bool is_watched { false };
        bool is_running { false };
        // Since when the first job waits for the thread, or has it.
        MonotonicTime since { MonotonicTime::now_coarse() };
    };

    Worker(size_t capacity_in_bytes, RefPtr<WorkerPool>);

    void post(Job, Importance);
    static void watch(NonnullRefPtr<Queue>);
    static void run_writes(Database&, Vector<Job>&);

    NonnullRefPtr<Queue> m_queue;
    // One of these.
    RefPtr<WorkerPool> m_pool;
    RefPtr<Threading::Thread> m_thread;
};

// Threads for workers that come and go, such as one for each site. A worker's work runs in order, on one thread at a
// time. There are as many threads as workers have work at once, up to a limit, and they go again once they are idle.
class DATABASE_API WorkerPool : public AtomicRefCounted<WorkerPool> {
    AK_MAKE_NONCOPYABLE(WorkerPool);
    AK_MAKE_NONMOVABLE(WorkerPool);

public:
    AK_ALLOC_WITH_KMALLOC;

    // NB: Each may wait for a disk, so this is about how many sites do that at once rather than about processors.
    static constexpr size_t default_maximum_thread_count = 16;

    // How long a thread waits for work before it goes.
    static constexpr AK::Duration default_idle_thread_lifetime = AK::Duration::from_seconds(10);

    static ErrorOr<NonnullRefPtr<WorkerPool>> create(size_t maximum_thread_count = default_maximum_thread_count, AK::Duration idle_thread_lifetime = default_idle_thread_lifetime);
    ~WorkerPool();

private:
    friend class Worker;

    struct State : public AtomicRefCounted<State> {
        State(size_t maximum_thread_count, AK::Duration idle_thread_lifetime)
            : maximum_thread_count(maximum_thread_count)
            , idle_thread_lifetime(idle_thread_lifetime)
        {
        }

        void thread_main();

        size_t const maximum_thread_count;
        AK::Duration const idle_thread_lifetime;
        Mutex mutex;
        ConditionVariable has_work { mutex };
        Vector<NonnullRefPtr<Worker::Queue>> ready;
        size_t thread_count { 0 };
        size_t idle_thread_count { 0 };
        bool is_stopping { false };
    };

    WorkerPool(size_t maximum_thread_count, AK::Duration idle_thread_lifetime);

    void submit(NonnullRefPtr<Worker::Queue>);
    ErrorOr<void> start_thread();

    NonnullRefPtr<State> m_state;
};

// Computes something on the worker, as Worker::run() does, and hands what came of it to the completion function on the
// event loop. Without a worker, both run here before this returns. An error only comes from work that was turned away.
template<typename Result>
void compute_on(Worker* worker, size_t bytes, Function<Result()> compute, Function<void(ErrorOr<Result>)> on_complete, Worker::Importance importance = Worker::Importance::Required)
{
    if (!worker) {
        on_complete(compute());
        return;
    }
    // NB: This goes to the other thread and back as a whole, so no two threads share it.
    struct Computation {
        AK_ALLOC_WITH_KMALLOC;

        Function<Result()> compute;
        Function<void(ErrorOr<Result>)> on_complete;
        Optional<Result> result {};
    };
    auto computation = make<Computation>(move(compute), move(on_complete));
    auto* on_worker = computation.ptr();
    worker->run(
        bytes,
        [on_worker]() -> ErrorOr<void> {
            on_worker->result = on_worker->compute();
            on_worker->compute = nullptr;
            return {};
        },
        [computation = move(computation)](ErrorOr<void> outcome) mutable {
            if (outcome.is_error())
                computation->on_complete(outcome.release_error());
            else
                computation->on_complete(computation->result.release_value());
        },
        importance);
}

}
