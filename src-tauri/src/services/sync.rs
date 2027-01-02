// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Stateless free functions that take their collaborators as arguments.

use std::time::Instant;

use chrono::{DateTime, Duration, SubsecRound, Utc};

use crate::domain::models::{AppConfig, ChunkSyncState, ExternalEventRecord, GoogleAuthState};
use crate::error::AppError;
use crate::services::trigger::RescheduleTrigger;
use crate::traits::calendar_sync::{
    CalendarSync, ChunkEventPayload, ExternalEvent, RemoteChunkEvent, SyncOp, SyncOpResult,
    UserEventPayload,
};
use crate::traits::clock::ClockProvider;
use crate::traits::scheduling::{ScheduleResult, Scheduler};
use crate::traits::storage::Store;

const PULL_WINDOW_BACK_DAYS: i64 = 7;
/// Remote deletions up to this count never trigger the mass-delete guard.
const MASS_DELETE_MIN_CHUNKS: usize = 5;
/// The guard triggers when the remote deletions exceed the larger of `MASS_DELETE_MIN_CHUNKS`
/// and the synced chunks divided by this divisor.
const MASS_DELETE_FRACTION_DIVISOR: usize = 2;
pub(crate) const CHUNK_EVENT_HEADER: &str = "Après Work";
pub(super) const KEY_PULL_CALENDAR_IDS: &str = "pull_calendar_ids";
const KEY_LAST_SYNC_AT: &str = "last_sync_at";
pub(crate) const KEY_LAST_SYNC_ERROR: &str = "last_sync_error";
/// The stored `KEY_LAST_SYNC_ERROR` value when there is no error.
pub(crate) const NO_SYNC_ERROR: &str = "";

/// Logs `what` with the time elapsed since `started`, at info level.
fn log_timed(clock: &dyn ClockProvider, started: Instant, what: std::fmt::Arguments<'_>) {
    log::info!("{what} in {}ms", clock.elapsed_since(started).as_millis());
}

fn horizon_end(config: &AppConfig, now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::days(config.planning_horizon_days)
}

/// Disconnects the calendar provider, then clears the local Google auth, chunk sync state and
/// external events. Remote data is never touched.
///
/// The provider disconnect runs FIRST (outside the transaction).
///
/// # Errors
///
/// Returns [`AppError::CalendarSync`] if `sync.disconnect()` fails.
/// Returns [`AppError::Database`] if the DB wipe fails.
pub fn disconnect_provider(store: &dyn Store, sync: &dyn CalendarSync) -> Result<(), AppError> {
    sync.disconnect()?;

    store.with_tx(&mut |tx| {
        tx.clear_google_auth()?;
        tx.clear_all_chunk_sync_state()?;
        tx.clear_all_external_events()?;
        Ok(())
    })
}

/// Parse the `KEY_PULL_CALENDAR_IDS` config value into a list of calendar IDs.
///
/// `None` or blank text gives an empty list.
///
/// Returns [`AppError::Validation`] if the value is not a JSON array of strings.
pub(crate) fn parse_pull_calendar_ids(raw: Option<&str>) -> Result<Vec<String>, AppError> {
    let Some(s) = raw else {
        return Ok(vec![]);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    serde_json::from_str::<Vec<String>>(trimmed).map_err(|_| {
        AppError::Validation(format!(
            "{KEY_PULL_CALENDAR_IDS} must be a JSON array of calendar ids"
        ))
    })
}

/// This is the single authoritative read-side of the picker; all callers must
/// use this function rather than reading `KEY_PULL_CALENDAR_IDS` directly so the
/// parse logic has one definition.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if the stored value is not a valid JSON
/// array of strings.
/// Returns [`AppError::Database`] on storage failure.
pub fn get_pull_calendars(store: &dyn Store) -> Result<Vec<String>, AppError> {
    let raw = store.get_config_value(KEY_PULL_CALENDAR_IDS)?;
    parse_pull_calendar_ids(raw.as_deref())
}

/// Stores the ids as a JSON array. Each id is trimmed, and a repeated id is kept once.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if any calendar id is blank after trim,
/// [`AppError::Internal`] if JSON serialization fails (practically unreachable; `Vec<String>`
/// always serialises), and [`AppError::Database`] on storage failure.
pub fn set_pull_calendars(store: &dyn Store, ids: &[String]) -> Result<(), AppError> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut deduped: Vec<String> = Vec::with_capacity(ids.len());
    for raw_id in ids {
        require_non_blank(raw_id, "calendar id")?;
        let trimmed = raw_id.trim();
        if seen.insert(trimmed) {
            deduped.push(trimmed.to_owned());
        }
    }

    // Serialize in the same JSON-array format that parse_pull_calendar_ids reads.
    let json = serde_json::to_string(&deduped)
        .map_err(|e| AppError::Internal(format!("failed to serialise calendar ids: {e}")))?;
    store.set_config_value(KEY_PULL_CALENDAR_IDS, &json)
}

