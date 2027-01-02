// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for the user-owned event write-through service functions —
//! `create_user_event`, `update_user_event`, and `delete_user_event` (G11).

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use test_case::test_case;

use super::test_util::{count_rows, make_trigger};
use super::{create_user_event, delete_user_event, update_user_event};
use crate::db::sqlite::SqliteStore;
use crate::domain::models::ExternalEventRecord;
use crate::error::AppError;
use crate::scheduler::engine::DefaultScheduler;
use crate::services::trigger::RescheduleTrigger;
use crate::test_support::calendar::{MockCalendarSync, UserEventOp};
use crate::test_support::{test_now, test_store};
use crate::traits::calendar_sync::UserEventPayload;
use crate::traits::storage::ExternalEventStore;

const TEST_CALENDAR_ID: &str = "cal-a";
const PROVIDER_ERROR_MSG: &str = "boom";
const MISSING_EVENT_ID: &str = "missing";
const BLANK_INPUT: &str = "   ";
const PAYLOAD_TITLE: &str = "Dinner";
const MOCK_FIRST_EVENT_ID: &str = "mock-ev-0";
const SEED_EVENT_ID: &str = "ev-1";
const SEED_START_HOURS: i64 = 1;
const SEED_END_HOURS: i64 = 2;
const PAYLOAD_START_HOURS: i64 = 2;
const PAYLOAD_END_HOURS: i64 = 3;
const PAYLOAD_DESCRIPTION: &str = "with friends";
const SEED_TITLE: &str = "Original";
const UPDATED_TITLE: &str = "Updated dinner";

fn valid_payload(now: DateTime<Utc>) -> UserEventPayload {
    UserEventPayload {
        title: PAYLOAD_TITLE.to_owned(),
        description: Some(PAYLOAD_DESCRIPTION.to_owned()),
        start: now + Duration::hours(PAYLOAD_START_HOURS),
        end: now + Duration::hours(PAYLOAD_END_HOURS),
        all_day: false,
    }
}

/// Seed one mirrored external event; returns its stable DB row id.
fn seed_external_event(
    store: &SqliteStore,
    calendar_id: &str,
    event_id: &str,
    title: &str,
    now: DateTime<Utc>,
) -> String {
    let id = format!("seed-{event_id}");
    let record = ExternalEventRecord {
        id: id.clone(),
        calendar_id: calendar_id.to_owned(),
        event_id: event_id.to_owned(),
        title: title.to_owned(),
        description: None,
        start_time: now + Duration::hours(SEED_START_HOURS),
        end_time: now + Duration::hours(SEED_END_HOURS),
        busy: true,
        declined: false,
        all_day: false,
        updated_at: now,
    };
    store.upsert_external_event(&record).expect("seed upsert");
    id
}

/// The mock provider, scheduler, and reschedule trigger shared by every
/// test that doesn't need provider-error injection.
fn bare_rig(
    store: &std::sync::Arc<SqliteStore>,
) -> (MockCalendarSync, DefaultScheduler, RescheduleTrigger) {
    let sync = MockCalendarSync::new(true, HashMap::new());
    let scheduler = DefaultScheduler;
    let trigger = make_trigger(store);
    (sync, scheduler, trigger)
}

fn fresh_rig() -> (
    std::sync::Arc<SqliteStore>,
    DateTime<Utc>,
    MockCalendarSync,
    DefaultScheduler,
    RescheduleTrigger,
) {
    let store = std::sync::Arc::new(test_store());
    let now = test_now();
    let (sync, scheduler, trigger) = bare_rig(&store);
    (store, now, sync, scheduler, trigger)
}

fn create_ok(
    now: DateTime<Utc>,
    payload: &UserEventPayload,
) -> (
    std::sync::Arc<SqliteStore>,
    MockCalendarSync,
    ExternalEventRecord,
) {
    let store = std::sync::Arc::new(test_store());
    let (sync, scheduler, trigger) = bare_rig(&store);
    let record = create_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        payload,
        now,
    )
    .expect("create ok");
    (store, sync, record)
}

