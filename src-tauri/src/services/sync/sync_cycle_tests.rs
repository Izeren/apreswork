// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for `sync_cycle` (G5 push sync).

use std::sync::Arc;

use chrono::{DateTime, Duration, SubsecRound, Utc};

use crate::db::sqlite::SqliteStore;
use crate::domain::enums::{ChunkStatus, TaskStatus};
use crate::domain::models::GoogleAuthState;
use crate::domain::models::{Chunk, ChunkSyncState, Task};
use crate::error::AppError;
use crate::scheduler::engine::DefaultScheduler;
use crate::services::sync::{sync_cycle, PushCounts, CHUNK_EVENT_HEADER};
use crate::test_support::TestClock;
use crate::test_support::{calendar::MockCalendarSync, test_now};
use crate::traits::calendar_sync::{RemoteChunkEvent, SyncOp};
use crate::traits::scheduling::Scheduler;
use crate::traits::storage::{ChunkStore, GoogleAuthStore, Store, TaskStore};

use super::test_util::make_trigger;

const SUB_SECOND_REMOTE_DRIFT_NANOS: i64 = 606_881_160;
const SUB_SECOND_LOCAL_DRIFT_MILLIS: i64 = 606;
const BASE_QUERY_WINDOW_DAYS: i64 = 31;
const TASK_DURATION_MINUTES: i64 = 60;
const TASK_MIN_CHUNK_MINUTES: i64 = 30;
const TASK_DEADLINE_DAYS: i64 = 30;
const MASS_DELETE_GUARD_CHUNK_COUNT: u32 = 10;
const SECOND_CHUNK_OFFSET_HOURS: i64 = 3;
const MOVED_START_OFFSET_HOURS: i64 = 2;
const LOCAL_SHIFT_MINUTES: i64 = 30;
const REMOTE_MOVE_MINUTES: i64 = 30;
const ORIGINAL_START_OFFSET_MINUTES: i64 = 30;
const LOCAL_CONFLICT_START_OFFSET_MINUTES: i64 = 90;
const REMOTE_CONFLICT_START_OFFSET_MINUTES: i64 = 15;
const LOCAL_EDIT_BUMP_SECONDS: i64 = 5;
const LOOKBEHIND_WINDOW_DAYS: i64 = 1;
const TWO_CHUNK_TASK_CHUNK_COUNT: usize = 2;
const TEST_TASK_TITLE: &str = "Test task";
const TEST_ETAG: &str = "etag-v1";
const APP_CALENDAR_ID: &str = "cal-app";
const CHUNK_DURATION_HOURS: i64 = 1;
const FIRST_CHUNK_OFFSET_HOURS: i64 = 1;
const WHOLE_SECOND_DIGITS: u16 = 0;
const DEADLINE_OVERSHOOT_HOURS: i64 = 1;
const SINGLE_CHUNK_TASK_CHUNK_COUNT: usize = 1;
const THREE_CHUNK_TASK_CHUNK_COUNT: usize = 3;

/// Inserts a Scheduled chunk of `CHUNK_DURATION_HOURS` for `task_id` at `start` and returns its
/// new random UUID id. Panics when the store rejects the chunk.
fn insert_scheduled_chunk(
    store: &dyn Store,
    task_id: &str,
    start: DateTime<Utc>,
    now: DateTime<Utc>,
) -> String {
    let chunk_id = uuid::Uuid::new_v4().to_string();
    store
        .create_chunk(&scheduled_chunk(&chunk_id, task_id, start, now))
        .expect("create chunk");
    chunk_id
}

/// Inserts a test task with one chunk at `start` and returns (task id, chunk id). The task has
/// the default schedule and a deadline `TASK_DEADLINE_DAYS` after `now`. Panics when a store
/// read or write fails.
fn insert_task_with_chunk(
    store: &dyn Store,
    start: DateTime<Utc>,
    now: DateTime<Utc>,
) -> (String, String) {
    let task_id = uuid::Uuid::new_v4().to_string();

    let schedule_id = store
        .get_default_schedule()
        .expect("get default schedule")
        .id;

    let task = Task {
        id: task_id.clone(),
        title: TEST_TASK_TITLE.to_owned(),
        description: None,
        duration_minutes: TASK_DURATION_MINUTES,
        time_logged_minutes: 0,
        priority: crate::domain::enums::Priority::Medium,
        status: TaskStatus::Scheduled,
        start_date: None,
        deadline: Some(now + Duration::days(TASK_DEADLINE_DAYS)),
        schedule_id,
        min_chunk_minutes: TASK_MIN_CHUNK_MINUTES,
        no_split: false,
        recurring_template_id: None,
        expire_at: None,
        is_pinned: false,
        labels: vec![],
        created_at: now,
        updated_at: now,
    };
    store.create_task(&task).expect("create task");

    let chunk_id = insert_scheduled_chunk(store, &task_id, start, now);
    (task_id, chunk_id)
}

