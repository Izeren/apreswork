// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Duration, Utc, Weekday};
use test_case::test_case;

use super::{create_template, delete_template, get_orphaned_template_instances, update_template};
use crate::db::sqlite::SqliteStore;
use crate::domain::cadence::Cadence;
use crate::domain::enums::{ChunkStatus, Priority, TaskStatus};
use crate::domain::inputs::{CreateTemplateInput, UpdateTemplateInput};
use crate::domain::models::{AppConfig, Chunk, RecurringTemplate, Task};
use crate::error::AppError;
use crate::test_support::{
    default_config, default_schedule_id, schedule_with_window, seed_chunk, seed_task,
    seed_template, test_now, test_store_with_config, utc,
};
use crate::traits::storage::{
    ChunkStore, ConfigStore, RecurringTemplateStore, ScheduleStore, TaskStore,
};

/// A window that fits every duration these tests use.
const FULL_WINDOW_MIN: i64 = 120;
/// A window too small for a 60-minute template.
const TIGHT_WINDOW_MIN: i64 = 50;
const DEFAULT_DURATION_MIN: i64 = 60;
const PATCHED_DURATION_MIN: i64 = 90;
const MULTI_PATCH_DURATION_MIN: i64 = 15;
const DEADLINE_HORIZON_DAYS: i64 = 30;
const CREATE_ANCHOR_OFFSET_SECS: i64 = 45;
const UPDATE_ANCHOR_OFFSET_SECS: i64 = 30;
const WEEKLY_DURATION_MIN: i64 = 45;
const CRITICAL_DURATION_MIN: i64 = 30;
const CUSTOM_DURATION_MIN: i64 = 75;
const MONTHLY_DAY_OF_MONTH: u8 = 15;
const CUSTOM_MONTH_DAY: u8 = 3;
const PATCHED_MONTH_DAY: u8 = 20;
const CADENCE_CHANGE_MONTH_DAY: u8 = 10;
const MONTHLY_REPORT_DURATION_MIN: i64 = 90;
const NEW_TITLE: &str = "New title";
const NEW_DESC: &str = "New desc";
const PATCHED_PRIORITY: Priority = Priority::Critical;
const PATCHED_SCHEDULE_ID: &str = "sched-x";
const PATCHED_LABELS: [&str; 2] = ["a", "b"];
const MULTI_PATCH_TITLE: &str = "Multi";

fn patched_labels() -> Vec<String> {
    PATCHED_LABELS.map(str::to_owned).to_vec()
}

fn create_anchor_base() -> DateTime<Utc> {
    utc(2026, 6, 1, 14, 30)
}

fn berlin_anchor() -> DateTime<Utc> {
    utc(2026, 6, 1, 0, 30)
}

fn berlin_local_midnight() -> DateTime<Utc> {
    utc(2026, 5, 31, 22, 0)
}

fn june_first() -> DateTime<Utc> {
    utc(2026, 6, 1, 0, 0)
}

fn update_anchor_base() -> DateTime<Utc> {
    utc(2026, 7, 1, 9, 15)
}

fn july_first() -> DateTime<Utc> {
    utc(2026, 7, 1, 0, 0)
}

fn survival_start_date() -> DateTime<Utc> {
    utc(2026, 7, 8, 0, 0)
}

fn patched_start_date() -> DateTime<Utc> {
    utc(2026, 8, 1, 0, 0)
}

fn multi_patch_start_date() -> DateTime<Utc> {
    utc(2026, 9, 1, 0, 0)
}

#[test_case("UTC", create_anchor_base() + Duration::seconds(CREATE_ANCHOR_OFFSET_SECS) => june_first() ; "utc strips the time of day")]
#[test_case("Europe/Berlin", berlin_anchor() => berlin_local_midnight() ; "berlin floors to local midnight (prev-day utc)")]
fn create_template_truncates_anchor(tz: &str, anchor: DateTime<Utc>) -> DateTime<Utc> {
    let store = test_store_with_config(AppConfig {
        timezone: tz.to_owned(),
        ..default_config()
    });
    let mut input = CreateTemplateInput::test_default();
    input.start_date = Some(anchor);
    create_template(&store, input, test_now())
        .expect("should succeed")
        .start_date
}

