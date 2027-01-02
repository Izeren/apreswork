// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Thin Tauri command wrappers for calendar auth, calendar picker persistence and listing,
//! manual event pull, manual full sync, sync-status readout and clearing, and user-owned
//! event create/update/delete (G11).

// Tauri command signatures require by-value `State` and `Vec<String>` params;
// the `#[tauri::command]` macro handles extraction from IPC.
#![allow(clippy::needless_pass_by_value)]

use std::time::Instant;

use chrono::Utc;

use crate::domain::models::ExternalEventRecord;
use crate::error::AppError;
use crate::services::sync::{SyncStatus, KEY_LAST_SYNC_ERROR, NO_SYNC_ERROR};
use crate::services::trigger::RescheduleTrigger;
use crate::state::{ActiveState, SyncWriteHandles};
use crate::traits::calendar_sync::{AuthStatus, CalendarSync, ExternalCalendar, UserEventPayload};
use crate::traits::clock::{ClockProvider, SystemClock};
use crate::traits::scheduling::{ScheduleResult, Scheduler};
use crate::traits::storage::Store;

type ServiceRefs<'a> = (
    &'a dyn Store,
    &'a dyn CalendarSync,
    &'a dyn Scheduler,
    &'a RescheduleTrigger,
);

fn service_refs(handles: &SyncWriteHandles) -> ServiceRefs<'_> {
    let (store, sync, scheduler, trigger) = handles;
    (
        store.as_ref(),
        sync.as_ref(),
        scheduler.as_ref(),
        trigger.as_ref(),
    )
}

/// Runs `f` on Tauri's blocking pool and returns its result. `what` names the task in the error
/// message. Returns `AppError::Internal` if the spawned task panics or is cancelled.
///
/// Use this for any provider call that makes blocking HTTP requests — those must not run on a
/// tokio worker thread (constructing or dropping a `reqwest::blocking::Client` there panics
/// with "Cannot drop a runtime…").
async fn run_blocking<T>(
    what: &str,
    f: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError>
where
    T: Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| AppError::Internal(format!("{what} task failed: {e}")))?
}

/// Start the `OAuth2` loopback flow.
///
/// Returns the consent URL; the UI opens it in the system browser and polls
/// `google_auth_status`. The code→token exchange completes on a background
/// worker when the redirect arrives on the one-shot `127.0.0.1` listener.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::CalendarSync`] if no provider is configured or the
/// flow cannot be started.
#[tauri::command]
pub fn begin_google_auth(active: tauri::State<'_, ActiveState>) -> Result<String, AppError> {
    let state = active.get()?;
    state.calendar_sync.begin_auth(Utc::now(), Instant::now())
}

/// Return the current authentication state without hitting the network.
///
/// The UI polls this while the browser flow is in flight to detect when the
/// exchange completes (`Connected`) or fails (`NotConnected`).
///
/// # Errors
///
/// Returns [`AppError::Validation`] when no profile is active.
#[tauri::command]
pub fn google_auth_status(active: tauri::State<'_, ActiveState>) -> Result<AuthStatus, AppError> {
    let state = active.get()?;
    Ok(state.calendar_sync.auth_status(Instant::now()))
}

/// Local-wipe disconnect.
///
/// Deletes the local token file and clears `google_auth`, `chunk_sync_state`,
/// and `external_events` in a single DB transaction. Remote data is never
/// touched. No reschedule is triggered — removing external events only relaxes
/// constraints, so freed slots are picked up at the next scheduled reschedule.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::CalendarSync`] if the provider-side disconnect fails
/// (the DB rows are then left intact so the user can retry).
/// Returns [`AppError::Database`] if the DB wipe fails.
#[tauri::command]
pub fn google_disconnect(active: tauri::State<'_, ActiveState>) -> Result<(), AppError> {
    let state = active.get()?;
    crate::services::sync::disconnect_provider(state.store.as_ref(), state.calendar_sync.as_ref())
}

/// Return the persisted calendar picker selection.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active or the stored value is malformed.
/// Returns [`AppError::Database`] on storage failure.
#[tauri::command]
pub fn get_pull_calendars(active: tauri::State<'_, ActiveState>) -> Result<Vec<String>, AppError> {
    let state = active.get()?;
    crate::services::sync::get_pull_calendars(state.store.as_ref())
}