/// Builds the mirror record of a provider event, shared by the mirror pull and the user-event
/// write-through so both build records identically. The `id` is a new `UUIDv7` made from `now`, not
/// the stored row id. A timestamp before the Unix epoch gives the id no
/// whole seconds and keeps its fraction.
fn external_event_to_record(event: ExternalEvent, now: DateTime<Utc>) -> ExternalEventRecord {
    ExternalEventRecord {
        id: uuid::Uuid::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            u64::try_from(now.timestamp()).unwrap_or_default(),
            now.timestamp_subsec_nanos(),
        ))
        .to_string(),
        calendar_id: event.calendar_id,
        event_id: event.event_id,
        title: event.title,
        description: event.description,
        start_time: event.start,
        end_time: event.end,
        busy: event.busy,
        declined: event.declined,
        all_day: event.all_day,
        updated_at: now,
    }
}

/// Refresh the local `external_events` mirror from the provider.
///
/// Deletions and updates apply atomically per calendar. Rows outside the pull
/// window are retained for selected calendars.
///
/// Returns early when the provider is unavailable. Deletes the mirror rows of calendars that are
/// no longer selected, which is every row when no calendar is selected.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if the stored `KEY_PULL_CALENDAR_IDS` is malformed while the
/// provider is available.
/// Returns [`AppError::Database`] on storage failure.
/// Returns [`AppError::CalendarSync`] if any `list_events` call fails.
///
/// # Panics
///
/// Panics when the provider is available and the stored `planning_horizon_days` puts the horizon
/// out of the range of `DateTime<Utc>`.
pub fn pull_external_events(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    now: DateTime<Utc>,
    clock: &dyn ClockProvider,
) -> Result<(), AppError> {
    if !sync.is_available() {
        return Ok(());
    }

    let ids = get_pull_calendars(store)?;

    // TODO(atomicity): cross-method transaction is missing; see commit_external_event_change.
    let mirrored_calendar_ids = store.get_mirrored_calendar_ids()?;
    for deselected_id in mirrored_calendar_ids.iter().filter(|id| !ids.contains(id)) {
        store.delete_external_events_for_calendar(deselected_id)?;
    }

    let config = store.get_config()?;
    let window_start = now - Duration::days(PULL_WINDOW_BACK_DAYS);
    let window_end = horizon_end(&config, now);

    for calendar_id in &ids {
        let started = clock.instant();
        let events = sync.list_events(now, calendar_id, window_start, window_end)?;
        let records: Vec<ExternalEventRecord> = events
            .into_iter()
            .map(|ev| external_event_to_record(ev, now))
            .collect();
        store.replace_external_events_in_window(calendar_id, window_start, window_end, &records)?;
        log_timed(
            clock,
            started,
            format_args!(
                "sync: pulled {} events from calendar {calendar_id}",
                records.len()
            ),
        );
    }

    Ok(())
}

/// Refreshes the external-event mirror and reschedules. The reschedule holds the trigger's
/// mutation guard, and the pull does not. The reschedule runs even when the pull reads no events
/// (provider unavailable or no calendars selected) so that any existing mirror data is
/// incorporated.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if the stored `KEY_PULL_CALENDAR_IDS` is malformed while the
/// provider is available.
/// Returns [`AppError::CalendarSync`] if the pull fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on scheduling or
/// lock failure.
///
/// # Panics
///
/// Panics when the stored `planning_horizon_days` puts the horizon out of the range of
/// `DateTime<Utc>`.
pub fn pull_and_reschedule(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    now: DateTime<Utc>,
    clock: &dyn ClockProvider,
) -> Result<ScheduleResult, AppError> {
    pull_external_events(store, sync, now, clock)?;
    let _guard = trigger.mutation_guard()?;
    crate::services::scheduling::reschedule(store, scheduler, now)
}