/// Records a sync base with `CHUNK_EVENT_HEADER` for `chunk_id` that starts at `start` and lasts
/// `CHUNK_DURATION_HOURS`. Panics when the store rejects the write.
fn insert_synced_base(
    store: &dyn Store,
    chunk_id: &str,
    event_id: &str,
    start: DateTime<Utc>,
    now: DateTime<Utc>,
) {
    let end = start + Duration::hours(CHUNK_DURATION_HOURS);
    insert_sync_base(
        store,
        chunk_id,
        event_id,
        start,
        end,
        CHUNK_EVENT_HEADER,
        now,
    );
}

/// Inserts a sync base for `chunk_id` with etag `TEST_ETAG`, title `TEST_TASK_TITLE`, and
/// `synced_description`. Panics when the store rejects the write.
fn insert_sync_base(
    store: &dyn Store,
    chunk_id: &str,
    event_id: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    synced_description: &str,
    now: DateTime<Utc>,
) {
    store
        .upsert_chunk_sync_state(&ChunkSyncState {
            chunk_id: chunk_id.to_owned(),
            event_id: event_id.to_owned(),
            etag: Some(TEST_ETAG.to_owned()),
            synced_start: start,
            synced_end: end,
            synced_title: TEST_TASK_TITLE.to_owned(),
            synced_description: synced_description.to_owned(),
            updated_at: now,
        })
        .expect("upsert sync base");
}

/// Builds a remote event with etag `TEST_ETAG`, title `TEST_TASK_TITLE`, and
/// `CHUNK_EVENT_HEADER` as its description.
fn make_remote_event(event_id: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> RemoteChunkEvent {
    RemoteChunkEvent {
        event_id: event_id.to_owned(),
        etag: Some(TEST_ETAG.to_owned()),
        start,
        end,
        title: TEST_TASK_TITLE.to_owned(),
        description: Some(CHUNK_EVENT_HEADER.to_owned()),
    }
}

/// Stores the calendar id `APP_CALENDAR_ID` in the Google auth row and returns a connected mock that
/// holds `events` on that calendar. Panics when the store write fails.
fn connected_sync(store: &dyn Store, events: Vec<RemoteChunkEvent>) -> MockCalendarSync {
    set_google_auth_calendar(store, Some(APP_CALENDAR_ID));
    connected_mock().with_app_calendar(APP_CALENDAR_ID, events)
}

fn connected_mock() -> MockCalendarSync {
    MockCalendarSync::new(true, std::collections::HashMap::new())
}

/// Writes the Google auth row with `calendar_id` and no connection time. Panics when the store
/// write fails.
fn set_google_auth_calendar(store: &dyn Store, calendar_id: Option<&str>) {
    store
        .set_google_auth(&GoogleAuthState {
            calendar_id: calendar_id.map(str::to_owned),
            connected_at: None,
        })
        .expect("set google auth");
}

fn run_cycle(
    store: &Arc<SqliteStore>,
    sync: &MockCalendarSync,
    now: DateTime<Utc>,
) -> Result<PushCounts, AppError> {
    run_cycle_with(store, sync, &DefaultScheduler, now)
}

fn run_cycle_with(
    store: &Arc<SqliteStore>,
    sync: &MockCalendarSync,
    scheduler: &dyn Scheduler,
    now: DateTime<Utc>,
) -> Result<PushCounts, AppError> {
    let trigger = make_trigger(store);
    sync_cycle(store.as_ref(), sync, scheduler, &trigger, now, &TestClock)
}

/// Creates a task with one chunk that starts `FIRST_CHUNK_OFFSET_HOURS` after `now` and lasts
/// `CHUNK_DURATION_HOURS`, plus a sync base for that chunk with `event_id`. Returns (task id,
/// chunk id, start, end). Panics when a store read or write fails.
fn seed_synced_chunk(
    store: &dyn Store,
    event_id: &str,
    now: DateTime<Utc>,
) -> (String, String, DateTime<Utc>, DateTime<Utc>) {
    let start = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);
    let end = start + Duration::hours(CHUNK_DURATION_HOURS);
    let (task_id, chunk_id) = insert_task_with_chunk(store, start, now);
    insert_synced_base(store, &chunk_id, event_id, start, now);
    (task_id, chunk_id, start, end)
}

