/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/JsonObject.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Timer.h>
#include <LibGC/Cell.h>
#include <LibGC/CellAllocator.h>
#include <LibGC/Heap.h>
#include <LibGC/IdleCollectionPolicy.h>
#include <LibGC/Testing.h>
#include <LibTest/TestCase.h>

using Decision = GC::IdleCollectionPolicy::Decision;

namespace {

bool s_abandoned_cell_was_destroyed = false;

class AbandonedCell final : public GC::Cell {
    GC_CELL(AbandonedCell, GC::Cell);
    GC_DECLARE_ALLOCATOR(AbandonedCell);

public:
    virtual ~AbandonedCell() override { s_abandoned_cell_was_destroyed = true; }

private:
    AbandonedCell() = default;

    [[maybe_unused]] FlatPtr m_room_for_a_freelist_entry[2] {};
};

GC_DEFINE_ALLOCATOR(AbandonedCell);

NEVER_INLINE void allocate_abandoned_cell(GC::Heap& heap)
{
    (void)heap.allocate<AbandonedCell>();
}

}

TEST_CASE(collects_once_the_allocation_rate_drops)
{
    GC::IdleCollectionPolicy policy;
    policy.reset(0);

    // A burst establishes the episode's peak rate; a single tick is never itself a rate drop.
    EXPECT(policy.evaluate(16 * MiB, 16 * MiB, 8 * MiB) == Decision::KeepWaiting);

    // No further allocation: the rate has collapsed and there is plenty of garbage, so collect.
    EXPECT(policy.evaluate(16 * MiB, 16 * MiB, 8 * MiB) == Decision::Collect);
}

TEST_CASE(rate_drop_is_gated_on_having_enough_garbage)
{
    GC::IdleCollectionPolicy policy;
    policy.reset(0);

    // A burst far below the minimum-garbage gate (threshold / 16, i.e. 0.5 MiB here).
    EXPECT(policy.evaluate(64 * KiB, 64 * KiB, 8 * MiB) == Decision::KeepWaiting);

    // The rate has dropped, but there still isn't enough garbage to be worth marking the whole live heap.
    EXPECT(policy.evaluate(64 * KiB, 64 * KiB, 8 * MiB) == Decision::KeepWaiting);
}

TEST_CASE(a_quiet_tick_collects_a_few_mib_of_garbage_below_the_rate_drop_gate)
{
    GC::IdleCollectionPolicy policy;
    policy.reset(0);

    // A burst far below the rate-drop gate of a large heap (threshold / 16, i.e. 16 MiB here).
    EXPECT(policy.evaluate(3 * MiB, 3 * MiB, 256 * MiB) == Decision::KeepWaiting);
    EXPECT(!policy.last_tick_was_quiet());

    // Next to no allocation since: the heap went quiet, and a few MiB of garbage are enough.
    EXPECT(policy.evaluate(3 * MiB + 64 * KiB, 3 * MiB + 64 * KiB, 256 * MiB) == Decision::Collect);
    EXPECT(policy.last_tick_was_quiet());
}

TEST_CASE(watchdog_collects_when_the_rate_never_drops)
{
    GC::IdleCollectionPolicy policy;
    policy.reset(0);

    // Steady allocation every tick never looks like a rate drop, so only the watchdog can fire.
    u64 total = 0;
    for (u32 tick = 1; tick < GC::IdleCollectionPolicy::watchdog_ticks; ++tick) {
        total += MiB;
        EXPECT(policy.evaluate(total, 1 * MiB, 8 * MiB) == Decision::KeepWaiting);
    }

    // The watchdog fires on the final tick regardless of the rate or the gate.
    total += MiB;
    EXPECT(policy.evaluate(total, 1 * MiB, 8 * MiB) == Decision::Collect);
}

TEST_CASE(parks_when_there_is_nothing_to_collect)
{
    GC::IdleCollectionPolicy policy;
    policy.reset(0);
    EXPECT(policy.evaluate(4 * MiB, 0, 8 * MiB) == Decision::Park);
}

TEST_CASE(an_abandoned_object_graph_is_collected_without_further_allocation)
{
    Core::EventLoop event_loop;
    GC::Heap heap([](auto&) { }, GC::Heap::BecomeThreadDefault::No);

    s_abandoned_cell_was_destroyed = false;
    allocate_abandoned_cell(heap);
    GC::scrub_stack_for_testing();

    heap.did_abandon_object_graph();
    event_loop.spin_until([] { return s_abandoned_cell_was_destroyed; });
}

