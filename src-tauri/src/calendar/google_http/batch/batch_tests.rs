// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for the `calendar::google_http` multipart batch push path
//! (`batch_sync_ops` and its codec helpers).
//!
//! Pure codec tests need no network; the end-to-end tests drive `batch_sync_ops`
//! against a local 127.0.0.1 `multipart/mixed` mock.

use std::time::Duration;

use reqwest::StatusCode;
use test_case::test_case;

use super::super::test_support::{
    assert_cud_batch_single_post, batch_body, chunk_payload, cud_batch_env, cud_ops, cud_results,
    instant_backoff, mock_server_ct, ok_event_part, seed_provider, test_now, RecordedRequest,
};
use super::{
    batch_sync_ops, batch_url, boundary_from_content_type, chunk_create_body, chunk_event_fields,
    classify_part, encode_batch, inner_is_retryable, jitter, max_hint, parse_batch_response,
    parse_retry_after, resource_path, retry_delay, BackoffPolicy, BatchInnerResponse,
    BATCH_MAX_OPS, BATCH_PATH, HTTP_BAD_GATEWAY, HTTP_FORBIDDEN, HTTP_GATEWAY_TIMEOUT,
    HTTP_INTERNAL_SERVER_ERROR, HTTP_NOT_FOUND, HTTP_SERVICE_UNAVAILABLE, HTTP_TOO_MANY_REQUESTS,
    HTTP_VERSION_LINE, MAX_BACKOFF, TIME_ZONE_UTC,
};
use crate::calendar::google::GoogleCalendarSync;
use crate::error::AppError;
use crate::traits::calendar_sync::{ChunkEventPayload, SyncOp, SyncOpResult, CHUNK_MARKER_KEY};

/// The window of the shared `chunk_payload` fixture, as it goes on the wire.
const CHUNK_START_RFC3339: &str = "2026-07-15T18:00:00+00:00";
const CHUNK_END_RFC3339: &str = "2026-07-15T19:00:00+00:00";
/// A batch limit small enough that three ops need two requests.
const CHUNK_TEST_BATCH_MAX: usize = 2;
const SUB_BATCH_COUNT: usize = 2;
const JSON_INNER_BODY_COUNT: usize = 2;
/// Jitter adds less than one base delay to each bound.
const FIRST_DELAY_MAX_MULT: u64 = 2;
const THIRD_DELAY_MIN_MULT: u64 = 4;
const THIRD_DELAY_MAX_MULT: u64 = 5;
/// The largest seed, so each delay carries a jitter value.
const SEED: u128 = u128::MAX;
const BACKOFF_BASE_MS: u64 = 100;
const TEST_MAX_ATTEMPTS: u32 = 8;
/// Large enough to overflow the doubling if it did not saturate.
const HUGE_ATTEMPT: u32 = 40;
const HINT_SHORT_SECS: u64 = 5;
const HINT_SHORT_DOUBLED_SECS: u64 = 2 * HINT_SHORT_SECS;
const HINT_LONG_SECS: u64 = 120;
const RETRY_AFTER_SECS: u64 = 7;
const SMALL_HINT_SECS: u64 = 3;
const LARGE_HINT_SECS: u64 = 8;
/// The first request plus one retry of the throttled op.
const RETRY_REQUEST_COUNT: usize = 2;
const SINGLE_ATTEMPT: usize = 1;
const FIRST_RETRY: u32 = 1;
const THIRD_RETRY: u32 = 3;
const TEST_CALENDAR_ID: &str = "cal-1";
const TEST_API_BASE: &str = "http://api.test";
const MOCK_API_BASE: &str = "http://127.0.0.1:8080";
const SEED_LOW: u128 = 1;
const SEED_HIGH: u128 = 2;
const UNREACHABLE_BASE_URL: &str = "http://127.0.0.1:1";
const THROTTLED_BODY_JSON: &str = r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#;
const HTTP_OK: u16 = StatusCode::OK.as_u16();
const HTTP_NO_CONTENT: u16 = StatusCode::NO_CONTENT.as_u16();
const HTTP_BAD_REQUEST: u16 = StatusCode::BAD_REQUEST.as_u16();
const HTTP_CONFLICT: u16 = StatusCode::CONFLICT.as_u16();
const HTTP_PRECONDITION_FAILED: u16 = StatusCode::PRECONDITION_FAILED.as_u16();

