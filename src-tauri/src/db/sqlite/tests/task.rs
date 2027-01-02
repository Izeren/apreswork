// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for the `TaskStore` and `LabelStore` implementations and task
//! conversion helpers.

use chrono::{DateTime, TimeZone, Utc};
use test_case::test_case;

use super::{create_labeled_task, make_test_task, make_test_template};
use crate::db::sqlite::task::{fetch_labels_for_tasks, status_from_str, status_to_str};
use crate::db::sqlite::{priority_from_i64, priority_to_i64, SqliteStore};
use crate::domain::enums::{Priority, TaskStatus};
use crate::domain::inputs::TaskFilter;
use crate::domain::models::Task;
use crate::traits::storage::{LabelStore, RecurringTemplateStore, Store, TaskStore};

const TEST_YEAR: i32 = 2026;
const EXPECTED_NO_TASKS: i64 = 0;
const EXPECTED_ONE_TASK: i64 = 1;
const EXPECTED_TWO_TASKS: i64 = 2;
const EXPECTED_NO_ROWS: usize = 0;
const EXPECTED_ONE_ROW: usize = 1;
const EXPECTED_TWO_ROWS: usize = 2;
const MIDNIGHT_HOUR: u32 = 0;
const MIDNIGHT_MINUTE: u32 = 0;
const MIDNIGHT_SECOND: u32 = 0;
const EXPIRE_MONTH: u32 = 8;
const EXPIRE_DAY: u32 = 1;
const TEST_MONTH: u32 = 3;
const START_DATE_DAY: u32 = 2;
const CREATED_DAY: u32 = 3;
const UPDATED_DAY: u32 = 4;
const UPDATED_DURATION_MINUTES: i64 = 120;
const UPDATED_LOGGED_MINUTES: i64 = 30;
const UPDATED_MIN_CHUNK_MINUTES: i64 = 15;
const PENDING_DURATION_MINUTES: i64 = 60;
const PARTLY_LOGGED_MINUTES: i64 = PENDING_DURATION_MINUTES / 2;
const PRIORITY_LOW_CODE: i64 = 0;
const PRIORITY_MEDIUM_CODE: i64 = 1;
const PRIORITY_HIGH_CODE: i64 = 2;
const PRIORITY_CRITICAL_CODE: i64 = 3;
const UNKNOWN_PRIORITY_CODE: i64 = 99;

#[test]
fn create_and_get_task_roundtrip() {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);

    store.create_task(&task).expect("create_task");
    let loaded = store
        .get_task(&task.id)
        .expect("get_task")
        .expect("task should exist");

    assert_eq!(loaded.id, task.id);
    assert_eq!(loaded.title, task.title);
    assert_eq!(loaded.description, task.description);
    assert_eq!(loaded.duration_minutes, task.duration_minutes);
    assert_eq!(loaded.time_logged_minutes, task.time_logged_minutes);
    assert_eq!(loaded.priority, task.priority);
    assert_eq!(loaded.status, task.status);
    assert_eq!(loaded.deadline, task.deadline);
    assert_eq!(loaded.start_date, task.start_date);
    assert_eq!(loaded.schedule_id, task.schedule_id);
    assert_eq!(loaded.min_chunk_minutes, task.min_chunk_minutes);
    assert_eq!(loaded.no_split, task.no_split);
    assert_eq!(loaded.recurring_template_id, task.recurring_template_id);
    assert_eq!(loaded.expire_at, task.expire_at);
    assert_eq!(loaded.labels, [] as [String; 0]);
}

// Positional parameters of one type hold different values, so a wrong order fails the round trip.
#[test]
fn set_fields_round_trip_through_create_and_update() {
    let store = SqliteStore::new_in_memory();
    let template = make_test_template(&store);
    store.create_template(&template).expect("create_template");
    let mut task = make_test_task(&store);
    task.duration_minutes = UPDATED_DURATION_MINUTES;
    task.time_logged_minutes = UPDATED_LOGGED_MINUTES;
    task.priority = Priority::High;
    task.status = TaskStatus::Scheduled;
    task.start_date = Some(utc_midnight(TEST_MONTH, START_DATE_DAY));
    task.min_chunk_minutes = UPDATED_MIN_CHUNK_MINUTES;
    task.no_split = true;
    task.recurring_template_id = Some(template.id);
    task.is_pinned = false;
    task.labels = vec!["urgent".to_owned()];
    task.created_at = utc_midnight(TEST_MONTH, CREATED_DAY);
    task.updated_at = utc_midnight(TEST_MONTH, UPDATED_DAY);

    store.create_task(&task).expect("create_task");
    let created = store.get_task(&task.id).expect("get_task");
    assert_eq!(created.as_ref(), Some(&task));

    task.title = "Updated title".to_owned();
    task.no_split = false;
    task.is_pinned = true;
    store.update_task(&task).expect("update_task");
    let updated = store.get_task(&task.id).expect("get_task");
    assert_eq!(updated.as_ref(), Some(&task));
}

