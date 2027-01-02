// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Duration, Utc};
use test_case::test_case;

use super::{create_task, delete_task, get_task, update_task};
use crate::domain::enums::{Priority, TaskStatus};
use crate::domain::inputs::{CreateTaskInput, UpdateTaskInput};
use crate::domain::models::{Schedule, Task};
use crate::error::AppError;
use crate::services::task::test_helpers::{make_completed_chunk, make_scheduled_chunk, make_task};
use crate::test_support::{
    default_schedule_id, schedule_with_window, seed_chunk, seed_task, test_now, test_store, utc,
};
use crate::traits::storage::{ChunkStore, ScheduleStore, Store, TaskStore};

fn recurring_start() -> DateTime<Utc> {
    utc(2026, 3, 2, 0, 0)
}

fn recurring_mid_window() -> DateTime<Utc> {
    utc(2026, 3, 5, 12, 0)
}

fn recurring_expiry() -> DateTime<Utc> {
    utc(2026, 3, 9, 23, 59)
}

fn recurring_first_deadline() -> DateTime<Utc> {
    utc(2026, 3, 2, 23, 59)
}

fn recurring_day_after_start() -> DateTime<Utc> {
    recurring_start() + Duration::days(1)
}

fn recurring_before_start() -> DateTime<Utc> {
    recurring_start() - Duration::days(1)
}

fn recurring_after_expiry() -> DateTime<Utc> {
    recurring_expiry() + Duration::days(1)
}

fn window_start() -> DateTime<Utc> {
    utc(2026, 6, 1, 0, 0)
}

fn window_end() -> DateTime<Utc> {
    utc(2026, 6, 10, 0, 0)
}

fn after_window_end() -> DateTime<Utc> {
    utc(2026, 6, 15, 0, 0)
}

fn before_window_start() -> DateTime<Utc> {
    utc(2026, 5, 1, 0, 0)
}

fn early_date() -> DateTime<Utc> {
    utc(2026, 1, 1, 0, 0)
}

fn late_date() -> DateTime<Utc> {
    utc(2026, 9, 1, 0, 0)
}

const DEFAULT_MIN_CHUNK_MINUTES: i64 = 30;
const TEST_DURATION_MINUTES: i64 = 60;
const WINDOW_FITS_MIN_CHUNK_MINUTES: i64 = 60;
const MIN_CHUNK_OVERRIDE_MINUTES: i64 = 60;
const LONG_DURATION_MINUTES: i64 = 120;
const TINY_WINDOW_MINUTES: i64 = 25;
const SHORT_DURATION_MINUTES: i64 = 25;
const SMALL_WINDOW_MINUTES: i64 = 50;
const MICRO_WINDOW_MINUTES: i64 = 19;
const BELOW_MIN_CHUNK_MINUTES: i64 = 20;
const BELOW_LOGGED_FLOOR_MINUTES: i64 = 29;

fn stamp_now() -> DateTime<Utc> {
    utc(2026, 5, 15, 10, 0)
}

fn valid_create_input() -> CreateTaskInput {
    CreateTaskInput {
        title: "Read a book".to_owned(),
        description: Some("Chapter 1".to_owned()),
        ..CreateTaskInput::test_default()
    }
}

fn empty_update_input() -> UpdateTaskInput {
    UpdateTaskInput::default()
}

/// Shared by tests that only check the transition succeeded, not side effects.
fn assert_status_transition_succeeds(store: &dyn Store, target: TaskStatus) -> Task {
    let mut input = empty_update_input();
    input.status = Some(target);
    let updated =
        update_task(store, "task-1", input, test_now()).expect("transition should succeed");
    assert_eq!(updated.status, target);
    updated
}

#[test]
fn create_task_happy_path() {
    let store = test_store();
    let input = valid_create_input();
    let task = create_task(&store, input, test_now()).expect("should succeed");

    assert_eq!(task.title, "Read a book");
    assert_eq!(task.description, Some("Chapter 1".to_owned()));
    assert_eq!(task.duration_minutes, TEST_DURATION_MINUTES);
    assert_eq!(task.time_logged_minutes, 0);
    assert_eq!(task.priority, Priority::Medium);
    assert_eq!(task.status, TaskStatus::Pending);
    assert_eq!(task.min_chunk_minutes, DEFAULT_MIN_CHUNK_MINUTES);
    assert!(!task.no_split);
    assert_eq!(task.labels, [] as [String; 0]);
    assert!(task.recurring_template_id.is_none());
    assert!(task.deadline.is_some());

    assert!(store.get_task(&task.id).unwrap().is_some());
}

