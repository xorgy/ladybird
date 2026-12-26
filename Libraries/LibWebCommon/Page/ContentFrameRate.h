/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Types.h>

namespace Web {

// The frames per second that what a page mostly shows was made at, such as 24000/1001, or 0/1 while that is unknown or
// nothing of the page plays. A window system that is told may refresh at a multiple of it.
struct ContentFrameRate {
    u32 numerator { 0 };
    u32 denominator { 1 };

    bool operator==(ContentFrameRate const&) const = default;
};

}
