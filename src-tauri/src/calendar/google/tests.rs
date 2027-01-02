// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

use crate::test_support::test_instant_now;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use chrono::{DateTime, TimeZone as _, Utc};

use test_case::test_case;
use url::Url;

use std::sync::Arc;

use super::{
    ClientCredentialStore, GoogleCalendarSync, GoogleCredentials, GoogleEndpoints,
    DEFAULT_TOKEN_TTL_SECS, HTTP_OK_STATUS_LINE, LOOPBACK_HOST, TOKEN_REFRESH_MARGIN_SECS,
};
use crate::calendar::google_http::test_support::mock_keyring;
use crate::calendar::google_token::test_support::{fail_entry, make_mock_entry};
use crate::calendar::google_token::{
    KeyringStore, PersistedCredential, KEYRING_UNAVAILABLE_MESSAGE,
};
use crate::error::AppError;
use crate::traits::calendar_sync::{AuthStatus, CalendarSync};

const AUTH_TIMEOUT_DEFAULT: Duration = Duration::from_secs(5);
const AUTH_TIMEOUT_SHORT: Duration = Duration::from_secs(2);
const HTTP_RESPONSE_BUFFER: usize = 8192;
const TEST_TIMEOUT_MEDIUM: Duration = Duration::from_secs(3);
const IDLE_AUTH_TIMEOUT: Duration = Duration::from_millis(100);
// The total wait stays under `AUTH_TIMEOUT_DEFAULT`, so the newer flow cannot end inside it.
const STALE_WORKER_EXIT_POLLS: u32 = 300;
const STALE_WORKER_EXIT_INTERVAL: Duration = Duration::from_millis(10);
const PROVIDER_AND_ONE_WORKER: usize = 2;
const WITHIN_MARGIN_OFFSET_SECS: i64 = 30;
const YEAR_FAR_FUTURE: i32 = 2999;
const HTTP_STATUS_OK: u16 = 200;
const HTTP_STATUS_BAD_REQUEST: u16 = 400;
const MOCK_REQUEST_BUFFER_SIZE: usize = 8192;
const HTTP_HEADER_SEP: &str = "\r\n\r\n";
const MOCK_REDIRECT_CODE: &str = "4%2Fcode";
const UNREACHABLE_PORT: u16 = 1;
const EXPIRED_BY: chrono::Duration = chrono::Duration::hours(1);
const FUTURE_EXPIRY_OFFSET: chrono::Duration = chrono::Duration::hours(2);

/// Status of a mock token endpoint response.
#[derive(Clone, Copy)]
enum MockStatus {
    Ok,
    BadRequest,
}

impl MockStatus {
    /// HTTP status code that the mock endpoint sends for this variant.
    fn code(self) -> u16 {
        match self {
            Self::Ok => HTTP_STATUS_OK,
            Self::BadRequest => HTTP_STATUS_BAD_REQUEST,
        }
    }

    /// Reason phrase of the HTTP status line.
    fn reason(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::BadRequest => "Bad Request",
        }
    }
}

/// URL of `path` on `LOOPBACK_HOST` at `UNREACHABLE_PORT`, where no server listens.
/// `path` is appended after `/`, so it must not start with `/`.
fn unreachable_url(path: &str) -> String {
    format!("http://{LOOPBACK_HOST}:{UNREACHABLE_PORT}/{path}")
}

fn test_creds() -> GoogleCredentials {
    creds("test-client-id", "test-secret")
}

fn test_provider(keyring: KeyringStore, token_url: &str) -> GoogleCalendarSync {
    test_provider_with_timeout(keyring, token_url, AUTH_TIMEOUT_DEFAULT)
}

/// Builds a provider with the mock keyring, the test credentials, and `auth_timeout`.
///
/// Only `token_url` can be a live endpoint. The auth and API URLs are unreachable
/// placeholders.
fn test_provider_with_timeout(
    keyring: KeyringStore,
    token_url: &str,
    auth_timeout: Duration,
) -> GoogleCalendarSync {
    GoogleCalendarSync::with_mock_keyring(
        test_creds(),
        keyring,
        GoogleEndpoints {
            auth_url: unreachable_url("auth"),
            token_url: token_url.to_owned(),
            api_base_url: unreachable_url("api"),
        },
        auth_timeout,
    )
}