/// Returns the sync bases from `now` to `BASE_QUERY_WINDOW_DAYS` days later. Panics when the
/// query fails.
fn bases_in_next_month(store: &dyn Store, now: DateTime<Utc>) -> Vec<ChunkSyncState> {
    bases_from_window(store, now, now)
}

/// Returns the sync bases from `from` to `BASE_QUERY_WINDOW_DAYS` days after `now`. Panics when
/// the query fails.
fn bases_from_window(
    store: &dyn Store,
    from: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<ChunkSyncState> {
    store
        .get_chunk_sync_states_in_range(from, now + Duration::days(BASE_QUERY_WINDOW_DAYS))
        .expect("get bases")
}

/// Builds a Scheduled chunk with a duration of `CHUNK_DURATION_HOURS` that is not fixed and has
/// no Google event id.
fn scheduled_chunk(id: &str, task_id: &str, start: DateTime<Utc>, now: DateTime<Utc>) -> Chunk {
    Chunk {
        id: id.to_owned(),
        task_id: task_id.to_owned(),
        start_time: start,
        end_time: start + Duration::hours(CHUNK_DURATION_HOURS),
        status: ChunkStatus::Scheduled,
        is_fixed: false,
        logged_minutes: None,
        completed_at: None,
        google_event_id: None,
        created_at: now,
        updated_at: now,
    }
}

fn store_with_synced_chunk(event_id: &str) -> (Arc<SqliteStore>, DateTime<Utc>, String) {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let (_task_id, chunk_id, _, _) = seed_synced_chunk(store.as_ref(), event_id, now);
    (store, now, chunk_id)
}

struct TwoChunkTask {
    store: Arc<SqliteStore>,
    now: DateTime<Utc>,
    chunk1: String,
    chunk2: String,
    start1: DateTime<Utc>,
    start2: DateTime<Utc>,
}

/// Creates a fresh in-memory store with one task that has two chunks: the first starts
/// `FIRST_CHUNK_OFFSET_HOURS` after `test_now()`, the second `SECOND_CHUNK_OFFSET_HOURS` after.
/// Panics when a store read or write fails.
fn two_chunk_task() -> TwoChunkTask {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let start1 = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);
    let start2 = now + Duration::hours(SECOND_CHUNK_OFFSET_HOURS);
    let (task_id, chunk1) = insert_task_with_chunk(store.as_ref(), start1, now);
    let chunk2 = insert_scheduled_chunk(store.as_ref(), &task_id, start2, now);
    TwoChunkTask {
        store,
        now,
        chunk1,
        chunk2,
        start1,
        start2,
    }
}

/// Stores the calendar id `APP_CALENDAR_ID`, runs one sync cycle against a connected mock that holds
/// `events`, and returns the counts and the recorded ops. Panics when the cycle returns an
/// error.
fn push_events(
    store: &Arc<SqliteStore>,
    now: DateTime<Utc>,
    events: Vec<RemoteChunkEvent>,
) -> (PushCounts, Vec<SyncOp>) {
    let sync = connected_sync(store.as_ref(), events);
    let counts = run_cycle(store, &sync, now).expect("sync_cycle ok");
    let ops = sync.get_recorded_sync_ops();
    (counts, ops)
}

/// Panics unless no push op was recorded and the counts are zero.
fn assert_noop(ops: &[SyncOp], counts: PushCounts) {
    assert!(ops.is_empty(), "expected no push ops; got {ops:?}");
    assert_eq!(counts, PushCounts::default(), "no-op sync must count zero");
}