#[test]
fn create_task_with_labels() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.labels = vec!["urgent".to_owned(), "personal".to_owned()];

    store.create_task(&task).expect("create_task");
    let loaded = store
        .get_task(&task.id)
        .expect("get_task")
        .expect("task should exist");

    let mut labels = loaded.labels;
    labels.sort();
    assert_eq!(labels, vec!["personal", "urgent"]);
}

#[test]
fn get_task_not_found() {
    let store = SqliteStore::new_in_memory();
    let result = store.get_task("nonexistent-id").expect("get_task");
    assert!(result.is_none());
}

#[test]
fn update_task_roundtrip() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    store.create_task(&task).expect("create_task");

    task.title = "Updated title".to_owned();
    task.description = Some("Updated description".to_owned());
    task.duration_minutes = UPDATED_DURATION_MINUTES;
    task.time_logged_minutes = UPDATED_LOGGED_MINUTES;
    task.priority = Priority::High;
    task.status = TaskStatus::Scheduled;
    task.no_split = true;
    task.min_chunk_minutes = UPDATED_MIN_CHUNK_MINUTES;
    task.expire_at = Some(utc_midnight(EXPIRE_MONTH, EXPIRE_DAY));
    store.update_task(&task).expect("update_task");

    let loaded = store
        .get_task(&task.id)
        .expect("get_task")
        .expect("task should exist");
    assert_eq!(loaded.title, "Updated title");
    assert_eq!(loaded.description, Some("Updated description".to_owned()));
    assert_eq!(loaded.duration_minutes, UPDATED_DURATION_MINUTES);
    assert_eq!(loaded.time_logged_minutes, UPDATED_LOGGED_MINUTES);
    assert_eq!(loaded.priority, Priority::High);
    assert_eq!(loaded.status, TaskStatus::Scheduled);
    assert!(loaded.no_split);
    assert_eq!(loaded.min_chunk_minutes, UPDATED_MIN_CHUNK_MINUTES);
    assert_eq!(loaded.expire_at, task.expire_at);
}

#[test]
fn update_task_replaces_labels() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.labels = vec!["a".to_owned(), "b".to_owned()];
    store.create_task(&task).expect("create_task");

    task.labels = vec!["c".to_owned()];
    store.update_task(&task).expect("update_task");

    let loaded = store
        .get_task(&task.id)
        .expect("get_task")
        .expect("task should exist");
    assert_eq!(loaded.labels, vec!["c"]);
}

#[test]
fn delete_task_removes_task_and_labels() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.labels = vec!["label1".to_owned()];
    store.create_task(&task).expect("create_task");

    store.delete_task(&task.id).expect("delete_task");

    let loaded = store.get_task(&task.id).expect("get_task");
    assert!(loaded.is_none());

    let conn = store.conn.lock().expect("lock");
    let label_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_labels WHERE task_id = ?1",
            [&task.id],
            |row| row.get(0),
        )
        .expect("count labels");
    assert_eq!(label_count, 0);
}

#[test]
fn list_tasks_empty_filter() {
    let store = SqliteStore::new_in_memory();
    let first = make_test_task(&store);
    let second = make_test_task(&store);
    store.create_task(&first).expect("create first");
    store.create_task(&second).expect("create second");

    let filter = TaskFilter::default();
    let found = store.list_tasks(&filter).expect("list_tasks");
    assert_eq!(found.len(), EXPECTED_TWO_ROWS);
}