/// Content-Type value of a batch response with `boundary` as its delimiter.
fn multipart_ct(boundary: &str) -> String {
    format!("multipart/mixed; boundary={boundary}")
}

const HTTP_DATE_RETRY_AFTER: &str = "Wed, 21 Oct 2026 07:28:00 GMT";

/// Content-ID header line of the op at `index`, in the form `Content-ID: <item-N>`.
fn content_id(index: usize) -> String {
    format!("Content-ID: <item-{index}>")
}

/// HTTP status line for `code`, starting with `HTTP_VERSION_LINE`.
fn status_line(code: StatusCode) -> String {
    format!("{HTTP_VERSION_LINE} {code}")
}

const CHUNK_ID: &str = "chunk-42";
const ZERO_SECS: u64 = 0;

/// Request line of a batch part: the method, the event path with `event_suffix` appended, and
/// `HTTP_VERSION_LINE`.
fn request_line(method: &str, event_suffix: &str) -> String {
    format!("{method} /calendars/{TEST_CALENDAR_ID}/events{event_suffix} {HTTP_VERSION_LINE}")
}

fn payload() -> ChunkEventPayload {
    chunk_payload(CHUNK_ID, "Leg day")
}

fn run_batch(
    provider: &GoogleCalendarSync,
    batch_max: usize,
    ops: &[SyncOp],
) -> Result<Vec<SyncOpResult>, AppError> {
    batch_sync_ops(
        provider,
        &instant_backoff(),
        test_now(),
        batch_max,
        TEST_CALENDAR_ID,
        ops,
    )
}

/// Runs `batch_sync_ops` on `ops` against the mock at `base` and checks the outcome. When
/// `needle` is `Some`, the error message must contain it. Panics when the batch succeeds, fails
/// with another variant, or records a request count other than `attempts`. Joins the mock
/// thread `handle`.
fn assert_batch_err(
    base: &str,
    token: &str,
    handle: std::thread::JoinHandle<Vec<RecordedRequest>>,
    ops: &[SyncOp],
    needle: Option<&str>,
    attempts: usize,
) {
    let provider = seed_provider(base, token);
    let err = run_batch(&provider, BATCH_MAX_OPS, ops).unwrap_err();
    let recorded = handle.join().expect("mock join");
    match &err {
        AppError::CalendarSync(msg) => {
            if let Some(needle) = needle {
                assert!(msg.contains(needle), "expected {needle:?} in: {msg}");
            }
        }
        other => panic!("expected CalendarSync, got {other:?}"),
    }
    assert_eq!(recorded.len(), attempts, "recorded attempts");
}

#[test]
fn batch_url_is_sibling_of_api_base() {
    assert_eq!(
        batch_url("https://www.googleapis.com/calendar/v3").expect("prod"),
        format!("https://www.googleapis.com{BATCH_PATH}")
    );
    assert_eq!(
        batch_url(MOCK_API_BASE).expect("mock"),
        format!("{MOCK_API_BASE}{BATCH_PATH}")
    );
}

#[test]
fn events_and_event_paths_are_host_relative_and_encoded() {
    assert_eq!(
        resource_path(TEST_API_BASE, TEST_CALENDAR_ID, None).expect("events"),
        format!("/calendars/{TEST_CALENDAR_ID}/events")
    );
    assert_eq!(
        resource_path(TEST_API_BASE, TEST_CALENDAR_ID, Some("evt-9")).expect("event"),
        format!("/calendars/{TEST_CALENDAR_ID}/events/evt-9")
    );
    assert_eq!(
        resource_path(
            "https://www.googleapis.com/calendar/v3",
            TEST_CALENDAR_ID,
            None
        )
        .expect("prod events"),
        format!("/calendar/v3/calendars/{TEST_CALENDAR_ID}/events")
    );
    assert_eq!(
        resource_path(TEST_API_BASE, "team@x.com", Some("a/b")).expect("encoded"),
        "/calendars/team@x.com/events/a%2Fb"
    );
}

