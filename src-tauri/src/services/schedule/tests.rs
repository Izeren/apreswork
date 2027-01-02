// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

use chrono::{NaiveTime, Weekday};
use test_case::test_case;

use super::{create_schedule, delete_schedule, get_schedule, list_schedules, update_schedule};

use crate::db::sqlite::SqliteStore;
use crate::domain::enums::TaskStatus;
use crate::domain::inputs::{CreateScheduleInput, ScheduleWindowInput, UpdateScheduleInput};
use crate::domain::models::{RecurringTemplate, Schedule, ScheduleWindow, Task};
use crate::error::AppError;
use crate::test_support::{
    assert_not_found, assert_validation, assert_validation_contains, default_schedule_id,
    seed_schedule, seed_task, seed_template, test_now, test_store,
};
use crate::traits::storage::{ConfigStore, RecurringTemplateStore, ScheduleStore, TaskStore};

/// Returns the time at the start of hour `h`.
/// Panics when `h` is not a valid hour of the day.
fn hour(h: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, 0, 0).expect("valid time")
}

fn custom_window_start() -> NaiveTime {
    hour(CUSTOM_WINDOW_START_HOUR)
}

fn custom_window_end(minutes: i64) -> NaiveTime {
    custom_window_start() + chrono::Duration::minutes(minutes)
}

fn make_window_input(day: Weekday, start: NaiveTime, end: NaiveTime) -> ScheduleWindowInput {
    ScheduleWindowInput {
        day_of_week: day,
        start_time: start,
        end_time: end,
    }
}

/// Returns a create input that `create_schedule` accepts, with a Monday and a Wednesday window.
fn valid_create_input() -> CreateScheduleInput {
    CreateScheduleInput {
        name: "Evening".to_owned(),
        windows: vec![
            make_window_input(
                Weekday::Mon,
                hour(FIRST_SLOT_START_HOUR),
                hour(FIRST_SLOT_END_HOUR),
            ),
            make_window_input(
                Weekday::Wed,
                hour(SECOND_SLOT_START_HOUR),
                hour(SECOND_SLOT_END_HOUR),
            ),
        ],
    }
}

/// Earlier than `test_now()`, so a missing stamp is visible.
fn seeded_before_now() -> chrono::DateTime<chrono::Utc> {
    test_now() - chrono::Duration::days(1)
}

fn empty_update_input() -> UpdateScheduleInput {
    UpdateScheduleInput {
        name: None,
        windows: None,
    }
}

fn single_tue_window(end: NaiveTime) -> UpdateScheduleInput {
    let mut input = empty_update_input();
    input.windows = Some(vec![make_window_input(
        Weekday::Tue,
        custom_window_start(),
        end,
    )]);
    input
}

const SAT_START_HOUR: u32 = 10;
const SAT_END_HOUR: u32 = 14;
const EARLY_START_HOUR: u32 = 17;
const FIRST_SLOT_START_HOUR: u32 = 18;
const SECOND_SLOT_START_HOUR: u32 = 19;
const FIRST_SLOT_END_HOUR: u32 = 20;
const SECOND_SLOT_END_HOUR: u32 = 21;
const CUSTOM_WINDOW_START_HOUR: u32 = 19;
const SPLITTABLE_DURATION_MIN: i64 = 180;
const SPLITTABLE_MIN_CHUNK_MIN: i64 = 90;
const OVERSIZED_DURATION_MIN: i64 = 90;
/// The template rows ignore `min_chunk`.
const NO_MIN_CHUNK_PLACEHOLDER: i64 = 0;
const RENAME_DURATION_MIN: i64 = 300;
const RENAME_MIN_CHUNK_MIN: i64 = 200;
const NO_SPLIT_DURATION_MIN: i64 = 60;
const NO_SPLIT_MIN_CHUNK_MIN: i64 = 30;
const AUTO_NO_SPLIT_DURATION_MIN: i64 = 20;
const AUTO_NO_SPLIT_MIN_CHUNK_MIN: i64 = 30;
const CUSTOM_WINDOW_MIN: i64 = 120;
const GROWN_WINDOW_MIN: i64 = 180;
const SHRUNK_80_MIN: i64 = 80;
const SHRUNK_50_MIN: i64 = 50;
const SHRUNK_15_MIN: i64 = 15;
const DEFAULT_AND_CUSTOM_COUNT: usize = 2;
const DEFAULT_ONLY_COUNT: usize = 1;
const SINGLE_WINDOW: usize = 1;
const TWO_WINDOWS: usize = 2;
const OTHER_SCHEDULE_ID: &str = "other-sched";

