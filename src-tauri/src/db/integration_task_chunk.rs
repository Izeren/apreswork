// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! These tests focus on scenarios that span both stores (e.g. cascade deletes,
//! interleaved data across tasks, complex filter combinations) rather than
//! duplicating basic CRUD already covered in `sqlite.rs`.

use chrono::{DateTime, TimeZone, Utc};
use test_case::test_case;

use crate::db::sqlite::SqliteStore;
use crate::domain::enums::{ChunkStatus, Priority, TaskStatus};
use crate::domain::inputs::TaskFilter;
use crate::domain::models::{Chunk, RecurringTemplate, Task};
use crate::test_support::test_now;
use crate::traits::storage::{ChunkStore, RecurringTemplateStore, ScheduleStore, TaskStore};

const FIXTURE_CHUNK_MONTH: u32 = 3;
const FIXTURE_CHUNK_DAY: u32 = 15;
// Disjoint one-hour (start, end) slots on the fixture day, in time order.
const SLOT_1: (u32, u32) = (10, 11);
const SLOT_2: (u32, u32) = (12, 13);
const SLOT_3: (u32, u32) = (14, 15);
const SLOT_4: (u32, u32) = (16, 17);
const SLOT_5: (u32, u32) = (18, 19);
const BEFORE_SLOTS_HOUR: u32 = 9;
const HALF_PAST_MINUTE: u32 = 30;
const QUARTER_TO_MINUTE: u32 = 45;
const FILTER_RANGE_EARLY_DAY: u32 = 1;
const FILTER_RANGE_AFTER_DAY: u32 = 5;
const FILTER_RANGE_BEFORE_DAY: u32 = 25;
const FILTER_RANGE_LATE_DAY: u32 = 30;
const FIXTURE_LOGGED_MINUTES: i64 = 60;
const FIXTURE_TASK_DURATION_MINUTES: i64 = 60;
const FIXTURE_TEMPLATE_DURATION_MINUTES: i64 = 30;

const FIXTURE_YEAR: i32 = 2026;
const FIXTURE_DEADLINE_MONTH: u32 = 12;
const FIXTURE_DEADLINE_DAY: u32 = 31;
const FIXTURE_DEADLINE_HOUR: u32 = 23;
const FIXTURE_DEADLINE_MINUTE: u32 = 59;
const FIXTURE_DEADLINE_SECOND: u32 = 59;
const FIXTURE_EARLIEST_MONTH: u32 = 1;
const FIXTURE_EARLIEST_DAY: u32 = 1;

/// Builds a UTC instant on `day` of `FIXTURE_CHUNK_MONTH` in `FIXTURE_YEAR`, at `hour` and
/// `minute`. Panics when `day`, `hour` or `minute` is out of range for that month.
fn march(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(FIXTURE_YEAR, FIXTURE_CHUNK_MONTH, day, hour, minute, 0)
        .unwrap()
}

/// Fixed deadline from the `FIXTURE_YEAR` and `FIXTURE_DEADLINE_*` constants, far enough past
/// every chunk fixture that no deadline constrains them. Panics only if the fixed date is not a
/// valid UTC instant.
fn fixture_deadline() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(
        FIXTURE_YEAR,
        FIXTURE_DEADLINE_MONTH,
        FIXTURE_DEADLINE_DAY,
        FIXTURE_DEADLINE_HOUR,
        FIXTURE_DEADLINE_MINUTE,
        FIXTURE_DEADLINE_SECOND,
    )
    .unwrap()
}

/// Builds a task with a new id and the default schedule of `store`. The task is not saved.
/// Panics when `store` has no default schedule.
fn make_task(store: &SqliteStore) -> Task {
    let schedule = store.get_default_schedule().expect("get default schedule");
    Task {
        id: uuid::Uuid::new_v4().to_string(),
        title: "Integration test task".to_owned(),
        description: Some("Integration test description".to_owned()),
        deadline: Some(fixture_deadline()),
        schedule_id: schedule.id,
        created_at: test_now(),
        updated_at: test_now(),
        ..Task::test_default()
    }
}