#[test]
fn chunk_create_body_stamps_marker_and_reminders() {
    let body = chunk_create_body(&payload());
    assert_eq!(body["summary"], "Gym");
    assert_eq!(body["description"], "Leg day");
    assert_eq!(
        body["extendedProperties"]["private"][CHUNK_MARKER_KEY],
        CHUNK_ID
    );
    assert_eq!(body["reminders"]["useDefault"], false);
    assert_eq!(body["reminders"]["overrides"], serde_json::json!([]));
    assert_eq!(body["start"]["dateTime"], CHUNK_START_RFC3339);
    assert_eq!(body["start"]["timeZone"], TIME_ZONE_UTC);
    assert_eq!(body["end"]["dateTime"], CHUNK_END_RFC3339);
    assert_eq!(body["end"]["timeZone"], TIME_ZONE_UTC);
}

#[test]
fn chunk_event_fields_omit_marker_and_reminders() {
    let body = chunk_event_fields(&payload());
    assert_eq!(body["summary"], "Gym");
    assert!(
        body.get("extendedProperties").is_none(),
        "PATCH must not re-stamp the chunk marker: {body}"
    );
    assert!(
        body.get("reminders").is_none(),
        "PATCH must not touch reminders: {body}"
    );
    assert_eq!(body["start"]["dateTime"], CHUNK_START_RFC3339);
    assert_eq!(body["end"]["dateTime"], CHUNK_END_RFC3339);
}

#[test]
fn encode_batch_frames_each_op_with_indexed_content_id() {
    let create = SyncOp::Create(payload());
    let update = SyncOp::Update {
        event_id: "evt-u".to_owned(),
        payload: payload(),
    };
    let delete = SyncOp::Delete {
        event_id: "evt-d".to_owned(),
    };
    let ops: Vec<(usize, &SyncOp)> = vec![(0, &create), (1, &update), (2, &delete)];

    let (boundary, body) = encode_batch(TEST_API_BASE, TEST_CALENDAR_ID, &ops).expect("encode");

    assert!(boundary.starts_with("batch_"), "boundary: {boundary}");
    assert!(body.contains(&format!("--{boundary}\r\n")));
    assert!(
        body.contains(&format!("--{boundary}--")),
        "closing delimiter"
    );
    assert!(body.contains(&content_id(0)));
    assert!(body.contains(&content_id(1)));
    assert!(body.contains(&content_id(2)));
    assert!(body.contains(&request_line("POST", "")));
    assert!(body.contains(&request_line("PATCH", "/evt-u")));
    assert!(body.contains(&request_line("DELETE", "/evt-d")));
    assert!(body.contains(CHUNK_MARKER_KEY));

    assert_eq!(
        body.matches("Content-Type: application/json").count(),
        JSON_INNER_BODY_COUNT,
        "only create+update carry a JSON inner body"
    );
}

#[test]
fn parse_batch_response_decodes_status_body_and_retry_after() {
    let boundary = "resp_bnd";
    let retry_header = format!("Retry-After: {RETRY_AFTER_SECS}\r\n");
    let replies = [
        ok_event_part(r#"{"id":"evt-c","etag":"\"e1\""}"#),
        (&status_line(StatusCode::NO_CONTENT), "", ""),
        (
            &status_line(StatusCode::TOO_MANY_REQUESTS),
            retry_header.as_str(),
            THROTTLED_BODY_JSON,
        ),
    ];
    let body = batch_body(boundary, &replies);
    let ct = multipart_ct(boundary);

    let parts = parse_batch_response(&ct, &body).expect("parse");

    assert_eq!(parts.len(), replies.len());
    assert_eq!(parts[0].status, HTTP_OK);
    assert!(parts[0].body.contains("evt-c"), "body: {}", parts[0].body);
    assert_eq!(parts[0].retry_after, None);
    assert_eq!(parts[1].status, HTTP_NO_CONTENT);
    assert_eq!(parts[1].body, "");
    assert_eq!(parts[2].status, HTTP_TOO_MANY_REQUESTS);
    assert_eq!(
        parts[2].retry_after,
        Some(Duration::from_secs(RETRY_AFTER_SECS))
    );
}

#[test]
fn parse_batch_response_quoted_boundary_is_accepted() {
    let body = batch_body("qb", &[(&status_line(StatusCode::NO_CONTENT), "", "")]);
    let parts = parse_batch_response("multipart/mixed; boundary=\"qb\"", &body).expect("parse");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].status, HTTP_NO_CONTENT);
}