/// Returns a provider with a mock keyring whose token endpoint answers `{}` with
/// HTTP 200.
///
/// Starts a loopback listener thread that serves that one response. The thread is
/// not joined.
fn test_provider_with_empty_ok_mock() -> GoogleCalendarSync {
    let (token_url, _handle) = mock_token_endpoint("{}", MockStatus::Ok);
    test_provider(mock_keyring(), &token_url)
}

/// Returns a keyring and a provider whose URLs point at `UNREACHABLE_PORT`, so a
/// request that goes out fails with a connect error.
fn dead_provider() -> (KeyringStore, GoogleCalendarSync) {
    let keyring = mock_keyring();
    let provider = test_provider(keyring.clone(), &unreachable_url("token"));
    (keyring, provider)
}

/// Saves a credential with `refresh_token` and `expires_at` to the keyring.
///
/// Panics when the save fails.
fn seed_credential(keyring: &KeyringStore, refresh_token: Option<&str>, expires_at: DateTime<Utc>) {
    keyring
        .save(&PersistedCredential {
            refresh_token: refresh_token.map(str::to_owned),
            expires_at,
        })
        .expect("seed credential");
}

/// Saves a refresh token `rt` that expired one hour before the test clock to the
/// keyring.
///
/// Panics when the save fails.
fn seed_expired_token(keyring: &KeyringStore) {
    seed_credential(
        keyring,
        Some("rt"),
        crate::test_support::test_now() - EXPIRED_BY,
    );
}

/// Returns an expiry time two hours after the test clock, in UTC.
fn future_expiry() -> DateTime<Utc> {
    crate::test_support::test_now() + FUTURE_EXPIRY_OFFSET
}

/// Returns midnight UTC on 1 January of `YEAR_FAR_FUTURE`.
///
/// Panics when that date does not exist.
fn far_future() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(YEAR_FAR_FUTURE, 1, 1, 0, 0, 0)
        .single()
        .expect("far future")
}

/// Returns a provider whose token endpoint answers one refresh with `access_token`,
/// and the join handle of that endpoint. The handle yields the request body, or
/// `None`.
/// Starts a loopback listener thread that serves that one response.
///
/// The common fields (`refresh_token`, `expires_in`, `token_type`) are fixed, so each test only
/// sets the access token and the repeated inline JSON literals are avoided.
fn provider_with_refresh_mock(
    keyring: KeyringStore,
    access_token: &str,
) -> (GoogleCalendarSync, std::thread::JoinHandle<Option<String>>) {
    let body = token_body(access_token, Some("rt"));
    let (token_url, mock_handle) = mock_token_endpoint(&body, MockStatus::Ok);
    let provider = test_provider(keyring, &token_url);
    (provider, mock_handle)
}

/// Asserts that `access_token` fails with `AppError::CalendarSync` and that the
/// message contains `needle`.
///
/// Panics on success, on another error variant, or when the message lacks `needle`.
fn assert_calendar_sync_error(provider: &GoogleCalendarSync, needle: &str) {
    let err = provider
        .access_token(crate::test_support::test_now(), false)
        .unwrap_err();
    match &err {
        crate::error::AppError::CalendarSync(msg) => {
            assert!(msg.contains(needle), "error must mention {needle:?}: {msg}");
        }
        other => panic!("expected CalendarSync error, got: {other:?}"),
    }
}

/// Writes an expired refresh credential to the keyring, then runs
/// `assert_calendar_sync_error` with `needle`.
fn seed_expired_and_assert_calendar_sync_error(
    keyring: &KeyringStore,
    provider: &GoogleCalendarSync,
    needle: &str,
) {
    seed_expired_token(keyring);
    assert_calendar_sync_error(provider, needle);
}

