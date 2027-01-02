// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Shared fixtures and tests of the `SqliteStore` constructor, transaction guard, and snapshot
//! method.
//! Entity-specific tests live in the sibling modules.

mod chunk;
mod comment;
mod config_busy;
mod external_event_single;
mod schedule;
mod sync_state;
mod task;
mod template;
mod tx;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc, Weekday};

use crate::test_support::{default_schedule_id, fixture_base};

use crate::db::sqlite::SqliteStore;
use crate::domain::cadence::Cadence;
use crate::domain::enums::ChunkStatus;
use crate::domain::models::{
    Chunk, ExternalEventRecord, RecurringTemplate, Schedule, ScheduleWindow, Task,
};
use crate::error::AppError;
use crate::traits::storage::{Store, TaskStore};

const FIXTURE_TASK_DEADLINE: &str = "2026-04-01T23:59:59Z";
const FIXTURE_TASK_EXPIRE_AT: &str = "2026-05-01T12:00:00Z";
const FIXTURE_TEMPLATE_DURATION_MINUTES: i64 = 30;
const FIXTURE_TEMPLATE_UPDATE_HOURS: i64 = 1;
const WORK_START_HOUR: u32 = 9;
const WORK_END_HOUR: u32 = 17;
const EVENING_START_HOUR: u32 = 18;
const EVENING_END_HOUR: u32 = 22;
const EVENT_YEAR: i32 = 2026;
const EVENT_MONTH: u32 = 3;
const EVENT_DAY: u32 = 13;

/// Parses a fixture string as an RFC 3339 instant in UTC.
/// Panics when the text is not RFC 3339.
fn fixture_instant(rfc3339: &str) -> DateTime<Utc> {
    rfc3339.parse().expect("RFC3339 fixture")
}

/// Builds an unsaved task with a new random id, the fixture deadline and expiry, and the default
/// schedule.
/// Panics when the store has no default schedule.
fn make_test_task(store: &SqliteStore) -> Task {
    let schedule_id = default_schedule_id(store);

    Task {
        id: uuid::Uuid::new_v4().to_string(),
        title: "Test task".to_owned(),
        description: Some("A test task description".to_owned()),
        deadline: Some(fixture_instant(FIXTURE_TASK_DEADLINE)),
        expire_at: Some(fixture_instant(FIXTURE_TASK_EXPIRE_AT)),
        schedule_id,
        ..Task::test_default()
    }
}

/// Stores a test task with the given labels and returns it.
/// Panics when the task cannot be stored.
fn create_labeled_task(store: &SqliteStore, labels: &[&str]) -> Task {
    let mut task = make_test_task(store);
    task.labels = labels.iter().map(|s| (*s).to_owned()).collect();
    store.create_task(&task).expect("create labeled task");
    task
}

const FIXTURE_CHUNK_DURATION_MINUTES: i64 = 60;

/// Builds an unsaved chunk for `task_id`, starting at the fixture base time and lasting
/// `FIXTURE_CHUNK_DURATION_MINUTES`. The status is Scheduled and the chunk is not fixed.
fn make_chunk_for_task(task_id: &str) -> Chunk {
    let now = fixture_base();
    Chunk {
        id: uuid::Uuid::new_v4().to_string(),
        task_id: task_id.to_owned(),
        start_time: now,
        end_time: now + Duration::minutes(FIXTURE_CHUNK_DURATION_MINUTES),
        status: ChunkStatus::Scheduled,
        is_fixed: false,
        logged_minutes: None,
        completed_at: None,
        google_event_id: None,
        created_at: now,
        updated_at: now,
    }
}

/// Stores a new parent task and returns a chunk for it.
/// Panics when the parent task cannot be stored.
fn make_chunk_with_stored_task(store: &SqliteStore) -> Chunk {
    let task = make_test_task(store);
    store.create_task(&task).expect("create parent task");
    make_chunk_for_task(&task.id)
}