#[test]
fn parse_batch_response_missing_boundary_errs() {
    let err = parse_batch_response("application/json", "not multipart").unwrap_err();
    assert!(
        matches!(&err, AppError::CalendarSync(m) if m.contains("boundary")),
        "err: {err:?}"
    );
}

#[test]
fn parse_batch_response_malformed_part_errs() {
    let body = "--b\r\nno-blank-line-here\r\n--b--\r\n";
    let err = parse_batch_response(&multipart_ct("b"), body).unwrap_err();
    assert!(matches!(&err, AppError::CalendarSync(_)), "err: {err:?}");
}

#[test]
fn parse_batch_response_non_http_status_line_errs() {
    let body = batch_body("b", &[("GARBAGE LINE", "", "")]);
    let err = parse_batch_response(&multipart_ct("b"), &body).unwrap_err();
    assert!(
        matches!(&err, AppError::CalendarSync(m) if m.contains("status")),
        "err: {err:?}"
    );
}

#[test_case("multipart/mixed; boundary=", None ; "empty_value")]
#[test_case("multipart/mixed; boundary=\"\"", None ; "empty_quoted")]
#[test_case("multipart/mixed; boundary=abc", Some("abc") ; "real_boundary")]
fn boundary_from_content_type_cases(ct: &str, expected: Option<&str>) {
    assert_eq!(boundary_from_content_type(ct).as_deref(), expected);
}

#[test]
fn parse_batch_response_skips_empty_segments() {
    // Two adjacent delimiters yield an empty segment the decoder must skip.
    let body = format!(
        "--b\r\n\r\n--b\r\nContent-Type: application/http\r\n\r\n\
         {}\r\n\r\n\r\n--b--\r\n",
        status_line(StatusCode::NO_CONTENT)
    );
    let parts = parse_batch_response(&multipart_ct("b"), &body).expect("parse");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].status, HTTP_NO_CONTENT);
}

#[test_case(&HINT_SHORT_SECS.to_string(), Some(Duration::from_secs(HINT_SHORT_SECS)))]
#[test_case(&format!(" {HINT_SHORT_DOUBLED_SECS} "), Some(Duration::from_secs(HINT_SHORT_DOUBLED_SECS)))]
#[test_case(&ZERO_SECS.to_string(), Some(Duration::from_secs(ZERO_SECS)))]
#[test_case("abc", None)]
#[test_case("", None)]
// HTTP-date form is not supported (Calendar sends seconds when it sends any).
#[test_case(HTTP_DATE_RETRY_AFTER, None)]
fn parse_retry_after_cases(input: &str, expected: Option<Duration>) {
    assert_eq!(parse_retry_after(input), expected);
}

#[test_case(HTTP_TOO_MANY_REQUESTS, "", true)]
#[test_case(HTTP_INTERNAL_SERVER_ERROR, "", true)]
#[test_case(HTTP_BAD_GATEWAY, "", true)]
#[test_case(HTTP_SERVICE_UNAVAILABLE, "", true)]
#[test_case(HTTP_GATEWAY_TIMEOUT, "", true)]
#[test_case(
    HTTP_FORBIDDEN,
    r#"{"error":{"errors":[{"domain":"usageLimits"}]}}"#,
    true
)]
#[test_case(HTTP_FORBIDDEN, "rateLimitExceeded", true)]
#[test_case(HTTP_FORBIDDEN, "userRateLimitExceeded", true)]
#[test_case(HTTP_FORBIDDEN, r#"{"error":"permission denied"}"#, false)]
#[test_case(HTTP_OK, "", false)]
#[test_case(HTTP_BAD_REQUEST, "", false)]
#[test_case(HTTP_NOT_FOUND, "", false)]
#[test_case(HTTP_CONFLICT, "", false)]
#[test_case(HTTP_PRECONDITION_FAILED, "", false)]
fn inner_is_retryable_cases(status: u16, body: &str, expected: bool) {
    assert_eq!(inner_is_retryable(status, body), expected);
}