#[test_case(TaskStatus::Backlog ; "backlog")]
#[test_case(TaskStatus::Pending ; "pending")]
#[test_case(TaskStatus::Scheduled ; "scheduled")]
#[test_case(TaskStatus::Completed ; "completed")]
#[test_case(TaskStatus::Cancelled ; "cancelled")]
fn list_tasks_filter_by_status(status: TaskStatus) {
    let store = SqliteStore::new_in_memory();
    seed_tasks_with(
        &store,
        &[
            ("backlog", TaskStatus::Backlog),
            ("pending", TaskStatus::Pending),
            ("scheduled", TaskStatus::Scheduled),
            ("completed", TaskStatus::Completed),
            ("cancelled", TaskStatus::Cancelled),
        ],
        |task, value| task.status = value,
    );

    let filter = TaskFilter {
        statuses: Some(vec![status]),
        ..TaskFilter::default()
    };
    assert_single_title(&store, &filter, status_to_str(status));
}

/// Stores one task for each `(title, value)` row, with `apply` setting the value on the task.
/// Panics when an insert fails.
fn seed_tasks_with<T: Copy>(store: &SqliteStore, rows: &[(&str, T)], apply: fn(&mut Task, T)) {
    for &(title, value) in rows {
        let mut task = make_test_task(store);
        task.title = title.to_owned();
        apply(&mut task, value);
        store.create_task(&task).expect("create task");
    }
}

fn owned_labels(labels: &[&str]) -> Vec<String> {
    labels.iter().map(|&l| l.to_owned()).collect()
}

/// Inserts four tasks into `store`, each with the labels in its tuple. The expected titles of
/// every caller depend on this exact set. Panics when an insert fails.
fn seed_labeled_tasks(store: &SqliteStore) {
    for (title, labels) in [
        ("both", &["work", "urgent"][..]),
        ("work-only", &["work"][..]),
        ("personal-only", &["personal"][..]),
        ("unlabeled", &[][..]),
    ] {
        let mut task = make_test_task(store);
        task.title = title.to_owned();
        task.labels = owned_labels(labels);
        store.create_task(&task).expect("create labeled task");
    }
}

/// Seeds a new in-memory store, then asserts that the sorted titles of the tasks matched by
/// `filter` equal `expected_titles`. `expected_titles` must be sorted in ascending order. Panics
/// when listing fails or when they differ.
fn assert_filter_titles(filter: &TaskFilter, expected_titles: &[&str]) {
    let store = SqliteStore::new_in_memory();
    seed_labeled_tasks(&store);
    let mut titles: Vec<String> = store
        .list_tasks(filter)
        .expect("list_tasks")
        .into_iter()
        .map(|task| task.title)
        .collect();
    titles.sort();
    assert_eq!(titles, expected_titles);
}

/// Seeds a new in-memory store, then asserts that `filter` matches exactly one task with the
/// title `expected_title`. Panics when listing fails, when the count is not one, or when the title
/// differs.
fn assert_filter_single_title(filter: &TaskFilter, expected_title: &str) {
    let store = SqliteStore::new_in_memory();
    seed_labeled_tasks(&store);
    assert_single_title(&store, filter, expected_title);
}

/// Asserts that `filter` matches exactly one task in `store`, with the title `expected_title`.
/// Panics when listing fails, when the count is not one, or when the title differs.
fn assert_single_title(store: &SqliteStore, filter: &TaskFilter, expected_title: &str) {
    let found = store.list_tasks(filter).expect("list_tasks");
    assert_eq!(found.len(), EXPECTED_ONE_ROW);
    assert_eq!(found[0].title, expected_title);
}

/// Empty collection fields in the filter must behave like `None`. Creates one task with
/// `task_labels` in a new in-memory store, then asserts that `filter` returns exactly one row.
/// Panics when creating or listing fails, or when the count is not one.
fn assert_filter_returns_single_task(task_labels: &[&str], filter: &TaskFilter) {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.labels = owned_labels(task_labels);
    store.create_task(&task).expect("create_task");
    let found = store.list_tasks(filter).expect("list_tasks");
    assert_eq!(found.len(), EXPECTED_ONE_ROW);
}