/// Persist the calendar picker selection.
///
/// No reschedule is triggered — the mirror is unchanged until the next pull.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active or any calendar id is blank.
/// Returns [`AppError::Database`] on storage failure.
#[tauri::command]
pub fn set_pull_calendars(
    active: tauri::State<'_, ActiveState>,
    calendar_ids: Vec<String>,
) -> Result<(), AppError> {
    let state = active.get()?;
    crate::services::sync::set_pull_calendars(state.store.as_ref(), &calendar_ids)
}

/// List calendars visible to the connected account.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::CalendarSync`] on provider or network error.
/// Returns [`AppError::Internal`] if the blocking task panics or is cancelled.
#[tauri::command]
pub async fn google_list_calendars(
    active: tauri::State<'_, ActiveState>,
) -> Result<Vec<ExternalCalendar>, AppError> {
    let state = active.get()?;
    let sync = state.calendar_sync.clone();
    let now = chrono::Utc::now();
    run_blocking("calendar list", move || sync.list_calendars(now)).await
}

fn run_sync_service<T>(
    handles: &SyncWriteHandles,
    now: chrono::DateTime<Utc>,
    op: impl FnOnce(
        &dyn Store,
        &dyn CalendarSync,
        &dyn Scheduler,
        &RescheduleTrigger,
        chrono::DateTime<Utc>,
        &dyn ClockProvider,
    ) -> Result<T, AppError>,
) -> Result<T, AppError> {
    let (store, sync, scheduler, trigger) = service_refs(handles);
    op(store, sync, scheduler, trigger, now, &SystemClock)
}

/// Refresh the external-event mirror then run a full reschedule.
///
/// Delegates to [`crate::services::sync::pull_and_reschedule`]: pull is outside
/// the mutation guard (network; must not hold a mutex across I/O), and the guard
/// is held only around the reschedule itself.
///
/// # Errors
///
/// Returns [`AppError::CalendarSync`] if the pull or `list_events` call fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on scheduling
/// failure.
pub fn run_pull_and_reschedule(
    handles: SyncWriteHandles,
    now: chrono::DateTime<Utc>,
) -> Result<ScheduleResult, AppError> {
    run_sync_service(&handles, now, crate::services::sync::pull_and_reschedule)
}