#[test]
fn jitter_is_bounded_by_base_and_zero_for_zero_base() {
    let base = Duration::from_millis(BACKOFF_BASE_MS);
    for seed in [0, base.as_nanos() - 1, base.as_nanos(), u128::MAX] {
        assert!(jitter(base, seed) < base);
    }
    assert_ne!(jitter(base, SEED_LOW), jitter(base, SEED_HIGH));
    assert_eq!(jitter(Duration::ZERO, u128::MAX), Duration::ZERO);
}

#[test]
fn retry_delay_grows_exponentially_honors_hint_and_caps() {
    let bp = BackoffPolicy {
        base_delay: Duration::from_millis(BACKOFF_BASE_MS),
        max_attempts: TEST_MAX_ATTEMPTS,
    };
    let d1 = retry_delay(&bp, FIRST_RETRY, None, SEED);
    assert!(
        (Duration::from_millis(BACKOFF_BASE_MS)
            ..Duration::from_millis(FIRST_DELAY_MAX_MULT * BACKOFF_BASE_MS))
            .contains(&d1),
        "d1: {d1:?}"
    );
    let d3 = retry_delay(&bp, THIRD_RETRY, None, SEED);
    assert!(
        (Duration::from_millis(THIRD_DELAY_MIN_MULT * BACKOFF_BASE_MS)
            ..Duration::from_millis(THIRD_DELAY_MAX_MULT * BACKOFF_BASE_MS))
            .contains(&d3),
        "d3: {d3:?}"
    );
    assert_eq!(
        retry_delay(
            &bp,
            FIRST_RETRY,
            Some(Duration::from_secs(HINT_SHORT_SECS)),
            SEED
        ),
        Duration::from_secs(HINT_SHORT_SECS)
    );
    assert_eq!(
        retry_delay(
            &bp,
            FIRST_RETRY,
            Some(Duration::from_secs(HINT_LONG_SECS)),
            SEED
        ),
        MAX_BACKOFF
    );
    assert!(retry_delay(&bp, HUGE_ATTEMPT, None, SEED) <= MAX_BACKOFF);
}

#[test]
fn classify_part_delete_permanent_error_errs() {
    let op = SyncOp::Delete {
        event_id: "evt-x".to_owned(),
    };
    let part = BatchInnerResponse {
        status: HTTP_BAD_REQUEST,
        retry_after: None,
        body: r#"{"error":"bad delete"}"#.to_owned(),
    };
    let err = classify_part(&op, &part).unwrap_err();
    assert!(
        matches!(&err, AppError::CalendarSync(m) if m.contains(&HTTP_BAD_REQUEST.to_string())),
        "err: {err:?}"
    );
}

#[test_case(
    Some(Duration::from_secs(SMALL_HINT_SECS)),
    Some(Duration::from_secs(LARGE_HINT_SECS)),
    Some(Duration::from_secs(LARGE_HINT_SECS))
)]
#[test_case(
    Some(Duration::from_secs(LARGE_HINT_SECS)),
    Some(Duration::from_secs(SMALL_HINT_SECS)),
    Some(Duration::from_secs(LARGE_HINT_SECS))
)]
#[test_case(
    None,
    Some(Duration::from_secs(SMALL_HINT_SECS)),
    Some(Duration::from_secs(SMALL_HINT_SECS))
)]
#[test_case(
    Some(Duration::from_secs(SMALL_HINT_SECS)),
    None,
    Some(Duration::from_secs(SMALL_HINT_SECS))
)]
#[test_case(None, None, None)]
fn max_hint_cases(a: Option<Duration>, b: Option<Duration>, expected: Option<Duration>) {
    assert_eq!(max_hint(a, b), expected);
}

/// Runs the CUD ops as one batch against `provider` and joins the mock thread `handle`. Returns
/// the op results and the requests the mock recorded. Panics when the batch fails or the mock
/// thread panics.
fn run_cud_batch(
    provider: &GoogleCalendarSync,
    handle: std::thread::JoinHandle<Vec<RecordedRequest>>,
) -> (Vec<SyncOpResult>, Vec<RecordedRequest>) {
    let ops = cud_ops(&payload());
    let results = run_batch(provider, BATCH_MAX_OPS, &ops).expect("batch");
    let recorded = handle.join().expect("mock join");
    (results, recorded)
}