/// Returns a token response body with `access_token`, the optional `refresh_token`,
/// and `expires_in` set to `DEFAULT_TOKEN_TTL_SECS`. A `None` refresh token leaves the
/// `refresh_token` key out of the body.
fn token_body(access_token: &str, refresh_token: Option<&str>) -> String {
    let refresh_field = refresh_token
        .map(|token| format!(r#""refresh_token":"{token}","#))
        .unwrap_or_default();
    format!(
        r#"{{"access_token":"{access_token}",{refresh_field}"expires_in":{DEFAULT_TOKEN_TTL_SECS},"token_type":"Bearer"}}"#
    )
}

/// Token endpoint URL on `LOOPBACK_HOST` at `port`.
fn token_url(port: u16) -> String {
    format!("http://{LOOPBACK_HOST}:{port}/token")
}

/// Binds a loopback listener on a free port and spawns a thread that answers one
/// request with `status` and `body`.
///
/// Returns the token URL and a join handle that yields the request body, or `None`
/// when the accept or the read fails, or the request has no header end. Panics when the bind or
/// the address lookup fails.
fn mock_token_endpoint(
    body: &str,
    status: MockStatus,
) -> (String, std::thread::JoinHandle<Option<String>>) {
    let listener = TcpListener::bind((LOOPBACK_HOST, 0)).expect("mock listener");
    let port = listener.local_addr().expect("mock addr").port();
    let url = token_url(port);
    let body = body.to_owned();

    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().ok()?;
        let mut buf = vec![0u8; MOCK_REQUEST_BUFFER_SIZE];
        let n = stream.read(&mut buf).ok()?;
        let request = String::from_utf8_lossy(&buf[..n]).into_owned();

        let request_body = request
            .find(HTTP_HEADER_SEP)
            .map(|i| request[i + HTTP_HEADER_SEP.len()..].to_owned());

        let response = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}{HTTP_HEADER_SEP}{body}",
            status.code(),
            status.reason(),
            body.len()
        );
        stream.write_all(response.as_bytes()).ok();
        request_body
    });

    (url, handle)
}

/// Reads the `state` parameter and the port of the `redirect_uri` parameter from a
/// consent URL, and returns both.
///
/// Panics when the consent URL does not parse, when the `redirect_uri` does not parse, when either
/// value is missing, or when the redirect has no port.
fn extract_state_and_port(consent_url: &str) -> (String, u16) {
    let parsed = Url::parse(consent_url).expect("parse consent URL");
    let mut state = String::new();
    let mut port = 0u16;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "state" => state = v.into_owned(),
            "redirect_uri" => {
                let redirect = Url::parse(v.as_ref()).expect("parse redirect_uri");
                port = redirect.port().expect("redirect port");
            }
            _ => {}
        }
        if !state.is_empty() && port > 0 {
            break;
        }
    }
    assert!(!state.is_empty(), "state missing from consent URL");
    assert!(port > 0, "redirect port missing from consent URL");
    (state, port)
}

