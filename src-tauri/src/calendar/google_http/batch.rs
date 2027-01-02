// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Google Calendar batch push path (`multipart/mixed`).
//!
//! Encodes chunk create/update/delete ops into one batch request, decodes the
//! multipart reply, and retries the inner ops that return a retryable status
//! (rate limit or 5xx) with truncated exponential backoff. Tokens are NEVER
//! logged or included in error messages.

use std::borrow::Cow;
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;

use super::{
    api_base_of, build_events_url, execute_authorized_raw, BackoffPolicy, GoogleCalendarSync,
    TIME_ZONE_UTC,
};
use crate::error::AppError;
use crate::traits::calendar_sync::{ChunkEventPayload, SyncOp, SyncOpResult, CHUNK_MARKER_KEY};

/// Each inner call counts against the per-user quota, so this cap sets only the
/// round-trip count, not throttling.
pub(crate) const BATCH_MAX_OPS: usize = 250;

pub(super) const BATCH_PATH: &str = "/batch/calendar/v3";
pub(super) const HTTP_VERSION_LINE: &str = "HTTP/1.1";

/// Ceiling for any single retry backoff sleep (Google's suggested maximum for
/// truncated exponential backoff).
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(64);

const HTTP_SUCCESS_MIN: u16 = StatusCode::OK.as_u16();
const HTTP_SUCCESS_END_EXCLUSIVE: u16 = StatusCode::MULTIPLE_CHOICES.as_u16();
const HTTP_FORBIDDEN: u16 = StatusCode::FORBIDDEN.as_u16();
const HTTP_NOT_FOUND: u16 = StatusCode::NOT_FOUND.as_u16();
const HTTP_TOO_MANY_REQUESTS: u16 = StatusCode::TOO_MANY_REQUESTS.as_u16();
const HTTP_INTERNAL_SERVER_ERROR: u16 = StatusCode::INTERNAL_SERVER_ERROR.as_u16();
const HTTP_BAD_GATEWAY: u16 = StatusCode::BAD_GATEWAY.as_u16();
const HTTP_SERVICE_UNAVAILABLE: u16 = StatusCode::SERVICE_UNAVAILABLE.as_u16();
const HTTP_GATEWAY_TIMEOUT: u16 = StatusCode::GATEWAY_TIMEOUT.as_u16();
const MAX_BACKOFF_SHIFT: u32 = u32::BITS - 1;
const BOUNDARY_PARAM: &str = "boundary=";

/// What a failed batch HTTP status refers to.
#[derive(Clone, Copy)]
enum BatchScope {
    Request,
    Operation,
}

impl BatchScope {
    /// Word that names the scope in a batch error message.
    fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Operation => "operation",
        }
    }
}

/// One decoded inner response from a `multipart/mixed` batch reply.
#[derive(Debug)]
struct BatchInnerResponse {
    status: u16,
    retry_after: Option<Duration>,
    body: String,
}

/// Per-op outcome after classifying its inner response.
#[derive(Debug)]
enum Slot {
    Done(SyncOpResult),
    Retry,
}

fn is_success_status(status: u16) -> bool {
    (HTTP_SUCCESS_MIN..HTTP_SUCCESS_END_EXCLUSIVE).contains(&status)
}

/// Deriving the batch URL from `api_base`, rather than storing a second endpoint, keeps one
/// injected base and rules out host drift.
///
/// Gives `AppError::CalendarSync` when `api_base` or the joined `BATCH_PATH` is not a valid
/// URL.
fn batch_url(api_base: &str) -> Result<String, AppError> {
    let base = url::Url::parse(api_base)
        .map_err(|e| AppError::CalendarSync(format!("internal: invalid API base URL: {e}")))?;
    let batch = base
        .join(BATCH_PATH)
        .map_err(|e| AppError::CalendarSync(format!("internal: invalid batch URL: {e}")))?;
    Ok(batch.to_string())
}

fn resource_path(
    api_base: &str,
    calendar_id: &str,
    event_id: Option<&str>,
) -> Result<String, AppError> {
    Ok(build_events_url(api_base, calendar_id, event_id)?
        .path()
        .to_owned())
}