/// Builds a provider whose batch endpoint answers with `r1_replies` to the first batch and one
/// `event_json` part to the second. Starts the mock server on a new thread and returns its join
/// handle.
fn two_batch_response_env(
    r1_replies: &[(&str, &str, &str)],
    event_json: &'static str,
    token: &str,
) -> (
    GoogleCalendarSync,
    std::thread::JoinHandle<Vec<RecordedRequest>>,
) {
    let r1 = batch_body("b1", r1_replies);
    let r2 = batch_body("b2", &[ok_event_part(event_json)]);
    let (base, handle) = mock_server_ct(vec![
        (HTTP_OK, multipart_ct("b1"), r1),
        (HTTP_OK, multipart_ct("b2"), r2),
    ]);
    let provider = seed_provider(&base, token);
    (provider, handle)
}

#[test]
fn batch_sync_ops_maps_all_variants_in_one_request() {
    let (provider, handle) = cud_batch_env("rb1", "tok-batch");

    let (results, recorded) = run_cud_batch(&provider, handle);

    assert_cud_batch_single_post(&results, &recorded);
    assert_eq!(recorded[0].authorization, "Bearer tok-batch");
    assert!(recorded[0].body.starts_with("--batch_"));
    assert!(recorded[0].body.contains(&request_line("POST", "")));
    assert!(recorded[0].body.contains(&request_line("PATCH", "/evt-u")));
    assert!(recorded[0].body.contains(&request_line("DELETE", "/evt-d")));
}