/// Runs `f` with the active profile's sync write handles and the current time, on the blocking
/// pool. Reads the clock once, before the blocking task starts.
///
/// Mirrors `run_sync_handles_op` in the REST layer — kept separate because
/// Tauri's `spawn_blocking` is distinct from Axum's; see the "Provider / async
/// lore" note in `src-tauri/CLAUDE.md`.
///
/// Returns [`AppError::Validation`] if no profile is active and [`AppError::Internal`] if the
/// blocking task panics or is cancelled. Propagates any error from `f`.
async fn run_sync_tauri_op<T>(
    active: &tauri::State<'_, ActiveState>,
    task_name: &'static str,
    f: impl FnOnce(SyncWriteHandles, chrono::DateTime<Utc>) -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError>
where
    T: Send + 'static,
{
    let handles = active.sync_write_handles()?;
    let now = Utc::now();
    run_blocking(task_name, move || f(handles, now)).await
}

/// See [`run_pull_and_reschedule`] for the pull/reschedule behavior.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::Internal`] if the blocking task panics or is cancelled.
/// Propagates any error from [`run_pull_and_reschedule`].
#[tauri::command]
pub async fn pull_external_events(
    active: tauri::State<'_, ActiveState>,
) -> Result<ScheduleResult, AppError> {
    run_sync_tauri_op(&active, "pull", run_pull_and_reschedule).await
}

/// Runs a full sync of the external mirror and the app calendar.
///
/// Delegates to [`crate::services::sync::sync_now`], which also records the
/// `last_sync_at` / `last_sync_error` bookkeeping read by `get_sync_status`.
///
/// # Errors
///
/// Returns [`AppError::CalendarSync`] if the pull or any push step fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on scheduling or
/// bookkeeping failure.
pub fn run_sync_now(
    handles: SyncWriteHandles,
    now: chrono::DateTime<Utc>,
) -> Result<crate::services::sync::SyncOutcome, AppError> {
    run_sync_service(&handles, now, crate::services::sync::sync_now)
}

/// See [`run_sync_now`] for the sync behavior.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::Internal`] if the blocking task panics or is cancelled.
/// Propagates any error from [`run_sync_now`].
#[tauri::command]
pub async fn sync_now(
    active: tauri::State<'_, ActiveState>,
) -> Result<crate::services::sync::SyncOutcome, AppError> {
    run_sync_tauri_op(&active, "sync", run_sync_now).await
}

/// Return the last-sync bookkeeping for the Settings UI. No network call.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::Database`] on storage failure.
#[tauri::command]
pub fn get_sync_status(active: tauri::State<'_, ActiveState>) -> Result<SyncStatus, AppError> {
    let state = active.get()?;
    crate::services::sync::get_sync_status(state.store.as_ref())
}

/// Call this after a successful OAuth reconnect so that the stale error does
/// not reappear on the next app open (before a new sync has run).
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active.
/// Returns [`AppError::Database`] on storage failure.
#[tauri::command]
pub fn clear_sync_error(active: tauri::State<'_, ActiveState>) -> Result<(), AppError> {
    let state = active.get()?;
    state
        .store
        .set_config_value(KEY_LAST_SYNC_ERROR, NO_SYNC_ERROR)
}

/// Creates a user-owned calendar event in the provider and the local mirror, and triggers a
/// reschedule.
///
/// Delegates to [`crate::services::sync::create_user_event`]; the locking order is
/// explained in [`run_pull_and_reschedule`].
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active, if `calendar_id` is blank, or if the
/// payload is invalid (blank title, or start not before end).
/// Returns [`AppError::CalendarSync`] if the provider write fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on mirror-write,
/// scheduling, or lock failure, or if the blocking task panics or is cancelled.
#[tauri::command]
pub async fn create_user_event(
    active: tauri::State<'_, ActiveState>,
    calendar_id: String,
    payload: UserEventPayload,
) -> Result<ExternalEventRecord, AppError> {
    run_sync_tauri_op(&active, "create user event", move |handles, now| {
        let (store, sync, scheduler, trigger) = service_refs(&handles);
        crate::services::sync::create_user_event(
            store,
            sync,
            scheduler,
            trigger,
            &calendar_id,
            &payload,
            now,
        )
    })
    .await
}

/// Update a user-owned calendar event, write through, re-mirror, and reschedule.
///
/// Delegates to [`crate::services::sync::update_user_event`]. The event must
/// already exist in the local mirror (trust-boundary guard); an unknown id yields
/// [`AppError::NotFound`] before any provider call.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active, if `calendar_id`/`event_id` are
/// blank, or if the payload is invalid.
/// Returns [`AppError::NotFound`] if the event is not mirrored locally.
/// Returns [`AppError::CalendarSync`] if the provider write fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on mirror-write,
/// scheduling, or lock failure, or if the blocking task panics or is cancelled.
#[tauri::command]
pub async fn update_user_event(
    active: tauri::State<'_, ActiveState>,
    calendar_id: String,
    event_id: String,
    payload: UserEventPayload,
) -> Result<ExternalEventRecord, AppError> {
    run_sync_tauri_op(&active, "update user event", move |handles, now| {
        let (store, sync, scheduler, trigger) = service_refs(&handles);
        crate::services::sync::update_user_event(
            store,
            sync,
            scheduler,
            trigger,
            &calendar_id,
            &event_id,
            &payload,
            now,
        )
    })
    .await
}

/// Delete a user-owned calendar event, remove it from the mirror, and reschedule.
///
/// Delegates to [`crate::services::sync::delete_user_event`]; see [`update_user_event`] for
/// the trust-boundary guard.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if no profile is active or `calendar_id`/`event_id` are blank.
/// Returns [`AppError::NotFound`] if the event is not mirrored locally.
/// Returns [`AppError::CalendarSync`] if the provider delete fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on mirror-write,
/// scheduling, or lock failure, or if the blocking task panics or is cancelled.
#[tauri::command]
pub async fn delete_user_event(
    active: tauri::State<'_, ActiveState>,
    calendar_id: String,
    event_id: String,
) -> Result<(), AppError> {
    run_sync_tauri_op(&active, "delete user event", move |handles, now| {
        let (store, sync, scheduler, trigger) = service_refs(&handles);
        crate::services::sync::delete_user_event(
            store,
            sync,
            scheduler,
            trigger,
            &calendar_id,
            &event_id,
            now,
        )
    })
    .await
}