/// Panics unless exactly one sync base exists in the window and it has the times `start` and
/// `end`.
fn assert_single_base_times(
    store: &dyn Store,
    now: DateTime<Utc>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) {
    let bases = bases_in_next_month(store, now);
    assert_eq!(bases.len(), 1);
    assert_eq!(bases[0].synced_start, start);
    assert_eq!(bases[0].synced_end, end);
}

fn run_cycle_one_remote(
    store: &Arc<SqliteStore>,
    now: DateTime<Utc>,
    remote: RemoteChunkEvent,
) -> Vec<SyncOp> {
    push_events(store, now, vec![remote]).1
}

/// Returns a new in-memory store and `test_now()`, with a Google auth row that has no calendar
/// id. Panics when the auth write fails.
fn store_with_no_calendar_id() -> (Arc<SqliteStore>, DateTime<Utc>) {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    set_google_auth_calendar(store.as_ref(), None);
    (store, now)
}

#[test]
fn no_op_when_provider_unavailable() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let sync = MockCalendarSync::default(); // available=false
    let now = test_now();
    // A chunk with no sync base: an available provider gets a Create op for it.
    insert_task_with_chunk(
        store.as_ref(),
        now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS),
        now,
    );

    run_cycle(&store, &sync, now).expect("sync_cycle ok");

    assert!(
        sync.get_recorded_sync_ops().is_empty(),
        "no ops must be recorded when provider is unavailable"
    );
}

#[test]
fn creates_event_for_new_chunk() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let chunk_start = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);

    let (_task_id, chunk_id) = insert_task_with_chunk(store.as_ref(), chunk_start, now);

    let sync = connected_sync(store.as_ref(), vec![]);
    let counts = run_cycle(&store, &sync, now).expect("sync_cycle ok");

    let ops = sync.get_recorded_sync_ops();
    assert_eq!(ops.len(), 1, "must issue exactly one Create op");
    assert!(
        matches!(&ops[0], crate::traits::calendar_sync::SyncOp::Create(p) if p.chunk_id == chunk_id),
        "op must be Create for the new chunk"
    );
    assert_eq!(
        counts,
        PushCounts {
            created: 1,
            updated: 0,
            deleted: 0
        },
        "returned counts must reflect the single Create"
    );

    let bases = bases_in_next_month(store.as_ref(), now);
    assert_eq!(bases.len(), 1, "one sync base must exist");
    assert_eq!(bases[0].chunk_id, chunk_id);
}

#[test]
fn updates_locally_changed_chunk() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let (_task_id, chunk_id, original_start, original_end) =
        seed_synced_chunk(store.as_ref(), "ev-1", now);

    let new_start = original_start + Duration::minutes(LOCAL_SHIFT_MINUTES);
    let new_end = new_start + Duration::hours(CHUNK_DURATION_HOURS);
    let mut chunk = store.get_chunk(&chunk_id).expect("get chunk").unwrap();
    chunk.start_time = new_start;
    chunk.end_time = new_end;
    chunk.updated_at = now + Duration::seconds(LOCAL_EDIT_BUMP_SECONDS);
    store.update_chunk(&chunk).expect("update chunk");

    // Remote has original time (= base) → local changed → Update.
    let remote = make_remote_event("ev-1", original_start, original_end);
    let (counts, ops) = push_events(&store, now, vec![remote]);
    assert_eq!(ops.len(), 1, "must issue exactly one Update op");
    assert!(
        matches!(&ops[0], crate::traits::calendar_sync::SyncOp::Update { event_id, .. } if event_id == "ev-1"),
        "op must be Update on ev-1"
    );
    assert_eq!(
        counts,
        PushCounts {
            created: 0,
            updated: 1,
            deleted: 0
        },
        "returned counts must reflect the single Update"
    );

    assert_single_base_times(store.as_ref(), now, new_start, new_end);
}

#[test]
fn skips_unchanged_chunk() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();

    let (_task_id, _chunk_id, start, end) = seed_synced_chunk(store.as_ref(), "ev-same", now);
    let remote = make_remote_event("ev-same", start, end);
    let (counts, ops) = push_events(&store, now, vec![remote]);
    assert_noop(&ops, counts);
}