#[test_case(BELOW_MIN_CHUNK_MINUTES, Some(DEFAULT_MIN_CHUNK_MINUTES), true  ; "duration below min_chunk")]
#[test_case(DEFAULT_MIN_CHUNK_MINUTES, Some(DEFAULT_MIN_CHUNK_MINUTES), true  ; "duration equals min_chunk")]
#[test_case(TEST_DURATION_MINUTES, Some(DEFAULT_MIN_CHUNK_MINUTES), false ; "duration above min_chunk")]
#[test_case(SHORT_DURATION_MINUTES, None,     true  ; "duration below default min_chunk")]
#[test_case(DEFAULT_MIN_CHUNK_MINUTES, None,     true  ; "duration equals default min_chunk")]
#[test_case(TEST_DURATION_MINUTES, None,     false ; "duration above default min_chunk")]
fn create_task_auto_no_split(duration: i64, min_chunk: Option<i64>, expected_no_split: bool) {
    let store = test_store();
    let mut input = valid_create_input();
    input.duration_minutes = duration;
    input.min_chunk_minutes = min_chunk;
    input.no_split = Some(false); // explicitly false, should be overridden when applicable
    let task = create_task(&store, input, test_now()).expect("should succeed");
    assert_eq!(task.no_split, expected_no_split);
}

#[test]
fn create_task_no_auto_no_split_respects_true() {
    let store = test_store();
    let mut input = valid_create_input();
    input.duration_minutes = LONG_DURATION_MINUTES;
    input.min_chunk_minutes = Some(DEFAULT_MIN_CHUNK_MINUTES);
    input.no_split = Some(true);
    let task = create_task(&store, input, test_now()).expect("should succeed");
    assert!(task.no_split);
}

#[test]
fn create_task_validation_error() {
    let store = test_store();
    let mut input = valid_create_input();
    input.duration_minutes = 0;
    let result = create_task(&store, input, test_now());
    assert!(matches!(result, Err(AppError::Validation(_))));
}

#[test]
fn create_task_uses_default_schedule() {
    let store = test_store();
    let input = valid_create_input();
    let task = create_task(&store, input, test_now()).expect("should succeed");
    assert_eq!(task.schedule_id, default_schedule_id(&store));
}

#[test]
fn create_task_with_explicit_schedule() {
    let store = test_store();
    // Needs a window ≥ min_chunk (30 min default) for the splittable task.
    store
        .create_schedule(&schedule_with_window(
            "my-custom-schedule",
            WINDOW_FITS_MIN_CHUNK_MINUTES,
        ))
        .expect("seed schedule");
    let mut input = valid_create_input();
    input.schedule_id = Some("my-custom-schedule".to_owned());
    let task = create_task(&store, input, test_now()).expect("should succeed");
    assert_eq!(task.schedule_id, "my-custom-schedule");
}

#[test]
fn create_task_with_labels() {
    let store = test_store();
    let mut input = valid_create_input();
    input.labels = Some(vec!["urgent".to_owned(), "reading".to_owned()]);
    let task = create_task(&store, input, test_now()).expect("should succeed");
    assert_eq!(task.labels, vec!["urgent", "reading"]);
}

#[test]
fn create_task_with_status_backlog() {
    let store = test_store();
    let mut input = valid_create_input();
    input.status = Some(TaskStatus::Backlog);
    let task = create_task(&store, input, test_now()).expect("should succeed");
    assert_eq!(task.status, TaskStatus::Backlog);
}