/// Reject a blank value, such as a calendar id or an event title, arriving over the IPC/REST trust
/// boundary. Gives `AppError::Validation` when `value` is blank after trim; `field` names the value
/// in the message.
fn require_non_blank(value: &str, field: &str) -> Result<(), AppError> {
    if value.trim().is_empty() {
        return Err(AppError::Validation(format!("{field} must not be empty")));
    }
    Ok(())
}

/// Returns the mirrored row that has these ids. Gives `AppError::Validation` when `calendar_id`
/// or `event_id` is blank after trim, and `AppError::NotFound` when no mirrored row has these
/// ids. Propagates the errors of `get_external_event`. See [`require_non_blank`] for the
/// trust-boundary rule.
fn require_mirrored_event(
    store: &dyn Store,
    calendar_id: &str,
    event_id: &str,
) -> Result<ExternalEventRecord, AppError> {
    require_non_blank(calendar_id, "calendar id")?;
    require_non_blank(event_id, "event id")?;
    store
        .get_external_event(calendar_id, event_id)?
        .ok_or_else(|| AppError::NotFound {
            entity: "external event".to_owned(),
            id: event_id.to_owned(),
        })
}

/// Gives `AppError::Validation` when the title is blank after trim or when `start` is not
/// before `end`.
fn validate_user_event_payload(payload: &UserEventPayload) -> Result<(), AppError> {
    require_non_blank(&payload.title, "event title")?;
    if payload.start >= payload.end {
        return Err(AppError::Validation(
            "event start must be before end".into(),
        ));
    }
    Ok(())
}

/// The provider write must already have completed OUTSIDE the guard (network
/// I/O must never be held across the mutation lock).
///
/// Holds the mutation guard, applies `mirror_op`, then reschedules.
/// Propagates the errors of `mutation_guard`, `mirror_op`, and `scheduling::reschedule`.
fn commit_external_event_change(
    store: &dyn Store,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    now: DateTime<Utc>,
    mirror_op: impl FnOnce(&dyn Store) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let _guard = trigger.mutation_guard()?;
    // TODO(atomicity): the mirror write and the reschedule run in separate per-method
    // transactions; fold into one cross-store transaction once with_tx cross-method
    // support exists.
    mirror_op(store)?;
    crate::services::scheduling::reschedule(store, scheduler, now)?;
    Ok(())
}

/// Write-through model: the provider is the source of truth.
///
/// Creates the event at the provider first, then upserts the mirror row and reschedules.
/// Gives the mirror record built from the provider event, with a new `UUIDv7` id.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if `calendar_id` is blank or the payload is
/// invalid (blank title, or start not before end).
/// Returns [`AppError::CalendarSync`] if the provider write fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on mirror-write,
/// scheduling, or lock failure.
pub fn create_user_event(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    calendar_id: &str,
    payload: &UserEventPayload,
    now: DateTime<Utc>,
) -> Result<ExternalEventRecord, AppError> {
    require_non_blank(calendar_id, "calendar id")?;
    validate_user_event_payload(payload)?;

    let event = sync.create_user_event(now, calendar_id, payload)?;
    let record = external_event_to_record(event, now);

    commit_external_event_change(store, scheduler, trigger, now, |s| {
        s.upsert_external_event(&record)
    })?;
    Ok(record)
}

/// Updates the event at the provider, then the mirror row, then reschedules.
///
/// The returned record has the id of the mirrored row.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if `calendar_id`/`event_id` are blank or the
/// payload is invalid.
/// Returns [`AppError::NotFound`] if the event is not mirrored locally.
/// Returns [`AppError::CalendarSync`] if the provider write fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on mirror-write,
/// scheduling, or lock failure.
// Every argument is essential: the reschedule context (store/sync/scheduler/
// trigger, mirroring `pull_and_reschedule`), the event target (calendar_id +
// event_id), the new payload, and the time `now`. A context struct would
// diverge from the sibling sync signatures for no real gain.
#[allow(clippy::too_many_arguments)]
pub fn update_user_event(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    calendar_id: &str,
    event_id: &str,
    payload: &UserEventPayload,
    now: DateTime<Utc>,
) -> Result<ExternalEventRecord, AppError> {
    validate_user_event_payload(payload)?;

    // The check runs outside the guard, so a concurrent pull can remove the row.
    // TOCTOU is benign: the re-mirror re-inserts the Google-confirmed row.
    let existing = require_mirrored_event(store, calendar_id, event_id)?;

    let event = sync.update_user_event(now, calendar_id, event_id, payload)?;
    let mut record = external_event_to_record(event, now);
    // Echo the persisted surrogate id: the upsert's ON CONFLICT keeps the existing
    // row id, so return it rather than the throwaway uuid external_event_to_record
    // minted (which the conflict path discards).
    record.id = existing.id;

    commit_external_event_change(store, scheduler, trigger, now, |s| {
        s.upsert_external_event(&record)
    })?;
    Ok(record)
}