/// Google stores whole seconds, so the echoed times are truncated.
#[test]
fn sub_second_remote_drift_is_not_a_remote_change() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    // Chunk + base carry sub-second precision (as pre-fix syncs recorded).
    let start = (now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS))
        .trunc_subsecs(WHOLE_SECOND_DIGITS)
        + Duration::nanoseconds(SUB_SECOND_REMOTE_DRIFT_NANOS);
    let end = start + Duration::hours(CHUNK_DURATION_HOURS);

    let (_task_id, chunk_id) = insert_task_with_chunk(store.as_ref(), start, now);
    insert_synced_base(store.as_ref(), &chunk_id, "ev-drift", start, now);

    let remote = make_remote_event(
        "ev-drift",
        start.trunc_subsecs(WHOLE_SECOND_DIGITS),
        end.trunc_subsecs(WHOLE_SECOND_DIGITS),
    );
    let (counts, ops) = push_events(&store, now, vec![remote]);
    assert_noop(&ops, counts);

    let chunk = store.get_chunk(&chunk_id).expect("get chunk").unwrap();
    assert!(
        !chunk.is_fixed,
        "sub-second drift must not be accepted as a remote move (would pin the chunk)"
    );
}

#[test]
fn sub_second_local_drift_is_not_a_local_change() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let base_start =
        (now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS)).trunc_subsecs(WHOLE_SECOND_DIGITS);
    let base_end = base_start + Duration::hours(CHUNK_DURATION_HOURS);

    let chunk_start = base_start + Duration::milliseconds(SUB_SECOND_LOCAL_DRIFT_MILLIS);
    let (_task_id, chunk_id) = insert_task_with_chunk(store.as_ref(), chunk_start, now);
    insert_synced_base(store.as_ref(), &chunk_id, "ev-local", base_start, now);

    let remote = make_remote_event("ev-local", base_start, base_end);
    let (counts, ops) = push_events(&store, now, vec![remote]);
    assert_noop(&ops, counts);
}

#[test]
fn remote_delete_removes_local_chunk_and_sync_base() {
    let (store, now, chunk_id) = store_with_synced_chunk("ev-gone");

    let sync = connected_sync(store.as_ref(), vec![]);
    run_cycle(&store, &sync, now).expect("sync_cycle ok");

    let chunk_after = store.get_chunk(&chunk_id).expect("get chunk");
    assert!(
        chunk_after.is_none(),
        "chunk must be deleted when remote removed the event"
    );

    // Sync base must be gone (cascaded via ON DELETE CASCADE).
    let bases = bases_from_window(
        store.as_ref(),
        now - Duration::days(LOOKBEHIND_WINDOW_DAYS),
        now,
    );
    assert!(bases.is_empty(), "sync base must cascade-delete with chunk");

    let ops = sync.get_recorded_sync_ops();
    assert!(
        ops.is_empty(),
        "no SyncOps for a remote-deleted chunk; got {ops:?}"
    );
}

/// Scheduler double that always fails — pins the error path of the
/// post-merge incremental reschedule.
struct FailingScheduler;

impl crate::traits::scheduling::Scheduler for FailingScheduler {
    fn schedule(
        &self,
        _input: crate::traits::scheduling::ScheduleInput,
    ) -> Result<crate::traits::scheduling::ScheduleResult, AppError> {
        Err(AppError::Internal("mock: scheduler failed".to_owned()))
    }
}

#[test]
fn reschedule_error_after_remote_delete_propagates() {
    let (store, now, chunk_id) = store_with_synced_chunk("ev-gone");

    let sync = connected_sync(store.as_ref(), vec![]);

    let err = run_cycle_with(&store, &sync, &FailingScheduler, now).unwrap_err();
    assert!(
        matches!(&err, AppError::Internal(msg) if msg.contains("scheduler failed")),
        "reschedule failure must propagate, got: {err:?}"
    );

    // The Step-2 local apply committed before the reschedule ran.
    assert!(
        store.get_chunk(&chunk_id).expect("get chunk").is_none(),
        "chunk deletion must have committed before the failed reschedule"
    );
}

#[test]
fn mass_delete_guard_aborts() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();

    for i in 0..MASS_DELETE_GUARD_CHUNK_COUNT {
        let start = now + Duration::hours(i64::from(i) + 1);
        let (_, chunk_id) = insert_task_with_chunk(store.as_ref(), start, now);
        insert_synced_base(store.as_ref(), &chunk_id, &format!("ev-{i}"), start, now);
    }

    // Remote returns no events → would delete every chunk.
    let sync = connected_sync(store.as_ref(), vec![]);
    let err = run_cycle(&store, &sync, now).unwrap_err();
    assert!(
        matches!(&err, AppError::CalendarSync(msg) if msg.contains("mass delete guard")),
        "expected mass delete guard error, got: {err:?}"
    );
}

