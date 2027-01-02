// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Defines the [`BackoffPolicy`] that the Google calls use. The batch retry delay in
//! `batch.rs` has its own ceiling, `MAX_BACKOFF`. Tokens are NEVER logged or included in error
//! messages.

use std::time::Duration;

use chrono::{DateTime, Local, NaiveDate, Utc};
use reqwest::StatusCode;

use super::google::GoogleCalendarSync;
use crate::error::AppError;
use crate::traits::calendar_sync::{
    ExternalCalendar, ExternalEvent, RemoteChunkEvent, UserEventPayload, CHUNK_MARKER_KEY,
};

/// Wraps an error message as `AppError::CalendarSync`, with the prefix
/// `PARSE_ERR_PREFIX`. The message can be a JSON error or a body read error.
fn parse_err(e: impl std::fmt::Display) -> AppError {
    AppError::CalendarSync(format!("{PARSE_ERR_PREFIX}: {e}"))
}

/// Deserializes `json` into `T`. Gives `AppError::CalendarSync` when the shape does not match
/// `T`.
fn parse_json<T: serde::de::DeserializeOwned>(json: serde_json::Value) -> Result<T, AppError> {
    serde_json::from_value(json).map_err(parse_err)
}

/// Builds the `AppError::CalendarSync` for a non-success status, with the status code in the
/// message. `attempts` adds the attempt count of an exhausted retry.
fn http_status_err(status_u16: u16, attempts: Option<u32>) -> AppError {
    let suffix = attempts.map_or_else(String::new, |n| format!(" after {n} attempts"));
    AppError::CalendarSync(format!(
        "Google API request failed with HTTP {status_u16}{suffix}"
    ))
}

/// Retry policy for Google API calls (403 / 429 rate-limit responses).
pub(crate) struct BackoffPolicy {
    /// Initial delay (doubles each retry attempt).
    pub base_delay: Duration,
    /// Count of `StatusCode::FORBIDDEN` and `StatusCode::TOO_MANY_REQUESTS` responses at which the
    /// call gives `Err`. A `StatusCode::UNAUTHORIZED` response is not counted.
    pub max_attempts: u32,
}

const DEFAULT_BACKOFF_BASE_DELAY_MS: u64 = 500;
const DEFAULT_BACKOFF_MAX_ATTEMPTS: u32 = 3;
const CALENDAR_LIST_MAX_RESULTS: &str = "250";
const EVENTS_LIST_MAX_RESULTS: &str = "2500";
/// The format of the `date` field of an all-day event.
const DATE_FORMAT: &str = "%Y-%m-%d";
const CALENDAR_TITLE: &str = "Après Work";
const PARSE_ERR_PREFIX: &str = "Google API response parse error";
/// The `timeZone` sent with timed event bounds.
const TIME_ZONE_UTC: &str = "UTC";

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_millis(DEFAULT_BACKOFF_BASE_DELAY_MS),
            max_attempts: DEFAULT_BACKOFF_MAX_ATTEMPTS,
        }
    }
}

/// One page of a list endpoint.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    // A plain `default` makes the derive require `T: Default`.
    #[serde(default = "Vec::new")]
    items: Vec<T>,
    next_page_token: Option<String>,
}