/// Sends a `GET` request with `query` to the loopback listener on `port` and returns
/// the raw response text.
///
/// Reads one chunk of at most `HTTP_RESPONSE_BUFFER` bytes, so a longer response is
/// cut. Invalid UTF-8 is replaced.
///
/// Panics when the connect, the write, or the read fails.
fn send_redirect(port: u16, query: &str) -> String {
    let mut stream =
        TcpStream::connect((LOOPBACK_HOST, port)).expect("connect to loopback listener");
    let request = format!("GET /?{query} HTTP/1.1\r\nHost: {LOOPBACK_HOST}{HTTP_HEADER_SEP}");
    stream
        .write_all(request.as_bytes())
        .expect("write redirect");
    let mut buf = vec![0u8; HTTP_RESPONSE_BUFFER];
    let n = stream.read(&mut buf).expect("read redirect response");
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Waits up to `max_wait` for the auth status to change and returns the status.
///
/// Returns `AuthStatus::Pending` when no change comes before `max_wait` elapses.
/// The wait starts at `test_instant_now()`.
fn wait_for_status_change(provider: &GoogleCalendarSync, max_wait: Duration) -> AuthStatus {
    provider.wait_status_change(max_wait, test_instant_now())
}

/// Starts an auth flow at the test clock and returns its consent URL.
///
/// Panics when `begin_auth` fails.
fn begin_auth(provider: &GoogleCalendarSync) -> String {
    provider
        .begin_auth(
            crate::test_support::test_now(),
            crate::test_support::test_instant_now(),
        )
        .expect("begin_auth")
}

/// Starts an auth flow and returns the `state` and the loopback redirect port from
/// its consent URL.
///
/// Panics when `begin_auth` fails or the URL lacks either value.
fn begin_auth_and_extract(provider: &GoogleCalendarSync) -> (String, u16) {
    extract_state_and_port(&begin_auth(provider))
}

/// Query string of a redirect that succeeds: `state` and the mock code.
fn success_redirect_query(state: &str) -> String {
    format!("state={state}&code={MOCK_REDIRECT_CODE}")
}

/// Starts an auth flow, sends a mock redirect with its state, and asserts
/// `NotConnected` after the status change, with `msg` as the failure text.
///
/// Panics when the flow cannot start, when the consent URL lacks `state` or the
/// redirect port, and when the status differs.
fn run_exchange_assert_not_connected(provider: &GoogleCalendarSync, msg: &str) {
    let (state, port) = begin_auth_and_extract(provider);
    send_redirect(port, &success_redirect_query(&state));
    let final_status = wait_for_status_change(provider, AUTH_TIMEOUT_DEFAULT);
    assert_eq!(final_status, AuthStatus::NotConnected, "{msg}");
}

#[test]
// TODO(too-many-lines): split; task 019f9907-ed75-7552-8051-5fe4ffd2e01b
#[allow(clippy::too_many_lines)]
fn begin_auth_returns_url_with_required_params() {
    let provider = test_provider_with_empty_ok_mock();

    let consent_url = begin_auth(&provider);
    let parsed = Url::parse(&consent_url).expect("parse consent URL");

    assert!(
        consent_url.starts_with(&unreachable_url("auth")),
        "unexpected base: {consent_url}"
    );

    let params: std::collections::HashMap<_, _> = parsed.query_pairs().collect();
    assert!(params.contains_key("client_id"), "missing client_id");
    assert!(
        params.contains_key("code_challenge"),
        "missing code_challenge"
    );
    assert_eq!(
        params
            .get("code_challenge_method")
            .map(std::convert::AsRef::as_ref),
        Some("S256"),
        "code_challenge_method must be S256"
    );
    assert!(params.contains_key("state"), "missing state");
    assert_eq!(
        params.get("access_type").map(std::convert::AsRef::as_ref),
        Some("offline")
    );
    assert_eq!(
        params.get("prompt").map(std::convert::AsRef::as_ref),
        Some("consent")
    );

    let scope_str = params.get("scope").map_or("", |s| s.as_ref());
    assert!(
        scope_str.contains("calendar.app.created"),
        "missing app.created scope"
    );
    assert!(
        scope_str.contains("calendar.events"),
        "missing events scope"
    );
    assert!(
        !scope_str.contains("calendar.events.readonly"),
        "events scope must be read/write (calendar.events), not readonly"
    );
    assert!(
        scope_str.contains("calendar.calendarlist.readonly"),
        "missing calendarlist scope"
    );

    let redirect_uri = params
        .get("redirect_uri")
        .expect("redirect_uri missing")
        .as_ref();
    let redirect_parsed = Url::parse(redirect_uri).expect("parse redirect_uri");
    assert_eq!(
        redirect_parsed.host_str(),
        Some(LOOPBACK_HOST),
        "redirect must be loopback"
    );
    assert!(
        redirect_parsed.port().unwrap_or(0) > 0,
        "redirect port must be set"
    );

    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::Pending
    );
}

#[test]
fn happy_path_connects_and_saves_token() {
    let keyring = mock_keyring();
    let mock_body = token_body("at-1", Some("rt-1"));
    let (token_url, mock_handle) = mock_token_endpoint(&mock_body, MockStatus::Ok);
    let provider = test_provider(keyring.clone(), &token_url);

    let (state, port) = begin_auth_and_extract(&provider);

    let response = send_redirect(port, &success_redirect_query(&state));
    assert!(
        response.starts_with(HTTP_OK_STATUS_LINE),
        "redirect response must be 200: {response}"
    );
    assert!(
        response.contains("close this tab"),
        "redirect response must have close-tab message: {response}"
    );
    assert!(
        response.contains("charset=utf-8"),
        "redirect response must declare UTF-8 (em dash renders as mojibake without it): {response}"
    );

    let final_status = wait_for_status_change(&provider, AUTH_TIMEOUT_DEFAULT);
    assert_eq!(
        final_status,
        AuthStatus::Connected { email: None },
        "expected Connected after happy path"
    );

    let stored = keyring.load().expect("load").expect("Some");
    assert_eq!(stored.refresh_token.as_deref(), Some("rt-1"));

    // cached_access_token() bypasses the expiry check: the exchange worker
    // uses Utc::now() for expires_at, which predates test_now().
    assert_eq!(
        provider.cached_access_token().as_deref(),
        Some("at-1"),
        "access token must be cached after exchange"
    );

    let req_body = mock_handle.join().expect("mock join").unwrap_or_default();
    assert!(
        req_body.contains("code_verifier"),
        "exchange POST must include code_verifier: {req_body}"
    );
}