#[test_case(
    "Weekly review", WEEKLY_DURATION_MIN, Cadence::weekly(vec![Weekday::Mon, Weekday::Wed, Weekday::Fri]),
    None, None, None, None
    ; "weekly, optionals defaulted"
)]
#[test_case(
    "Monthly report", MONTHLY_REPORT_DURATION_MIN, Cadence::monthly(MONTHLY_DAY_OF_MONTH),
    None, None, None, None
    ; "monthly, optionals defaulted"
)]
#[test_case(
    "Critical review", CRITICAL_DURATION_MIN, Cadence::weekly(vec![Weekday::Tue]),
    Some(Priority::Critical), Some(vec!["fitness".to_owned(), "weekly".to_owned()]),
    Some(june_first()), None
    ; "explicit priority, labels, start_date"
)]
#[test_case(
    "Custom scheduled", CUSTOM_DURATION_MIN, Cadence::monthly(CUSTOM_MONTH_DAY),
    None, None, None, Some("custom-schedule".to_owned())
    ; "explicit schedule_id"
)]
// test_case passes arguments by value.
#[allow(clippy::needless_pass_by_value)]
fn create_template_persists_fields_and_applies_defaults(
    title: &str,
    duration: i64,
    cadence: Cadence,
    priority: Option<Priority>,
    labels: Option<Vec<String>>,
    start_date: Option<DateTime<Utc>>,
    schedule_id: Option<String>,
) {
    let store = test_store_with_config(default_config());
    if let Some(id) = &schedule_id {
        store
            .create_schedule(&schedule_with_window(id, FULL_WINDOW_MIN))
            .expect("seed schedule");
    }

    let input = CreateTemplateInput {
        title: title.to_owned(),
        duration_minutes: duration,
        cadence: cadence.clone(),
        priority,
        labels: labels.clone(),
        start_date,
        schedule_id: schedule_id.clone(),
        ..CreateTemplateInput::test_default()
    };
    let template = create_template(&store, input, test_now()).expect("should succeed");

    assert_eq!(template.title, title);
    assert_eq!(template.duration_minutes, duration);
    assert_eq!(template.cadence, cadence);
    assert_eq!(template.priority, priority.unwrap_or(Priority::Medium));
    assert_eq!(template.labels, labels.unwrap_or_default());
    assert_eq!(
        template.schedule_id,
        schedule_id.unwrap_or_else(|| default_schedule_id(&store))
    );
    assert!(template.is_active);
    if let Some(anchor) = start_date {
        assert_eq!(template.start_date, anchor);
    } else {
        // Default anchor = injected now floored to local midnight (UTC = same value).
        assert_eq!(template.start_date, test_now());
    }
    assert!(store.get_template(&template.id).unwrap().is_some());
}

#[test]
fn create_template_zero_duration_rejected() {
    let store = test_store_with_config(default_config());
    let mut input = CreateTemplateInput::test_default();
    input.duration_minutes = 0;
    assert!(matches!(
        create_template(&store, input, test_now()),
        Err(AppError::Validation(_))
    ));
}

#[test]
fn create_template_rejects_duration_exceeding_largest_window() {
    let store = test_store_with_config(default_config());
    store
        .create_schedule(&schedule_with_window("tiny-sched-tmpl", TIGHT_WINDOW_MIN))
        .expect("seed schedule");
    let mut input = CreateTemplateInput::test_default();
    input.duration_minutes = DEFAULT_DURATION_MIN;
    input.schedule_id = Some("tiny-sched-tmpl".to_owned());
    let result = create_template(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error, got: {result:?}"
    );
}

#[test]
fn create_template_bogus_explicit_schedule_id_returns_not_found() {
    let store = test_store_with_config(default_config());
    let mut input = CreateTemplateInput::test_default();
    input.schedule_id = Some("nonexistent-schedule".to_owned());
    let result = create_template(&store, input, test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound for bogus schedule_id, got: {result:?}"
    );
}

#[test_case("UTC", update_anchor_base() + Duration::seconds(UPDATE_ANCHOR_OFFSET_SECS) => july_first() ; "utc strips the time of day")]
#[test_case("Europe/Berlin", berlin_anchor() => berlin_local_midnight() ; "berlin floors to local midnight (prev-day utc)")]
fn update_template_truncates_anchor(tz: &str, anchor: DateTime<Utc>) -> DateTime<Utc> {
    let store = test_store_with_config(AppConfig {
        timezone: tz.to_owned(),
        ..default_config()
    });
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-anchor")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    let input = UpdateTemplateInput {
        start_date: Some(anchor),
        ..UpdateTemplateInput::default()
    };
    update_template(&store, "tmpl-anchor", input, test_now())
        .expect("should succeed")
        .start_date
}