/// Creates a task with `deadline` in `store`, and returns it. Panics when `store` has no default
/// schedule or the insert fails.
fn task_with_deadline(store: &SqliteStore, deadline: DateTime<Utc>) -> Task {
    let mut task = make_task(store);
    task.deadline = Some(deadline);
    store.create_task(&task).expect("create task");
    task
}

/// Builds an unsaved scheduled chunk on `FIXTURE_CHUNK_DAY` from `start_hour` to `end_hour`.
/// The hours are UTC, and the minutes are zero. Panics when an hour is
/// 24 or more. The chunk has no logged minutes, no completion time, and is not fixed.
fn make_chunk(task_id: &str, (start_hour, end_hour): (u32, u32)) -> Chunk {
    let now = test_now();
    Chunk {
        id: uuid::Uuid::new_v4().to_string(),
        task_id: task_id.to_owned(),
        start_time: march(FIXTURE_CHUNK_DAY, start_hour, 0),
        end_time: march(FIXTURE_CHUNK_DAY, end_hour, 0),
        status: ChunkStatus::Scheduled,
        is_fixed: false,
        logged_minutes: None,
        completed_at: None,
        google_event_id: None,
        created_at: now,
        updated_at: now,
    }
}

/// Builds an unsaved recurring template that starts now, lasts
/// `FIXTURE_TEMPLATE_DURATION_MINUTES`, and uses the default schedule of `store`. Panics when
/// `store` has no default schedule.
fn make_template(store: &SqliteStore) -> RecurringTemplate {
    let schedule = store.get_default_schedule().expect("get default schedule");
    RecurringTemplate {
        id: uuid::Uuid::new_v4().to_string(),
        title: "Template".to_owned(),
        duration_minutes: FIXTURE_TEMPLATE_DURATION_MINUTES,
        schedule_id: schedule.id,
        start_date: test_now(),
        created_at: test_now(),
        updated_at: test_now(),
        ..RecurringTemplate::test_default()
    }
}

/// The task has the deadline `fixture_deadline`. Panics when `store` has no default schedule or
/// the insert fails.
fn seed_task(store: &SqliteStore) -> Task {
    task_with_deadline(store, fixture_deadline())
}

/// Asserts that `chunks` and `expected` have the same ids, in any order. Panics when they differ.
fn assert_chunk_ids(chunks: &[Chunk], expected: &[&Chunk]) {
    let mut actual_ids: Vec<&str> = chunks.iter().map(|c| c.id.as_str()).collect();
    let mut expected_ids: Vec<&str> = expected.iter().map(|c| c.id.as_str()).collect();
    actual_ids.sort_unstable();
    expected_ids.sort_unstable();
    assert_eq!(actual_ids, expected_ids);
}

/// Asserts that `filter` selects exactly one task in `store`, and that this task has the id of
/// `expected`. Panics when `list_tasks` fails or the assertion fails.
fn assert_filter_selects_one(store: &SqliteStore, filter: &TaskFilter, expected: &Task) {
    let found = store.list_tasks(filter).expect("list_tasks");
    let found_ids: Vec<&str> = found.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(found_ids, [expected.id.as_str()]);
}

#[test]
fn task_with_multiple_chunks_returns_all_via_get_chunks_for_task() {
    let store = SqliteStore::new_in_memory();
    let task = seed_task(&store);

    let c1 = make_chunk(&task.id, SLOT_1);
    let c2 = make_chunk(&task.id, SLOT_2);
    let c3 = make_chunk(&task.id, SLOT_3);
    store.create_chunk(&c1).expect("create c1");
    store.create_chunk(&c2).expect("create c2");
    store.create_chunk(&c3).expect("create c3");

    let chunks = store.get_chunks_for_task(&task.id).expect("get chunks");
    assert_chunk_ids(&chunks, &[&c1, &c2, &c3]);
}

#[test]
fn multiple_tasks_chunks_are_correctly_isolated() {
    let store = SqliteStore::new_in_memory();

    let task_a = seed_task(&store);
    let task_b = seed_task(&store);

    let ca1 = make_chunk(&task_a.id, SLOT_1);
    let ca2 = make_chunk(&task_a.id, SLOT_2);
    let cb1 = make_chunk(&task_b.id, SLOT_3);
    store.create_chunk(&ca1).expect("create ca1");
    store.create_chunk(&ca2).expect("create ca2");
    store.create_chunk(&cb1).expect("create cb1");

    let chunks_a = store.get_chunks_for_task(&task_a.id).expect("chunks a");
    assert_chunk_ids(&chunks_a, &[&ca1, &ca2]);
    assert!(chunks_a.iter().all(|c| c.task_id == task_a.id));

    let chunks_b = store.get_chunks_for_task(&task_b.id).expect("chunks b");
    assert_chunk_ids(&chunks_b, &[&cb1]);
    assert!(chunks_b.iter().all(|c| c.task_id == task_b.id));
}