#[test_case(
    &TaskFilter { labels: Some(owned_labels(&["work"])), ..TaskFilter::default() },
    &["both", "work-only"];
    "single label matches every carrier"
)]
#[test_case(
    &TaskFilter { labels: Some(owned_labels(&["work", "urgent"])), ..TaskFilter::default() },
    &["both"];
    "two labels require both"
)]
#[test_case(
    &TaskFilter { labels: Some(owned_labels(&["work", "personal"])), ..TaskFilter::default() },
    &[];
    "labels never co-carried match nothing"
)]
#[test_case(
    &TaskFilter { labels: Some(owned_labels(&["work", "work"])), ..TaskFilter::default() },
    &["both", "work-only"];
    "duplicate labels deduplicate"
)]
#[test_case(
    &TaskFilter { labels: Some(owned_labels(&["missing"])), ..TaskFilter::default() },
    &[];
    "unknown label matches nothing"
)]
#[test_case(
    &TaskFilter { excluded_labels: Some(owned_labels(&["work"])), ..TaskFilter::default() },
    &["personal-only", "unlabeled"];
    "excluding a label removes every carrier"
)]
#[test_case(
    &TaskFilter { excluded_labels: Some(owned_labels(&["work", "personal"])), ..TaskFilter::default() },
    &["unlabeled"];
    "excluding several labels removes any carrier"
)]
#[test_case(
    &TaskFilter { excluded_labels: Some(owned_labels(&["urgent"])), ..TaskFilter::default() },
    &["personal-only", "unlabeled", "work-only"];
    "exclusion removes only actual carriers"
)]
#[test_case(
    &TaskFilter { excluded_labels: Some(owned_labels(&["missing"])), ..TaskFilter::default() },
    &["both", "personal-only", "unlabeled", "work-only"];
    "unknown excluded label removes nothing"
)]
#[test_case(
    &TaskFilter { unlabeled: Some(true), labels: Some(owned_labels(&[])), ..TaskFilter::default() },
    &["unlabeled"];
    "true keeps only tasks with no labels"
)]
#[test_case(
    &TaskFilter { unlabeled: Some(false), labels: Some(owned_labels(&[])), ..TaskFilter::default() },
    &["both", "personal-only", "work-only"];
    "false keeps only labeled tasks"
)]
#[test_case(
    &TaskFilter { unlabeled: Some(true), labels: Some(owned_labels(&["work"])), ..TaskFilter::default() },
    &[];
    "true with a label include matches nothing"
)]
#[test_case(
    &TaskFilter { unlabeled: None, labels: Some(owned_labels(&[])), ..TaskFilter::default() },
    &["both", "personal-only", "unlabeled", "work-only"];
    "none leaves labels unconstrained"
)]
fn list_tasks_filter_by_label_fields(filter: &TaskFilter, expected_titles: &[&str]) {
    assert_filter_titles(filter, expected_titles);
}

#[test]
fn list_tasks_filter_combines_statuses_and_labels() {
    let store = SqliteStore::new_in_memory();

    for (title, status, labels) in [
        ("scheduled-work", TaskStatus::Scheduled, &["work"][..]),
        ("backlog-work", TaskStatus::Backlog, &["work"][..]),
        ("scheduled-plain", TaskStatus::Scheduled, &[][..]),
    ] {
        let mut task = make_test_task(&store);
        task.title = title.to_owned();
        task.status = status;
        task.labels = owned_labels(labels);
        store.create_task(&task).expect("create task");
    }

    let filter = TaskFilter {
        statuses: Some(vec![TaskStatus::Scheduled]),
        labels: Some(vec!["work".to_owned()]),
        ..TaskFilter::default()
    };
    assert_single_title(&store, &filter, "scheduled-work");
}

#[test_case(
    &TaskFilter { labels: Some(vec!["work".to_owned()]), excluded_labels: Some(vec!["urgent".to_owned()]), ..TaskFilter::default() },
    "work-only";
    "include work then drop urgent carriers"
)]
#[test_case(
    &TaskFilter { unlabeled: Some(false), excluded_labels: Some(vec!["work".to_owned()]), ..TaskFilter::default() },
    "personal-only";
    "labeled only minus work carriers"
)]
fn list_tasks_filter_combines_label_filters(filter: &TaskFilter, expected_title: &str) {
    assert_filter_single_title(filter, expected_title);
}