#[derive(serde::Deserialize)]
struct CalendarListItem {
    id: Option<String>,
    summary: Option<String>,
    primary: Option<bool>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventItem {
    id: Option<String>,
    status: Option<String>,
    summary: Option<String>,
    description: Option<String>,
    start: Option<EventDateTime>,
    end: Option<EventDateTime>,
    transparency: Option<String>,
    #[serde(default)]
    attendees: Vec<Attendee>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventDateTime {
    date_time: Option<String>,
    date: Option<String>,
}

#[derive(serde::Deserialize)]
struct Attendee {
    /// JSON key is `"self"` — a keyword in Rust.
    #[serde(rename = "self", default)]
    self_: bool,
    #[serde(rename = "responseStatus")]
    response_status: Option<String>,
}

#[derive(serde::Deserialize)]
struct CreateCalendarResponse {
    id: String,
}

/// Separate from `EventItem` (used by `list_events`) to include `extended_properties`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppEventItem {
    id: Option<String>,
    etag: Option<String>,
    start: Option<EventDateTime>,
    end: Option<EventDateTime>,
    summary: Option<String>,
    description: Option<String>,
    extended_properties: Option<AppExtendedProperties>,
}

#[derive(serde::Deserialize)]
struct AppExtendedProperties {
    private: Option<std::collections::HashMap<String, String>>,
}

/// Execute an authorized request with 401-refresh-once and 403/429 backoff.
///
/// Returns the raw `Response` for any status that is not retried:
/// - **401**: refreshes token once; second 401 → `Err`.
/// - **403 / 429**: exponential backoff up to `backoff.max_attempts`; exhausted → `Err`.
/// - **All other statuses** (2xx, 404, 5xx …): returned as-is so callers can
///   inspect the status and body as appropriate.
///
/// Blocks the thread with `std::thread::sleep` during backoff. A network error from `send`
/// gives `AppError::CalendarSync`.
///
/// A token error from `provider.access_token` is returned as `Err`, before the first request and
/// during the 401 refresh.
pub(crate) fn execute_authorized_raw(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    build: &dyn Fn(&str) -> reqwest::blocking::RequestBuilder,
) -> Result<reqwest::blocking::Response, AppError> {
    let mut token = provider.access_token(now, false)?;
    let mut refreshed_once = false;
    let mut backoff_attempt: u32 = 0;

    // Terminates: see the status rules in the doc comment above.
    loop {
        let started = provider.clock().instant();
        // The error is dropped: its text holds the request URL.
        let response = build(&token).send().map_err(|_| {
            AppError::CalendarSync("Google API request failed: network error".into())
        })?;

        let status_u16 = response.status().as_u16();
        log::info!(
            "google_http: {} -> {status_u16} in {}ms",
            response.url().path(),
            provider.clock().elapsed_since(started).as_millis()
        );

        if response.status() == StatusCode::UNAUTHORIZED {
            if refreshed_once {
                return Err(AppError::CalendarSync(format!(
                    "reconnect required: Google rejected the credentials (HTTP {})",
                    StatusCode::UNAUTHORIZED.as_u16()
                )));
            }
            log::info!("google_http: 401 — refreshing token");
            token = provider.access_token(now, true)?;
            refreshed_once = true;
            continue;
        }

        if matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
        ) {
            backoff_attempt += 1;
            if backoff_attempt >= backoff.max_attempts {
                return Err(http_status_err(status_u16, Some(backoff.max_attempts)));
            }
            let factor = 1u32
                .checked_shl(backoff_attempt.saturating_sub(1))
                .unwrap_or(u32::MAX);
            let delay = backoff.base_delay.saturating_mul(factor);
            log::info!(
                "google_http: backoff {}ms after HTTP {status_u16}",
                delay.as_millis()
            );
            std::thread::sleep(delay);
            continue;
        }

        return Ok(response);
    }
}

/// Send an authorized request and parse the JSON body of a 2xx reply.
///
/// See [`execute_authorized_raw`] for the retry statuses.
///
/// A non-2xx status gives the HTTP error, except a second 401, which gives the reconnect error.
/// A network or token error from `execute_authorized_raw` gives `AppError::CalendarSync`.
/// A body that cannot be read or is not JSON gives a parse error.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
fn send_authorized(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    build: &dyn Fn(&str) -> reqwest::blocking::RequestBuilder,
) -> Result<serde_json::Value, AppError> {
    let response = execute_authorized_raw(provider, backoff, now, build)?;

    let status = response.status();
    let status_u16 = status.as_u16();

    if !status.is_success() {
        return Err(http_status_err(status_u16, None));
    }

    let text = response
        .text()
        .map_err(|_| parse_err("failed to read body"))?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(parse_err)?;
    Ok(json)
}