#[test]
fn create_task_rejects_splittable_min_chunk_exceeds_largest_window() {
    let store = test_store();
    store
        .create_schedule(&schedule_with_window("tiny-sched", TINY_WINDOW_MINUTES))
        .expect("seed schedule");
    let mut input = valid_create_input();
    input.schedule_id = Some("tiny-sched".to_owned());
    input.min_chunk_minutes = Some(DEFAULT_MIN_CHUNK_MINUTES);
    input.duration_minutes = LONG_DURATION_MINUTES;
    let result = create_task(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn create_task_rejects_no_split_duration_exceeds_largest_window() {
    let store = test_store();
    store
        .create_schedule(&schedule_with_window("small-sched", SMALL_WINDOW_MINUTES))
        .expect("seed schedule");
    let mut input = valid_create_input();
    input.schedule_id = Some("small-sched".to_owned());
    input.duration_minutes = TEST_DURATION_MINUTES;
    input.no_split = Some(true);
    let result = create_task(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn create_task_rejects_auto_no_split_duration_exceeds_largest_window() {
    let store = test_store();
    // Auto-no-split applies when duration is at most min_chunk.
    store
        .create_schedule(&schedule_with_window("micro-sched", MICRO_WINDOW_MINUTES))
        .expect("seed schedule");
    let mut input = valid_create_input();
    input.schedule_id = Some("micro-sched".to_owned());
    input.duration_minutes = BELOW_MIN_CHUNK_MINUTES;
    input.min_chunk_minutes = Some(DEFAULT_MIN_CHUNK_MINUTES);
    input.no_split = Some(false);
    let result = create_task(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn create_task_bogus_explicit_schedule_id_returns_not_found() {
    let store = test_store();
    let mut input = valid_create_input();
    input.schedule_id = Some("no-such-schedule".to_owned());
    let result = create_task(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound for bogus schedule_id, got: {result:?}"
    );
}

#[test]
fn get_task_found() {
    let store = test_store();
    let original = make_task("task-1");
    seed_task(&store, &original);

    let task = get_task(&store, "task-1").expect("should succeed");
    assert_eq!(task.id, "task-1");
    assert_eq!(task.title, "Test task");
}

#[test]
fn get_task_not_found() {
    let store = test_store();
    let result = get_task(&store, "nonexistent");
    assert!(
        matches!(
            result,
            Err(AppError::NotFound { ref entity, ref id })
            if entity == "Task" && id == "nonexistent"
        ),
        "expected NotFound, got: {result:?}"
    );
}

#[test]
fn update_task_happy_path() {
    let store = test_store();
    let original = make_task("task-1");
    seed_task(&store, &original);

    let mut input = empty_update_input();
    input.title = Some("Updated title".to_owned());
    input.priority = Some(Priority::High);

    let updated = update_task(&store, "task-1", input, test_now()).expect("should succeed");
    assert_eq!(updated.title, "Updated title");
    assert_eq!(updated.priority, Priority::High);
    assert!(updated.updated_at >= original.updated_at);
}

#[test]
fn update_task_duration_floor() {
    let store = test_store();
    let mut task = make_task("task-1");
    task.time_logged_minutes = DEFAULT_MIN_CHUNK_MINUTES;
    seed_task(&store, &task);

    let mut input = empty_update_input();
    input.duration_minutes = Some(BELOW_LOGGED_FLOOR_MINUTES);

    let result = update_task(&store, "task-1", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(ref msg)) if msg.contains("time_logged_minutes")),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn update_task_duration_floor_exact() {
    let store = test_store();
    let mut task = make_task("task-1");
    task.time_logged_minutes = DEFAULT_MIN_CHUNK_MINUTES;
    seed_task(&store, &task);

    let mut input = empty_update_input();
    input.duration_minutes = Some(DEFAULT_MIN_CHUNK_MINUTES);

    let updated = update_task(&store, "task-1", input, test_now()).expect("should succeed");
    assert_eq!(updated.duration_minutes, DEFAULT_MIN_CHUNK_MINUTES);
}

#[test]
fn update_task_partial_patch() {
    let store = test_store();
    let mut original = make_task("task-1");
    original.title = "Original title".to_owned();
    original.description = Some("Original desc".to_owned());
    original.priority = Priority::Low;
    original.labels = vec!["label1".to_owned()];
    seed_task(&store, &original);

    let mut input = empty_update_input();
    input.title = Some("New title".to_owned());

    let updated = update_task(&store, "task-1", input, test_now()).expect("should succeed");
    assert_eq!(updated.title, "New title");
    assert_eq!(updated.description, Some("Original desc".to_owned()));
    assert_eq!(updated.priority, Priority::Low);
    assert_eq!(updated.labels, vec!["label1"]);
    assert_eq!(updated.duration_minutes, original.duration_minutes);
}

#[test]
fn update_task_clear_description() {
    let store = test_store();
    let mut original = make_task("task-1");
    original.description = Some("Has a description".to_owned());
    seed_task(&store, &original);

    let mut input = empty_update_input();
    input.description = Some(None);

    let updated = update_task(&store, "task-1", input, test_now()).expect("should succeed");
    assert_eq!(updated.description, None);
}

#[test]
fn update_task_not_found() {
    let store = test_store();
    let input = empty_update_input();
    let result = update_task(&store, "nonexistent", input, test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound, got: {result:?}"
    );
}

#[test]
fn update_task_validation_error() {
    let store = test_store();
    let original = make_task("task-1");
    seed_task(&store, &original);

    let mut input = empty_update_input();
    input.duration_minutes = Some(0);

    let result = update_task(&store, "task-1", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn update_task_rejects_raising_min_chunk_beyond_largest_window() {
    let store = test_store();
    store
        .create_schedule(&schedule_with_window("sched-small", SMALL_WINDOW_MINUTES))
        .expect("seed schedule");
    let task = Task {
        id: "task-cap1".to_owned(),
        duration_minutes: LONG_DURATION_MINUTES,
        min_chunk_minutes: DEFAULT_MIN_CHUNK_MINUTES,
        no_split: false,
        schedule_id: "sched-small".to_owned(),
        ..Task::test_default()
    };
    store.create_task(&task).expect("seed task");

    let mut input = empty_update_input();
    input.min_chunk_minutes = Some(MIN_CHUNK_OVERRIDE_MINUTES);
    let result = update_task(&store, "task-cap1", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn update_task_rejects_schedule_reassignment_that_makes_task_unfit() {
    let store = test_store();
    store
        .create_schedule(&schedule_with_window("big-sched", LONG_DURATION_MINUTES))
        .expect("seed big-sched");
    store
        .create_schedule(&schedule_with_window("small-sched", TINY_WINDOW_MINUTES))
        .expect("seed small-sched");

    let task = Task {
        id: "task-cap2".to_owned(),
        duration_minutes: LONG_DURATION_MINUTES,
        min_chunk_minutes: DEFAULT_MIN_CHUNK_MINUTES,
        no_split: false,
        schedule_id: "big-sched".to_owned(),
        ..Task::test_default()
    };
    store.create_task(&task).expect("seed task");

    let mut input = empty_update_input();
    input.schedule_id = Some("small-sched".to_owned());
    let result = update_task(&store, "task-cap2", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn update_task_rejects_no_split_toggle_when_duration_does_not_fit() {
    let store = test_store();
    store
        .create_schedule(&schedule_with_window("sched-small-b", SMALL_WINDOW_MINUTES))
        .expect("seed schedule");
    let task = Task {
        id: "task-cap3".to_owned(),
        duration_minutes: TEST_DURATION_MINUTES,
        min_chunk_minutes: DEFAULT_MIN_CHUNK_MINUTES,
        no_split: false,
        schedule_id: "sched-small-b".to_owned(),
        ..Task::test_default()
    };
    store.create_task(&task).expect("seed task");

    let mut input = empty_update_input();
    input.no_split = Some(true);
    let result = update_task(&store, "task-cap3", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test_case(TaskStatus::Completed ; "completed")]
#[test_case(TaskStatus::Cancelled ; "cancelled")]
fn update_task_terminal_task_cosmetic_edit_skips_capacity_validation(status: TaskStatus) {
    let store = test_store();
    // Window-less schedule → largest_window = 0; any task would fail if validated.
    store
        .create_schedule(&Schedule::test_default().with_id("zero-win-sched"))
        .expect("seed schedule");
    let task = Task {
        id: "task-done".to_owned(),
        status,
        duration_minutes: TEST_DURATION_MINUTES,
        min_chunk_minutes: DEFAULT_MIN_CHUNK_MINUTES,
        no_split: false,
        schedule_id: "zero-win-sched".to_owned(),
        ..Task::test_default()
    };
    // Bypass service: insert directly so capacity check is not run on create.
    store.create_task(&task).expect("seed terminal task");

    let mut input = empty_update_input();
    input.title = Some("Renamed".to_owned());
    let result = update_task(&store, "task-done", input, test_now());
    assert!(
        result.is_ok(),
        "cosmetic edit on terminal task must bypass capacity check: {result:?}"
    );
    assert_eq!(result.unwrap().title, "Renamed");
}

#[test]
fn update_task_terminal_task_bogus_schedule_reassignment_returns_not_found() {
    let store = test_store();
    let task = Task {
        id: "task-done-bogus".to_owned(),
        status: TaskStatus::Completed,
        ..Task::test_default()
    };
    seed_task(&store, &task);

    // Even though capacity validation is skipped for terminal tasks, the
    // schedule itself must still resolve: bogus reassignment → NotFound,
    // never a DB FK error.
    let mut input = empty_update_input();
    input.schedule_id = Some("no-such-schedule".to_owned());
    let result = update_task(&store, "task-done-bogus", input, test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound for bogus reassignment on terminal task, got: {result:?}"
    );
}

#[test]
fn update_task_bogus_schedule_reassignment_returns_not_found() {
    let store = test_store();
    seed_task(&store, &make_task("task-bogus-sched"));

    let mut input = empty_update_input();
    input.schedule_id = Some("nonexistent-schedule".to_owned());
    let result = update_task(&store, "task-bogus-sched", input, test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound for bogus schedule reassignment, got: {result:?}"
    );
}

fn recurring_instance(id: &str) -> Task {
    let base = make_task(id)
        .with_template("tmpl-x")
        .with_deadline(recurring_first_deadline())
        .with_expire_at(recurring_expiry());
    Task {
        start_date: Some(recurring_start()),
        ..base
    }
}

#[test]
fn update_task_rejects_start_date_change_on_recurring_instance() {
    let store = test_store();
    seed_task(&store, &recurring_instance("inst-1"));

    let mut input = empty_update_input();
    input.start_date = Some(Some(recurring_day_after_start()));

    let result = update_task(&store, "inst-1", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(ref m)) if m.contains("start_date cannot be changed")),
        "expected start_date Validation error, got: {result:?}"
    );
}

#[test]
fn update_task_allows_unchanged_start_date_on_recurring_instance() {
    // The edit form always re-sends start_date; the same value must be a no-op,
    // not a rejection.
    let store = test_store();
    seed_task(&store, &recurring_instance("inst-1"));

    let mut input = empty_update_input();
    input.start_date = Some(Some(recurring_start()));
    input.title = Some("Renamed".to_owned());

    let updated = update_task(&store, "inst-1", input, test_now()).expect("no-op start allowed");
    assert_eq!(updated.title, "Renamed");
}

#[test_case(recurring_before_start(), false ; "before start rejected")]
#[test_case(recurring_start(),   true  ; "exactly start allowed")]
#[test_case(recurring_mid_window(),  true  ; "within window allowed")]
#[test_case(recurring_expiry(), true  ; "exactly expiry allowed")]
#[test_case(recurring_after_expiry(), false ; "after expiry rejected")]
fn update_task_recurring_instance_deadline_bounds(deadline: DateTime<Utc>, ok: bool) {
    let store = test_store();
    seed_task(&store, &recurring_instance("inst-1"));

    let mut input = empty_update_input();
    input.deadline = Some(deadline);

    let result = update_task(&store, "inst-1", input, test_now());
    assert_eq!(result.is_ok(), ok, "deadline {deadline}: {result:?}");
    if ok {
        assert_eq!(result.expect("ok").deadline, Some(deadline));
    }
}

#[test]
fn update_task_allows_timing_changes_on_non_recurring_task() {
    // Non-recurring tasks have no cadence anchor, so start and deadline are
    // freely editable while start is at most deadline.
    let store = test_store();
    seed_task(&store, &make_task("task-1"));

    let mut input = empty_update_input();
    input.start_date = Some(Some(early_date()));
    input.deadline = Some(late_date());

    let updated = update_task(&store, "task-1", input, test_now()).expect("free timing edit");
    assert_eq!(updated.start_date, Some(early_date()));
    assert_eq!(updated.deadline, Some(late_date()));
}

#[test_case(TaskStatus::Backlog, TaskStatus::Pending, true  ; "backlog to pending allowed")]
#[test_case(TaskStatus::Pending, TaskStatus::Backlog, true  ; "pending to backlog allowed")]
#[test_case(TaskStatus::Scheduled, TaskStatus::Backlog, true ; "scheduled to backlog allowed")]
#[test_case(TaskStatus::Pending, TaskStatus::Scheduled, false ; "pending to scheduled rejected")]
#[test_case(TaskStatus::Backlog, TaskStatus::Cancelled, false ; "backlog to cancelled rejected")]
#[test_case(TaskStatus::Completed, TaskStatus::Pending, false ; "completed to pending rejected")]
fn update_task_status_transition(from: TaskStatus, to: TaskStatus, should_succeed: bool) {
    let store = test_store();
    let mut task = make_task("task-1");
    task.status = from;
    seed_task(&store, &task);

    let mut input = empty_update_input();
    input.status = Some(to);

    let result = update_task(&store, "task-1", input, test_now());
    if should_succeed {
        let updated = result.expect("transition should succeed");
        assert_eq!(updated.status, to);
    } else {
        assert!(
            matches!(result, Err(AppError::Validation(ref msg)) if msg.contains("not allowed")),
            "expected Validation error, got: {result:?}"
        );
    }
}

/// Leaving `Scheduled` for `Backlog` deletes auto chunks, because the scheduler
/// skips `Backlog` tasks and their chunks would stay as ghosts on the calendar.
/// Unlike `cancel_task` (lifecycle.rs), fixed and completed chunks are kept.
#[test]
fn update_task_scheduled_to_backlog_deletes_auto_chunks_only() {
    let store = test_store();
    let mut task = make_task("task-1");
    task.status = TaskStatus::Scheduled;
    seed_task(&store, &task);

    seed_chunk(
        &store,
        &make_scheduled_chunk("chunk-auto", "task-1", DEFAULT_MIN_CHUNK_MINUTES).with_fixed(false),
    );
    seed_chunk(
        &store,
        &make_scheduled_chunk("chunk-fixed", "task-1", DEFAULT_MIN_CHUNK_MINUTES).with_fixed(true),
    );
    seed_chunk(
        &store,
        &make_completed_chunk("chunk-completed", "task-1", DEFAULT_MIN_CHUNK_MINUTES),
    );

    assert_status_transition_succeeds(&store, TaskStatus::Backlog);

    assert!(
        store.get_chunk("chunk-auto").unwrap().is_none(),
        "auto (non-fixed, scheduled) chunk should be deleted"
    );
    assert!(
        store.get_chunk("chunk-fixed").unwrap().is_some(),
        "fixed chunk should be kept"
    );
    assert!(
        store.get_chunk("chunk-completed").unwrap().is_some(),
        "completed chunk should be kept as history"
    );
}

#[test]
fn update_task_pending_to_backlog_no_chunks_succeeds() {
    let store = test_store();
    let mut task = make_task("task-1");
    task.status = TaskStatus::Pending;
    seed_task(&store, &task);

    assert_status_transition_succeeds(&store, TaskStatus::Backlog);
}

#[test]
fn update_task_backlog_to_pending_leaves_chunks_untouched() {
    let store = test_store();
    let mut task = make_task("task-1");
    task.status = TaskStatus::Backlog;
    seed_task(&store, &task);
    seed_chunk(
        &store,
        &make_scheduled_chunk("chunk-auto", "task-1", DEFAULT_MIN_CHUNK_MINUTES).with_fixed(false),
    );

    assert_status_transition_succeeds(&store, TaskStatus::Pending);
    assert!(
        store.get_chunk("chunk-auto").unwrap().is_some(),
        "reverse transition (Backlog to Pending) must not delete any chunks"
    );
}

#[test]
fn create_task_rejects_start_after_deadline() {
    let store = test_store();
    let mut input = valid_create_input();
    input.deadline = window_start();
    input.start_date = Some(window_end()); // after deadline
    let result = create_task(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error for start > deadline, got: {result:?}"
    );
}

#[test_case(window_start(), window_end(), true  ; "start before deadline ok")]
#[test_case(window_start(), window_start(),  true  ; "start equals deadline ok")]
#[test_case(window_end(), window_start(), false ; "start after deadline fail")]
fn update_task_date_patch_both(start: DateTime<Utc>, deadline: DateTime<Utc>, ok: bool) {
    let store = test_store();
    seed_task(&store, &make_task("task-1"));
    let mut input = empty_update_input();
    input.start_date = Some(Some(start));
    input.deadline = Some(deadline);
    let result = update_task(&store, "task-1", input, test_now());
    assert_eq!(
        result.is_ok(),
        ok,
        "start={start}, deadline={deadline}: {result:?}"
    );
}

#[test_case(
    None, Some(window_end()),
    Some(Some(after_window_end())), None ;
    "start_date patch after existing deadline"
)]
#[test_case(
    Some(window_start()), Some(window_end()),
    None, Some(before_window_start()) ;
    "deadline patch before existing start_date"
)]
#[allow(clippy::option_option)] // UpdateTaskInput.start_date is Option<Option<T>>: None=no-patch, Some(None)=clear, Some(Some(v))=set
fn update_task_rejects_inconsistent_date_patch(
    task_start: Option<DateTime<Utc>>,
    task_deadline: Option<DateTime<Utc>>,
    input_start: Option<Option<DateTime<Utc>>>,
    input_deadline: Option<DateTime<Utc>>,
) {
    let store = test_store();
    let mut task = make_task("task-1");
    task.start_date = task_start;
    task.deadline = task_deadline;
    seed_task(&store, &task);

    let mut input = empty_update_input();
    input.start_date = input_start;
    input.deadline = input_deadline;

    let result = update_task(&store, "task-1", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test_case(TaskStatus::Completed ; "completed terminal task skips date check")]
#[test_case(TaskStatus::Cancelled ; "cancelled terminal task skips date check")]
fn update_task_terminal_task_skips_date_validation(status: TaskStatus) {
    let store = test_store();
    // see update_task_terminal_task_cosmetic_edit_skips_capacity_validation
    let mut task = make_task("task-term");
    task.status = status;
    task.start_date = Some(late_date());
    task.deadline = Some(early_date());
    seed_task(&store, &task);

    let mut input = empty_update_input();
    input.description = Some(Some("edited description".to_owned()));
    let result = update_task(&store, "task-term", input, test_now());
    assert!(
        result.is_ok(),
        "terminal task cosmetic edit must bypass date validation: {result:?}"
    );
}

#[test]
fn update_task_blank_title_rejected() {
    let store = test_store();
    seed_task(&store, &make_task("task-1"));

    let mut input = empty_update_input();
    input.title = Some("  ".to_owned());

    let result = update_task(&store, "task-1", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error for blank title, got: {result:?}"
    );
}

#[test]
fn update_task_stamps_injected_now() {
    let store = test_store();
    seed_task(&store, &make_task("task-1"));
    let now = stamp_now();
    let updated = update_task(&store, "task-1", empty_update_input(), now).expect("should succeed");
    assert_eq!(updated.updated_at, now);
}

#[test]
fn create_task_stamps_injected_now() {
    let store = test_store();
    let now = stamp_now();
    let task = create_task(&store, valid_create_input(), now).expect("should succeed");
    assert_eq!(task.created_at, now);
    assert_eq!(task.updated_at, now);
}

#[test]
fn delete_task_non_recurring() {
    let store = test_store();
    let task = make_task("task-1");
    seed_task(&store, &task);

    delete_task(&store, "task-1", test_now()).expect("should succeed");

    assert!(store.get_task("task-1").unwrap().is_none());
}

#[test]
fn delete_task_recurring_cancels() {
    let store = test_store();
    let task = make_task("task-1").with_template("template-1");
    seed_task(&store, &task);

    delete_task(&store, "task-1", test_now()).expect("should succeed");

    let cancelled = store
        .get_task("task-1")
        .unwrap()
        .expect("task should still exist");
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
}

#[test]
fn delete_task_recurring_stamps_updated_at() {
    let store = test_store();
    let task = make_task("task-1").with_template("template-1");
    seed_task(&store, &task);
    let now = stamp_now();

    delete_task(&store, "task-1", now).expect("should succeed");

    let cancelled = store
        .get_task("task-1")
        .unwrap()
        .expect("task should still exist");
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    assert_eq!(cancelled.updated_at, now);
}

#[test]
fn delete_task_not_found() {
    let store = test_store();
    let result = delete_task(&store, "nonexistent", test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound, got: {result:?}"
    );
}