/// Returns `Custom-` followed by `id`.
/// `schedules.name` is UNIQUE, so tests that seed several schedules need distinct
/// names.
fn custom_name(id: &str) -> String {
    format!("Custom-{id}")
}

/// Returns a schedule that is not the default, with the name `custom_name(id)` and one Tuesday
/// window that starts at `custom_window_start()` and lasts `CUSTOM_WINDOW_MIN` minutes. The window
/// id is `id` followed by `-window-1`. `created_at` and `updated_at` are `seeded_before_now()`. The function stores
/// nothing, so the caller seeds it.
fn make_custom_schedule(id: &str) -> Schedule {
    let now = seeded_before_now();
    Schedule {
        id: id.to_owned(),
        name: custom_name(id),
        is_default: false,
        windows: vec![ScheduleWindow {
            id: format!("{id}-window-1"),
            schedule_id: id.to_owned(),
            day_of_week: Weekday::Tue,
            start_time: custom_window_start(),
            end_time: custom_window_end(CUSTOM_WINDOW_MIN),
        }],
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn create_schedule_happy_path() {
    let store = test_store();
    let input = valid_create_input();
    let schedule = create_schedule(&store, input, test_now()).expect("should succeed");

    assert_eq!(schedule.name, "Evening");
    assert!(!schedule.is_default);
    assert_eq!(schedule.windows.len(), TWO_WINDOWS);
    assert_eq!(schedule.created_at, test_now());
    assert_eq!(schedule.updated_at, test_now());

    for window in &schedule.windows {
        assert_ne!(window.id, "");
        assert_eq!(window.schedule_id, schedule.id);
    }

    assert_eq!(schedule.windows[0].day_of_week, Weekday::Mon);
    assert_eq!(schedule.windows[0].start_time, hour(FIRST_SLOT_START_HOUR));
    assert_eq!(schedule.windows[0].end_time, hour(FIRST_SLOT_END_HOUR));

    assert_eq!(schedule.windows[1].day_of_week, Weekday::Wed);
    assert_eq!(schedule.windows[1].start_time, hour(SECOND_SLOT_START_HOUR));
    assert_eq!(schedule.windows[1].end_time, hour(SECOND_SLOT_END_HOUR));

    let persisted = store.get_schedule(&schedule.id).unwrap().unwrap();
    assert_eq!(persisted.created_at, test_now());
    assert_eq!(persisted.updated_at, test_now());
}

#[test]
fn create_schedule_generates_unique_ids() {
    let store = test_store();
    let s1 = create_schedule(&store, valid_create_input(), test_now()).unwrap();
    let mut input2 = valid_create_input();
    input2.name = "Evening-2".to_owned();
    let s2 = create_schedule(&store, input2, test_now()).unwrap();

    assert_ne!(s1.id, s2.id);
    assert_ne!(s1.windows[0].id, s2.windows[0].id);
}

#[test_case(""   ; "empty name")]
#[test_case("  " ; "whitespace-only name")]
fn create_schedule_empty_name_rejected(name: &str) {
    let store = test_store();
    let mut input = valid_create_input();
    input.name = name.to_owned();
    let result = create_schedule(&store, input, test_now());
    assert_validation(&result);
}

#[test]
fn create_schedule_empty_windows_rejected() {
    let store = test_store();
    let mut input = valid_create_input();
    input.windows = vec![];
    let result = create_schedule(&store, input, test_now());
    assert_validation(&result);
}

#[test]
fn create_schedule_overlapping_windows_rejected() {
    let store = test_store();
    let mut input = valid_create_input();
    input.windows = vec![
        make_window_input(
            Weekday::Mon,
            hour(FIRST_SLOT_START_HOUR),
            hour(FIRST_SLOT_END_HOUR),
        ),
        make_window_input(
            Weekday::Mon,
            hour(SECOND_SLOT_START_HOUR),
            hour(SECOND_SLOT_END_HOUR),
        ),
    ];
    let result = create_schedule(&store, input, test_now());
    assert_validation(&result);
}

#[test]
fn create_schedule_invalid_window_time_rejected() {
    let store = test_store();
    let mut input = valid_create_input();
    input.windows = vec![make_window_input(
        Weekday::Mon,
        hour(FIRST_SLOT_END_HOUR),
        hour(FIRST_SLOT_START_HOUR),
    )];
    let result = create_schedule(&store, input, test_now());
    assert_validation(&result);
}

#[test]
fn create_schedule_windows_populated_with_ids() {
    let store = test_store();
    let input = valid_create_input();
    let schedule = create_schedule(&store, input, test_now()).unwrap();

    for window in &schedule.windows {
        assert!(!window.id.is_empty(), "window ID should be non-empty");
        assert_eq!(window.schedule_id, schedule.id);
    }

    let ids: Vec<&str> = schedule.windows.iter().map(|w| w.id.as_str()).collect();
    let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
    assert_eq!(ids.len(), unique.len(), "window IDs must be unique");
}

#[test]
fn get_schedule_found() {
    let store = test_store();
    let id = default_schedule_id(&store);
    let result = get_schedule(&store, &id);
    assert!(result.is_ok());
    assert_eq!(result.unwrap().name, "Default");
}

#[test]
fn get_schedule_not_found() {
    let store = test_store();
    let result = get_schedule(&store, "nonexistent");
    assert_not_found(&result, "Schedule", "nonexistent");
}

#[test]
fn list_schedules_includes_default() {
    let store = test_store();
    let result = list_schedules(&store).expect("should succeed");
    assert_eq!(result.len(), DEFAULT_ONLY_COUNT);
    assert!(result[0].is_default);
}

#[test]
fn list_schedules_includes_custom() {
    let store = test_store();
    let custom = make_custom_schedule("sched-list");
    seed_schedule(&store, &custom);

    let result = list_schedules(&store).expect("should succeed");
    assert_eq!(result.len(), DEFAULT_AND_CUSTOM_COUNT);
}

#[test]
fn update_schedule_name_change() {
    let store = test_store();
    let custom = make_custom_schedule("sched-1");
    seed_schedule(&store, &custom);

    let mut input = empty_update_input();
    input.name = Some("New Name".to_owned());

    let result = update_schedule(&store, "sched-1", input, test_now()).expect("should succeed");
    assert_eq!(result.name, "New Name");
    assert_eq!(result.updated_at, test_now());
    assert_eq!(result.windows.len(), SINGLE_WINDOW);
    assert_eq!(result.windows[0].day_of_week, Weekday::Tue);
}

#[test]
fn update_schedule_window_replace() {
    let store = test_store();
    let custom = make_custom_schedule("sched-2");
    seed_schedule(&store, &custom);

    let mut input = empty_update_input();
    input.windows = Some(vec![
        make_window_input(
            Weekday::Fri,
            hour(EARLY_START_HOUR),
            hour(SECOND_SLOT_START_HOUR),
        ),
        make_window_input(Weekday::Sat, hour(SAT_START_HOUR), hour(SAT_END_HOUR)),
    ]);

    let result = update_schedule(&store, "sched-2", input, test_now()).expect("should succeed");
    assert_eq!(result.windows.len(), TWO_WINDOWS);
    assert_eq!(result.windows[0].day_of_week, Weekday::Fri);
    assert_eq!(result.windows[1].day_of_week, Weekday::Sat);
    assert_ne!(result.windows[0].id, custom.windows[0].id);

    let stored = get_schedule(&store, "sched-2").expect("read back");
    assert_eq!(stored.windows.len(), TWO_WINDOWS);
    assert_eq!(stored.windows[0].day_of_week, Weekday::Fri);
    assert_eq!(stored.windows[1].day_of_week, Weekday::Sat);
}

#[test]
fn update_schedule_patch_semantics_no_op() {
    let store = test_store();
    let custom = make_custom_schedule("sched-3");
    seed_schedule(&store, &custom);

    let input = empty_update_input();
    let result = update_schedule(&store, "sched-3", input, test_now()).expect("should succeed");

    assert_eq!(result.name, custom_name("sched-3"));
    assert_eq!(result.windows.len(), SINGLE_WINDOW);
    assert_eq!(result.updated_at, test_now());
}

#[test]
fn update_schedule_not_found() {
    let store = test_store();
    let input = empty_update_input();
    let result = update_schedule(&store, "nonexistent", input, test_now());
    assert_not_found(&result, "Schedule", "nonexistent");
}

#[test]
fn update_default_schedule_name_change_rejected() {
    let store = test_store();
    let id = default_schedule_id(&store);
    let mut input = empty_update_input();
    input.name = Some("Renamed Default".to_owned());

    let result = update_schedule(&store, &id, input, test_now());
    assert_validation_contains(&result, "default");
}

#[test]
fn update_default_schedule_same_name_allowed() {
    let store = test_store();
    let id = default_schedule_id(&store);
    let default_name = store.get_schedule(&id).unwrap().unwrap().name;
    let mut input = empty_update_input();
    input.name = Some(default_name);

    let result = update_schedule(&store, &id, input, test_now());
    assert!(result.is_ok(), "setting same name should be allowed");
}

#[test]
fn update_default_schedule_windows_allowed() {
    let store = test_store();
    let id = default_schedule_id(&store);
    let mut input = empty_update_input();
    input.windows = Some(vec![make_window_input(
        Weekday::Fri,
        hour(EARLY_START_HOUR),
        hour(FIRST_SLOT_END_HOUR),
    )]);

    let result = update_schedule(&store, &id, input, test_now());
    assert!(
        result.is_ok(),
        "updating default schedule windows is allowed"
    );
    let updated = result.unwrap();
    assert_eq!(updated.windows.len(), SINGLE_WINDOW);
    assert_eq!(updated.windows[0].day_of_week, Weekday::Fri);
}

#[test]
fn update_schedule_window_validation_on_update() {
    let store = test_store();
    let custom = make_custom_schedule("sched-val");
    seed_schedule(&store, &custom);

    let mut input = empty_update_input();
    input.windows = Some(vec![
        make_window_input(
            Weekday::Mon,
            hour(FIRST_SLOT_START_HOUR),
            hour(FIRST_SLOT_END_HOUR),
        ),
        make_window_input(
            Weekday::Mon,
            hour(SECOND_SLOT_START_HOUR),
            hour(SECOND_SLOT_END_HOUR),
        ),
    ]);

    let result = update_schedule(&store, "sched-val", input, test_now());
    assert_validation(&result);
}

#[test]
fn update_schedule_empty_windows_rejected() {
    let store = test_store();
    let custom = make_custom_schedule("sched-empty");
    seed_schedule(&store, &custom);

    let mut input = empty_update_input();
    input.windows = Some(vec![]);

    let result = update_schedule(&store, "sched-empty", input, test_now());
    assert_validation(&result);
}

#[test]
fn update_schedule_sets_last_mutation() {
    let store = test_store();
    let custom = make_custom_schedule("sched-mut");
    seed_schedule(&store, &custom);

    let config_before = store.get_config().unwrap();
    assert!(config_before.last_mutation.is_none());

    let input = empty_update_input();
    update_schedule(&store, "sched-mut", input, test_now()).unwrap();

    let config_after = store.get_config().unwrap();
    assert!(
        config_after.last_mutation.is_some(),
        "last_mutation should be set after update"
    );
}

#[test]
fn delete_schedule_happy_path() {
    let store = test_store();
    let custom = make_custom_schedule("sched-del");
    seed_schedule(&store, &custom);

    delete_schedule(&store, "sched-del", test_now()).expect("should succeed");

    assert!(store.get_schedule("sched-del").unwrap().is_none());
}

#[test]
fn delete_schedule_not_found() {
    let store = test_store();
    let result = delete_schedule(&store, "nonexistent", test_now());
    assert_not_found(&result, "Schedule", "nonexistent");
}

#[test]
fn delete_default_schedule_rejected() {
    let store = test_store();
    let id = default_schedule_id(&store);
    let result = delete_schedule(&store, &id, test_now());
    assert_validation_contains(&result, "default");
}

#[test_case(false ; "tasks reassigned to default")]
#[test_case(true ; "templates reassigned to default")]
#[allow(clippy::too_many_lines)] // Task and RecurringTemplate struct construction differs enough to require separate branches
fn delete_schedule_reassigns_entities_to_default(is_template: bool) {
    let store = test_store();
    let def_id = default_schedule_id(&store);
    let custom = make_custom_schedule("sched-reassign");
    seed_schedule(&store, &custom);

    if is_template {
        let tmpl1 = RecurringTemplate::test_default()
            .with_id("tmpl-1")
            .with_schedule("sched-reassign");
        let tmpl2 = RecurringTemplate::test_default()
            .with_id("tmpl-2")
            .with_schedule("sched-reassign");
        let tmpl_other = RecurringTemplate::test_default()
            .with_id("tmpl-other")
            .with_schedule("other-schedule");
        seed_template(&store, &tmpl1);
        seed_template(&store, &tmpl2);
        seed_template(&store, &tmpl_other);

        delete_schedule(&store, "sched-reassign", test_now()).unwrap();

        assert_eq!(
            store.get_template("tmpl-1").unwrap().unwrap().schedule_id,
            def_id
        );
        assert_eq!(
            store.get_template("tmpl-2").unwrap().unwrap().schedule_id,
            def_id
        );
        assert_eq!(
            store
                .get_template("tmpl-other")
                .unwrap()
                .unwrap()
                .schedule_id,
            "other-schedule"
        );
    } else {
        let task_a = Task::test_default()
            .with_id("task-1")
            .with_schedule("sched-reassign");
        let task_b = Task::test_default()
            .with_id("task-2")
            .with_schedule("sched-reassign");
        let task_other = Task::test_default()
            .with_id("task-other")
            .with_schedule("other-schedule");
        seed_task(&store, &task_a);
        seed_task(&store, &task_b);
        seed_task(&store, &task_other);

        delete_schedule(&store, "sched-reassign", test_now()).unwrap();

        assert_eq!(
            store.get_task("task-1").unwrap().unwrap().schedule_id,
            def_id
        );
        assert_eq!(
            store.get_task("task-2").unwrap().unwrap().schedule_id,
            def_id
        );
        assert_eq!(
            store.get_task("task-other").unwrap().unwrap().schedule_id,
            "other-schedule"
        );
    }
}

#[test]
fn delete_schedule_sets_last_mutation() {
    let store = test_store();
    let custom = make_custom_schedule("sched-mut-del");
    seed_schedule(&store, &custom);

    let config_before = store.get_config().unwrap();
    assert!(config_before.last_mutation.is_none());

    delete_schedule(&store, "sched-mut-del", test_now()).unwrap();

    let config_after = store.get_config().unwrap();
    assert!(
        config_after.last_mutation.is_some(),
        "last_mutation should be set after delete"
    );
}

#[test]
fn delete_schedule_with_no_tasks_or_templates() {
    let store = test_store();
    let custom = make_custom_schedule("sched-empty-del");
    seed_schedule(&store, &custom);

    delete_schedule(&store, "sched-empty-del", test_now())
        .expect("should succeed with no assigned items");

    assert!(store.get_schedule("sched-empty-del").unwrap().is_none());
}

#[test_case(false ; "tasks get updated timestamp")]
#[test_case(true ; "templates get updated timestamp")]
fn delete_schedule_reassigned_entities_have_updated_timestamp(is_template: bool) {
    let store = test_store();
    if is_template {
        let custom = make_custom_schedule("sched-ts2");
        seed_schedule(&store, &custom);

        let tmpl = RecurringTemplate {
            updated_at: seeded_before_now(),
            ..RecurringTemplate::test_default()
        }
        .with_id("tmpl-ts")
        .with_schedule("sched-ts2");
        seed_template(&store, &tmpl);

        delete_schedule(&store, "sched-ts2", test_now()).unwrap();

        let reassigned = store.get_template("tmpl-ts").unwrap().unwrap();
        assert_eq!(
            reassigned.updated_at,
            test_now(),
            "reassigned template should have updated timestamp"
        );
    } else {
        let custom = make_custom_schedule("sched-ts");
        seed_schedule(&store, &custom);

        let task = Task {
            updated_at: seeded_before_now(),
            ..Task::test_default()
        }
        .with_id("task-ts")
        .with_schedule("sched-ts");
        seed_task(&store, &task);

        delete_schedule(&store, "sched-ts", test_now()).unwrap();

        let reassigned = store.get_task("task-ts").unwrap().unwrap();
        assert_eq!(
            reassigned.updated_at,
            test_now(),
            "reassigned task should have updated timestamp"
        );
    }
}

#[test_case(SPLITTABLE_MIN_CHUNK_MIN, SPLITTABLE_DURATION_MIN, false, false, custom_window_end(SHRUNK_80_MIN) ; "splittable task min_chunk fails after shrink to 80 min")]
#[test_case(NO_SPLIT_MIN_CHUNK_MIN, NO_SPLIT_DURATION_MIN, true, false, custom_window_end(SHRUNK_50_MIN) ; "no-split task duration fails after shrink to 50 min")]
#[test_case(NO_MIN_CHUNK_PLACEHOLDER, OVERSIZED_DURATION_MIN, false, true, custom_window_end(SHRUNK_80_MIN) ; "active template duration fails after shrink to 80 min")]
fn update_schedule_shrink_rejects_oversized_entity(
    min_chunk: i64,
    duration: i64,
    no_split: bool,
    is_template: bool,
    shrink_end: NaiveTime,
) {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-shrink-param"));
    if is_template {
        let tmpl = RecurringTemplate {
            id: "entity-sh-param".to_owned(),
            duration_minutes: duration,
            schedule_id: "sched-shrink-param".to_owned(),
            is_active: true,
            ..RecurringTemplate::test_default()
        };
        seed_template(&store, &tmpl);
    } else {
        let task = Task {
            id: "entity-sh-param".to_owned(),
            duration_minutes: duration,
            min_chunk_minutes: min_chunk,
            no_split,
            schedule_id: "sched-shrink-param".to_owned(),
            ..Task::test_default()
        };
        seed_task(&store, &task);
    }
    let result = update_schedule(
        &store,
        "sched-shrink-param",
        single_tue_window(shrink_end),
        test_now(),
    );
    assert_validation(&result);
}

#[test]
fn update_schedule_shrink_succeeds_when_only_terminal_task_is_oversized() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-terminal"));

    let task = Task {
        id: "task-done".to_owned(),
        status: TaskStatus::Completed,
        duration_minutes: SPLITTABLE_DURATION_MIN,
        min_chunk_minutes: SPLITTABLE_MIN_CHUNK_MIN,
        no_split: false,
        schedule_id: "sched-terminal".to_owned(),
        ..Task::test_default()
    };
    seed_task(&store, &task);

    let result = update_schedule(
        &store,
        "sched-terminal",
        single_tue_window(custom_window_end(SHRUNK_80_MIN)),
        test_now(),
    );
    assert!(
        result.is_ok(),
        "terminal tasks must not block schedule shrinking: {result:?}"
    );
}

#[test]
fn update_schedule_shrink_succeeds_when_only_inactive_template_is_oversized() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-inactive-tmpl"));

    let tmpl = RecurringTemplate {
        id: "tmpl-inactive".to_owned(),
        duration_minutes: OVERSIZED_DURATION_MIN,
        schedule_id: "sched-inactive-tmpl".to_owned(),
        is_active: false,
        ..RecurringTemplate::test_default()
    };
    seed_template(&store, &tmpl);

    let result = update_schedule(
        &store,
        "sched-inactive-tmpl",
        single_tue_window(custom_window_end(SHRUNK_80_MIN)),
        test_now(),
    );
    assert!(
        result.is_ok(),
        "inactive templates must not block schedule shrinking: {result:?}"
    );
}