#[test]
fn update_template_not_found() {
    let store = test_store_with_config(default_config());
    let result = update_template(
        &store,
        "nonexistent",
        UpdateTemplateInput::default(),
        test_now(),
    );
    assert!(matches!(
        result,
        Err(AppError::NotFound { ref entity, ref id })
        if entity == "RecurringTemplate" && id == "nonexistent"
    ));
}

#[test]
fn update_template_zero_duration_rejected() {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-3")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    let input = UpdateTemplateInput {
        duration_minutes: Some(0),
        ..UpdateTemplateInput::default()
    };
    assert!(matches!(
        update_template(&store, "tmpl-3", input, test_now()),
        Err(AppError::Validation(_))
    ));
}

// Comparing the whole struct (minus the always-bumped `updated_at`) proves
// patch independence.
#[test_case(
    UpdateTemplateInput { title: Some(NEW_TITLE.to_owned()), ..UpdateTemplateInput::default() },
    (|t: &mut RecurringTemplate| t.title = NEW_TITLE.to_owned()) as fn(&mut RecurringTemplate)
    ; "title"
)]
#[test_case(
    UpdateTemplateInput {
        description: Some(Some(NEW_DESC.to_owned())),
        ..UpdateTemplateInput::default()
    },
    (|t| t.description = Some(NEW_DESC.to_owned())) as fn(&mut RecurringTemplate)
    ; "description"
)]
#[test_case(
    UpdateTemplateInput { duration_minutes: Some(PATCHED_DURATION_MIN), ..UpdateTemplateInput::default() },
    (|t| t.duration_minutes = PATCHED_DURATION_MIN) as fn(&mut RecurringTemplate)
    ; "duration"
)]
#[test_case(
    UpdateTemplateInput { priority: Some(PATCHED_PRIORITY), ..UpdateTemplateInput::default() },
    (|t| t.priority = PATCHED_PRIORITY) as fn(&mut RecurringTemplate)
    ; "priority"
)]
#[test_case(
    UpdateTemplateInput { schedule_id: Some(PATCHED_SCHEDULE_ID.to_owned()), ..UpdateTemplateInput::default() },
    (|t| t.schedule_id = PATCHED_SCHEDULE_ID.to_owned()) as fn(&mut RecurringTemplate)
    ; "schedule_id"
)]
#[test_case(
    UpdateTemplateInput { cadence: Some(Cadence::monthly(PATCHED_MONTH_DAY)), ..UpdateTemplateInput::default() },
    (|t| t.cadence = Cadence::monthly(PATCHED_MONTH_DAY)) as fn(&mut RecurringTemplate)
    ; "cadence"
)]
#[test_case(
    UpdateTemplateInput {
        labels: Some(patched_labels()),
        ..UpdateTemplateInput::default()
    },
    (|t| t.labels = patched_labels()) as fn(&mut RecurringTemplate)
    ; "labels"
)]
#[test_case(
    UpdateTemplateInput { is_active: Some(false), ..UpdateTemplateInput::default() },
    (|t| t.is_active = false) as fn(&mut RecurringTemplate)
    ; "is_active deactivates"
)]
#[test_case(
    UpdateTemplateInput { start_date: Some(patched_start_date()), ..UpdateTemplateInput::default() },
    (|t| t.start_date = patched_start_date()) as fn(&mut RecurringTemplate)
    ; "start_date"
)]
#[test_case(
    UpdateTemplateInput {
        title: Some(MULTI_PATCH_TITLE.to_owned()),
        duration_minutes: Some(MULTI_PATCH_DURATION_MIN),
        start_date: Some(multi_patch_start_date()),
        ..UpdateTemplateInput::default()
    },
    (|t| {
        t.title = MULTI_PATCH_TITLE.to_owned();
        t.duration_minutes = MULTI_PATCH_DURATION_MIN;
        t.start_date = multi_patch_start_date();
    }) as fn(&mut RecurringTemplate)
    ; "multiple fields at once"
)]
// test_case passes arguments by value.
#[allow(clippy::needless_pass_by_value)]
fn update_template_patches_field(input: UpdateTemplateInput, patch: fn(&mut RecurringTemplate)) {
    let store = test_store_with_config(default_config());
    // Needs a window ≥ template duration (60 min default) to pass capacity check.
    store
        .create_schedule(&schedule_with_window(PATCHED_SCHEDULE_ID, FULL_WINDOW_MIN))
        .expect("seed sched-x");
    let seeded = RecurringTemplate::test_default()
        .with_id("tmpl-all")
        .with_cadence(Cadence::weekly(vec![Weekday::Mon]));
    seed_template(&store, &seeded);

    let mut expected = seeded;
    patch(&mut expected);

    let result = update_template(&store, "tmpl-all", input, test_now()).expect("should succeed");

    assert_eq!(result.updated_at, test_now());
    expected.updated_at = test_now();
    assert_eq!(result, expected);
}