/// The provider delete is idempotent, so a remote-side already-deleted event is
/// still a success.
///
/// Deletes the event at the provider, then the mirror row, then reschedules.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if `calendar_id`/`event_id` are blank.
/// Returns [`AppError::NotFound`] if the event is not mirrored locally.
/// Returns [`AppError::CalendarSync`] if the provider delete fails.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on mirror-write,
/// scheduling, or lock failure.
pub fn delete_user_event(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    calendar_id: &str,
    event_id: &str,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    require_mirrored_event(store, calendar_id, event_id)?;

    sync.delete_user_event(now, calendar_id, event_id)?;

    commit_external_event_change(store, scheduler, trigger, now, |s| {
        s.delete_external_event(calendar_id, event_id)
    })?;
    Ok(())
}

/// Builds the event description for one chunk of `total` chunks. `chunk_index` is zero-based; the
/// part marker shows `chunk_index + 1`. A task with one chunk has no part marker. A blank task
/// description is left out.
fn make_chunk_description(
    task: &crate::domain::models::Task,
    chunk_index: usize,
    total: usize,
) -> String {
    let marker = if total > 1 {
        format!("Part {} of {total} — {CHUNK_EVENT_HEADER}", chunk_index + 1)
    } else {
        CHUNK_EVENT_HEADER.to_owned()
    };
    match &task.description {
        Some(desc) if !desc.trim().is_empty() => {
            format!("{marker}\n\n{desc}").trim_end().to_owned()
        }
        _ => marker,
    }
}

/// Position of `chunk_id` in `sorted_task_chunks`, which must be sorted by start time, or the
/// first index when the id is not there.
fn chunk_index_in_task(
    chunk_id: &str,
    sorted_task_chunks: &[crate::domain::models::Chunk],
) -> usize {
    sorted_task_chunks
        .iter()
        .position(|c| c.id == chunk_id)
        .unwrap_or(0)
}

/// Loads the task of a chunk and builds the chunk's event description. `None` if the task row is
/// gone. Otherwise gives the task and the description, which uses the chunk's position among the
/// task's chunks sorted by start time.
/// Propagates the errors of `get_task` and `get_chunks_for_task`.
fn chunk_task_and_description(
    store: &dyn Store,
    chunk: &crate::domain::models::Chunk,
) -> Result<Option<(crate::domain::models::Task, String)>, AppError> {
    let Some(task) = store.get_task(&chunk.task_id)? else {
        return Ok(None);
    };
    let mut sorted = store.get_chunks_for_task(&chunk.task_id)?;
    sorted.sort_by_key(|c| c.start_time);
    let index = chunk_index_in_task(&chunk.id, &sorted);
    let description = make_chunk_description(&task, index, sorted.len());
    Ok(Some((task, description)))
}

/// Records the chunk's current times, the title of its task, and its event description as its
/// sync base. Does nothing when the task row is gone. Propagates the errors of
/// `chunk_task_and_description` and `upsert_chunk_sync_state`.
fn upsert_chunk_sync_base(
    tx: &dyn Store,
    chunk: &crate::domain::models::Chunk,
    event_id: &str,
    etag: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    let Some((task, desc)) = chunk_task_and_description(tx, chunk)? else {
        return Ok(());
    };

    tx.upsert_chunk_sync_state(&ChunkSyncState {
        chunk_id: chunk.id.clone(),
        event_id: event_id.to_owned(),
        etag: etag.map(str::to_owned),
        synced_start: chunk.start_time,
        synced_end: chunk.end_time,
        synced_title: task.title,
        synced_description: desc,
        updated_at: now,
    })?;
    Ok(())
}