#[test_case("state=WRONG_STATE&code={code}" ; "wrong_state")]
#[test_case("error=access_denied" ; "error_param")]
#[test_case("state={state}&noop=1" ; "missing_code")]
fn failure_redirect_leaves_not_connected(redirect_suffix: &str) {
    let keyring = mock_keyring();
    // No thread accepts here, so a request to the token endpoint stays queued for the final `accept`.
    let token_listener = TcpListener::bind((LOOPBACK_HOST, 0)).expect("token listener");
    token_listener
        .set_nonblocking(true)
        .expect("nonblocking token listener");
    let token_url = token_url(
        token_listener
            .local_addr()
            .expect("token listener addr")
            .port(),
    );
    let provider = test_provider_with_timeout(keyring.clone(), &token_url, AUTH_TIMEOUT_SHORT);

    let (state, port) = begin_auth_and_extract(&provider);

    let query = redirect_suffix
        .replace("{state}", &state)
        .replace("{code}", MOCK_REDIRECT_CODE);
    send_redirect(port, &query);

    let final_status = wait_for_status_change(&provider, TEST_TIMEOUT_MEDIUM);
    assert_eq!(
        final_status,
        AuthStatus::NotConnected,
        "failure redirect must leave NotConnected"
    );
    assert!(
        keyring.load().expect("load").is_none(),
        "no keyring credential should be saved on failure"
    );

    let accept_error = token_listener
        .accept()
        .map(|_| ())
        .expect_err("token endpoint must NOT be contacted on a rejected redirect");
    assert_eq!(accept_error.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn timeout_leaves_not_connected() {
    let keyring = mock_keyring();
    let provider =
        test_provider_with_timeout(keyring, &unreachable_url("token"), IDLE_AUTH_TIMEOUT);

    begin_auth(&provider);
    let final_status = wait_for_status_change(&provider, AUTH_TIMEOUT_SHORT);
    assert_eq!(
        final_status,
        AuthStatus::NotConnected,
        "timed-out flow must leave NotConnected"
    );
}

#[test]
fn superseded_flow_does_not_connect() {
    let keyring = mock_keyring();

    let mock_body = token_body("at-super", Some("rt-super"));
    let (token_url1, mock1) = mock_token_endpoint(&mock_body, MockStatus::Ok);

    let provider = test_provider(keyring.clone(), &token_url1);

    let (state1, port1) = begin_auth_and_extract(&provider);

    begin_auth(&provider);

    send_redirect(port1, &success_redirect_query(&state1));

    assert!(
        mock1.join().expect("mock join").is_some(),
        "stale flow must still reach the token endpoint"
    );

    // Each auth worker holds one clone of `pending`. The provider and the newer worker remain.
    for _ in 0..STALE_WORKER_EXIT_POLLS {
        if Arc::strong_count(&provider.pending) == PROVIDER_AND_ONE_WORKER {
            break;
        }
        std::thread::sleep(STALE_WORKER_EXIT_INTERVAL);
    }
    assert_eq!(
        Arc::strong_count(&provider.pending),
        PROVIDER_AND_ONE_WORKER,
        "stale worker must end"
    );
    assert!(
        keyring.load().expect("load").is_none(),
        "stale flow must not produce a keyring credential"
    );
}

#[test]
fn disconnect_during_pending_clears_state() {
    let (keyring, provider) = dead_provider();

    begin_auth(&provider);
    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::Pending
    );
    provider.disconnect().expect("disconnect during pending");
    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::NotConnected
    );
    assert!(
        keyring.load().expect("load").is_none(),
        "keyring must be empty after disconnect"
    );
}

#[test]
fn disconnect_when_already_disconnected_is_ok() {
    let (_, provider) = dead_provider();
    provider.disconnect().expect("disconnect (no-op)");
    provider
        .disconnect()
        .expect("second disconnect (idempotent)");
    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::NotConnected
    );
}