#[test]
fn list_tasks_filter_by_search_text() {
    let store = SqliteStore::new_in_memory();

    let mut login_title = make_test_task(&store);
    login_title.title = "Fix the login bug".to_owned();
    login_title.description = Some("Description A".to_owned());
    store.create_task(&login_title).expect("create login_title");

    let mut login_desc = make_test_task(&store);
    login_desc.title = "Add feature X".to_owned();
    login_desc.description = Some("This involves login improvements".to_owned());
    store.create_task(&login_desc).expect("create login_desc");

    let mut unrelated = make_test_task(&store);
    unrelated.title = "Refactor module Y".to_owned();
    unrelated.description = None;
    store.create_task(&unrelated).expect("create unrelated");

    let filter = TaskFilter {
        search_text: Some("login".to_owned()),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    assert_eq!(found.len(), EXPECTED_TWO_ROWS);
}

#[test_case(Priority::Low, "low" ; "low")]
#[test_case(Priority::Medium, "medium" ; "medium")]
#[test_case(Priority::High, "high" ; "high")]
#[test_case(Priority::Critical, "critical" ; "critical")]
fn list_tasks_filter_by_priority(priority: Priority, expected_title: &str) {
    let store = SqliteStore::new_in_memory();
    seed_tasks_with(
        &store,
        &[
            ("low", Priority::Low),
            ("medium", Priority::Medium),
            ("high", Priority::High),
            ("critical", Priority::Critical),
        ],
        |task, value| task.priority = value,
    );

    let filter = TaskFilter {
        priorities: Some(vec![priority]),
        ..TaskFilter::default()
    };
    assert_single_title(&store, &filter, expected_title);
}

#[test]
fn list_tasks_filter_by_multiple_priorities_matches_any() {
    let store = SqliteStore::new_in_memory();

    for priority in [Priority::Critical, Priority::High, Priority::Low] {
        let mut task = make_test_task(&store);
        task.priority = priority;
        store.create_task(&task).expect("create task");
    }

    let filter = TaskFilter {
        priorities: Some(vec![Priority::High, Priority::Critical]),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    assert_eq!(found.len(), EXPECTED_TWO_ROWS);
    assert!(found.iter().all(|t| t.priority != Priority::Low));
}

#[test]
fn get_schedulable_tasks_filters_correctly() {
    let store = SqliteStore::new_in_memory();

    let mut task_pending = make_test_task(&store);
    task_pending.status = TaskStatus::Pending;
    task_pending.duration_minutes = PENDING_DURATION_MINUTES;
    task_pending.time_logged_minutes = 0;
    store.create_task(&task_pending).expect("create pending");

    let mut task_scheduled = make_test_task(&store);
    task_scheduled.status = TaskStatus::Scheduled;
    task_scheduled.duration_minutes = PENDING_DURATION_MINUTES;
    task_scheduled.time_logged_minutes = PARTLY_LOGGED_MINUTES;
    store
        .create_task(&task_scheduled)
        .expect("create scheduled");

    let mut task_completed = make_test_task(&store);
    task_completed.status = TaskStatus::Completed;
    store
        .create_task(&task_completed)
        .expect("create completed");

    let mut task_fully_logged = make_test_task(&store);
    task_fully_logged.status = TaskStatus::Pending;
    task_fully_logged.duration_minutes = PENDING_DURATION_MINUTES;
    task_fully_logged.time_logged_minutes = PENDING_DURATION_MINUTES;
    store
        .create_task(&task_fully_logged)
        .expect("create fully logged");

    let mut task_backlog = make_test_task(&store);
    task_backlog.status = TaskStatus::Backlog;
    store.create_task(&task_backlog).expect("create backlog");

    let mut task_cancelled = make_test_task(&store);
    task_cancelled.status = TaskStatus::Cancelled;
    store
        .create_task(&task_cancelled)
        .expect("create cancelled");

    let schedulable = store
        .get_schedulable_tasks()
        .expect("get_schedulable_tasks");
    assert_eq!(schedulable.len(), EXPECTED_TWO_ROWS);

    let ids: Vec<&str> = schedulable.iter().map(|t| t.id.as_str()).collect();
    assert!(ids.contains(&task_pending.id.as_str()));
    assert!(ids.contains(&task_scheduled.id.as_str()));
}

#[test_case(PENDING_DURATION_MINUTES - 1, EXPECTED_ONE_ROW; "one minute left is schedulable")]
#[test_case(PENDING_DURATION_MINUTES, EXPECTED_NO_ROWS; "fully logged is not schedulable")]
#[test_case(PENDING_DURATION_MINUTES + 1, EXPECTED_NO_ROWS; "over-logged is not schedulable")]
fn get_schedulable_tasks_time_left_boundary(time_logged_minutes: i64, expected_count: usize) {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.status = TaskStatus::Pending;
    task.duration_minutes = PENDING_DURATION_MINUTES;
    task.time_logged_minutes = time_logged_minutes;
    store.create_task(&task).expect("create task");

    let schedulable = store
        .get_schedulable_tasks()
        .expect("get_schedulable_tasks");
    assert_eq!(schedulable.len(), expected_count);
}

#[test_case(Priority::Low, PRIORITY_LOW_CODE ; "low")]
#[test_case(Priority::Medium, PRIORITY_MEDIUM_CODE ; "medium")]
#[test_case(Priority::High, PRIORITY_HIGH_CODE ; "high")]
#[test_case(Priority::Critical, PRIORITY_CRITICAL_CODE ; "critical")]
fn priority_round_trips_all_variants(variant: Priority, expected_i64: i64) {
    assert_eq!(priority_to_i64(variant), expected_i64);
    assert_eq!(priority_from_i64(expected_i64).unwrap(), variant);
}

#[test]
fn priority_from_i64_rejects_unknown() {
    assert!(priority_from_i64(UNKNOWN_PRIORITY_CODE).is_err());
}

#[test_case(TaskStatus::Backlog, "backlog" ; "backlog")]
#[test_case(TaskStatus::Pending, "pending" ; "pending")]
#[test_case(TaskStatus::Scheduled, "scheduled" ; "scheduled")]
#[test_case(TaskStatus::Completed, "completed" ; "completed")]
#[test_case(TaskStatus::Cancelled, "cancelled" ; "cancelled")]
fn status_round_trips_all_variants(variant: TaskStatus, expected_str: &str) {
    assert_eq!(status_to_str(variant), expected_str);
    assert_eq!(status_from_str(expected_str).unwrap(), variant);
}

#[test]
fn status_from_str_rejects_unknown() {
    assert!(status_from_str("bogus").is_err());
}

#[test_case(
    |t: &mut Task| { t.start_date = None; t.deadline = None; },
    |l: &Task| l.start_date.is_none() && l.deadline.is_none();
    "start date and deadline"
)]
#[test_case(|t: &mut Task| t.expire_at = None, |l: &Task| l.expire_at.is_none(); "expire at")]
fn optional_field_none_roundtrips(clear: fn(&mut Task), is_none: fn(&Task) -> bool) {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    clear(&mut task);

    store.create_task(&task).expect("create_task");
    let loaded = store
        .get_task(&task.id)
        .expect("get_task")
        .expect("task should exist");

    assert!(is_none(&loaded));
}