fn chunk_event_fields(payload: &ChunkEventPayload) -> serde_json::Value {
    serde_json::json!({
        "summary": payload.title,
        "description": payload.description,
        "start": {"dateTime": payload.start.to_rfc3339(), "timeZone": TIME_ZONE_UTC},
        "end":   {"dateTime": payload.end.to_rfc3339(),   "timeZone": TIME_ZONE_UTC},
    })
}

/// The marker lets the pull path recognise app-owned events.
fn chunk_create_body(payload: &ChunkEventPayload) -> serde_json::Value {
    let mut body = chunk_event_fields(payload);
    body["reminders"] = serde_json::json!({"useDefault": false, "overrides": []});
    body["extendedProperties"] =
        serde_json::json!({"private": {CHUNK_MARKER_KEY: payload.chunk_id}});
    body
}

/// The line that opens a multipart part. The closing delimiter appends `--`.
fn multipart_delimiter(boundary: &str) -> String {
    format!("--{boundary}")
}

/// Builds the multipart/mixed body for `ops` and returns `(boundary, body)`. Gives
/// `AppError::CalendarSync` when a JSON body cannot be serialized or a resource path is
/// invalid.
/// `index` is the op's ORIGINAL position. Responses are correlated back by order (Google
/// preserves it within a batch), so the id is for spec-compliance and debugging, not parsing.
fn encode_batch(
    api_base: &str,
    calendar_id: &str,
    ops: &[(usize, &SyncOp)],
) -> Result<(String, String), AppError> {
    let boundary = format!("batch_{}", uuid::Uuid::new_v4());
    let events_path = resource_path(api_base, calendar_id, None)?;
    let mut body = String::new();
    let delimiter = multipart_delimiter(&boundary);
    for &(index, op) in ops {
        body.push_str(&delimiter);
        body.push_str("\r\nContent-Type: application/http\r\nContent-ID: <item-");
        body.push_str(&index.to_string());
        body.push_str(">\r\n\r\n");

        let (method, path, json_body) = match op {
            SyncOp::Create(payload) => (
                "POST",
                Cow::Borrowed(events_path.as_str()),
                Some(chunk_create_body(payload)),
            ),
            // The PATCH merge keeps the chunk marker and the reminders set on create.
            SyncOp::Update { event_id, payload } => (
                "PATCH",
                Cow::Owned(resource_path(api_base, calendar_id, Some(event_id))?),
                Some(chunk_event_fields(payload)),
            ),
            SyncOp::Delete { event_id } => (
                "DELETE",
                Cow::Owned(resource_path(api_base, calendar_id, Some(event_id))?),
                None,
            ),
        };

        body.push_str(method);
        body.push(' ');
        body.push_str(&path);
        body.push(' ');
        body.push_str(HTTP_VERSION_LINE);
        body.push_str("\r\n");
        if let Some(json_body) = json_body {
            let serialized = serde_json::to_string(&json_body).map_err(|e| {
                AppError::CalendarSync(format!("internal: batch body serialize error: {e}"))
            })?;
            body.push_str("Content-Type: application/json\r\n\r\n");
            body.push_str(&serialized);
            body.push_str("\r\n");
        } else {
            body.push_str("\r\n");
        }
    }
    body.push_str(&delimiter);
    body.push_str("--\r\n");
    Ok((boundary, body))
}

/// Returns the boundary parameter of a Content-Type header, unquoted and without the parameters
/// after `;`. Gives `None` when the boundary is absent or empty.
fn boundary_from_content_type(content_type: &str) -> Option<String> {
    let idx = content_type.to_ascii_lowercase().find(BOUNDARY_PARAM)?;
    let start = idx.saturating_add(BOUNDARY_PARAM.len());
    let raw = content_type
        .get(start..)?
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"');
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_owned())
    }
}