#[test]
fn disconnect_clears_cache_and_keyring() {
    let (keyring, provider) = dead_provider();
    seed_credential(&keyring, Some("rt"), far_future());
    provider.seed_access_token("at".to_owned(), far_future());

    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::Connected { email: None }
    );
    provider.disconnect().expect("disconnect");
    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::NotConnected
    );
    assert!(
        keyring.load().expect("load after disconnect").is_none(),
        "keyring must be empty after disconnect"
    );
}

#[test_case(chrono::Duration::seconds(0) ; "at_expiry")]
#[test_case(chrono::Duration::seconds(WITHIN_MARGIN_OFFSET_SECS) ; "within_margin")]
#[test_case(chrono::Duration::seconds(TOKEN_REFRESH_MARGIN_SECS) ; "at_margin")]
fn access_token_nearly_expired_cache_triggers_refresh(offset: chrono::Duration) {
    let keyring = mock_keyring();
    let (provider, mock_handle) = provider_with_refresh_mock(keyring.clone(), "fresh-at");
    provider.seed_access_token(
        "stale-at".to_owned(),
        crate::test_support::test_now() + offset,
    );
    seed_credential(&keyring, Some("rt"), future_expiry());
    let at = provider
        .access_token(crate::test_support::test_now(), false)
        .expect("access_token (cache expired)");
    assert_eq!(at, "fresh-at");
    mock_handle.join().expect("mock join");
}

#[test]
fn access_token_refresh_preserves_old_refresh_token() {
    let keyring = mock_keyring();
    // Response deliberately omits `refresh_token` — old one must be kept.
    let mock_body = token_body("refreshed-at", None);
    let (token_url, mock_handle) = mock_token_endpoint(&mock_body, MockStatus::Ok);
    let provider = test_provider(keyring.clone(), &token_url);

    seed_credential(
        &keyring,
        Some("keep-me"),
        crate::test_support::test_now() - EXPIRED_BY,
    );

    let new_at = provider
        .access_token(crate::test_support::test_now(), false)
        .expect("access_token refresh");
    assert_eq!(new_at, "refreshed-at");

    let saved = keyring.load().expect("load").expect("Some");
    assert_eq!(saved.refresh_token.as_deref(), Some("keep-me"));

    mock_handle.join().expect("mock join");
}

#[test]
fn access_token_refresh_updates_cache() {
    let keyring = mock_keyring();
    let mock_body = token_body("new-at", Some("rt"));
    let (token_url, mock_handle) = mock_token_endpoint(&mock_body, MockStatus::Ok);
    let provider = test_provider(keyring.clone(), &token_url);

    seed_expired_token(&keyring);

    let at = provider
        .access_token(crate::test_support::test_now(), false)
        .expect("access_token");
    assert_eq!(at, "new-at");

    assert_eq!(
        provider.cached_access_token().as_deref(),
        Some("new-at"),
        "cache must be updated on the provider that performed the refresh"
    );

    mock_handle.join().expect("mock join");
}

#[test_case(TOKEN_REFRESH_MARGIN_SECS + 1 ; "just_above_margin")]
#[test_case(2 * DEFAULT_TOKEN_TTL_SECS ; "far_future")]
fn access_token_fresh_cache_returns_without_http_call(offset_secs: i64) {
    let (_, provider) = dead_provider();
    let expires_at = crate::test_support::test_now() + chrono::Duration::seconds(offset_secs);
    provider.seed_access_token("cached-at".to_owned(), expires_at);
    let at = provider
        .access_token(crate::test_support::test_now(), false)
        .expect("access_token (cache hit)");
    assert_eq!(at, "cached-at");
}

#[test]
fn access_token_force_refresh_bypasses_cache() {
    let keyring = mock_keyring();
    let (provider, mock_handle) = provider_with_refresh_mock(keyring.clone(), "forced-at");

    provider.seed_access_token("stale-at".to_owned(), future_expiry());
    seed_credential(&keyring, Some("rt"), future_expiry());

    let at = provider
        .access_token(crate::test_support::test_now(), true)
        .expect("forced refresh");
    assert_eq!(at, "forced-at");

    mock_handle.join().expect("mock join");
}

#[test]
fn access_token_refresh_missing_refresh_token_returns_err() {
    let (keyring, provider) = dead_provider();

    seed_credential(&keyring, None, crate::test_support::test_now() - EXPIRED_BY);

    assert_calendar_sync_error(&provider, "reconnect");
}

