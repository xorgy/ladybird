/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::time::Duration;

use super::harness::{default_options, run_test, start_request};
use super::scripted_http_server::{ScriptedHttpServer, ServerResponse};
use crate::ipc_types::{HTTP_Cookie_IncludeCredentials, RequestServer_SiteBinding, request_server};
use crate::request::{STALL_REPORT_DELAY_FOR_TESTING, STALLS_FOR_TESTING};

fn request(
    request_id: u64,
    url: &str,
    include_credentials: HTTP_Cookie_IncludeCredentials,
) -> request_server::messages::StartRequest {
    request_server::messages::StartRequest {
        include_credentials,
        ..start_request(request_id, url)
    }
}

const SHORT_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

#[test]
fn a_request_that_gets_nowhere_is_reported_once_by_the_state_it_is_stuck_in() {
    STALL_REPORT_DELAY_FOR_TESTING.set(Some(Duration::from_millis(150)));
    run_test(default_options(), async |mut service| {
        let answers = ScriptedHttpServer::start(|_| Some(ServerResponse::at_once(SHORT_RESPONSE)));
        let never_answers = ScriptedHttpServer::start(|_| None);
        let mut client = service.connect_client(RequestServer_SiteBinding::Unrestricted).await;

        // As many as a page asks for at once.
        for request_id in 1..=25 {
            client.post(request(
                request_id,
                &answers.url("/"),
                HTTP_Cookie_IncludeCredentials::No,
            ));
        }
        for request_id in 1..=25 {
            let finished = client.wait_for_request_to_finish(request_id).await;
            assert_eq!(finished.network_error, None);
        }

        client.post(request(26, &never_answers.url("/"), HTTP_Cookie_IncludeCredentials::No));
        // Nobody answers this one's question for the cookies of its URL.
        client.post(request(27, &answers.url("/"), HTTP_Cookie_IncludeCredentials::Yes));
        tokio::time::sleep(Duration::from_millis(600)).await;
        let mut stalls = STALLS_FOR_TESTING.take();
        stalls.sort_unstable();
        assert_eq!(stalls, [(26, "Fetch"), (27, "RetrieveCookie")]);
    });
}