fn check_sets_last_mutation(service_call: impl FnOnce(&SqliteStore, DateTime<Utc>)) {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("t")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    let now_ts = test_now();
    service_call(&store, now_ts);
    let last_mut = store
        .get_config()
        .expect("config")
        .last_mutation
        .expect("last_mutation should be Some");
    assert_eq!(last_mut, now_ts);
}

#[test]
fn update_template_sets_last_mutation() {
    check_sets_last_mutation(|store, now| {
        update_template(store, "t", UpdateTemplateInput::default(), now).expect("should succeed");
    });
}

#[test]
fn update_template_rejects_schedule_reassignment_to_smaller_schedule() {
    let store = test_store_with_config(default_config());
    store
        .create_schedule(&schedule_with_window("big-sched-tmpl", FULL_WINDOW_MIN))
        .expect("seed big schedule");
    store
        .create_schedule(&schedule_with_window("small-sched-tmpl", TIGHT_WINDOW_MIN))
        .expect("seed small schedule");

    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-reassign")
            .with_schedule("big-sched-tmpl")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );

    let input = UpdateTemplateInput {
        schedule_id: Some("small-sched-tmpl".to_owned()),
        ..UpdateTemplateInput::default()
    };
    let result = update_template(&store, "tmpl-reassign", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error for reassignment to smaller schedule, got: {result:?}"
    );
}

#[test]
fn update_template_accepts_cadence_change_when_duration_still_fits() {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-cadence")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    // default-schedule-id is auto-created with 300-min window → duration=60 fits
    let input = UpdateTemplateInput {
        cadence: Some(Cadence::monthly(MONTHLY_DAY_OF_MONTH)),
        ..UpdateTemplateInput::default()
    };
    let result = update_template(&store, "tmpl-cadence", input, test_now());
    let updated = result.expect("cadence change on fitting template must succeed");
    assert_eq!(updated.cadence, Cadence::monthly(MONTHLY_DAY_OF_MONTH));
}

#[test]
fn update_template_rejects_reactivation_when_oversized() {
    let store = test_store_with_config(default_config());
    store
        .create_schedule(&schedule_with_window("tight-sched", TIGHT_WINDOW_MIN))
        .expect("seed schedule");
    // Must bypass the service capacity check, so seed directly at store level.
    let tmpl = RecurringTemplate {
        id: "tmpl-inactive".to_owned(),
        duration_minutes: DEFAULT_DURATION_MIN,
        schedule_id: "tight-sched".to_owned(),
        is_active: false,
        ..RecurringTemplate::test_default()
    };
    store
        .create_template(&tmpl)
        .expect("seed inactive template");

    let input = UpdateTemplateInput {
        is_active: Some(true),
        ..UpdateTemplateInput::default()
    };
    let result = update_template(&store, "tmpl-inactive", input, test_now());
    assert!(
        matches!(result, Err(AppError::Validation(_))),
        "expected Validation error on reactivation of oversized template, got: {result:?}"
    );
}

#[test]
fn update_template_bogus_schedule_reassignment_returns_not_found() {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-bogus-sched")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    let input = UpdateTemplateInput {
        schedule_id: Some("no-such-schedule".to_owned()),
        ..UpdateTemplateInput::default()
    };
    let result = update_template(&store, "tmpl-bogus-sched", input, test_now());
    assert!(
        matches!(result, Err(AppError::NotFound { .. })),
        "expected NotFound for bogus schedule reassignment, got: {result:?}"
    );
}