#[test]
fn delete_task_cascades_to_all_chunks_but_not_sibling_tasks() {
    let store = SqliteStore::new_in_memory();

    let task_a = seed_task(&store);
    let task_b = seed_task(&store);

    let c1 = make_chunk(&task_a.id, SLOT_1);
    let c2 = make_chunk(&task_a.id, SLOT_2);
    let c3 = make_chunk(&task_a.id, SLOT_3);
    store.create_chunk(&c1).expect("create c1");
    store.create_chunk(&c2).expect("create c2");
    store.create_chunk(&c3).expect("create c3");

    let sibling_chunk = make_chunk(&task_b.id, SLOT_5);
    store
        .create_chunk(&sibling_chunk)
        .expect("create sibling_chunk");

    store.delete_task(&task_a.id).expect("delete task_a");

    assert!(store.get_chunk(&c1.id).expect("get c1").is_none());
    assert!(store.get_chunk(&c2.id).expect("get c2").is_none());
    assert!(store.get_chunk(&c3.id).expect("get c3").is_none());
    assert!(store
        .get_chunks_for_task(&task_a.id)
        .expect("list")
        .is_empty());

    assert!(store
        .get_chunk(&sibling_chunk.id)
        .expect("get sibling")
        .is_some());
}

#[test]
fn get_auto_chunks_and_fixed_completed_across_multiple_tasks() {
    let store = SqliteStore::new_in_memory();

    let task_a = seed_task(&store);
    let task_b = seed_task(&store);

    let ca_auto = make_chunk(&task_a.id, SLOT_1);
    store.create_chunk(&ca_auto).expect("create ca_auto");

    let mut ca_fixed = make_chunk(&task_a.id, SLOT_2);
    ca_fixed.is_fixed = true;
    store.create_chunk(&ca_fixed).expect("create ca_fixed");

    let mut cb_comp = make_chunk(&task_b.id, SLOT_3);
    cb_comp.status = ChunkStatus::Completed;
    cb_comp.completed_at = Some(test_now());
    store.create_chunk(&cb_comp).expect("create cb_comp");

    let chunk_b_auto = make_chunk(&task_b.id, SLOT_4);
    store
        .create_chunk(&chunk_b_auto)
        .expect("create chunk_b_auto");

    let auto = store.get_auto_chunks().expect("get_auto_chunks");
    assert_chunk_ids(&auto, &[&ca_auto, &chunk_b_auto]);

    let fixed_comp = store
        .get_fixed_or_completed_chunks()
        .expect("get_fixed_comp");
    assert_chunk_ids(&fixed_comp, &[&ca_fixed, &cb_comp]);
}

#[test]
fn filter_multiple_criteria_simultaneously() {
    let store = SqliteStore::new_in_memory();

    let mut matching = make_task(&store);
    matching.status = TaskStatus::Pending;
    matching.priority = Priority::High;
    matching.title = "Fix the login page".to_owned();
    matching.labels = vec!["urgent".to_owned(), "frontend".to_owned()];
    store.create_task(&matching).expect("create matching");

    let mut wrong_status = make_task(&store);
    wrong_status.status = TaskStatus::Completed;
    wrong_status.priority = Priority::High;
    wrong_status.title = "Fix the settings page".to_owned();
    wrong_status.labels = vec!["urgent".to_owned()];
    store
        .create_task(&wrong_status)
        .expect("create wrong_status");

    let mut wrong_label = make_task(&store);
    wrong_label.status = TaskStatus::Pending;
    wrong_label.priority = Priority::High;
    wrong_label.title = "Fix the backend".to_owned();
    wrong_label.labels = vec!["backend".to_owned()];
    store.create_task(&wrong_label).expect("create wrong_label");

    let mut wrong_priority = make_task(&store);
    wrong_priority.status = TaskStatus::Pending;
    wrong_priority.priority = Priority::Low;
    wrong_priority.title = "Fix the footer login".to_owned();
    wrong_priority.labels = vec!["urgent".to_owned()];
    store
        .create_task(&wrong_priority)
        .expect("create wrong_priority");

    let filter = TaskFilter {
        statuses: Some(vec![TaskStatus::Pending]),
        labels: Some(vec!["urgent".to_owned()]),
        priorities: Some(vec![Priority::High]),
        search_text: Some("login".to_owned()),
        ..TaskFilter::default()
    };
    assert_filter_selects_one(&store, &filter, &matching);
}