#[test_case(|t: &mut Task| t.priority = Priority::Low; "priority low")]
#[test_case(|t: &mut Task| t.priority = Priority::Medium; "priority medium")]
#[test_case(|t: &mut Task| t.priority = Priority::High; "priority high")]
#[test_case(|t: &mut Task| t.priority = Priority::Critical; "priority critical")]
#[test_case(|t: &mut Task| t.status = TaskStatus::Backlog; "status backlog")]
#[test_case(|t: &mut Task| t.status = TaskStatus::Pending; "status pending")]
#[test_case(|t: &mut Task| t.status = TaskStatus::Scheduled; "status scheduled")]
#[test_case(|t: &mut Task| t.status = TaskStatus::Completed; "status completed")]
#[test_case(|t: &mut Task| t.status = TaskStatus::Cancelled; "status cancelled")]
fn create_task_field_roundtrip(set: fn(&mut Task)) {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    set(&mut task);
    store.create_task(&task).expect("create_task");
    let loaded = store
        .get_task(&task.id)
        .expect("get_task")
        .expect("task should exist");
    assert_eq!(
        (loaded.priority, loaded.status),
        (task.priority, task.status)
    );
}

const EARLY_DEADLINE_DAY: u32 = 10;
const BEFORE_CUTOFF_DAY: u32 = 15;
const MID_DEADLINE_DAY: u32 = 20;
const AFTER_CUTOFF_DAY: u32 = 25;
const LATE_DEADLINE_DAY: u32 = 30;

/// UTC midnight on `month` and `day` of `TEST_YEAR`. Panics when the month and day are not a
/// valid date.
fn utc_midnight(month: u32, day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(
        TEST_YEAR,
        month,
        day,
        MIDNIGHT_HOUR,
        MIDNIGHT_MINUTE,
        MIDNIGHT_SECOND,
    )
    .unwrap()
}

fn deadline_on(day: u32) -> DateTime<Utc> {
    utc_midnight(TEST_MONTH, day)
}

/// Stores one task with `deadline` set. Panics when the insert fails.
fn test_task_with_deadline(store: &SqliteStore, deadline: DateTime<Utc>) {
    let mut task = make_test_task(store);
    task.deadline = Some(deadline);
    store.create_task(&task).expect("create task");
}