/// Google Calendar, when it sends `Retry-After` at all, uses delta-seconds; any value that is not
/// a non-negative whole number of seconds, such as an HTTP-date, is treated as absent (backoff
/// falls back to the computed delay).
fn parse_retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Splits a multipart/mixed reply into one `BatchInnerResponse` per part, in order. Stops at
/// the closing delimiter and skips empty parts. Gives `AppError::CalendarSync` when the
/// boundary is missing or a part is malformed.
fn parse_batch_response(
    content_type: &str,
    body: &str,
) -> Result<Vec<BatchInnerResponse>, AppError> {
    let boundary = boundary_from_content_type(content_type).ok_or_else(|| {
        AppError::CalendarSync("Google batch response missing multipart boundary".into())
    })?;
    let delimiter = multipart_delimiter(&boundary);

    let mut parts = Vec::new();
    for segment in body.split(delimiter.as_str()).skip(1) {
        let trimmed = segment.trim_start_matches(['\r', '\n']);
        if trimmed.starts_with("--") {
            break;
        }
        if trimmed.trim().is_empty() {
            continue;
        }
        parts.push(parse_batch_part(trimmed)?);
    }
    Ok(parts)
}

/// Parses one part into its inner status, Retry-After hint, and trimmed body. Gives
/// `AppError::CalendarSync` when the part has no blank line after its headers or no status
/// code. A part with no blank line after the inner headers has an empty body.
fn parse_batch_part(segment: &str) -> Result<BatchInnerResponse, AppError> {
    let inner = segment
        .split_once("\r\n\r\n")
        .map(|(_, rest)| rest)
        .ok_or_else(|| AppError::CalendarSync("Google batch response part is malformed".into()))?;

    let (head, inner_body) = inner.split_once("\r\n\r\n").unwrap_or((inner, ""));

    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|status_line| status_line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            AppError::CalendarSync("Google batch response has no inner status".into())
        })?;

    let retry_after = lines
        .find(|line| line.to_ascii_lowercase().starts_with("retry-after:"))
        .and_then(|line| line.split_once(':'))
        .and_then(|(_, value)| parse_retry_after(value));

    Ok(BatchInnerResponse {
        status,
        retry_after,
        body: inner_body.trim().to_owned(),
    })
}

/// Returns true when an inner batch status is worth retrying: rate limit, gateway, and server
/// errors. `HTTP_FORBIDDEN` is retryable only when the body names a usage or rate limit.
fn inner_is_retryable(status: u16, body: &str) -> bool {
    match status {
        HTTP_TOO_MANY_REQUESTS
        | HTTP_INTERNAL_SERVER_ERROR
        | HTTP_BAD_GATEWAY
        | HTTP_SERVICE_UNAVAILABLE
        | HTTP_GATEWAY_TIMEOUT => true,
        HTTP_FORBIDDEN => {
            body.contains("usageLimits")
                || body.contains("rateLimitExceeded")
                || body.contains("userRateLimitExceeded")
        }
        _ => false,
    }
}

#[derive(serde::Deserialize)]
struct EventWriteResponse {
    id: String,
    etag: Option<String>,
}

/// Gives `AppError::CalendarSync` when the body does not match `EventWriteResponse`.
fn parse_event_write(body: &str) -> Result<EventWriteResponse, AppError> {
    serde_json::from_str(body)
        .map_err(|e| AppError::CalendarSync(format!("{}: {e}", super::PARSE_ERR_PREFIX)))
}

/// Builds the error for a failed batch request or operation with the HTTP status.
fn http_failure(scope: BatchScope, status: u16) -> AppError {
    AppError::CalendarSync(format!(
        "Google batch {} failed with HTTP {status}",
        scope.as_str()
    ))
}

/// Classifies a non-success inner response. Gives `Slot::Retry` when `inner_is_retryable` is
/// true. Otherwise gives `AppError::CalendarSync` for the operation.
fn non_success_slot(status: u16, body: &str) -> Result<Slot, AppError> {
    if inner_is_retryable(status, body) {
        Ok(Slot::Retry)
    } else {
        Err(http_failure(BatchScope::Operation, status))
    }
}