/// Collects the items of all pages, following `next_page_token` until it is absent. The first
/// request or parse error is returned as `Err`.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
fn fetch_all_pages<T: serde::de::DeserializeOwned>(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    url: &str,
    base_query: &[(&str, &str)],
) -> Result<Vec<T>, AppError> {
    let mut results: Vec<T> = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let pt = page_token.take();
        let json = send_authorized(provider, backoff, now, &|token| {
            let mut req = provider
                .http()
                .get(url)
                .bearer_auth(token)
                .query(base_query);
            if let Some(ref pt_val) = pt {
                req = req.query(&[("pageToken", pt_val.as_str())]);
            }
            req
        })?;

        let page: Page<T> = parse_json(json)?;
        results.extend(page.items);

        page_token = page.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    Ok(results)
}

/// Lists the calendars. Entries without an `id` are dropped. A missing title is an empty
/// string, and a missing `primary` is `false`.
///
/// The first failed page request or parse error is returned as `Err(AppError::CalendarSync)`.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
pub(crate) fn list_calendars(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
) -> Result<Vec<ExternalCalendar>, AppError> {
    let api_base = api_base_of(provider);
    let cal_list_url = format!("{api_base}/users/me/calendarList");

    let items = fetch_all_pages::<CalendarListItem>(
        provider,
        backoff,
        now,
        &cal_list_url,
        &[("maxResults", CALENDAR_LIST_MAX_RESULTS)],
    )?;

    Ok(items
        .into_iter()
        .filter_map(|item| {
            let id = item.id?;
            Some(ExternalCalendar {
                id,
                title: item.summary.unwrap_or_default(),
                primary: item.primary.unwrap_or(false),
            })
        })
        .collect())
}