#[test]
fn update_schedule_rename_only_skips_capacity_check() {
    let store = test_store();
    let custom = make_custom_schedule("sched-rename");
    seed_schedule(&store, &custom);

    let task = Task {
        id: "task-rename".to_owned(),
        duration_minutes: RENAME_DURATION_MIN,
        min_chunk_minutes: RENAME_MIN_CHUNK_MIN,
        no_split: false,
        schedule_id: "sched-rename".to_owned(),
        ..Task::test_default()
    };
    seed_task(&store, &task);

    let mut input = empty_update_input();
    input.name = Some("Renamed Evening".to_owned());
    let result = update_schedule(&store, "sched-rename", input, test_now());
    assert!(
        result.is_ok(),
        "rename-only update must skip capacity check: {result:?}"
    );
}

#[test]
fn update_schedule_window_growth_always_succeeds() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-grow"));

    let task = Task {
        id: "task-grow".to_owned(),
        duration_minutes: NO_SPLIT_DURATION_MIN,
        no_split: true,
        schedule_id: "sched-grow".to_owned(),
        ..Task::test_default()
    };
    seed_task(&store, &task);

    let result = update_schedule(
        &store,
        "sched-grow",
        single_tue_window(custom_window_end(GROWN_WINDOW_MIN)),
        test_now(),
    );
    assert!(
        result.is_ok(),
        "window growth must always succeed: {result:?}"
    );
    assert_eq!(
        result.unwrap().windows[0].end_time,
        custom_window_end(GROWN_WINDOW_MIN)
    );
}