/// Reads the chunk again and records its sync base when `is_current` accepts it.
/// Does nothing when the chunk is gone or its task row is gone.
/// Propagates the errors of `get_chunk` and `upsert_chunk_sync_base`.
fn record_chunk_base(
    tx: &dyn Store,
    chunk_id: &str,
    event_id: &str,
    etag: Option<&str>,
    now: DateTime<Utc>,
    is_current: impl FnOnce(&crate::domain::models::Chunk) -> bool,
) -> Result<(), AppError> {
    match tx.get_chunk(chunk_id)? {
        Some(chunk) if is_current(&chunk) => {
            upsert_chunk_sync_base(tx, &chunk, event_id, etag, now)
        }
        _ => Ok(()),
    }
}

/// True when `new_end` is not after the task deadline. A task without a deadline always gives
/// true.
fn is_within_deadline(new_end: DateTime<Utc>, task: &crate::domain::models::Task) -> bool {
    task.deadline.is_none_or(|dl| new_end <= dl)
}

/// Keeps the `connected_at` that is already stored.
/// Propagates the errors of `get_google_auth` and `set_google_auth`.
fn store_calendar_id(store: &dyn Store, calendar_id: &str) -> Result<(), AppError> {
    let connected_at = store.get_google_auth()?.and_then(|a| a.connected_at);
    store.set_google_auth(&GoogleAuthState {
        calendar_id: Some(calendar_id.to_owned()),
        connected_at,
    })
}

const WHOLE_SECONDS: u16 = 0;

/// Google Calendar truncates event times to whole seconds (verified live
/// 2026-07-16: a pushed sub-second time comes back truncated). Every
/// local-vs-base and remote-vs-base time comparison in the merge must use
/// this, or sub-second drift between what we recorded and what the provider
/// echoes reads as a permanent change and flags false conflicts.
fn times_match(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    a.trunc_subsecs(WHOLE_SECONDS) == b.trunc_subsecs(WHOLE_SECONDS)
}

fn span_differs(
    start_a: DateTime<Utc>,
    end_a: DateTime<Utc>,
    start_b: DateTime<Utc>,
    end_b: DateTime<Utc>,
) -> bool {
    !times_match(start_a, start_b) || !times_match(end_a, end_b)
}

/// How many provider events a [`sync_cycle`] push touched, by op kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct PushCounts {
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
}