/// Turns one inner response into the `Slot` for its op. A `Delete` op with status 404 or a
/// success status gives `Slot::Done(SyncOpResult::Deleted)` without reading the body. Gives
/// `Slot::Retry` for a retryable status, `AppError::CalendarSync` for another non-success
/// status, and `AppError::CalendarSync` when a `Create` or `Update` op gets a successful body
/// that is not an event.
fn classify_part(op: &SyncOp, part: &BatchInnerResponse) -> Result<Slot, AppError> {
    let status = part.status;
    // An already-deleted event is an idempotent success.
    let already_deleted = matches!(op, SyncOp::Delete { .. }) && status == HTTP_NOT_FOUND;
    if !already_deleted && !is_success_status(status) {
        return non_success_slot(status, &part.body);
    }
    let result = match op {
        SyncOp::Delete { .. } => SyncOpResult::Deleted,
        SyncOp::Create(payload) => {
            let EventWriteResponse { id, etag } = parse_event_write(&part.body)?;
            SyncOpResult::Created {
                chunk_id: payload.chunk_id.clone(),
                event_id: id,
                etag,
            }
        }
        SyncOp::Update { event_id, payload } => {
            let EventWriteResponse { etag, .. } = parse_event_write(&part.body)?;
            SyncOpResult::Updated {
                chunk_id: payload.chunk_id.clone(),
                event_id: event_id.clone(),
                etag,
            }
        }
    };
    Ok(Slot::Done(result))
}

/// A new seed for each retry desyncs concurrent retriers.
///
/// Returns an offset below `base`, or zero when `base` is zero.
fn jitter(base: Duration, seed: u128) -> Duration {
    let Some(offset) = seed.checked_rem(base.as_nanos()) else {
        return Duration::ZERO;
    };
    Duration::from_nanos(u64::try_from(offset).unwrap_or(u64::MAX))
}

/// Returns the larger of two server Retry-After hints, or the one that is present. Gives `None`
/// when both are absent.
fn max_hint(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// Delay before retry `attempt`, where the first retry is attempt 1. A server hint wins, capped
/// at `MAX_BACKOFF`. Otherwise the delay is `base_delay` doubled for each attempt after the
/// first, plus `jitter`, capped at `MAX_BACKOFF`.
fn retry_delay(
    backoff: &BackoffPolicy,
    attempt: u32,
    server_hint: Option<Duration>,
    seed: u128,
) -> Duration {
    if let Some(hint) = server_hint {
        return hint.min(MAX_BACKOFF);
    }
    let shift = attempt.saturating_sub(1).min(MAX_BACKOFF_SHIFT);
    #[allow(clippy::arithmetic_side_effects)] // the cap above keeps 1u32 << shift in range
    let factor = 1u32 << shift;
    backoff
        .base_delay
        .saturating_mul(factor)
        .saturating_add(jitter(backoff.base_delay, seed))
        .min(MAX_BACKOFF)
}

// TODO(too-many-lines): split; task 019f9907-ed75-7552-8051-5fe4ffd2e01b
/// Sends one batch and retries its ops that have a retryable status with backoff until each op
/// has a result.
/// Returns one `(index, SyncOpResult)` pair for each op in `chunk`. Pairs can be out of input
/// order, because retried ops finish later.
/// Gives `AppError::CalendarSync` on a non-success HTTP status, on a part count mismatch, when
/// `backoff.max_attempts` is reached, or when `api_base` is not a valid URL. It also gives
/// `AppError::CalendarSync` when the reply cannot be read or parsed, when an op gets a
/// non-retryable status, and when a `Create` or `Update` op gets a successful body that is not
/// an event.
/// It also passes on the errors of `execute_authorized_raw` (token access, a network error on
/// send, the reconnect-required error after a second HTTP 401, and a `StatusCode::FORBIDDEN` or
/// `StatusCode::TOO_MANY_REQUESTS` response that repeats until `backoff.max_attempts` is
/// reached) and of `encode_batch`.
/// Sends HTTP requests and sleeps the thread between retries.
#[allow(clippy::too_many_lines)]
fn execute_one_batch(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    calendar_id: &str,
    api_base: &str,
    chunk: &[(usize, &SyncOp)],
) -> Result<Vec<(usize, SyncOpResult)>, AppError> {
    let batch_endpoint = batch_url(api_base)?;
    let mut pending: Vec<(usize, &SyncOp)> = chunk.to_vec();
    let mut done: Vec<(usize, SyncOpResult)> = Vec::with_capacity(chunk.len());
    let mut attempt: u32 = 0;

    loop {
        let (boundary, req_body) = encode_batch(api_base, calendar_id, &pending)?;
        let content_type = format!("multipart/mixed; {BOUNDARY_PARAM}{boundary}");
        let req_body = Bytes::from(req_body);

        let response = execute_authorized_raw(provider, backoff, now, &|token| {
            provider
                .http()
                .post(&batch_endpoint)
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, content_type.as_str())
                .body(req_body.clone())
        })?;

        let status_u16 = response.status().as_u16();
        if !is_success_status(status_u16) {
            return Err(http_failure(BatchScope::Request, status_u16));
        }
        let resp_content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let text = response.text().map_err(|_| {
            AppError::CalendarSync("Google batch response parse error: failed to read body".into())
        })?;

        let parts = parse_batch_response(&resp_content_type, &text)?;
        if parts.len() != pending.len() {
            return Err(AppError::CalendarSync(format!(
                "Google batch response part count mismatch: expected {}, got {}",
                pending.len(),
                parts.len()
            )));
        }

        let mut next_pending: Vec<(usize, &SyncOp)> = Vec::new();
        let mut hint: Option<Duration> = None;
        for (&(index, op), part) in pending.iter().zip(parts.iter()) {
            match classify_part(op, part)? {
                Slot::Done(result) => done.push((index, result)),
                Slot::Retry => {
                    next_pending.push((index, op));
                    hint = max_hint(hint, part.retry_after);
                }
            }
        }

        if next_pending.is_empty() {
            return Ok(done);
        }

        attempt = attempt.saturating_add(1);
        if attempt >= backoff.max_attempts {
            return Err(AppError::CalendarSync(format!(
                "Google batch throttled: {} operation(s) still rate-limited after {} attempts",
                next_pending.len(),
                backoff.max_attempts
            )));
        }
        let seed = uuid::Uuid::new_v4().as_u128();
        let delay = retry_delay(backoff, attempt, hint, seed);
        log::info!(
            "google_http: batch retry — {} op(s) rate-limited, sleeping {}ms",
            next_pending.len(),
            delay.as_millis()
        );
        std::thread::sleep(delay);
        pending = next_pending;
    }
}