#[test_case(
    &TaskFilter { deadline_before: Some(deadline_on(BEFORE_CUTOFF_DAY)), ..TaskFilter::default() },
    EXPECTED_ONE_ROW;
    "before is strict so a deadline equal to the cutoff is excluded"
)]
#[test_case(
    &TaskFilter { deadline_before: Some(deadline_on(MID_DEADLINE_DAY)), ..TaskFilter::default() },
    EXPECTED_TWO_ROWS;
    "before a middle cutoff keeps the earlier deadlines"
)]
#[test_case(
    &TaskFilter { deadline_after: Some(deadline_on(AFTER_CUTOFF_DAY)), ..TaskFilter::default() },
    EXPECTED_ONE_ROW;
    "after is strict so a deadline equal to the cutoff is excluded"
)]
#[test_case(
    &TaskFilter { deadline_after: Some(deadline_on(MID_DEADLINE_DAY)), ..TaskFilter::default() },
    EXPECTED_TWO_ROWS;
    "after a middle cutoff keeps the later deadlines"
)]
#[test_case(
    &TaskFilter { deadline_before: Some(deadline_on(BEFORE_CUTOFF_DAY - 1)), ..TaskFilter::default() },
    EXPECTED_ONE_ROW;
    "before one day under a deadline keeps the earlier one"
)]
#[test_case(
    &TaskFilter { deadline_before: Some(deadline_on(BEFORE_CUTOFF_DAY + 1)), ..TaskFilter::default() },
    EXPECTED_TWO_ROWS;
    "before one day past a deadline keeps that deadline"
)]
#[test_case(
    &TaskFilter { deadline_after: Some(deadline_on(AFTER_CUTOFF_DAY - 1)), ..TaskFilter::default() },
    EXPECTED_TWO_ROWS;
    "after one day under a deadline keeps that deadline"
)]
#[test_case(
    &TaskFilter { deadline_after: Some(deadline_on(AFTER_CUTOFF_DAY + 1)), ..TaskFilter::default() },
    EXPECTED_ONE_ROW;
    "after one day past a deadline excludes it"
)]
fn list_tasks_filter_by_deadline_cutoff(filter: &TaskFilter, expected_count: usize) {
    let store = SqliteStore::new_in_memory();
    for day in [
        EARLY_DEADLINE_DAY,
        BEFORE_CUTOFF_DAY,
        MID_DEADLINE_DAY,
        AFTER_CUTOFF_DAY,
        LATE_DEADLINE_DAY,
    ] {
        test_task_with_deadline(&store, deadline_on(day));
    }
    // A task without a deadline is neither before nor after any cutoff.
    let mut undated = make_test_task(&store);
    undated.deadline = None;
    store.create_task(&undated).expect("create undated task");
    let found = store.list_tasks(filter).expect("list_tasks");
    assert_eq!(found.len(), expected_count);
}

#[test]
fn list_tasks_filter_by_schedule_id() {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);
    store.create_task(&task).expect("create_task");
    let schedule_id = task.schedule_id;

    let filter = TaskFilter {
        schedule_id: Some(schedule_id),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    assert_eq!(found.len(), EXPECTED_ONE_ROW);

    let filter = TaskFilter {
        schedule_id: Some("nonexistent".to_owned()),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    assert_eq!(found, []);
}

#[test]
fn list_tasks_filter_by_recurring_template_id() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);

    let template = make_test_template(&store);
    store.create_template(&template).expect("create_template");
    task.recurring_template_id = Some(template.id.clone());
    store.create_task(&task).expect("create_task");
    let untemplated = make_test_task(&store);
    store.create_task(&untemplated).expect("create_task");

    let filter = TaskFilter {
        recurring_template_id: Some(template.id),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    let found_ids: Vec<_> = found.iter().map(|t| &t.id).collect();
    assert_eq!(found_ids, [&task.id]);
}

#[test_case(
    &TaskFilter { statuses: Some(Vec::new()), ..TaskFilter::default() },
    &[];
    "empty statuses is unconstrained"
)]
#[test_case(
    &TaskFilter { labels: Some(Vec::new()), ..TaskFilter::default() },
    &[];
    "empty labels is unconstrained"
)]
#[test_case(
    &TaskFilter { excluded_labels: Some(Vec::new()), ..TaskFilter::default() },
    &["work"];
    "empty excluded_labels is unconstrained"
)]
#[test_case(
    &TaskFilter { priorities: Some(Vec::new()), ..TaskFilter::default() },
    &[];
    "empty priorities is unconstrained"
)]
fn list_tasks_with_empty_collection_is_unconstrained(filter: &TaskFilter, task_labels: &[&str]) {
    assert_filter_returns_single_task(task_labels, filter);
}