TEST_CASE(a_gap_of_the_event_loop_collects_once_a_share_of_the_budget_is_used)
{
    Core::EventLoop event_loop;
    GC::Heap heap([](auto&) { }, GC::Heap::BecomeThreadDefault::No);
    heap.enable_stats();

    s_abandoned_cell_was_destroyed = false;
    allocate_abandoned_cell(heap);
    GC::scrub_stack_for_testing();

    // Half the budget is too little for a collection on allocation.
    AK::JsonObject stats;
    heap.add_stats(stats);
    heap.did_allocate_external_memory(stats.get_u64("gc.threshold_bytes"sv).value() / 2);
    heap.add_stats(stats);
    EXPECT_EQ(stats.get_u64("gc.collections"sv), 0u);

    event_loop.spin_until([] { return s_abandoned_cell_was_destroyed; });
    heap.add_stats(stats);
    EXPECT_EQ(stats.get_u64("gc.collections"sv), 1u);
    EXPECT_EQ(stats.get_string("gc.last_trigger"sv), "event loop gap"sv);
}

static u64 collections_of(GC::Heap& heap)
{
    AK::JsonObject stats;
    heap.add_stats(stats);
    return stats.get_u64("gc.collections"sv).value();
}

TEST_CASE(patient_external_memory_does_not_bring_the_next_collection_forward)
{
    Core::EventLoop event_loop;
    GC::Heap heap([](auto&) { }, GC::Heap::BecomeThreadDefault::No);
    heap.enable_stats();

    // As much as a page full of pictures, which would be over the threshold for cells.
    for (size_t i = 0; i < 60; ++i)
        heap.did_allocate_patient_external_memory(MiB);
    auto timer = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(100), [] { });
    timer->start();
    event_loop.spin_until([&] { return !timer->is_active(); });
    EXPECT_EQ(collections_of(heap), 0u);
}

TEST_CASE(patient_external_memory_over_its_limit_is_collected_in_a_gap)
{
    Core::EventLoop event_loop;
    GC::Heap heap([](auto&) { }, GC::Heap::BecomeThreadDefault::No);
    heap.enable_stats();

    s_abandoned_cell_was_destroyed = false;
    allocate_abandoned_cell(heap);
    GC::scrub_stack_for_testing();

    heap.did_allocate_patient_external_memory(65 * MiB);
    EXPECT_EQ(collections_of(heap), 0u);
    event_loop.spin_until([] { return s_abandoned_cell_was_destroyed; });
    EXPECT_EQ(collections_of(heap), 1u);
}

TEST_CASE(patient_external_memory_far_over_its_limit_is_collected_at_once)
{
    Core::EventLoop event_loop;
    GC::Heap heap([](auto&) { }, GC::Heap::BecomeThreadDefault::No);
    heap.enable_stats();

    heap.did_allocate_patient_external_memory(81 * MiB, GC::Heap::MayCollectNow::No);
    EXPECT_EQ(collections_of(heap), 0u);
    heap.did_allocate_patient_external_memory(1);
    EXPECT_EQ(collections_of(heap), 1u);

    // What was let go of does not count.
    heap.did_allocate_patient_external_memory(60 * MiB);
    heap.did_free_patient_external_memory(60 * MiB);
    heap.did_allocate_patient_external_memory(60 * MiB);
    EXPECT_EQ(collections_of(heap), 1u);
}

TEST_CASE(patient_external_memory_waits_for_the_collection_of_an_abandoned_object_graph)
{
    Core::EventLoop event_loop;
    GC::Heap heap([](auto&) { }, GC::Heap::BecomeThreadDefault::No);
    heap.enable_stats();

    // What the graph leaves behind does not count against what replaces it.
    heap.did_allocate_patient_external_memory(60 * MiB);
    heap.did_abandon_object_graph();
    heap.did_allocate_patient_external_memory(65 * MiB);
    auto timer = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(100), [] { });
    timer->start();
    event_loop.spin_until([&] { return !timer->is_active(); });
    EXPECT_EQ(collections_of(heap), 0u);

    // It does not wait for it without a bound.
    heap.did_allocate_patient_external_memory(16 * MiB);
    EXPECT_EQ(collections_of(heap), 1u);
}