#[test]
fn honors_valid_remote_move() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let (_task_id, chunk_id, _, _) = seed_synced_chunk(store.as_ref(), "ev-move", now);

    let new_start = now + Duration::hours(MOVED_START_OFFSET_HOURS);
    let new_end = new_start + Duration::hours(CHUNK_DURATION_HOURS);
    let remote = make_remote_event("ev-move", new_start, new_end);
    let sync = connected_sync(store.as_ref(), vec![remote]);
    run_cycle(&store, &sync, now).expect("sync_cycle ok");

    let ops = sync.get_recorded_sync_ops();
    assert!(
        ops.is_empty(),
        "no ops for accepted remote move; got {ops:?}"
    );

    let chunk = store.get_chunk(&chunk_id).expect("get chunk").unwrap();
    assert_eq!(chunk.start_time, new_start, "chunk start must be updated");
    assert_eq!(chunk.end_time, new_end, "chunk end must be updated");
    assert!(chunk.is_fixed, "chunk must be pinned after remote move");

    assert_single_base_times(store.as_ref(), now, new_start, new_end);
}

#[test]
fn remote_delete_of_both_chunks_same_task_deletes_both() {
    let TwoChunkTask {
        store,
        now,
        chunk1,
        chunk2,
        start1,
        start2,
    } = two_chunk_task();
    insert_synced_base(store.as_ref(), &chunk1, "ev-1", start1, now);
    insert_synced_base(store.as_ref(), &chunk2, "ev-2", start2, now);

    // Remote deleted both events (2 of 2 stays under the max(5, n/2) guard).
    let sync = connected_sync(store.as_ref(), vec![]);
    run_cycle(&store, &sync, now).expect("sync_cycle ok");

    assert!(
        store.get_chunk(&chunk1).expect("get chunk1").is_none(),
        "chunk1 must be deleted"
    );
    assert!(
        store.get_chunk(&chunk2).expect("get chunk2").is_none(),
        "chunk2 must be deleted"
    );
}

#[test]
fn accepts_two_remote_moves_on_same_task() {
    let TwoChunkTask {
        store,
        now,
        chunk1,
        chunk2,
        start1,
        start2,
    } = two_chunk_task();
    // Bases must carry the multi-chunk descriptions or the content-changed
    // comparison would route to case G (app wins) instead of accepting the move.
    let task_id = store
        .get_chunk(&chunk1)
        .expect("get chunk1")
        .unwrap()
        .task_id;
    let task = store.get_task(&task_id).expect("get task").unwrap();
    for (index, (chunk_id, event_id, start)) in
        [(&chunk1, "ev-1", start1), (&chunk2, "ev-2", start2)]
            .into_iter()
            .enumerate()
    {
        insert_sync_base(
            store.as_ref(),
            chunk_id,
            event_id,
            start,
            start + Duration::hours(CHUNK_DURATION_HOURS),
            &super::make_chunk_description(&task, index, TWO_CHUNK_TASK_CHUNK_COUNT),
            now,
        );
    }

    // Remote moved both events forward (still before the deadline).
    let moved1 = start1 + Duration::minutes(REMOTE_MOVE_MINUTES);
    let moved2 = start2 + Duration::minutes(REMOTE_MOVE_MINUTES);
    let sync = connected_sync(
        store.as_ref(),
        vec![
            make_remote_event(
                "ev-1",
                moved1,
                moved1 + Duration::hours(CHUNK_DURATION_HOURS),
            ),
            make_remote_event(
                "ev-2",
                moved2,
                moved2 + Duration::hours(CHUNK_DURATION_HOURS),
            ),
        ],
    );
    run_cycle(&store, &sync, now).expect("sync_cycle ok");

    let ops = sync.get_recorded_sync_ops();
    assert!(ops.is_empty(), "no ops for accepted moves; got {ops:?}");

    let c1 = store.get_chunk(&chunk1).expect("get chunk1").unwrap();
    assert_eq!(c1.start_time, moved1);
    assert!(c1.is_fixed, "chunk1 must be pinned");
    let c2 = store.get_chunk(&chunk2).expect("get chunk2").unwrap();
    assert_eq!(c2.start_time, moved2);
    assert!(c2.is_fixed, "chunk2 must be pinned");
}