#[test]
fn filter_deadline_range_combined() {
    let store = SqliteStore::new_in_memory();

    let _early = task_with_deadline(&store, march(FILTER_RANGE_EARLY_DAY, 0, 0));
    let mid = task_with_deadline(&store, march(FIXTURE_CHUNK_DAY, 0, 0));
    let _late = task_with_deadline(&store, march(FILTER_RANGE_LATE_DAY, 0, 0));

    let filter = TaskFilter {
        deadline_after: Some(march(FILTER_RANGE_AFTER_DAY, 0, 0)),
        deadline_before: Some(march(FILTER_RANGE_BEFORE_DAY, 0, 0)),
        ..TaskFilter::default()
    };
    assert_filter_selects_one(&store, &filter, &mid);
}

#[test]
fn filter_schedule_id_plus_statuses() {
    let store = SqliteStore::new_in_memory();
    let schedule = store.get_default_schedule().expect("get default");

    let mut pending = make_task(&store);
    pending.status = TaskStatus::Pending;
    store.create_task(&pending).expect("create pending");

    let mut completed = make_task(&store);
    completed.status = TaskStatus::Completed;
    store.create_task(&completed).expect("create completed");

    let filter = TaskFilter {
        schedule_id: Some(schedule.id),
        statuses: Some(vec![TaskStatus::Pending]),
        ..TaskFilter::default()
    };
    assert_filter_selects_one(&store, &filter, &pending);
}

#[test]
fn filter_recurring_template_id_plus_labels() {
    let store = SqliteStore::new_in_memory();

    let template = make_template(&store);
    store.create_template(&template).expect("create template");

    let mut with_label = make_task(&store);
    with_label.recurring_template_id = Some(template.id.clone());
    with_label.labels = vec!["exercise".to_owned()];
    store.create_task(&with_label).expect("create with_label");

    let mut without_label = make_task(&store);
    without_label.recurring_template_id = Some(template.id.clone());
    without_label.labels = vec!["cooking".to_owned()];
    store
        .create_task(&without_label)
        .expect("create without_label");

    let filter = TaskFilter {
        recurring_template_id: Some(template.id),
        labels: Some(vec!["exercise".to_owned()]),
        ..TaskFilter::default()
    };
    assert_filter_selects_one(&store, &filter, &with_label);
}

#[test]
fn filter_no_match_returns_empty() {
    let store = SqliteStore::new_in_memory();
    let task = make_task(&store);
    store.create_task(&task).expect("create task");

    let filter = TaskFilter {
        statuses: Some(vec![TaskStatus::Cancelled]),
        labels: Some(vec!["nonexistent-label".to_owned()]),
        priorities: Some(vec![Priority::Critical]),
        search_text: Some("zzz_no_match_zzz".to_owned()),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    assert_eq!(found, []);
}

#[test_case("%", "50% done", "50 done" ; "percent")]
#[test_case("_", "snake_case", "snake case" ; "underscore")]
#[test_case("\\", "a\\b", "ab" ; "backslash")]
fn search_text_matches_like_metacharacters_literally(needle: &str, hit: &str, miss: &str) {
    let store = SqliteStore::new_in_memory();
    for title in [hit, miss] {
        let mut task = make_task(&store);
        task.title = title.to_owned();
        task.description = None;
        store.create_task(&task).expect("create task");
    }

    let filter = TaskFilter {
        search_text: Some(needle.to_owned()),
        ..TaskFilter::default()
    };
    let found = store.list_tasks(&filter).expect("list_tasks");
    let titles: Vec<&str> = found.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, [hit]);
}

