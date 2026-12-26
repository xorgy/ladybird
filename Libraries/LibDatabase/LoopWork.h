/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/StringView.h>
#include <LibCore/LoopStep.h>
#include <LibDatabase/Forward.h>


namespace Database {

// What a worker's thread is doing, for the watch over workers (Worker.cpp). Gives back what it was doing before. Does
// nothing on other threads.
DATABASE_API char const* note_work_of_worker(char const* name);

// SQLite on a loop that passes input on holds that input: name it there. The names are static strings.
struct LoopWork {
    explicit LoopWork(StringView name)
        : m_site(name)
        , m_outer_work(note_work_of_worker(name.characters_without_null_termination()))
    {
    }
    ~LoopWork()
    {
        note_work_of_worker(m_outer_work);
    }

private:
    Core::LoopSite m_site;
    char const* m_outer_work { nullptr };
};

}