/// Fetches the events of `calendar_id` between `start` and `end` from Google.
/// Blocks the thread while it waits to retry a `StatusCode::FORBIDDEN` or
/// `StatusCode::TOO_MANY_REQUESTS` response.
/// Leaves out cancelled events and each event that `map_event` gives `None` for.
/// Propagates the errors of `fetch_events_in_range`.
pub(crate) fn list_events(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<ExternalEvent>, AppError> {
    let items =
        fetch_events_in_range::<EventItem>(provider, backoff, now, calendar_id, start, end, &[])?;

    Ok(items
        .iter()
        .filter_map(|item| map_event(calendar_id, item))
        .collect())
}

/// Derives `busy` and `declined` for each event that is not cancelled and has an id, a start
/// and an end (Decision 5). Gives `None` for the other events and logs a warning for a missing
/// or unparseable start or end.
/// `busy` is false for a transparent event and for a declined event.
/// `declined` is true when the self attendee of the event has `responseStatus` `declined`.
/// A missing summary gives an empty title.
fn map_event(calendar_id: &str, item: &EventItem) -> Option<ExternalEvent> {
    if item.status.as_deref() == Some("cancelled") {
        return None;
    }

    let event_id = item.id.clone()?;
    let title = item.summary.as_deref().unwrap_or("").to_owned();
    let description = item.description.clone();

    let Some(start_dt_field) = item.start.as_ref() else {
        log::warn!("google_http: skipping event {event_id}: missing start");
        return None;
    };
    let Some(end_dt_field) = item.end.as_ref() else {
        log::warn!("google_http: skipping event {event_id}: missing end");
        return None;
    };

    let Some(start) = parse_event_datetime(start_dt_field) else {
        log::warn!("google_http: skipping event {event_id}: unparseable start");
        return None;
    };
    let Some(end) = parse_event_datetime(end_dt_field) else {
        log::warn!("google_http: skipping event {event_id}: unparseable end");
        return None;
    };

    let declined = item
        .attendees
        .iter()
        .any(|a| a.self_ && a.response_status.as_deref() == Some("declined"));

    // Transparent means provider "free".
    let transparent = item.transparency.as_deref() == Some("transparent");
    // The scheduler can place chunks over declined events.
    let busy = !transparent && !declined;

    // `start`/`end` above still carry
    // the full local-day UTC span (parse_event_datetime); this only records the
    // original date-only representation for rendering + all-day write-back.
    let all_day = start_dt_field.date.is_some();

    Some(ExternalEvent {
        calendar_id: calendar_id.to_owned(),
        event_id,
        title,
        description,
        start,
        end,
        busy,
        declined,
        all_day,
    })
}

/// Parses an RFC 3339 timestamp into UTC. Gives `None` when `s` is not RFC 3339.
fn parse_rfc3339_utc(s: &str) -> Option<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// UTC instant of an event start or end. `date_time` wins over `date`. A date-only value is
/// local midnight of that day, and an ambiguous midnight takes the earlier instant. Gives
/// `None` when neither field parses or local midnight does not exist. A `date_time` that does not
/// parse gives `None`, even when `date` parses.
fn parse_event_datetime(dt: &EventDateTime) -> Option<DateTime<Utc>> {
    if let Some(dt_str) = &dt.date_time {
        return parse_rfc3339_utc(dt_str);
    }

    if let Some(date_str) = &dt.date {
        let naive = NaiveDate::parse_from_str(date_str, DATE_FORMAT).ok()?;
        let naive_midnight = naive.and_hms_opt(0, 0, 0)?;
        return naive_midnight
            .and_local_timezone(Local)
            .earliest()
            .map(|local_dt| local_dt.with_timezone(&Utc));
    }

    None
}

/// Creates a calendar with the title `CALENDAR_TITLE` and returns its id.
///
/// A failed request or a response without an id gives `AppError::CalendarSync`.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
pub(crate) fn create_calendar(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
) -> Result<String, AppError> {
    let api_base = api_base_of(provider);
    let url = calendars_url(api_base);
    let body = serde_json::json!({"summary": CALENDAR_TITLE});

    let json = send_authorized(provider, backoff, now, &|token| {
        provider.http().post(&url).bearer_auth(token).json(&body)
    })?;

    let resp: CreateCalendarResponse = parse_json(json)?;
    Ok(resp.id)
}

/// Filters to events that have the private extended property [`CHUNK_MARKER_KEY`].
/// Cancelled events are not returned. A missing summary gives an empty title.
///
/// Skips events without an id, and events whose start or end is absent or unparseable, with a
/// warning.
///
/// A failed page request or parse, or an invalid API base, gives `AppError::CalendarSync`.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
pub(crate) fn list_app_calendar_events(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<RemoteChunkEvent>, AppError> {
    let items = fetch_events_in_range::<AppEventItem>(
        provider,
        backoff,
        now,
        calendar_id,
        start,
        end,
        &[("showDeleted", "false")],
    )?;

    let mut results: Vec<RemoteChunkEvent> = Vec::new();
    for item in items {
        let has_marker = item
            .extended_properties
            .as_ref()
            .and_then(|ep| ep.private.as_ref())
            .and_then(|p| p.get(CHUNK_MARKER_KEY))
            .is_some();
        if !has_marker {
            continue;
        }

        let Some(event_id) = item.id else {
            log::warn!("google_http: app event has no id, skipping");
            continue;
        };

        let Some(start_time) = parse_app_event_time(item.start.as_ref(), &event_id, "start") else {
            continue;
        };

        let Some(end_time) = parse_app_event_time(item.end.as_ref(), &event_id, "end") else {
            continue;
        };

        results.push(RemoteChunkEvent {
            event_id,
            etag: item.etag,
            start: start_time,
            end: end_time,
            title: item.summary.unwrap_or_default(),
            description: item.description,
        });
    }

    Ok(results)
}

/// App-owned events are always timed (never all-day), so only `dateTime` is consulted.
///
/// Gives `None` when `dateTime` is missing or unparseable, and logs a warning.
fn parse_app_event_time(
    field: Option<&EventDateTime>,
    event_id: &str,
    which: &str,
) -> Option<DateTime<Utc>> {
    let parsed = field
        .and_then(|t| t.date_time.as_deref())
        .and_then(parse_rfc3339_utc);
    if parsed.is_none() {
        log::warn!("google_http: app event {event_id}: unparseable {which}, skipping");
    }
    parsed
}

/// 204 No Content (deleted) and 404 Not Found (already gone) are both treated
/// as success — this makes the operation idempotent.
///
/// Uses `execute_authorized_raw` directly (instead of `send_authorized`) because
/// a successful DELETE returns 204 with no body, which `send_authorized`'s JSON
/// parse would reject.
///
/// Other non-success statuses give an HTTP error, except a second 401, which gives the reconnect
/// error. An invalid API base and a network or token error give `AppError::CalendarSync`.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
pub(crate) fn delete_event(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    event_id: &str,
) -> Result<(), AppError> {
    let url_str = events_url(provider, calendar_id, Some(event_id))?;

    let response = execute_authorized_raw(provider, backoff, now, &|token| {
        provider.http().delete(url_str.as_str()).bearer_auth(token)
    })?;

    let status_u16 = response.status().as_u16();

    if response.status() == StatusCode::NOT_FOUND {
        return Ok(());
    }

    if !response.status().is_success() {
        return Err(http_status_err(status_u16, None));
    }

    Ok(())
}

/// Both write endpoints return the full event resource.
///
/// Gives `AppError::CalendarSync` when `map_event` gives `None`. A body that does not match the
/// event shape gives `AppError::CalendarSync`.
fn map_write_response(
    calendar_id: &str,
    json: serde_json::Value,
) -> Result<ExternalEvent, AppError> {
    let item: EventItem = parse_json(json)?;
    map_event(calendar_id, &item).ok_or_else(|| {
        AppError::CalendarSync("Google API response missing required event fields".into())
    })
}

/// Formats the instant as a `DATE_FORMAT` date in the machine's local zone.
fn local_date_string(instant: DateTime<Utc>) -> String {
    instant
        .with_timezone(&Local)
        .format(DATE_FORMAT)
        .to_string()
}

/// Builds the `start` or `end` value of an event body.
///
/// An all-day value is a `date` in the machine's local zone, so the date round-trips what the
/// all-day pull produced (`parse_event_datetime`). Google reads the `end` date as exclusive.
///
/// A timed value is a `dateTime` in RFC 3339 with `timeZone` set to `TIME_ZONE_UTC`.
fn event_time_value(instant: DateTime<Utc>, all_day: bool) -> serde_json::Value {
    if all_day {
        serde_json::json!({ "date": local_date_string(instant) })
    } else {
        serde_json::json!({ "dateTime": instant.to_rfc3339(), "timeZone": TIME_ZONE_UTC })
    }
}

/// Builds the JSON body that creates or updates a user event.
/// No chunk marker is written: the event belongs to the user.
///
/// `payload.all_day` selects the form of `start` and `end`: see `event_time_value`.
fn user_event_body(payload: &UserEventPayload) -> serde_json::Value {
    serde_json::json!({
        "summary": payload.title,
        "description": payload.description,
        "start": event_time_value(payload.start, payload.all_day),
        "end": event_time_value(payload.end, payload.all_day),
    })
}

/// Updates the event with `PATCH` when `event_id` is `Some`, otherwise creates one with
/// `POST`.
///
/// Gives `AppError::CalendarSync` when the URL cannot be built, when the request fails, or when
/// the response does not map to an event.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
fn send_user_event_request(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    event_id: Option<&str>,
    payload: &UserEventPayload,
) -> Result<ExternalEvent, AppError> {
    let url_str = events_url(provider, calendar_id, event_id)?;
    let body = user_event_body(payload);
    let json = send_authorized(provider, backoff, now, &|token| {
        let req = if event_id.is_some() {
            provider.http().patch(url_str.as_str())
        } else {
            provider.http().post(url_str.as_str())
        };
        req.bearer_auth(token).json(&body)
    })?;
    map_write_response(calendar_id, json)
}

/// Sets no `reminders` override, so the calendar's default reminders apply.
pub(crate) fn create_user_event(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    payload: &UserEventPayload,
) -> Result<ExternalEvent, AppError> {
    send_user_event_request(provider, backoff, now, calendar_id, None, payload)
}

/// A `null` description clears the field (merge-patch
/// semantics), matching a user who empties the description in the editor.
pub(crate) fn update_user_event(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    event_id: &str,
    payload: &UserEventPayload,
) -> Result<ExternalEvent, AppError> {
    send_user_event_request(provider, backoff, now, calendar_id, Some(event_id), payload)
}

fn api_base_of(provider: &GoogleCalendarSync) -> &str {
    provider.endpoints().api_base_url.trim_end_matches('/')
}

/// `api_base` must not end with a slash; `api_base_of` trims it.
fn calendars_url(api_base: &str) -> String {
    format!("{api_base}/calendars")
}

/// Builds the URL of the events of `calendar_id`, or of the event `event_id` when it is `Some`.
/// `None` gives the collection URL.
/// Each id is one path segment, percent-encoded by [`url::Url::path_segments_mut`]: for example,
/// `#` becomes `%23` and `@` stays as it is.
///
/// Gives `AppError::CalendarSync` when `api_base` is not a URL or cannot be a base.
fn build_events_url(
    api_base: &str,
    calendar_id: &str,
    event_id: Option<&str>,
) -> Result<url::Url, AppError> {
    let mut url = url::Url::parse(&calendars_url(api_base))
        .map_err(|e| AppError::CalendarSync(format!("internal: invalid API base URL: {e}")))?;
    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            AppError::CalendarSync("internal: API base URL is cannot-be-base".into())
        })?;
        segments.push(calendar_id).push("events");
        if let Some(id) = event_id {
            segments.push(id);
        }
    }
    Ok(url)
}

