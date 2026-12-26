/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibWeb/Export.h>

namespace Web::HTML {

// Has tasks of the main thread that take longer than two seconds name the script that takes the time: from then on, a
// thread asks for a sample of the script's stack every 100 ms, up to 40 times, and the functions that ran in the most of
// them get a line each in the log (LBSLOW), after those samples or as the task ends. Nothing is sampled before, and the
// thread sleeps while the loop is idle. LIBWEB_SLOW_TASK_MS names another time than two seconds.
//
// To be called once, by the main thread, once its VM exists and the process may start threads.
WEB_API void sample_slow_tasks();

}