/// Sends a Tuesday window of schedule `id` that ends `window_minutes` after
/// `custom_window_start()` to `update_schedule`, and gives the validation message that the update
/// fails with. Panics when the update does not fail with `AppError::Validation`, or when the
/// message does not name the schedule.
fn shrink_error_message(store: &SqliteStore, id: &str, window_minutes: i64) -> String {
    let result = update_schedule(
        store,
        id,
        single_tue_window(custom_window_end(window_minutes)),
        test_now(),
    );
    let msg = match result {
        Err(AppError::Validation(m)) => m,
        other => panic!("expected Validation error, got: {other:?}"),
    };
    assert!(
        msg.contains(&custom_name(id)),
        "schedule name missing: {msg}"
    );
    msg
}

#[test]
fn update_schedule_shrink_error_names_offending_task() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-msg"));

    let task = Task {
        id: "task-msg".to_owned(),
        title: "Read a book".to_owned(),
        duration_minutes: NO_SPLIT_DURATION_MIN,
        min_chunk_minutes: NO_SPLIT_MIN_CHUNK_MIN,
        no_split: true,
        schedule_id: "sched-msg".to_owned(),
        ..Task::test_default()
    };
    seed_task(&store, &task);

    let msg = shrink_error_message(&store, "sched-msg", SHRUNK_50_MIN);
    assert!(msg.contains("Read a book"), "task title missing: {msg}");
}