#[test]
fn delete_template_happy_path() {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-del")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    delete_template(&store, "tmpl-del", test_now()).expect("should succeed");
    assert!(store.get_template("tmpl-del").unwrap().is_none());
}

#[test]
fn delete_template_not_found() {
    let store = test_store_with_config(default_config());
    let result = delete_template(&store, "nonexistent", test_now());
    assert!(matches!(
        result,
        Err(AppError::NotFound { ref entity, ref id })
        if entity == "RecurringTemplate" && id == "nonexistent"
    ));
}

#[test_case(TaskStatus::Pending, false ; "pending instance deleted")]
#[test_case(TaskStatus::Scheduled, false ; "scheduled instance deleted")]
#[test_case(TaskStatus::Completed, true ; "completed instance delinked")]
#[test_case(TaskStatus::Cancelled, true ; "cancelled instance delinked")]
fn delete_template_disposes_instance_by_status(status: TaskStatus, delinked: bool) {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    seed_task(
        &store,
        &Task::test_default()
            .with_id("inst")
            .with_template("tmpl")
            .with_status(status),
    );
    seed_chunk(
        &store,
        &Chunk::test_default()
            .with_id("chunk")
            .with_task("inst")
            .with_status(ChunkStatus::Scheduled),
    );

    delete_template(&store, "tmpl", test_now()).expect("should succeed");

    let task = store.get_task("inst").expect("get_task");
    let chunk = store.get_chunk("chunk").expect("get_chunk");
    if delinked {
        assert_eq!(
            task.expect("closed instance preserved")
                .recurring_template_id,
            None
        );
        assert!(chunk.is_some(), "closed instance's chunk preserved");
    } else {
        assert!(task.is_none(), "open instance deleted");
        assert!(chunk.is_none(), "open instance's chunk deleted");
    }
}

#[test]
fn delete_template_sets_last_mutation() {
    check_sets_last_mutation(|store, now| {
        delete_template(store, "t", now).expect("should succeed");
    });
}

// A virtual "next" instance is returned only for an active template with no
// OPEN (pending/scheduled) instance; closed instances don't suppress it.
#[test_case(true, Cadence::weekly(vec![Weekday::Mon]), None => 1 ; "active, no instances")]
#[test_case(true, Cadence::monthly(MONTHLY_DAY_OF_MONTH), None => 1 ; "active monthly, no instances")]
#[test_case(true, Cadence::weekly(vec![Weekday::Mon]), Some(TaskStatus::Completed) => 1 ; "active, only a closed instance")]
#[test_case(true, Cadence::weekly(vec![Weekday::Mon]), Some(TaskStatus::Pending) => 0 ; "active, an open instance")]
#[test_case(true, Cadence::weekly(vec![Weekday::Mon]), Some(TaskStatus::Scheduled) => 0 ; "active, a scheduled instance")]
#[test_case(false, Cadence::weekly(vec![Weekday::Mon]), None => 0 ; "inactive template")]
fn get_orphaned_virtual_count(active: bool, cadence: Cadence, seeded: Option<TaskStatus>) -> usize {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl")
            .with_cadence(cadence)
            .with_active(active),
    );
    if let Some(status) = seeded {
        seed_task(
            &store,
            &Task::test_default()
                .with_id("inst")
                .with_template("tmpl")
                .with_status(status),
        );
    }
    get_orphaned_template_instances(&store, test_now())
        .expect("should succeed")
        .len()
}

#[test]
fn orphaned_template_with_no_instances_returns_virtual_task() {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-b")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon, Weekday::Fri])),
    );

    let result = get_orphaned_template_instances(&store, test_now()).expect("should succeed");
    assert_eq!(result.len(), 1);

    let virtual_task = &result[0];
    assert_eq!(virtual_task.id, "virtual-tmpl-b");
    assert_eq!(virtual_task.title, "Test template");
    assert_eq!(virtual_task.duration_minutes, DEFAULT_DURATION_MIN);
    assert_eq!(virtual_task.status, TaskStatus::Pending);
    assert!(virtual_task.no_split);
    assert_eq!(virtual_task.min_chunk_minutes, DEFAULT_DURATION_MIN);
    assert_eq!(
        virtual_task.recurring_template_id,
        Some("tmpl-b".to_owned())
    );
    assert!(virtual_task.deadline.is_some());
}