fn events_url(
    provider: &GoogleCalendarSync,
    calendar_id: &str,
    event_id: Option<&str>,
) -> Result<String, AppError> {
    Ok(build_events_url(api_base_of(provider), calendar_id, event_id)?.to_string())
}

/// Fetches the events of `calendar_id` between `start` and `end`.
/// Gives the items of all pages, each parsed as `T`.
/// `singleEvents=true` makes recurring events arrive pre-expanded.
///
/// `start` and `end` are sent as UTC RFC 3339 with whole seconds, and `extra_query` is appended
/// to the query.
///
/// Gives `AppError::CalendarSync` for an invalid API base and for the first failed page request or
/// parse.
///
/// Blocks the thread with `std::thread::sleep` while `execute_authorized_raw` retries a response.
fn fetch_events_in_range<T: serde::de::DeserializeOwned>(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    extra_query: &[(&str, &str)],
) -> Result<Vec<T>, AppError> {
    let url = events_url(provider, calendar_id, None)?;
    let time_min = start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let time_max = end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut query = vec![
        ("singleEvents", "true"),
        ("timeMin", time_min.as_str()),
        ("timeMax", time_max.as_str()),
        ("maxResults", EVENTS_LIST_MAX_RESULTS),
    ];
    query.extend_from_slice(extra_query);
    fetch_all_pages::<T>(provider, backoff, now, &url, &query)
}

mod batch;
pub(crate) use batch::{batch_sync_ops, BATCH_MAX_OPS};
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;