#[test_case(TaskStatus::Backlog, FIXTURE_TASK_DURATION_MINUTES, 0, false ; "backlog excluded")]
#[test_case(TaskStatus::Completed, FIXTURE_TASK_DURATION_MINUTES, 0, false ; "completed excluded")]
#[test_case(TaskStatus::Cancelled, FIXTURE_TASK_DURATION_MINUTES, 0, false ; "cancelled excluded")]
#[test_case(TaskStatus::Pending, FIXTURE_TASK_DURATION_MINUTES, FIXTURE_TASK_DURATION_MINUTES, false ; "pending fully logged excluded")]
#[test_case(TaskStatus::Scheduled, FIXTURE_TASK_DURATION_MINUTES, FIXTURE_TASK_DURATION_MINUTES, false ; "scheduled fully logged excluded")]
#[test_case(TaskStatus::Pending, FIXTURE_TASK_DURATION_MINUTES, 0, true ; "pending with remaining included")]
#[test_case(TaskStatus::Scheduled, FIXTURE_TASK_DURATION_MINUTES, FIXTURE_TASK_DURATION_MINUTES / 2, true ; "scheduled partially logged included")]
#[test_case(TaskStatus::Pending, FIXTURE_TASK_DURATION_MINUTES, FIXTURE_TASK_DURATION_MINUTES - 1, true ; "pending one minute remaining included")]
fn schedulable_tasks_by_status_and_logged(
    status: TaskStatus,
    duration: i64,
    logged: i64,
    should_include: bool,
) {
    let store = SqliteStore::new_in_memory();
    let mut task = make_task(&store);
    task.status = status;
    task.duration_minutes = duration;
    task.time_logged_minutes = logged;
    store.create_task(&task).expect("create task");

    let schedulable = store.get_schedulable_tasks().expect("get_schedulable");
    if should_include {
        let ids: Vec<&str> = schedulable.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, [task.id.as_str()], "expected task to be schedulable");
    } else {
        assert!(
            schedulable.is_empty(),
            "expected task to NOT be schedulable"
        );
    }
}

#[test]
fn chunks_in_range_with_interleaved_tasks() {
    let store = SqliteStore::new_in_memory();

    let task_a = seed_task(&store);
    let task_b = seed_task(&store);

    let ca = make_chunk(&task_a.id, SLOT_1);
    store.create_chunk(&ca).expect("create ca");

    let mut cb = make_chunk(&task_b.id, SLOT_1);
    cb.start_time = march(FIXTURE_CHUNK_DAY, SLOT_1.0, HALF_PAST_MINUTE);
    cb.end_time = march(FIXTURE_CHUNK_DAY, SLOT_1.1, HALF_PAST_MINUTE);
    store.create_chunk(&cb).expect("create cb");

    let ca2 = make_chunk(&task_a.id, SLOT_3);
    store.create_chunk(&ca2).expect("create ca2");

    let range_10_12 = store
        .get_chunks_in_range(
            march(FIXTURE_CHUNK_DAY, SLOT_1.0, 0),
            march(FIXTURE_CHUNK_DAY, SLOT_2.0, 0),
        )
        .expect("range 10-12");
    assert_chunk_ids(&range_10_12, &[&ca, &cb]);

    let range_13_16 = store
        .get_chunks_in_range(
            march(FIXTURE_CHUNK_DAY, SLOT_2.1, 0),
            march(FIXTURE_CHUNK_DAY, SLOT_4.0, 0),
        )
        .expect("range 13-16");
    assert_chunk_ids(&range_13_16, &[&ca2]);
}