/// Push-sync outstanding chunk changes to the dedicated app calendar.
///
/// Three-way merge: local state vs. remote state vs. the last-synced base. A chunk whose remote
/// event is gone is deleted locally. A remote move of an unchanged chunk is accepted, and the
/// chunk is pinned (`is_fixed`). A remote move past the task deadline is reverted to the local
/// time. When both sides changed a chunk, the local value wins.
///
/// The provider calls run with no guard held.
/// When no calendar id is stored, or the stored id is blank after trim, ensures that the app
/// calendar exists at the provider and stores its id.
/// Deletes the provider events that have no sync base, and skips a chunk whose task row is gone.
///
/// Gives `PushCounts::default()` and makes no provider call when the provider is unavailable.
/// Writes the chunk sync bases and reschedules the tasks whose chunks were deleted
/// remotely or whose remote move was accepted.
/// The push records no new sync base for a pushed chunk that changes during it, so the next cycle
/// reconciles that chunk.
///
/// # Errors
///
/// Returns [`AppError::CalendarSync`] on provider errors or if the mass-delete
/// guard triggers. Returns [`AppError::Database`] or [`AppError::Internal`] on storage,
/// scheduling, or lock failure.
///
/// # Panics
///
/// Panics when the provider is available and the stored `planning_horizon_days` puts the horizon
/// out of the range of `DateTime<Utc>`.
// The sync algorithm (five steps) is intentionally kept in one function so the
// sequence of guard acquisitions, network calls, and DB writes is auditable in
// one place. Extracting phases into helpers would hide the locking protocol.
#[allow(clippy::too_many_lines)]
// `SyncDecision` sits next to the merge that builds it, which is its only use.
#[allow(clippy::items_after_statements)]
pub fn sync_cycle(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    now: DateTime<Utc>,
    clock: &dyn ClockProvider,
) -> Result<PushCounts, AppError> {
    if !sync.is_available() {
        return Ok(PushCounts::default());
    }

    let calendar_id = {
        let auth = store.get_google_auth()?;
        if let Some(id) = auth
            .and_then(|a| a.calendar_id)
            .filter(|s| !s.trim().is_empty())
        {
            id
        } else {
            let new_id = sync.ensure_app_calendar(now)?;
            store_calendar_id(store, &new_id)?;
            new_id
        }
    };

    let config = store.get_config()?;
    let horizon_end = horizon_end(&config, now);

    let started_fetch = clock.instant();
    let remote_events = sync.list_app_calendar_events(now, &calendar_id, now, horizon_end)?;
    log_timed(
        clock,
        started_fetch,
        format_args!("sync_cycle: fetched {} remote events", remote_events.len()),
    );
    let remote_by_event_id: std::collections::HashMap<&str, &RemoteChunkEvent> = remote_events
        .iter()
        .map(|e| (e.event_id.as_str(), e))
        .collect();

    struct SyncDecision {
        ops: Vec<SyncOp>,
        /// `(chunk_id, event_id, etag)` for remote moves accepted without a `SyncOp`.
        accepted_moves: Vec<(String, String, Option<String>)>,
        reschedule_task_ids: std::collections::HashSet<String>,
        /// Snapshot of `chunk.updated_at` taken while the merge reads the chunks, for the
        /// staleness check after the push.
        chunk_updated_at_snapshot: std::collections::HashMap<String, DateTime<Utc>>,
    }

    let decision = {
        let _guard = trigger.mutation_guard()?;

        let bases = store.get_chunk_sync_states_in_range(now, horizon_end)?;
        let base_by_chunk_id: std::collections::HashMap<&str, &ChunkSyncState> =
            bases.iter().map(|b| (b.chunk_id.as_str(), b)).collect();
        let base_by_event_id: std::collections::HashMap<&str, &ChunkSyncState> =
            bases.iter().map(|b| (b.event_id.as_str(), b)).collect();

        let chunks_in_range = store.get_chunks_in_range(now, horizon_end)?;

        let mut ops: Vec<SyncOp> = vec![];
        let mut accepted_moves: Vec<(String, String, Option<String>)> = vec![];
        let mut moves_to_apply: Vec<(&str, DateTime<Utc>, DateTime<Utc>)> = vec![];
        let mut reschedule_task_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut chunk_updated_at_snapshot: std::collections::HashMap<String, DateTime<Utc>> =
            std::collections::HashMap::new();
        let mut chunks_to_delete: Vec<&str> = vec![];

        for chunk in &chunks_in_range {
            chunk_updated_at_snapshot.insert(chunk.id.clone(), chunk.updated_at);

            let Some((task, description)) = chunk_task_and_description(store, chunk)? else {
                continue;
            };

            let payload = ChunkEventPayload {
                chunk_id: chunk.id.clone(),
                title: task.title.clone(),
                description,
                start: chunk.start_time,
                end: chunk.end_time,
            };

            match base_by_chunk_id.get(chunk.id.as_str()) {
                None => {
                    ops.push(SyncOp::Create(payload));
                }
                Some(base) => match remote_by_event_id.get(base.event_id.as_str()) {
                    None => {
                        chunks_to_delete.push(chunk.id.as_str());
                        reschedule_task_ids.insert(chunk.task_id.clone());
                    }
                    Some(remote) => {
                        let local_time_changed = span_differs(
                            chunk.start_time,
                            chunk.end_time,
                            base.synced_start,
                            base.synced_end,
                        );
                        let local_content_changed = payload.title != base.synced_title
                            || payload.description != base.synced_description;
                        let remote_time_changed = span_differs(
                            remote.start,
                            remote.end,
                            base.synced_start,
                            base.synced_end,
                        );

                        let local_changed = local_time_changed || local_content_changed;

                        if remote_time_changed
                            && !local_changed
                            && is_within_deadline(remote.end, &task)
                        {
                            log::info!(
                                "sync_cycle: accepting remote move for chunk {} (pinned)",
                                chunk.id
                            );
                            moves_to_apply.push((chunk.id.as_str(), remote.start, remote.end));
                            accepted_moves.push((
                                chunk.id.clone(),
                                base.event_id.clone(),
                                remote.etag.clone(),
                            ));
                            reschedule_task_ids.insert(chunk.task_id.clone());
                        } else if local_changed || remote_time_changed {
                            if local_changed && remote_time_changed {
                                let cid = &chunk.id;
                                log::info!(
                                    "sync_cycle: conflict on chunk {cid} — both changed, app wins"
                                );
                            }
                            ops.push(SyncOp::Update {
                                event_id: base.event_id.clone(),
                                payload,
                            });
                        }
                    }
                },
            }
        }

        let remote_deleted_count = chunks_to_delete.len();
        let synced_count = bases.len();
        if synced_count > 0
            && remote_deleted_count
                > std::cmp::max(
                    MASS_DELETE_MIN_CHUNKS,
                    synced_count / MASS_DELETE_FRACTION_DIVISOR,
                )
        {
            return Err(AppError::CalendarSync(format!(
                "sync_cycle: mass delete guard triggered ({remote_deleted_count} of \
                 {synced_count} synced chunks missing from remote)"
            )));
        }

        // Sorted so the emitted Delete ops are deterministic across runs.
        let mut orphan_event_ids: Vec<&str> = remote_by_event_id
            .keys()
            .filter(|event_id| !base_by_event_id.contains_key(**event_id))
            .copied()
            .collect();
        orphan_event_ids.sort_unstable();
        for event_id in orphan_event_ids {
            ops.push(SyncOp::Delete {
                event_id: event_id.to_string(),
            });
        }

        // TODO(atomicity): cross-method transaction is missing; see commit_external_event_change.
        store.with_tx(&mut |tx| {
            for chunk_id in &chunks_to_delete {
                tx.delete_chunk(chunk_id)?;
                // chunk_sync_state cascades automatically via ON DELETE CASCADE.
            }
            for (chunk_id, new_start, new_end) in &moves_to_apply {
                if let Some(mut chunk) = tx.get_chunk(chunk_id)? {
                    chunk.start_time = *new_start;
                    chunk.end_time = *new_end;
                    chunk.is_fixed = true;
                    chunk.updated_at = now;
                    tx.update_chunk(&chunk)?;
                }
            }
            Ok(())
        })?;

        log::info!(
            "sync_cycle: merge decided {} push ops, {} accepted moves, {} local deletes",
            ops.len(),
            accepted_moves.len(),
            chunks_to_delete.len()
        );

        SyncDecision {
            ops,
            accepted_moves,
            reschedule_task_ids,
            chunk_updated_at_snapshot,
        }
    };

    let started_push = clock.instant();
    let results = if decision.ops.is_empty() {
        vec![]
    } else {
        // A failure here can leave provider writes applied with no bases
        // recorded, so the next cycle must reconcile them.
        sync.execute_sync_ops(now, &calendar_id, &decision.ops)?
    };
    let mut push_counts = PushCounts::default();
    for op in &decision.ops {
        match op {
            SyncOp::Create(_) => push_counts.created += 1,
            SyncOp::Update { .. } => push_counts.updated += 1,
            SyncOp::Delete { .. } => push_counts.deleted += 1,
        }
    }
    log_timed(
        clock,
        started_push,
        format_args!(
            "sync_cycle: pushed {} ops ({} created, {} updated, {} deleted)",
            decision.ops.len(),
            push_counts.created,
            push_counts.updated,
            push_counts.deleted
        ),
    );

    {
        let _guard = trigger.mutation_guard()?;
        store.with_tx(&mut |tx| {
            for result in &results {
                let (SyncOpResult::Created {
                    chunk_id,
                    event_id,
                    etag,
                }
                | SyncOpResult::Updated {
                    chunk_id,
                    event_id,
                    etag,
                }) = result
                else {
                    continue;
                };
                record_chunk_base(tx, chunk_id, event_id, etag.as_deref(), now, |chunk| {
                    let unchanged =
                        decision.chunk_updated_at_snapshot.get(chunk_id) == Some(&chunk.updated_at);
                    if !unchanged {
                        log::info!(
                            "sync_cycle: chunk {chunk_id} changed during push, skipping base update"
                        );
                    }
                    unchanged
                })?;
            }

            // Update bases for accepted remote moves (the remote time was already applied to the
            // chunk row; no SyncOp issued).
            for (chunk_id, event_id, etag) in &decision.accepted_moves {
                record_chunk_base(tx, chunk_id, event_id, etag.as_deref(), now, |_| true)?;
            }

            Ok(())
        })?;
    }

    if !decision.reschedule_task_ids.is_empty() {
        let _guard = trigger.mutation_guard()?;
        let task_ids: Vec<String> = decision.reschedule_task_ids.into_iter().collect();
        crate::services::scheduling::reschedule_incremental(store, scheduler, &task_ids, now)?;
    }

    Ok(push_counts)
}