/// Builds an unsaved schedule that is not the default, with a Monday work window and a
/// Wednesday evening window.
/// Panics when a window hour is not a valid time.
fn make_test_schedule() -> Schedule {
    let schedule_id = uuid::Uuid::new_v4().to_string();
    let now = fixture_base();
    Schedule {
        id: schedule_id.clone(),
        name: "Test Schedule".to_owned(),
        is_default: false,
        windows: vec![
            ScheduleWindow {
                id: uuid::Uuid::new_v4().to_string(),
                schedule_id: schedule_id.clone(),
                day_of_week: Weekday::Mon,
                start_time: NaiveTime::from_hms_opt(WORK_START_HOUR, 0, 0).unwrap(),
                end_time: NaiveTime::from_hms_opt(WORK_END_HOUR, 0, 0).unwrap(),
            },
            ScheduleWindow {
                id: uuid::Uuid::new_v4().to_string(),
                schedule_id,
                day_of_week: Weekday::Wed,
                start_time: NaiveTime::from_hms_opt(EVENING_START_HOUR, 0, 0).unwrap(),
                end_time: NaiveTime::from_hms_opt(EVENING_END_HOUR, 0, 0).unwrap(),
            },
        ],
        created_at: now,
        updated_at: now,
    }
}

/// Builds an unsaved weekly template on Monday and Wednesday with the fixture duration.
/// `updated_at` is one fixture update interval after `created_at`.
/// Panics when the store has no default schedule.
fn make_test_template(store: &SqliteStore) -> RecurringTemplate {
    let schedule_id = default_schedule_id(store);
    let created_at = fixture_base();
    let updated_at = created_at + Duration::hours(FIXTURE_TEMPLATE_UPDATE_HOURS);

    RecurringTemplate {
        id: uuid::Uuid::new_v4().to_string(),
        title: "Test Template".to_owned(),
        description: Some("A test template".to_owned()),
        duration_minutes: FIXTURE_TEMPLATE_DURATION_MINUTES,
        cadence: Cadence::weekly(vec![Weekday::Mon, Weekday::Wed]),
        schedule_id,
        created_at,
        updated_at,
        ..RecurringTemplate::test_default()
    }
}

/// Builds an external event on the fixed event date, from `start_hour` to `end_hour` in UTC.
/// Panics when the date or an hour is not valid. The event is busy, not declined, and not
/// all-day.
fn make_external_event(
    event_id: &str,
    calendar_id: &str,
    start_hour: u32,
    end_hour: u32,
) -> ExternalEventRecord {
    let date = NaiveDate::from_ymd_opt(EVENT_YEAR, EVENT_MONTH, EVENT_DAY).expect("event date");
    let at = |hour| date.and_hms_opt(hour, 0, 0).expect("event hour").and_utc();
    ExternalEventRecord {
        id: uuid::Uuid::new_v4().to_string(),
        calendar_id: calendar_id.to_owned(),
        event_id: event_id.to_owned(),
        title: format!("Event {event_id}"),
        description: None,
        start_time: at(start_hour),
        end_time: at(end_hour),
        busy: true,
        declined: false,
        all_day: false,
        updated_at: date.and_time(NaiveTime::MIN).and_utc(),
    }
}

#[test]
fn wal_mode_enabled() {
    // WAL is only meaningful for file-backed databases; in-memory uses
    // "memory" journal mode.
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("test.db");
    let store = SqliteStore::new(path.to_str().expect("path to str")).expect("open store");

    let conn = store.conn.lock().expect("lock");
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("query journal_mode");
    assert_eq!(mode, "wal");
}

const FK_PRAGMA_ON: i64 = 1;

#[test]
fn foreign_keys_enabled() {
    let store = SqliteStore::new_in_memory();
    let conn = store.conn.lock().expect("lock");
    let fk: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("query foreign_keys");
    assert_eq!(fk, FK_PRAGMA_ON);
}

#[test]
fn vacuum_into_is_refused_inside_a_transaction() {
    // `VACUUM INTO` cannot run inside an open transaction, so the trait's
    // default implementation (which `TxStore` inherits) must refuse.
    let store = SqliteStore::new_in_memory();
    let dir = tempfile::tempdir().expect("create temp dir");
    let dest = dir.path().join("snapshot.db");
    store
        .with_tx(&mut |tx| {
            let err = tx.vacuum_into(&dest).expect_err("must refuse in a tx");
            assert!(
                matches!(&err, AppError::Database(m) if m.contains("not supported")),
                "got: {err}"
            );
            Ok(())
        })
        .expect("tx itself succeeds");
}

#[cfg(unix)]
#[test]
fn vacuum_into_rejects_a_non_utf8_destination() {
    use std::os::unix::ffi::OsStrExt as _;
    let store = SqliteStore::new_in_memory();
    let dest = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"\xff\xfe-snapshot"));
    let err = store.vacuum_into(&dest).expect_err("must reject");
    assert!(
        matches!(&err, AppError::Database(m) if m.contains("invalid UTF-8")),
        "got: {err}"
    );
}