#[test]
fn orphaned_no_templates_returns_empty() {
    let store = test_store_with_config(default_config());
    assert_eq!(
        get_orphaned_template_instances(&store, test_now()).expect("should succeed"),
        []
    );
}

// The deadline > now filter includes the instance in the candidate set for
// deletion on cadence changes.
#[test_case(
    UpdateTemplateInput { title: Some("New".to_owned()), ..UpdateTemplateInput::default() },
    TaskStatus::Pending, false, true
    ; "non-cadence edit keeps open instance"
)]
#[test_case(
    UpdateTemplateInput { cadence: Some(Cadence::monthly(CADENCE_CHANGE_MONTH_DAY)), ..UpdateTemplateInput::default() },
    TaskStatus::Pending, false, false
    ; "cadence change deletes open unpinned future instance"
)]
#[test_case(
    UpdateTemplateInput { cadence: Some(Cadence::monthly(CADENCE_CHANGE_MONTH_DAY)), ..UpdateTemplateInput::default() },
    TaskStatus::Scheduled, true, true
    ; "cadence change keeps pinned instance"
)]
#[test_case(
    UpdateTemplateInput { cadence: Some(Cadence::monthly(CADENCE_CHANGE_MONTH_DAY)), ..UpdateTemplateInput::default() },
    TaskStatus::Completed, false, true
    ; "cadence change keeps closed instance"
)]
#[test_case(
    UpdateTemplateInput {
        cadence: Some(Cadence::weekly(vec![Weekday::Mon])),
        ..UpdateTemplateInput::default()
    },
    TaskStatus::Pending, false, true
    ; "equal cadence update keeps open instance"
)]
#[test_case(
    UpdateTemplateInput { start_date: Some(survival_start_date()), ..UpdateTemplateInput::default() },
    TaskStatus::Pending, false, false
    ; "start_date change deletes open unpinned future instance"
)]
// test_case passes arguments by value.
#[allow(clippy::needless_pass_by_value)]
fn update_template_instance_survival(
    input: UpdateTemplateInput,
    status: TaskStatus,
    is_pinned: bool,
    expected_survives: bool,
) {
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-surv")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    seed_task(
        &store,
        &Task::test_default()
            .with_id("inst-surv")
            .with_template("tmpl-surv")
            .with_status(status)
            .with_pinned(is_pinned)
            .with_deadline(test_now() + Duration::days(DEADLINE_HORIZON_DAYS)),
    );
    seed_chunk(
        &store,
        &Chunk::test_default()
            .with_id("chunk-surv")
            .with_task("inst-surv"),
    );

    update_template(&store, "tmpl-surv", input, test_now()).expect("should succeed");

    let task = store.get_task("inst-surv").expect("get_task");
    let chunk = store.get_chunk("chunk-surv").expect("get_chunk");
    if expected_survives {
        assert!(task.is_some(), "instance should survive");
        assert!(chunk.is_some(), "chunk should survive");
    } else {
        assert!(task.is_none(), "instance should be deleted");
        assert!(chunk.is_none(), "chunk should be deleted");
    }
}

#[test]
fn update_template_cadence_change_preserves_overdue_instance() {
    // auto_cancel_overdue handles overdue cleanup, not the cadence-edit path.
    // Task::test_default() deadline = fixture_base() + 7 days (2026-07-08),
    // which is before test_now() (2030-01-01) → overdue.
    let store = test_store_with_config(default_config());
    seed_template(
        &store,
        &RecurringTemplate::test_default()
            .with_id("tmpl-ovd")
            .with_cadence(Cadence::weekly(vec![Weekday::Mon])),
    );
    seed_task(
        &store,
        &Task::test_default()
            .with_id("inst-ovd")
            .with_template("tmpl-ovd")
            .with_status(TaskStatus::Pending),
    );

    let input = UpdateTemplateInput {
        cadence: Some(Cadence::monthly(CADENCE_CHANGE_MONTH_DAY)),
        ..UpdateTemplateInput::default()
    };
    update_template(&store, "tmpl-ovd", input, test_now()).expect("should succeed");

    assert!(
        store.get_task("inst-ovd").unwrap().is_some(),
        "overdue instance must not be deleted by a cadence change"
    );
}