/// Sync bookkeeping surfaced to the Settings UI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SyncStatus {
    /// Sync reference time (the `now` argument) of the last [`sync_now`] that succeeded while the
    /// provider was available, if any.
    pub last_sync_at: Option<DateTime<Utc>>,
    /// Message of the last failed sync; `None` after a successful sync with an available provider.
    pub last_sync_error: Option<String>,
}

/// Reads the sync bookkeeping that the Settings UI shows.
/// Lenient on a malformed `KEY_LAST_SYNC_AT` (returns `None` rather than an
/// error): the value is display-only and self-heals on the next successful
/// sync. A blank `KEY_LAST_SYNC_ERROR` ([`NO_SYNC_ERROR`], also the migration seed) maps to `None`.
///
/// # Errors
///
/// Returns [`AppError::Database`] on storage failure.
pub fn get_sync_status(store: &dyn Store) -> Result<SyncStatus, AppError> {
    let last_sync_at = store
        .get_config_value(KEY_LAST_SYNC_AT)?
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let last_sync_error = store
        .get_config_value(KEY_LAST_SYNC_ERROR)?
        .filter(|s| !s.trim().is_empty());
    Ok(SyncStatus {
        last_sync_at,
        last_sync_error,
    })
}

/// Result of a manual sync surfaced to the UI: the full-reschedule result
/// plus how many provider events the push touched.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncOutcome {
    /// Full-reschedule result (placed chunks + warnings).
    pub schedule: ScheduleResult,
    /// Provider events created/updated/deleted by the push.
    pub pushed: PushCounts,
}

