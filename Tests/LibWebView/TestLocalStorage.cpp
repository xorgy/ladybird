/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include "HeadlessTest.h"
#include "PageServer.h"
#include <AK/Utf16String.h>
#include <LibTest/TestCase.h>
#include <LibWebView/HeadlessWebView.h>

// The page waits for the Hub to connect it to its storage area, which the Hub may do later. An answer that the page does
// not take for one leaves it waiting for good, and the tab with it.
TEST_CASE(a_page_that_reads_local_storage_goes_on_loading)
{
    Test::HeadlessTestEnvironment environment { "TestLocalStorage"sv };
    auto app = TRY_OR_FAIL(environment.create_application());

    Test::PageServer server { [](StringView path) {
        if (path == "/writes"sv)
            return Test::PageResponse { .body = "<!DOCTYPE html><script>localStorage.setItem('theme', 'navy'); sessionStorage.setItem('tab', '1'); document.title = 'wrote ' + localStorage.length;</script>"sv };
        return Test::PageResponse { .body = "<!DOCTYPE html><script>document.title = localStorage.getItem('theme') + ' ' + sessionStorage.getItem('tab') + ' ' + localStorage.getItem('none');</script>"sv };
    } };

    auto view = Test::create_view();
    Utf16String title;
    view->on_title_change = [&](Utf16String const& new_title) { title = new_title; };

    view->load_from_browser_ui(server.url("127.0.0.1"sv, "/writes"sv));
    EXPECT(Test::spin_until([&] { return title == "wrote 1"sv; }));
    view->load_from_browser_ui(server.url("127.0.0.1"sv, "/reads"sv));
    EXPECT(Test::spin_until([&] { return title == "navy 1 null"sv; }));
}