#[test]
fn access_token_no_credential_returns_err() {
    let (_, provider) = dead_provider();
    let err = provider
        .access_token(crate::test_support::test_now(), false)
        .unwrap_err();
    assert!(matches!(err, crate::error::AppError::CalendarSync(_)));
}

#[test_case(false ; "without_credential")]
#[test_case(true ; "with_credential")]
fn is_available(should_have_cred: bool) {
    let (keyring, provider) = dead_provider();
    if should_have_cred {
        seed_credential(&keyring, Some("rt"), future_expiry());
    }
    assert_eq!(
        provider.is_available(),
        should_have_cred,
        "is_available must be {should_have_cred}"
    );
}

#[test]
fn auth_status_keyring_error_returns_not_connected() {
    let keyring = KeyringStore::with_mock_entry(fail_entry(true, false, false));
    let provider = test_provider(keyring, &unreachable_url("token"));
    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::NotConnected
    );
}

#[test]
fn cache_only_is_connected_and_available() {
    let (_, provider) = dead_provider();
    provider.seed_access_token("at".to_owned(), future_expiry());
    assert!(provider.is_available(), "cache-only → still available");
    assert_eq!(
        provider.auth_status(crate::test_support::test_instant_now()),
        AuthStatus::Connected { email: None },
        "in-memory cache → Connected without touching keyring"
    );
}

#[test]
fn access_token_refresh_http_error_returns_err() {
    let keyring = mock_keyring();
    let (token_url, _mock) =
        mock_token_endpoint("{\"error\":\"invalid_grant\"}", MockStatus::BadRequest);
    let provider = test_provider(keyring.clone(), &token_url);
    seed_expired_and_assert_calendar_sync_error(
        &keyring,
        &provider,
        &format!("token refresh failed with HTTP {HTTP_STATUS_BAD_REQUEST}"),
    );
}

#[test]
fn exchange_code_failure_leaves_not_connected() {
    let keyring = mock_keyring();
    let (token_url, mock) =
        mock_token_endpoint("{\"error\":\"invalid_code\"}", MockStatus::BadRequest);
    let provider = test_provider(keyring.clone(), &token_url);

    run_exchange_assert_not_connected(&provider, "exchange failure must leave NotConnected");
    assert!(
        mock.join().expect("mock join").is_some(),
        "exchange must reach the token endpoint"
    );
    assert!(
        keyring.load().expect("load").is_none(),
        "no keyring credential on exchange failure"
    );
}

#[test]
fn exchange_success_but_save_fails_leaves_not_connected() {
    // Exercises the log::warn branch in finish_flow.
    let keyring = KeyringStore::with_mock_entry(fail_entry(false, true, false));

    let mock_body = token_body("at-1", Some("rt-1"));
    let (token_url, mock) = mock_token_endpoint(&mock_body, MockStatus::Ok);
    let provider = test_provider(keyring, &token_url);

    run_exchange_assert_not_connected(
        &provider,
        "exchange succeeded but save failed → must be NotConnected",
    );
    assert!(
        mock.join().expect("mock join").is_some(),
        "exchange must reach the token endpoint before the save fails"
    );
}

#[test]
fn list_calendars_returns_calendar_sync_error() {
    let (_, provider) = dead_provider();
    let err = provider
        .list_calendars(crate::test_support::test_now())
        .unwrap_err();
    assert!(matches!(err, crate::error::AppError::CalendarSync(_)));
}

#[test]
fn list_events_returns_calendar_sync_error() {
    let (_, provider) = dead_provider();
    let window_start = crate::test_support::test_now();
    let window_end = future_expiry();
    let err = provider
        .list_events(window_start, "any", window_start, window_end)
        .unwrap_err();
    assert!(matches!(err, crate::error::AppError::CalendarSync(_)));
}

#[test]
fn compiled_without_env_vars_returns_none() {
    assert!(
        GoogleCredentials::compiled().is_none(),
        "compiled() must return None when env vars are absent at compile time"
    );
}

#[test]
fn access_token_refresh_network_error_returns_err() {
    let (keyring, provider) = dead_provider();
    seed_expired_and_assert_calendar_sync_error(&keyring, &provider, "request failed");
}

#[test]
fn access_token_refresh_json_error_returns_err() {
    let keyring = mock_keyring();
    let (token_url, _mock) = mock_token_endpoint("{\"not_a_token\": true}", MockStatus::Ok);
    let provider = test_provider(keyring.clone(), &token_url);
    seed_expired_and_assert_calendar_sync_error(&keyring, &provider, "parse error");
}