/// Composition order matters: the full reschedule runs BEFORE the push so the
/// events pushed to the provider reflect final chunk placements. Remote edits
/// made since the last sync are absorbed by [`sync_cycle`]'s three-way merge
/// afterwards; its incremental reschedule (remote deletes and accepted
/// remote moves) may still adjust chunks post-push — those adjustments reach the provider on the next sync.
///
/// While the provider is unavailable (no credentials, or in an error backoff), the bookkeeping is
/// untouched. "last sync" means last provider sync, not last local reschedule.
///
/// Pulls the provider events into the mirror, runs a full reschedule, then pushes.
/// A failed pull or reschedule skips the push, and its error is returned.
/// When the provider is available, a success sets `KEY_LAST_SYNC_AT` to `now` and
/// `KEY_LAST_SYNC_ERROR` to `NO_SYNC_ERROR`, and a failure sets `KEY_LAST_SYNC_ERROR` to the
/// error message and leaves `KEY_LAST_SYNC_AT` unchanged.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if the stored `KEY_PULL_CALENDAR_IDS` is malformed while the
/// provider is available.
/// Returns [`AppError::CalendarSync`] if the pull or any push step fails while the provider is
/// available.
/// Returns [`AppError::Database`] or [`AppError::Internal`] on scheduling,
/// lock, or bookkeeping-write failure.
///
/// # Panics
///
/// Panics when the stored `planning_horizon_days` puts the horizon out of the range of
/// `DateTime<Utc>`.
pub fn sync_now(
    store: &dyn Store,
    sync: &dyn CalendarSync,
    scheduler: &dyn Scheduler,
    trigger: &RescheduleTrigger,
    now: DateTime<Utc>,
    clock: &dyn ClockProvider,
) -> Result<SyncOutcome, AppError> {
    let started = clock.instant();
    let outcome =
        pull_and_reschedule(store, sync, scheduler, trigger, now, clock).and_then(|schedule| {
            sync_cycle(store, sync, scheduler, trigger, now, clock)
                .map(|pushed| SyncOutcome { schedule, pushed })
        });

    if sync.is_available() {
        match &outcome {
            Ok(_) => {
                store.set_config_value(KEY_LAST_SYNC_AT, &now.to_rfc3339())?;
                store.set_config_value(KEY_LAST_SYNC_ERROR, NO_SYNC_ERROR)?;
            }
            Err(e) => store.set_config_value(KEY_LAST_SYNC_ERROR, &e.to_string())?,
        }
    }
    log_timed(clock, started, format_args!("sync_now: finished"));
    outcome
}

#[cfg(test)]
mod test_util;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sync_cycle_tests;

#[cfg(test)]
mod sync_now_tests;

#[cfg(test)]
mod user_event_tests;