#[test]
fn chunks_in_range_boundary_half_open_interval() {
    let store = SqliteStore::new_in_memory();
    let task = seed_task(&store);

    let chunk = make_chunk(&task.id, SLOT_1);
    store.create_chunk(&chunk).expect("create chunk");

    // Intervals are half-open: a chunk ending at T does not overlap a query starting at T.
    let adjacent_after = store
        .get_chunks_in_range(
            march(FIXTURE_CHUNK_DAY, SLOT_1.1, 0),
            march(FIXTURE_CHUNK_DAY, SLOT_2.0, 0),
        )
        .expect("adjacent after");
    assert!(
        adjacent_after.is_empty(),
        "adjacent-after should not overlap"
    );

    let adjacent_before = store
        .get_chunks_in_range(
            march(FIXTURE_CHUNK_DAY, BEFORE_SLOTS_HOUR, 0),
            march(FIXTURE_CHUNK_DAY, SLOT_1.0, 0),
        )
        .expect("adjacent before");
    assert!(
        adjacent_before.is_empty(),
        "adjacent-before should not overlap"
    );

    let inside = store
        .get_chunks_in_range(
            march(FIXTURE_CHUNK_DAY, SLOT_1.0, HALF_PAST_MINUTE),
            march(FIXTURE_CHUNK_DAY, SLOT_1.0, QUARTER_TO_MINUTE),
        )
        .expect("inside");
    assert_chunk_ids(&inside, &[&chunk]);
}

#[test]
fn chunks_in_range_empty_when_no_chunks() {
    let store = SqliteStore::new_in_memory();

    let result = store
        .get_chunks_in_range(
            Utc.with_ymd_and_hms(
                FIXTURE_YEAR,
                FIXTURE_EARLIEST_MONTH,
                FIXTURE_EARLIEST_DAY,
                0,
                0,
                0,
            )
            .unwrap(),
            fixture_deadline(),
        )
        .expect("empty range");
    assert!(result.is_empty());
}

#[test]
fn auto_and_fixed_completed_with_all_four_combinations() {
    let store = SqliteStore::new_in_memory();

    let task = seed_task(&store);

    let auto_sched = make_chunk(&task.id, SLOT_1);
    store.create_chunk(&auto_sched).expect("create auto_sched");

    let mut fixed_sched = make_chunk(&task.id, SLOT_2);
    fixed_sched.is_fixed = true;
    store
        .create_chunk(&fixed_sched)
        .expect("create fixed_sched");

    let mut nonfixed_comp = make_chunk(&task.id, SLOT_3);
    nonfixed_comp.status = ChunkStatus::Completed;
    nonfixed_comp.completed_at = Some(test_now());
    nonfixed_comp.logged_minutes = Some(FIXTURE_LOGGED_MINUTES);
    store
        .create_chunk(&nonfixed_comp)
        .expect("create nonfixed_comp");

    let mut fixed_comp = make_chunk(&task.id, SLOT_4);
    fixed_comp.is_fixed = true;
    fixed_comp.status = ChunkStatus::Completed;
    fixed_comp.completed_at = Some(test_now());
    fixed_comp.logged_minutes = Some(FIXTURE_LOGGED_MINUTES);
    store.create_chunk(&fixed_comp).expect("create fixed_comp");

    let auto = store.get_auto_chunks().expect("auto");
    assert_chunk_ids(&auto, &[&auto_sched]);

    let fc = store
        .get_fixed_or_completed_chunks()
        .expect("fixed_completed");
    assert_chunk_ids(&fc, &[&fixed_sched, &nonfixed_comp, &fixed_comp]);
}

#[test]
fn auto_and_fixed_completed_empty_when_no_chunks() {
    let store = SqliteStore::new_in_memory();

    let auto = store.get_auto_chunks().expect("auto");
    assert!(auto.is_empty());

    let fc = store
        .get_fixed_or_completed_chunks()
        .expect("fixed_completed");
    assert!(fc.is_empty());
}

#[test]
fn auto_chunks_span_multiple_tasks_correctly() {
    let store = SqliteStore::new_in_memory();

    let task_a = seed_task(&store);
    let task_b = seed_task(&store);
    let task_c = seed_task(&store);

    let ca = make_chunk(&task_a.id, SLOT_1);
    store.create_chunk(&ca).expect("create ca");

    let mut cb = make_chunk(&task_b.id, SLOT_2);
    cb.is_fixed = true;
    store.create_chunk(&cb).expect("create cb");

    let cc1 = make_chunk(&task_c.id, SLOT_3);
    store.create_chunk(&cc1).expect("create cc1");
    let cc2 = make_chunk(&task_c.id, SLOT_4);
    store.create_chunk(&cc2).expect("create cc2");

    let auto = store.get_auto_chunks().expect("auto");
    assert_chunk_ids(&auto, &[&ca, &cc1, &cc2]);
}