#[test]
fn create_user_event_writes_through_mirrors_and_reschedules() {
    let now = test_now();
    let payload = valid_payload(now);
    let (store, sync, record) = create_ok(now, &payload);

    assert_eq!(record.calendar_id, TEST_CALENDAR_ID);
    assert_eq!(record.event_id, MOCK_FIRST_EVENT_ID);
    assert_eq!(record.title, PAYLOAD_TITLE);
    assert_eq!(record.description.as_deref(), Some(PAYLOAD_DESCRIPTION));
    assert_eq!(record.start_time, payload.start);
    assert_eq!(record.end_time, payload.end);
    assert!(record.busy, "fresh own event is busy");
    assert!(!record.declined);
    assert!(
        !record.all_day,
        "a timed payload mirrors as all_day = false"
    );
    assert_eq!(record.updated_at, now, "updated_at is the injected now");

    assert_eq!(
        sync.get_recorded_user_event_ops(),
        vec![UserEventOp::Create {
            calendar_id: TEST_CALENDAR_ID.to_owned(),
            payload,
        }]
    );

    assert_eq!(count_rows(&store, "external_events"), 1);
    let mirrored = store
        .get_external_event(TEST_CALENDAR_ID, MOCK_FIRST_EVENT_ID)
        .expect("get")
        .expect("mirror row exists");
    assert_eq!(mirrored.id, record.id);
    assert_eq!(mirrored.title, PAYLOAD_TITLE);
}

#[test]
fn create_user_event_all_day_mirrors_all_day_flag() {
    let now = test_now();
    let payload = UserEventPayload {
        all_day: true,
        ..valid_payload(now)
    };
    let (store, _sync, record) = create_ok(now, &payload);

    assert!(
        record.all_day,
        "an all-day payload mirrors as all_day = true"
    );
    let mirrored = store
        .get_external_event(TEST_CALENDAR_ID, MOCK_FIRST_EVENT_ID)
        .expect("get")
        .expect("mirror row exists");
    assert!(mirrored.all_day, "the mirror row persists the all_day flag");
}

#[test]
fn create_user_event_provider_error_leaves_no_mirror_row() {
    let store = std::sync::Arc::new(test_store());
    let now = test_now();
    let sync =
        MockCalendarSync::new(true, HashMap::new()).with_user_event_error(PROVIDER_ERROR_MSG);
    let scheduler = DefaultScheduler;
    let trigger = make_trigger(&store);

    let err = create_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        &valid_payload(now),
        now,
    )
    .unwrap_err();
    assert!(
        matches!(err, AppError::CalendarSync(_)),
        "expected CalendarSync, got: {err:?}"
    );
    assert_eq!(
        count_rows(&store, "external_events"),
        0,
        "provider failure must not mirror anything"
    );
}

#[derive(Debug, Clone, Copy)]
enum BadInput {
    BlankCalendar,
    BlankTitle,
    NonPositiveDuration,
}

#[test_case(BadInput::BlankCalendar ; "blank calendar id")]
#[test_case(BadInput::BlankTitle ; "blank title")]
#[test_case(BadInput::NonPositiveDuration ; "start not before end")]
fn create_user_event_rejects_invalid_input(bad: BadInput) {
    let (store, now, sync, scheduler, trigger) = fresh_rig();

    let (calendar_id, payload) = match bad {
        BadInput::BlankCalendar => (BLANK_INPUT, valid_payload(now)),
        BadInput::BlankTitle => (
            TEST_CALENDAR_ID,
            UserEventPayload {
                title: BLANK_INPUT.to_owned(),
                ..valid_payload(now)
            },
        ),
        BadInput::NonPositiveDuration => {
            let instant = now + Duration::hours(PAYLOAD_END_HOURS);
            (
                TEST_CALENDAR_ID,
                UserEventPayload {
                    start: instant,
                    end: instant,
                    ..valid_payload(now)
                },
            )
        }
    };

    let err = create_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        calendar_id,
        &payload,
        now,
    )
    .unwrap_err();
    assert!(
        matches!(err, AppError::Validation(_)),
        "expected Validation, got: {err:?}"
    );
    assert_eq!(sync.get_recorded_user_event_ops(), []);
    assert_eq!(count_rows(&store, "external_events"), 0);
}

#[test]
fn update_user_event_writes_through_remirrors_preserving_row_id() {
    let store = std::sync::Arc::new(test_store());
    let now = test_now();
    let seed_id = seed_external_event(
        store.as_ref(),
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        SEED_TITLE,
        now,
    );

    let (sync, scheduler, trigger) = bare_rig(&store);
    let payload = UserEventPayload {
        title: UPDATED_TITLE.to_owned(),
        ..valid_payload(now)
    };

    let record = update_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        &payload,
        now,
    )
    .expect("update ok");

    assert_eq!(record.title, UPDATED_TITLE);
    assert_eq!(record.event_id, SEED_EVENT_ID);
    assert_eq!(
        record.id, seed_id,
        "returned record echoes the persisted row id, not a throwaway surrogate"
    );

    assert_eq!(
        sync.get_recorded_user_event_ops(),
        vec![UserEventOp::Update {
            calendar_id: TEST_CALENDAR_ID.to_owned(),
            event_id: SEED_EVENT_ID.to_owned(),
            payload,
        }]
    );

    let back = store
        .get_external_event(TEST_CALENDAR_ID, SEED_EVENT_ID)
        .expect("get")
        .expect("still mirrored");
    assert_eq!(back.id, seed_id, "row id preserved across update");
    assert_eq!(back.title, UPDATED_TITLE);
    assert_eq!(count_rows(&store, "external_events"), 1);
}