#[test]
fn update_schedule_shrink_error_names_offending_template() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-tmpl-msg"));

    let tmpl = RecurringTemplate {
        id: "tmpl-msg".to_owned(),
        title: "Weekly fitness".to_owned(),
        duration_minutes: OVERSIZED_DURATION_MIN,
        schedule_id: "sched-tmpl-msg".to_owned(),
        is_active: true,
        ..RecurringTemplate::test_default()
    };
    seed_template(&store, &tmpl);

    let msg = shrink_error_message(&store, "sched-tmpl-msg", SHRUNK_80_MIN);
    assert!(
        msg.contains("Weekly fitness"),
        "template title missing: {msg}"
    );
}

#[test]
fn update_schedule_shrink_auto_no_split_task_uses_duration_as_required_window() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-auto-ns"));

    let task = Task {
        id: "task-auto-ns".to_owned(),
        duration_minutes: AUTO_NO_SPLIT_DURATION_MIN,
        min_chunk_minutes: AUTO_NO_SPLIT_MIN_CHUNK_MIN,
        no_split: false,
        schedule_id: "sched-auto-ns".to_owned(),
        ..Task::test_default()
    };
    seed_task(&store, &task);

    let result = update_schedule(
        &store,
        "sched-auto-ns",
        single_tue_window(custom_window_end(SHRUNK_15_MIN)),
        test_now(),
    );
    assert_validation(&result);
}

#[test]
fn update_schedule_window_check_ignores_templates_from_other_schedules() {
    let store = test_store();
    seed_schedule(&store, &make_custom_schedule("sched-filter"));
    seed_schedule(&store, &make_custom_schedule(OTHER_SCHEDULE_ID));

    let other_tmpl = RecurringTemplate {
        id: "tmpl-other-sched".to_owned(),
        duration_minutes: SPLITTABLE_DURATION_MIN,
        schedule_id: OTHER_SCHEDULE_ID.to_owned(),
        is_active: true,
        ..RecurringTemplate::test_default()
    };
    seed_template(&store, &other_tmpl);

    let result = update_schedule(
        &store,
        "sched-filter",
        single_tue_window(custom_window_end(SHRUNK_80_MIN)),
        test_now(),
    );
    assert!(
        result.is_ok(),
        "template on different schedule must not block shrinking: {result:?}"
    );
}