#[test_case::test_case(true ; "title_changed")]
#[test_case::test_case(false ; "description_changed")]
fn content_change_triggers_update_op(change_title: bool) {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let (task_id, _chunk_id, start, end) = seed_synced_chunk(store.as_ref(), "ev-1", now);

    // Change content only — times stay equal to the base.
    let mut task = store.get_task(&task_id).expect("get task").unwrap();
    if change_title {
        task.title = "Renamed task".to_owned();
    } else {
        task.description = Some("New notes".to_owned());
    }
    store.update_task(&task).expect("update task");

    let remote = make_remote_event("ev-1", start, end);
    let ops = run_cycle_one_remote(&store, now, remote);
    assert_eq!(ops.len(), 1, "content change must issue one Update");
    match &ops[0] {
        crate::traits::calendar_sync::SyncOp::Update { event_id, payload } => {
            assert_eq!(event_id, "ev-1");
            if change_title {
                assert_eq!(payload.title, "Renamed task");
            } else {
                assert!(
                    payload.description.contains("New notes"),
                    "description must carry the new notes: {}",
                    payload.description
                );
            }
        }
        other => panic!("expected Update, got {other:?}"),
    }

    let bases = bases_in_next_month(store.as_ref(), now);
    assert_eq!(bases.len(), 1);
    if change_title {
        assert_eq!(bases[0].synced_title, "Renamed task");
    } else {
        assert!(bases[0].synced_description.contains("New notes"));
    }
}

#[test]
fn reverts_invalid_remote_move_past_deadline() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let original_start = now + Duration::minutes(ORIGINAL_START_OFFSET_MINUTES);
    let original_end = original_start + Duration::hours(CHUNK_DURATION_HOURS);

    let (task_id, chunk_id) = insert_task_with_chunk(store.as_ref(), original_start, now);

    let mut task = store.get_task(&task_id).expect("get task").unwrap();
    task.deadline = Some(original_end);
    store.update_task(&task).expect("update task");

    insert_synced_base(store.as_ref(), &chunk_id, "ev-revert", original_start, now);

    let bad_end = original_end + Duration::hours(DEADLINE_OVERSHOOT_HOURS);
    let remote = make_remote_event("ev-revert", original_start, bad_end);
    let ops = run_cycle_one_remote(&store, now, remote);
    assert_eq!(ops.len(), 1, "must revert with an Update op");
    assert!(
        matches!(&ops[0], crate::traits::calendar_sync::SyncOp::Update { event_id, payload }
            if event_id == "ev-revert"
            && payload.start == original_start
            && payload.end == original_end),
        "Update op must restore original times; got {ops:?}"
    );
}

#[test]
fn conflict_app_wins() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();

    let base_start = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);

    let local_start = now + Duration::minutes(LOCAL_CONFLICT_START_OFFSET_MINUTES);
    let local_end = local_start + Duration::hours(CHUNK_DURATION_HOURS);

    let (_, chunk_id) = insert_task_with_chunk(store.as_ref(), local_start, now);
    let mut chunk = store.get_chunk(&chunk_id).expect("get chunk").unwrap();
    chunk.updated_at = now + Duration::seconds(LOCAL_EDIT_BUMP_SECONDS);
    store.update_chunk(&chunk).expect("update chunk");

    insert_synced_base(store.as_ref(), &chunk_id, "ev-conflict", base_start, now);

    let remote_start = base_start + Duration::minutes(REMOTE_CONFLICT_START_OFFSET_MINUTES);
    let remote_end = remote_start + Duration::hours(CHUNK_DURATION_HOURS);
    let remote = make_remote_event("ev-conflict", remote_start, remote_end);
    let ops = run_cycle_one_remote(&store, now, remote);
    assert_eq!(ops.len(), 1, "must issue exactly one Update op");
    assert!(
        matches!(&ops[0], crate::traits::calendar_sync::SyncOp::Update { payload, .. }
            if payload.start == local_start && payload.end == local_end),
        "Update must carry local (app) times; got {ops:?}"
    );
}