#[test]
fn wait_for_status_change_returns_pending_on_timeout() {
    let keyring = mock_keyring();
    let provider =
        test_provider_with_timeout(keyring, &unreachable_url("token"), IDLE_AUTH_TIMEOUT);
    begin_auth(&provider);
    let status = wait_for_status_change(&provider, Duration::ZERO);
    assert_eq!(status, AuthStatus::Pending);
}

fn creds(id: &str, secret: &str) -> GoogleCredentials {
    GoogleCredentials {
        client_id: id.to_owned(),
        client_secret: secret.to_owned(),
    }
}

#[test]
fn resolve_prefers_keyring_over_compiled() {
    let keyring_creds = creds("keyring-id", "keyring-secret");
    let compiled_creds = creds("compiled-id", "compiled-secret");
    let result = GoogleCredentials::resolve(Some(compiled_creds), || Ok(Some(keyring_creds)))
        .expect("no error");
    let got = result.expect("Some");
    assert_eq!(got.client_id, "keyring-id");
    assert_eq!(got.client_secret, "keyring-secret");
}

#[test]
fn resolve_falls_back_to_compiled_when_keyring_empty() {
    let compiled_creds = creds("compiled-id", "compiled-secret");
    let result = GoogleCredentials::resolve(Some(compiled_creds), || Ok(None)).expect("no error");
    let got = result.expect("Some");
    assert_eq!(got.client_id, "compiled-id");
}

#[test]
fn resolve_returns_none_when_both_absent() {
    let result = GoogleCredentials::resolve(None, || Ok(None)).expect("no error");
    assert!(result.is_none());
}

#[test]
fn resolve_propagates_keyring_error() {
    let err = GoogleCredentials::resolve(None, || {
        Err(AppError::CalendarSync("keyring unavailable".into()))
    });
    assert!(matches!(err, Err(AppError::CalendarSync(_))));
}

#[test]
fn env_or_keyring_propagates_keyring_error() {
    let result = GoogleCredentials::env_or_keyring(|| Err(AppError::CalendarSync("test".into())));
    assert!(matches!(result, Err(AppError::CalendarSync(_))));
}

#[test]
fn client_creds_save_then_load_roundtrip() {
    let entry = make_mock_entry();
    let writer = ClientCredentialStore::with_mock_entry(Arc::clone(&entry));
    let reader = ClientCredentialStore::with_mock_entry(entry);

    writer.save(&test_creds()).expect("save");
    let loaded = reader.load().expect("load").expect("Some");

    assert_eq!(loaded.client_id, test_creds().client_id);
    assert_eq!(loaded.client_secret, test_creds().client_secret);
}

#[test]
fn client_creds_load_missing_returns_none() {
    let store = ClientCredentialStore::with_mock_entry(make_mock_entry());
    assert!(store.load().expect("load").is_none());
}

#[test]
fn client_creds_load_corrupt_returns_err() {
    let entry = make_mock_entry();
    entry
        .set_password("not-valid-json")
        .expect("seed invalid json");
    let store = ClientCredentialStore::with_mock_entry(entry);
    let err = store.load().err().expect("expected Err for corrupt data");
    let msg = err.to_string();
    assert!(
        msg.starts_with("Calendar sync error:"),
        "expected CalendarSync variant, got: {msg}"
    );
    assert!(
        !msg.contains("not-valid-json"),
        "raw blob must not appear in error: {msg}"
    );
    assert!(msg.contains("unreadable"), "error: {msg}");
}

#[test]
fn client_creds_save_keyring_failure_propagates() {
    let store = ClientCredentialStore::with_mock_entry(fail_entry(false, true, false));
    let err = store
        .save(&test_creds())
        .expect_err("expected Err from save");
    assert!(matches!(err, AppError::CalendarSync(_)));
}

#[test]
fn client_creds_load_keyring_failure_propagates() {
    let store = ClientCredentialStore::with_mock_entry(fail_entry(true, false, false));
    let err = store.load().err().expect("expected Err from load");
    let msg = err.to_string();
    assert!(matches!(err, AppError::CalendarSync(_)));
    assert!(
        msg.contains(KEYRING_UNAVAILABLE_MESSAGE),
        "actionable keyring error must name a platform service: {msg}"
    );
}