/// Chunks `ops` at `batch_max` and returns exactly one [`SyncOpResult`] per op,
/// in input order. Any permanent failure or exhausted retry returns `Err` for
/// the whole call. Gives `AppError::CalendarSync` when an op has no result after all chunks run.
/// Ops in earlier chunks can already be applied; Phase B reconciles them on the next cycle.
/// A `batch_max` of zero is treated as one. Empty `ops` gives `Ok` with an empty list and sends
/// no request. Each chunk is sent as one HTTP batch request, and each retry sends the
/// ops with a retryable status again as a new batch request after the thread sleeps.
pub(crate) fn batch_sync_ops(
    provider: &GoogleCalendarSync,
    backoff: &BackoffPolicy,
    now: DateTime<Utc>,
    batch_max: usize,
    calendar_id: &str,
    ops: &[SyncOp],
) -> Result<Vec<SyncOpResult>, AppError> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    // `slice::chunks` panics on 0; the cap is `BATCH_MAX_OPS`, but stay defensive.
    let batch_max = batch_max.max(1);
    let api_base = api_base_of(provider);

    let mut results: Vec<Option<SyncOpResult>> = Vec::new();
    results.resize_with(ops.len(), || None);

    for (chunk_index, chunk) in ops.chunks(batch_max).enumerate() {
        let base_offset = chunk_index.saturating_mul(batch_max);
        let indexed: Vec<(usize, &SyncOp)> = chunk
            .iter()
            .enumerate()
            .map(|(i, op)| (base_offset.saturating_add(i), op))
            .collect();
        for (index, result) in
            execute_one_batch(provider, backoff, now, calendar_id, api_base, &indexed)?
        {
            if let Some(slot) = results.get_mut(index) {
                *slot = Some(result);
            }
        }
    }

    results
        .into_iter()
        .map(|slot| slot.ok_or_else(|| AppError::CalendarSync("internal: batch result gap".into())))
        .collect()
}

#[cfg(test)]
mod batch_tests;