#[test]
fn orphaned_remote_event_deleted() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let start = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);
    let end = start + Duration::hours(CHUNK_DURATION_HOURS);

    // No local chunks, no sync bases — but remote has one app-owned event.
    let remote = make_remote_event("ev-orphan", start, end);
    let (counts, ops) = push_events(&store, now, vec![remote]);
    assert_eq!(ops.len(), 1, "must issue exactly one Delete op");
    assert!(
        matches!(&ops[0], crate::traits::calendar_sync::SyncOp::Delete { event_id } if event_id == "ev-orphan"),
        "must delete the orphaned remote event"
    );
    assert_eq!(
        counts,
        PushCounts {
            created: 0,
            updated: 0,
            deleted: 1
        },
        "returned counts must reflect the single Delete"
    );
}

#[test]
fn ensure_calendar_error_propagates() {
    // No calendar_id in google_auth → triggers ensure_app_calendar.
    let (store, now) = store_with_no_calendar_id();

    let sync = connected_mock().with_ensure_calendar_error();
    let err = run_cycle(&store, &sync, now).unwrap_err();
    assert!(
        matches!(err, AppError::CalendarSync(_)),
        "expected CalendarSync error from ensure_app_calendar, got: {err:?}"
    );
}

#[test]
fn stores_calendar_id_when_none_present() {
    let (store, now) = store_with_no_calendar_id();

    let sync = connected_mock().with_app_calendar("new-cal-id", vec![]);
    run_cycle(&store, &sync, now).expect("sync_cycle ok");

    let auth = store
        .get_google_auth()
        .expect("get google auth")
        .expect("auth row must exist");
    assert_eq!(
        auth.calendar_id,
        Some("new-cal-id".to_owned()),
        "calendar_id must be stored after ensure_app_calendar"
    );
}

#[test]
fn execute_sync_ops_error_propagates() {
    let store = Arc::new(SqliteStore::new_in_memory());
    let now = test_now();
    let chunk_start = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);

    insert_task_with_chunk(store.as_ref(), chunk_start, now);

    let sync = connected_sync(store.as_ref(), vec![]).with_execute_ops_error("provider boom");
    let err = run_cycle(&store, &sync, now).unwrap_err();
    assert!(
        matches!(err, crate::error::AppError::CalendarSync(_)),
        "expected CalendarSync error from execute_sync_ops, got: {err:?}"
    );
}

#[test_case::test_case(None, "Après Work" ; "no_description")]
#[test_case::test_case(Some("Do laundry"), "Après Work\n\nDo laundry" ; "with_description")]
#[test_case::test_case(Some("   "), "Après Work" ; "whitespace_only_acts_as_none")]
fn make_chunk_description_single_chunk(description: Option<&str>, expected: &str) {
    let task = crate::domain::models::Task {
        description: description.map(str::to_owned),
        ..crate::domain::models::Task::test_default()
    };
    let desc = super::make_chunk_description(&task, 0, SINGLE_CHUNK_TASK_CHUNK_COUNT);
    assert_eq!(desc, expected);
}

#[test]
fn make_chunk_description_multi_chunk_with_description() {
    let task = crate::domain::models::Task {
        description: Some("Long project".to_owned()),
        ..crate::domain::models::Task::test_default()
    };
    let desc = super::make_chunk_description(&task, 1, THREE_CHUNK_TASK_CHUNK_COUNT);
    assert_eq!(desc, "Part 2 of 3 — Après Work\n\nLong project");
}

#[test]
fn upsert_chunk_sync_base_no_ops_when_owning_task_missing() {
    // Defensive guard: a chunk whose owning task row is gone (an FK-impossible
    // state) is skipped, leaving no sync base.
    let store = SqliteStore::new_in_memory();
    let now = test_now();
    let start = now + Duration::hours(FIRST_CHUNK_OFFSET_HOURS);
    let orphan = scheduled_chunk("orphan-chunk", "no-such-task", start, now);

    super::upsert_chunk_sync_base(&store, &orphan, "ev-orphan", None, now)
        .expect("missing task must no-op, not error");

    assert!(
        bases_in_next_month(&store, now).is_empty(),
        "no sync base may be written when the owning task is missing"
    );
}