#[test]
fn batch_sync_ops_retries_only_throttled_ops_and_preserves_order() {
    let r1 = [
        ok_event_part(r#"{"id":"evt-c","etag":"\"e-c\""}"#),
        (
            &status_line(StatusCode::TOO_MANY_REQUESTS),
            "",
            THROTTLED_BODY_JSON,
        ),
        (&status_line(StatusCode::NO_CONTENT), "", ""),
    ];
    let (provider, handle) =
        two_batch_response_env(&r1, r#"{"id":"evt-u","etag":"\"e-u\""}"#, "tok-retry");

    let (results, recorded) = run_cud_batch(&provider, handle);

    assert_eq!(results, cud_results());
    assert_eq!(recorded.len(), RETRY_REQUEST_COUNT);
    assert!(recorded[1].body.contains(&request_line("PATCH", "/evt-u")));
    assert!(recorded[1].body.contains(&content_id(1)));
    assert!(
        !recorded[1].body.contains(&request_line("POST", "")),
        "already-created op must not be resent"
    );
}

#[test]
fn batch_sync_ops_permanent_inner_failure_errs() {
    let resp = batch_body(
        "b",
        &[
            (
                &status_line(StatusCode::BAD_REQUEST),
                "",
                r#"{"error":"bad request"}"#,
            ),
            (&status_line(StatusCode::NO_CONTENT), "", ""),
        ],
    );
    let (base, handle) = mock_server_ct(vec![(HTTP_OK, multipart_ct("b"), resp)]);
    let ops = vec![
        SyncOp::Create(payload()),
        SyncOp::Delete {
            event_id: "evt-d".to_owned(),
        },
    ];
    assert_batch_err(
        &base,
        "tok-perm",
        handle,
        &ops,
        Some(&HTTP_BAD_REQUEST.to_string()),
        SINGLE_ATTEMPT,
    );
}

#[test]
fn batch_sync_ops_delete_404_is_idempotent_success() {
    let resp = batch_body(
        "b",
        &[(
            &status_line(StatusCode::NOT_FOUND),
            "",
            r#"{"error":"gone"}"#,
        )],
    );
    let (base, handle) = mock_server_ct(vec![(HTTP_OK, multipart_ct("b"), resp)]);
    let provider = seed_provider(&base, "tok-del404");

    let ops = vec![SyncOp::Delete {
        event_id: "evt-gone".to_owned(),
    }];
    let results = run_batch(&provider, BATCH_MAX_OPS, &ops).expect("batch");
    handle.join().expect("mock join");

    assert_eq!(results, vec![SyncOpResult::Deleted]);
}

#[test]
fn batch_sync_ops_chunks_at_batch_max_preserving_order() {
    let r1 = [
        ok_event_part(r#"{"id":"evt-a","etag":"\"ea\""}"#),
        ok_event_part(r#"{"id":"evt-b","etag":"\"eb\""}"#),
    ];
    let (provider, handle) =
        two_batch_response_env(&r1, r#"{"id":"evt-c","etag":"\"ec\""}"#, "tok-chunk");

    let ops = vec![
        SyncOp::Create(chunk_payload("c-a", "Leg day")),
        SyncOp::Create(chunk_payload("c-b", "Leg day")),
        SyncOp::Create(chunk_payload("c-c", "Leg day")),
    ];
    let results = run_batch(&provider, CHUNK_TEST_BATCH_MAX, &ops).expect("batch");
    let recorded = handle.join().expect("mock join");

    assert_eq!(
        results,
        vec![
            SyncOpResult::Created {
                chunk_id: "c-a".to_owned(),
                event_id: "evt-a".to_owned(),
                etag: Some("\"ea\"".to_owned()),
            },
            SyncOpResult::Created {
                chunk_id: "c-b".to_owned(),
                event_id: "evt-b".to_owned(),
                etag: Some("\"eb\"".to_owned()),
            },
            SyncOpResult::Created {
                chunk_id: "c-c".to_owned(),
                event_id: "evt-c".to_owned(),
                etag: Some("\"ec\"".to_owned()),
            },
        ]
    );
    assert_eq!(recorded.len(), SUB_BATCH_COUNT, "two sub-batches");
    assert!(recorded[0].body.contains(&content_id(0)));
    assert!(recorded[0].body.contains(&content_id(1)));
    assert!(!recorded[0].body.contains(&content_id(2)));
    assert!(recorded[1].body.contains(&content_id(2)));
}

#[test]
fn batch_sync_ops_gives_up_after_max_attempts_when_throttled() {
    let throttled = || {
        batch_body(
            "b",
            &[(
                &status_line(StatusCode::TOO_MANY_REQUESTS),
                "",
                THROTTLED_BODY_JSON,
            )],
        )
    };
    let attempts = usize::try_from(instant_backoff().max_attempts).expect("attempt count");
    let replies = (0..attempts)
        .map(|_| (HTTP_OK, multipart_ct("b"), throttled()))
        .collect();
    let (base, handle) = mock_server_ct(replies);
    let ops = vec![SyncOp::Create(payload())];
    assert_batch_err(&base, "tok-exhaust", handle, &ops, None, attempts);
}

#[test]
fn batch_sync_ops_empty_ops_makes_no_request() {
    let provider = seed_provider(UNREACHABLE_BASE_URL, "tok-empty");
    let results = run_batch(&provider, BATCH_MAX_OPS, &[]).expect("empty");
    assert_eq!(results, []);
}

#[test]
fn batch_sync_ops_whole_batch_http_error_errs() {
    let (base, handle) = mock_server_ct(vec![(
        HTTP_BAD_REQUEST,
        "application/json".to_owned(),
        "{}".to_owned(),
    )]);
    let ops = vec![SyncOp::Create(payload())];
    assert_batch_err(
        &base,
        "tok-batch400",
        handle,
        &ops,
        Some(&HTTP_BAD_REQUEST.to_string()),
        SINGLE_ATTEMPT,
    );
}

#[test]
fn batch_sync_ops_part_count_mismatch_errs() {
    let resp = batch_body("b", &[(&status_line(StatusCode::NO_CONTENT), "", "")]);
    let (base, handle) = mock_server_ct(vec![(HTTP_OK, multipart_ct("b"), resp)]);
    let ops = vec![
        SyncOp::Delete {
            event_id: "evt-1".to_owned(),
        },
        SyncOp::Delete {
            event_id: "evt-2".to_owned(),
        },
    ];
    assert_batch_err(
        &base,
        "tok-mismatch",
        handle,
        &ops,
        Some("part count"),
        SINGLE_ATTEMPT,
    );
}