/// Lists the labels of `store` as (label, task count) pairs, sorted by label. Panics when listing
/// fails.
fn label_pairs(store: &SqliteStore) -> Vec<(String, i64)> {
    store
        .list_labels()
        .expect("list_labels")
        .into_iter()
        .map(|l| (l.label, l.task_count))
        .collect()
}

#[test]
fn list_labels_empty_store_returns_empty() {
    let store = SqliteStore::new_in_memory();
    assert_eq!(label_pairs(&store), []);
}

#[test]
fn list_labels_counts_tasks_and_sorts_by_label() {
    let store = SqliteStore::new_in_memory();
    let mut a = make_test_task(&store);
    a.labels = vec!["deep".to_owned(), "agent".to_owned()];
    let mut b = make_test_task(&store);
    b.labels = vec!["agent".to_owned()];
    store.create_task(&a).expect("create a");
    store.create_task(&b).expect("create b");

    assert_eq!(
        label_pairs(&store),
        vec![
            ("agent".to_owned(), EXPECTED_TWO_TASKS),
            ("deep".to_owned(), EXPECTED_ONE_TASK)
        ]
    );
}

#[test]
fn list_labels_includes_template_only_labels_with_zero_count() {
    let store = SqliteStore::new_in_memory();
    create_labeled_task(&store, &["shared"]);

    // A label on a template must not inflate the task count.
    let mut template = make_test_template(&store);
    template.labels = vec!["shared".to_owned(), "template-only".to_owned()];
    store.create_template(&template).expect("create template");

    assert_eq!(
        label_pairs(&store),
        vec![
            ("shared".to_owned(), EXPECTED_ONE_TASK),
            ("template-only".to_owned(), EXPECTED_NO_TASKS)
        ]
    );
}

#[test]
fn list_labels_inside_transaction_sees_uncommitted_labels() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.labels = vec!["tx-label".to_owned()];

    store
        .with_tx(&mut |tx| {
            tx.create_task(&task)?;
            let labels = tx.list_labels()?;
            assert_eq!(labels.len(), EXPECTED_ONE_ROW);
            assert_eq!(labels[0].label, "tx-label");
            assert_eq!(labels[0].task_count, EXPECTED_ONE_TASK);
            Ok(())
        })
        .expect("with_tx");
}

#[test]
fn fetch_labels_for_tasks_empty_input() {
    let store = SqliteStore::new_in_memory();
    let result = store
        .with_conn_for_test(|conn| fetch_labels_for_tasks(conn, &[]).expect("fetch empty input"));
    assert!(result.is_empty());
}

#[test]
fn fetch_labels_for_tasks_single_task_multiple_labels() {
    let store = SqliteStore::new_in_memory();
    let mut task = make_test_task(&store);
    task.labels = vec!["b-label".to_owned(), "a-label".to_owned()];
    store.create_task(&task).expect("create task");

    let mut result = store.with_conn_for_test(|conn| {
        fetch_labels_for_tasks(conn, &[task.id.as_str()]).expect("fetch single task")
    });
    let mut labels = result.remove(&task.id).unwrap_or_default();
    labels.sort();
    assert_eq!(labels, vec!["a-label", "b-label"]);
}

#[test]
fn fetch_labels_for_tasks_multiple_tasks_no_cross_contamination() {
    let store = SqliteStore::new_in_memory();
    let task_a = create_labeled_task(&store, &["foo"]);
    let task_b = create_labeled_task(&store, &["bar"]);

    let mut result = store.with_conn_for_test(|conn| {
        fetch_labels_for_tasks(conn, &[task_a.id.as_str(), task_b.id.as_str()])
            .expect("fetch multiple tasks")
    });
    assert_eq!(result.remove(&task_a.id).unwrap_or_default(), vec!["foo"]);
    assert_eq!(result.remove(&task_b.id).unwrap_or_default(), vec!["bar"]);
}

#[test]
fn fetch_labels_for_tasks_unlabeled_task_absent_from_map() {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);
    store.create_task(&task).expect("create task");

    let result = store.with_conn_for_test(|conn| {
        fetch_labels_for_tasks(conn, &[task.id.as_str()]).expect("fetch unlabeled")
    });
    assert!(
        !result.contains_key(&task.id),
        "task with no labels must not appear in the map"
    );
}