#[test]
fn update_user_event_unmirrored_is_not_found_and_skips_provider() {
    let (store, now, sync, scheduler, trigger) = fresh_rig();

    let err = update_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        MISSING_EVENT_ID,
        &valid_payload(now),
        now,
    )
    .unwrap_err();
    assert!(
        matches!(err, AppError::NotFound { .. }),
        "expected NotFound, got: {err:?}"
    );
    assert!(
        sync.get_recorded_user_event_ops().is_empty(),
        "provider must not be called for an unmirrored event"
    );
}

#[test]
fn update_user_event_provider_error_leaves_mirror_unchanged() {
    let store = std::sync::Arc::new(test_store());
    let now = test_now();
    seed_external_event(
        store.as_ref(),
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        SEED_TITLE,
        now,
    );
    let sync =
        MockCalendarSync::new(true, HashMap::new()).with_user_event_error(PROVIDER_ERROR_MSG);
    let scheduler = DefaultScheduler;
    let trigger = make_trigger(&store);

    let err = update_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        &UserEventPayload {
            title: "Should not persist".to_owned(),
            ..valid_payload(now)
        },
        now,
    )
    .unwrap_err();
    assert!(matches!(err, AppError::CalendarSync(_)), "got: {err:?}");

    let back = store
        .get_external_event(TEST_CALENDAR_ID, SEED_EVENT_ID)
        .expect("get")
        .expect("row still present");
    assert_eq!(back.title, SEED_TITLE, "mirror unchanged on provider error");
}

#[test]
fn delete_user_event_writes_through_and_removes_mirror() {
    let store = std::sync::Arc::new(test_store());
    let now = test_now();
    seed_external_event(
        store.as_ref(),
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        "Doomed",
        now,
    );
    let (sync, scheduler, trigger) = bare_rig(&store);

    delete_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        now,
    )
    .expect("delete ok");

    assert!(
        store
            .get_external_event(TEST_CALENDAR_ID, SEED_EVENT_ID)
            .expect("get")
            .is_none(),
        "mirror row removed"
    );
    assert_eq!(
        sync.get_recorded_user_event_ops(),
        vec![UserEventOp::Delete {
            calendar_id: TEST_CALENDAR_ID.to_owned(),
            event_id: SEED_EVENT_ID.to_owned(),
        }]
    );
}

#[test]
fn delete_user_event_unmirrored_is_not_found_and_skips_provider() {
    let (store, now, sync, scheduler, trigger) = fresh_rig();

    let err = delete_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        MISSING_EVENT_ID,
        now,
    )
    .unwrap_err();
    assert!(matches!(err, AppError::NotFound { .. }), "got: {err:?}");
    assert_eq!(sync.get_recorded_user_event_ops(), []);
}

#[test]
fn delete_user_event_provider_error_keeps_mirror_row() {
    let store = std::sync::Arc::new(test_store());
    let now = test_now();
    seed_external_event(
        store.as_ref(),
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        "Survivor",
        now,
    );
    let sync =
        MockCalendarSync::new(true, HashMap::new()).with_user_event_error(PROVIDER_ERROR_MSG);
    let scheduler = DefaultScheduler;
    let trigger = make_trigger(&store);

    let err = delete_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        SEED_EVENT_ID,
        now,
    )
    .unwrap_err();
    assert!(matches!(err, AppError::CalendarSync(_)), "got: {err:?}");
    assert!(
        store
            .get_external_event(TEST_CALENDAR_ID, SEED_EVENT_ID)
            .expect("get")
            .is_some(),
        "mirror row must survive a failed provider delete"
    );
}

#[test]
fn update_and_delete_reject_blank_event_id() {
    let (store, now, sync, scheduler, trigger) = fresh_rig();

    let update_err = update_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        BLANK_INPUT,
        &valid_payload(now),
        now,
    )
    .unwrap_err();
    assert!(
        matches!(update_err, AppError::Validation(_)),
        "got: {update_err:?}"
    );

    let delete_err = delete_user_event(
        store.as_ref(),
        &sync,
        &scheduler,
        &trigger,
        TEST_CALENDAR_ID,
        BLANK_INPUT,
        now,
    )
    .unwrap_err();
    assert!(
        matches!(delete_err, AppError::Validation(_)),
        "got: {delete_err:?}"
    );

    assert_eq!(sync.get_recorded_user_event_ops(), []);
}
