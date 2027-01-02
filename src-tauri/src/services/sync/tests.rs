// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use test_case::test_case;

use super::test_util::{count_rows, make_trigger};
use super::{
    disconnect_provider, get_pull_calendars, parse_pull_calendar_ids, pull_and_reschedule,
    pull_external_events, set_pull_calendars, KEY_PULL_CALENDAR_IDS, PULL_WINDOW_BACK_DAYS,
};
use crate::calendar::google::{GoogleCalendarSync, GoogleCredentials, GoogleEndpoints};
use crate::calendar::google_token::{KeyringStore, PersistedCredential};
use crate::calendar::noop::NoopCalendarSync;
use crate::db::sqlite::SqliteStore;
use crate::domain::models::{Chunk, ChunkSyncState, ExternalEventRecord, GoogleAuthState, Task};
use crate::error::AppError;
use crate::scheduler::engine::DefaultScheduler;
use crate::test_support::calendar::{make_event, MockCalendarSync};
use crate::test_support::TestClock;
use crate::test_support::{
    default_config, seed_chunk, seed_task, test_now, test_store, test_store_with_config,
};
use crate::traits::calendar_sync::ExternalEvent;
use crate::traits::storage::{
    ChunkSyncStateStore, ConfigStore, ExternalEventStore, GoogleAuthStore,
};

/// One day wider than the pull lookback. The query bounds cover the rows that a pull writes;
/// older mirrored rows fall outside them.
const PULL_LOOKBACK_PAD_DAYS: i64 = PULL_WINDOW_BACK_DAYS + 1;
const TEST_HORIZON_DAYS: i64 = 30;
const HISTORICAL_OFFSET_DAYS: i64 = 60;
const HISTORICAL_EVENT_DAYS_BACK: i64 = 55;
const HISTORICAL_WINDOW_END_DAYS: i64 = 50;
const TEST_EVENT_LEN_HOURS: i64 = 1;
const TEST_WINDOW_AFTER_HOURS: i64 = 2;
const SECOND_PULL_OFFSET_SECS: i64 = 1;
const TEST_CLIENT_TIMEOUT_SECS: u64 = 5;
const TEST_TOKEN_TTL_HOURS: i64 = 1;
const TEST_WINDOW_PAD_HOURS: i64 = 1;
const EXPECTED_CALENDAR_CALLS: usize = 2;
const EXPECTED_SEEDED_CALENDAR_ROWS: i64 = 2;
const EXPECTED_MIRRORED_ROWS: i64 = 3;
const EXPECTED_SINGLE_ROW: i64 = 1;
const UNREACHABLE_BASE_URL: &str = "http://127.0.0.1:1";
const EXPECTED_HISTORICAL_ROWS: usize = 1;

/// Builds an in-memory store with a connected calendar `cal-id`, one mirrored
/// event `gcal-ev-1`, and one chunk `c-sync` with its sync state.
/// Panics when a seed write fails.
fn make_store_with_sync_data() -> SqliteStore {
    let store = SqliteStore::new_in_memory();

    store
        .set_google_auth(&GoogleAuthState {
            calendar_id: Some("cal-id".to_owned()),
            connected_at: None,
        })
        .expect("seed google_auth");

    let event = ext_event_record(
        "ev-1",
        "cal-id",
        "gcal-ev-1",
        "Test event",
        true,
        test_now(),
    );
    let window_start = test_now() - Duration::hours(TEST_WINDOW_PAD_HOURS);
    let window_end = test_now() + Duration::hours(TEST_WINDOW_AFTER_HOURS);
    store
        .replace_external_events_in_window("cal-id", window_start, window_end, &[event])
        .expect("seed external_events");

    // FK: chunk_sync_state needs a task and a chunk first.
    let task = Task::test_default().with_id("t-sync");
    seed_task(&store, &task);
    let chunk = Chunk::test_default().with_id("c-sync").with_task("t-sync");
    seed_chunk(&store, &chunk);
    store
        .upsert_chunk_sync_state(&ChunkSyncState {
            chunk_id: "c-sync".to_owned(),
            event_id: "gcal-ev-1".to_owned(),
            etag: None,
            synced_start: chunk.start_time,
            synced_end: chunk.end_time,
            synced_title: "Sync task".to_owned(),
            synced_description: String::new(),
            updated_at: chunk.updated_at,
        })
        .expect("seed chunk_sync_state");

    store
}

/// Test record of an external event that starts at `start_time`. The end is
/// `TEST_EVENT_LEN_HOURS` after the start, `declined` and `all_day` are false, and `updated_at`
/// is `start_time`.
fn ext_event_record(
    id: &str,
    calendar_id: &str,
    event_id: &str,
    title: &str,
    busy: bool,
    start_time: DateTime<Utc>,
) -> ExternalEventRecord {
    ExternalEventRecord {
        id: id.to_owned(),
        calendar_id: calendar_id.to_owned(),
        event_id: event_id.to_owned(),
        title: title.to_owned(),
        description: None,
        start_time,
        end_time: start_time + Duration::hours(TEST_EVENT_LEN_HOURS),
        busy,
        declined: false,
        all_day: false,
        updated_at: start_time,
    }
}

/// Stores `ids` as the `pull_calendar_ids` config value without validation. `ids` must be JSON
/// array text. Panics when the config write fails.
fn select_pull_calendars(store: &SqliteStore, ids: &str) {
    store
        .set_config_value(KEY_PULL_CALENDAR_IDS, ids)
        .expect("set cal ids");
}

fn store_with_pull_calendars(ids: &str) -> SqliteStore {
    let store = test_store_with_config(default_config());
    select_pull_calendars(&store, ids);
    store
}

/// A `MockCalendarSync` event map holding one calendar's events, built from
/// `(event_id, title, busy)` triples that all share `now` as their start time.
fn single_cal_events(
    calendar_id: &str,
    specs: &[(&str, &str, bool)],
    now: DateTime<Utc>,
) -> HashMap<String, Vec<ExternalEvent>> {
    let events = specs
        .iter()
        .map(|(event_id, title, busy)| make_event(calendar_id, event_id, title, *busy, now))
        .collect();
    HashMap::from([(calendar_id.to_owned(), events)])
}

/// Query bounds: the start is `PULL_LOOKBACK_PAD_DAYS` days before `now`, and the end is
/// `TEST_HORIZON_DAYS` days after `now`.
fn lookback_to_horizon(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    (
        now - Duration::days(PULL_LOOKBACK_PAD_DAYS),
        now + Duration::days(TEST_HORIZON_DAYS),
    )
}

/// Gives a default-config test store, the test `now`, and the query bounds `start` and `end`
/// from `lookback_to_horizon`, in that order.
fn deselection_test_store() -> (SqliteStore, DateTime<Utc>, DateTime<Utc>, DateTime<Utc>) {
    let store = test_store_with_config(default_config());
    let now = test_now();
    let (start, end) = lookback_to_horizon(now);
    (store, now, start, end)
}

/// Stores one `cal-b` event that starts at `now` in the window `[window_start, window_end]`,
/// replacing the `cal-b` rows in that window. Panics when the write fails.
fn seed_cal_b_event(
    store: &SqliteStore,
    now: DateTime<Utc>,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) {
    let event = ext_event_record("row-b", "cal-b", "ev-b1", "Event B", true, now);
    store
        .replace_external_events_in_window("cal-b", window_start, window_end, &[event])
        .expect("seed cal-b");
}

/// Selects the pull calendars `ids`, then pulls once from an available calendar that has no
/// events. Gives that calendar, so the caller can pull again or read its calls. Panics when the
/// config write or the pull fails.
fn pull_with_selection(store: &SqliteStore, ids: &str, now: DateTime<Utc>) -> MockCalendarSync {
    select_pull_calendars(store, ids);
    let sync = MockCalendarSync::new(true, HashMap::new());
    pull_external_events(store, &sync, now, &TestClock).expect("pull ok");
    sync
}

/// Pulls from an available calendar that has no events, and checks that the
/// `external_events` row count stays `expected`. Panics when the count is not
/// `expected` before the pull or after it, with `msg` as the message of the
/// second check. Panics when `pull_external_events` returns an error.
fn assert_empty_pull_preserves_count(
    store: &SqliteStore,
    now: DateTime<Utc>,
    expected: i64,
    msg: &str,
) {
    assert_eq!(count_rows(store, "external_events"), expected);
    let sync = MockCalendarSync::new(true, HashMap::new());
    pull_external_events(store, &sync, now, &TestClock).expect("pull ok");
    assert_eq!(count_rows(store, "external_events"), expected, "{msg}");
}

#[test]
fn disconnect_provider_clears_all_sync_tables() {
    let keyring = KeyringStore::with_mock_entry(std::sync::Arc::new(
        keyring::Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default())),
    ));
    keyring
        .save(&PersistedCredential {
            refresh_token: Some("rt".to_owned()),
            expires_at: test_now() + Duration::hours(TEST_TOKEN_TTL_HOURS),
        })
        .expect("seed keyring credential");

    let provider = GoogleCalendarSync::with_mock_keyring(
        GoogleCredentials {
            client_id: "ci".to_owned(),
            client_secret: "cs".to_owned(),
        },
        keyring.clone(),
        GoogleEndpoints {
            auth_url: format!("{UNREACHABLE_BASE_URL}/auth"),
            token_url: format!("{UNREACHABLE_BASE_URL}/token"),
            api_base_url: format!("{UNREACHABLE_BASE_URL}/api"),
        },
        std::time::Duration::from_secs(TEST_CLIENT_TIMEOUT_SECS),
    );

    let store = make_store_with_sync_data();

    disconnect_provider(&store, &provider).expect("disconnect_provider");

    assert_eq!(
        count_rows(&store, "google_auth"),
        0,
        "google_auth must be empty"
    );
    assert_eq!(
        count_rows(&store, "chunk_sync_state"),
        0,
        "chunk_sync_state must be empty"
    );
    assert_eq!(
        count_rows(&store, "external_events"),
        0,
        "external_events must be empty"
    );

    assert!(
        keyring.load().expect("load").is_none(),
        "keyring credential must be deleted after disconnect"
    );
}

#[test]
fn disconnect_provider_error_propagates_db_rows_remain() {
    let store = make_store_with_sync_data();
    let sync = MockCalendarSync::new(false, HashMap::new()).with_disconnect_error();
    let err = disconnect_provider(&store, &sync).unwrap_err();
    assert!(
        matches!(err, AppError::CalendarSync(_)),
        "expected CalendarSync error, got: {err:?}"
    );

    // DB rows must be untouched: provider error aborts before the with_tx.
    assert_eq!(
        count_rows(&store, "google_auth"),
        EXPECTED_SINGLE_ROW,
        "google_auth must be untouched on provider error"
    );
    assert_eq!(
        count_rows(&store, "chunk_sync_state"),
        EXPECTED_SINGLE_ROW,
        "chunk_sync_state must be untouched on provider error"
    );
    assert_eq!(
        count_rows(&store, "external_events"),
        EXPECTED_SINGLE_ROW,
        "external_events must be untouched on provider error"
    );
}

#[test]
fn disconnect_provider_noop_clears_db_tables() {
    // NoopCalendarSync.disconnect() always returns Ok(());
    let store = make_store_with_sync_data();
    disconnect_provider(&store, &NoopCalendarSync).expect("disconnect noop");
    assert_eq!(count_rows(&store, "google_auth"), 0);
    assert_eq!(count_rows(&store, "chunk_sync_state"), 0);
    assert_eq!(count_rows(&store, "external_events"), 0);
}

/// Asserts that two `Ok` results hold equal values. Two `AppError::Validation` results match
/// each other whatever their messages are. Any other pair of results panics, also when both are
/// equal errors of another variant.
fn assert_ids_result(got: Result<Vec<String>, AppError>, want: Result<Vec<String>, AppError>) {
    match (got, want) {
        (Ok(got), Ok(want)) => assert_eq!(got, want),
        (Err(AppError::Validation(_)), Err(AppError::Validation(_))) => {}
        (got, want) => panic!("expected {want:?}, got {got:?}"),
    }
}

#[test_case(None, Ok(vec![]) ; "none_returns_empty")]
#[test_case(Some(""), Ok(vec![]) ; "empty_string_returns_empty")]
#[test_case(Some("   "), Ok(vec![]) ; "whitespace_only_returns_empty")]
#[test_case(Some("[]"), Ok(vec![]) ; "empty_array_returns_empty")]
#[test_case(
    Some(r#"["a","b"]"#),
    Ok(vec!["a".to_owned(), "b".to_owned()]);
    "two_ids_parsed"
)]
#[test_case(Some("not json"), Err(AppError::Validation(String::new())) ; "invalid_json_validation_error")]
#[test_case(Some("[1,2]"), Err(AppError::Validation(String::new())) ; "array_of_numbers_validation_error")]
// test_case passes Option<&str> and a Result by value; the Ok variant uses
// owned Strings so parameters are fully self-contained.
#[allow(clippy::needless_pass_by_value)]
fn parse_pull_calendar_ids_parametrized(
    raw: Option<&str>,
    expected: Result<Vec<String>, AppError>,
) {
    let result = parse_pull_calendar_ids(raw);
    assert_ids_result(result, expected);
}

#[test_case(None, Ok(vec![]) ; "unset_returns_empty")]
#[test_case(Some(r#"["a","b"]"#), Ok(vec!["a".to_owned(), "b".to_owned()]) ; "set_returns_values")]
#[test_case(
    Some("not-json"),
    Err(AppError::Validation(String::new()));
    "malformed_returns_validation_error"
)]
// see parse_pull_calendar_ids_parametrized
#[allow(clippy::needless_pass_by_value)]
fn get_pull_calendars_parametrized(raw: Option<&str>, expected: Result<Vec<String>, AppError>) {
    let store = test_store_with_config(default_config());
    if let Some(v) = raw {
        store
            .set_config_value(KEY_PULL_CALENDAR_IDS, v)
            .expect("set");
    }
    let result = get_pull_calendars(&store);
    assert_ids_result(result, expected);
}

#[test_case(&["cal-a", "cal-b"], r#"["cal-a","cal-b"]"# ; "two_ids")]
#[test_case(&[], "[]" ; "empty_list")]
fn set_pull_calendars_writes_raw_json(ids: &[&str], expected_raw: &str) {
    let store = test_store_with_config(default_config());
    let owned: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
    set_pull_calendars(&store, &owned).expect("set ok");
    let raw = store
        .get_config_value(KEY_PULL_CALENDAR_IDS)
        .expect("get raw")
        .expect("value must exist");
    assert_eq!(raw, expected_raw);
}

#[test_case(
    vec!["a".to_owned(), "b".to_owned(), "a".to_owned()],
    vec!["a".to_owned(), "b".to_owned()];
    "dedup_preserves_first_seen_order"
)]
#[test_case(
    vec!["x".to_owned(), "y".to_owned(), "z".to_owned(), "y".to_owned()],
    vec!["x".to_owned(), "y".to_owned(), "z".to_owned()];
    "dedup_middle_duplicate"
)]
#[test_case(
    vec!["  cal-a  ".to_owned(), " cal-b".to_owned()],
    vec!["cal-a".to_owned(), "cal-b".to_owned()];
    "trims_whitespace"
)]
#[test_case(
    vec!["cal-1".to_owned(), "cal-2".to_owned(), "cal-3".to_owned()],
    vec!["cal-1".to_owned(), "cal-2".to_owned(), "cal-3".to_owned()];
    "roundtrip"
)]
// see parse_pull_calendar_ids_parametrized
#[allow(clippy::needless_pass_by_value)]
fn set_pull_calendars_deduplicates(input: Vec<String>, expected: Vec<String>) {
    let store = test_store_with_config(default_config());
    set_pull_calendars(&store, &input).expect("set ok");
    let ids_back = get_pull_calendars(&store).expect("get ok");
    assert_eq!(ids_back, expected);
}

#[test]
fn set_pull_calendars_blank_id_returns_validation_error_and_does_not_write() {
    let store = test_store_with_config(default_config());
    // migration_001.rs seeds pull_calendar_ids to "".
    let before = store
        .get_config_value(KEY_PULL_CALENDAR_IDS)
        .expect("get before");

    let ids = vec!["cal-a".to_owned(), "   ".to_owned()];
    let err = set_pull_calendars(&store, &ids).unwrap_err();
    assert!(
        matches!(err, AppError::Validation(_)),
        "expected Validation error, got: {err:?}"
    );

    let after = store
        .get_config_value(KEY_PULL_CALENDAR_IDS)
        .expect("get after");
    assert_eq!(
        after, before,
        "config key must be unchanged when set_pull_calendars returns an error"
    );
}

#[test]
fn pull_noop_when_unavailable() {
    let store = store_with_pull_calendars(r#"["cal-a"]"#);

    let sync = MockCalendarSync::new(false, HashMap::new());
    let now = test_now();

    pull_external_events(&store, &sync, now, &TestClock).expect("pull ok");

    assert!(
        sync.recorded_calls().is_empty(),
        "no list_events calls when unavailable"
    );
    assert_eq!(count_rows(&store, "external_events"), 0);
}

#[test]
fn pull_noop_when_no_calendars_selected() {
    let store = test_store_with_config(default_config());

    let sync = MockCalendarSync::new(true, HashMap::new());
    let now = test_now();

    pull_external_events(&store, &sync, now, &TestClock).expect("pull ok");

    assert_eq!(sync.recorded_calls(), []);
}

#[test]
fn pull_mirrors_selected_calendars() {
    let store = store_with_pull_calendars(r#"["cal-a","cal-b"]"#);

    let now = test_now();
    let mut events = HashMap::new();
    events.insert(
        "cal-a".to_owned(),
        vec![
            make_event("cal-a", "ev-a1", "Alpha 1", true, now),
            make_event("cal-a", "ev-a2", "Alpha 2", false, now),
        ],
    );
    events.insert(
        "cal-b".to_owned(),
        vec![make_event("cal-b", "ev-b1", "Beta 1", true, now)],
    );

    let sync = MockCalendarSync::new(true, events);

    pull_external_events(&store, &sync, now, &TestClock).expect("pull ok");

    assert_eq!(
        count_rows(&store, "external_events"),
        EXPECTED_MIRRORED_ROWS,
        "mirror must hold all provider events"
    );

    let (start, end) = lookback_to_horizon(now);
    let mirrored = store
        .get_external_events_in_range(start, end)
        .expect("get events");
    assert_eq!(
        i64::try_from(mirrored.len()),
        Ok(EXPECTED_MIRRORED_ROWS),
        "the range query must return every mirrored row"
    );
    for row in &mirrored {
        assert_eq!(
            row.updated_at, now,
            "row {} must have updated_at == now",
            row.event_id
        );
    }
}

#[test]
fn pull_window_spans_back_days_to_horizon() {
    let store = store_with_pull_calendars(r#"["cal-a","cal-b"]"#);

    let now = test_now();
    let sync = MockCalendarSync::new(true, HashMap::new());

    pull_external_events(&store, &sync, now, &TestClock).expect("pull ok");

    let calls = sync.recorded_calls();
    assert_eq!(
        calls.len(),
        EXPECTED_CALENDAR_CALLS,
        "one call per calendar"
    );

    let config = store.get_config().expect("config");
    let expected_start = now - Duration::days(PULL_WINDOW_BACK_DAYS);
    let expected_end = now + Duration::days(config.planning_horizon_days);

    for (cal, start, end) in &calls {
        assert_eq!(
            *start, expected_start,
            "window start for {cal} must be now - PULL_WINDOW_BACK_DAYS"
        );
        assert_eq!(
            *end, expected_end,
            "window end for {cal} must be now + planning_horizon_days"
        );
    }
}

#[test]
fn pull_second_run_applies_remote_changes() {
    let store = store_with_pull_calendars(r#"["cal-a"]"#);

    let now = test_now();

    let events_v1 = single_cal_events(
        "cal-a",
        &[("ev-A", "Original A", true), ("ev-B", "Event B", true)],
        now,
    );
    let sync_v1 = MockCalendarSync::new(true, events_v1);
    pull_external_events(&store, &sync_v1, now, &TestClock).expect("first pull ok");

    let (start, end) = lookback_to_horizon(now);
    let after_first = store
        .get_external_events_in_range(start, end)
        .expect("get after first");
    let row_a = after_first
        .iter()
        .find(|e| e.event_id == "ev-A")
        .expect("ev-A exists after first pull");
    let row_a_id = row_a.id.as_str();

    let now2 = now + Duration::seconds(SECOND_PULL_OFFSET_SECS);
    let events_v2 = single_cal_events(
        "cal-a",
        &[("ev-A", "Updated A", true), ("ev-C", "New C", false)],
        now2,
    );
    let sync_v2 = MockCalendarSync::new(true, events_v2);
    pull_external_events(&store, &sync_v2, now2, &TestClock).expect("second pull ok");

    let after_second = store
        .get_external_events_in_range(start, end)
        .expect("get after second");

    let event_ids: Vec<&str> = after_second.iter().map(|e| e.event_id.as_str()).collect();
    assert!(event_ids.contains(&"ev-A"), "ev-A must still exist");
    assert!(event_ids.contains(&"ev-C"), "ev-C must be present");
    assert!(!event_ids.contains(&"ev-B"), "ev-B must be removed");

    let updated_a = after_second
        .iter()
        .find(|e| e.event_id == "ev-A")
        .expect("ev-A in second pull");
    assert_eq!(
        updated_a.id, row_a_id,
        "ev-A row id must be preserved across updates"
    );
    assert_eq!(updated_a.title, "Updated A", "ev-A title must be updated");
    assert_eq!(
        updated_a.updated_at, now2,
        "ev-A updated_at must reflect second pull time"
    );
}

#[test]
fn pull_error_on_second_calendar_keeps_first() {
    let store = store_with_pull_calendars(r#"["cal-a","cal-b"]"#);

    let now = test_now();
    let events = single_cal_events("cal-a", &[("ev-a1", "From A", true)], now);
    let sync = MockCalendarSync::new(true, events)
        .with_calendar_error("cal-b", AppError::CalendarSync("network error".into()));

    let err = pull_external_events(&store, &sync, now, &TestClock).unwrap_err();
    assert!(
        matches!(err, AppError::CalendarSync(_)),
        "expected CalendarSync error, got: {err:?}"
    );

    // cal-a was processed first → its row must be mirrored.
    assert_eq!(
        count_rows(&store, "external_events"),
        EXPECTED_SINGLE_ROW,
        "cal-a events must be mirrored even when cal-b fails"
    );
    let (start, end) = lookback_to_horizon(now);
    let rows = store.get_external_events_in_range(start, end).expect("get");
    assert_eq!(rows[0].calendar_id, "cal-a");
}

#[test]
fn deselected_calendar_rows_cleared_on_pull() {
    let (store, now, window_start, window_end) = deselection_test_store();

    let ev_a = ext_event_record("row-a", "cal-a", "ev-a1", "Event A", true, now);
    store
        .replace_external_events_in_window("cal-a", window_start, window_end, &[ev_a])
        .expect("seed cal-a");
    seed_cal_b_event(&store, now, window_start, window_end);
    assert_eq!(
        count_rows(&store, "external_events"),
        EXPECTED_SEEDED_CALENDAR_ROWS
    );

    pull_with_selection(&store, r#"["cal-a"]"#, now);

    let events = store
        .get_external_events_in_range(window_start, window_end)
        .expect("get");
    assert!(
        !events.iter().any(|e| e.calendar_id == "cal-b"),
        "cal-b rows must be removed for deselected calendar"
    );
}

#[test]
fn deselected_calendar_rows_cleared_idempotent() {
    let (store, now, window_start, window_end) = deselection_test_store();
    seed_cal_b_event(&store, now, window_start, window_end);

    let sync = pull_with_selection(&store, r#"["cal-a"]"#, now);
    let rows_after_first = count_rows(&store, "external_events");
    pull_external_events(&store, &sync, now, &TestClock).expect("second pull ok (idempotent)");

    let events = store
        .get_external_events_in_range(window_start, window_end)
        .expect("get");
    assert!(
        !events.iter().any(|e| e.calendar_id == "cal-b"),
        "cal-b rows must stay removed"
    );
    assert_eq!(count_rows(&store, "external_events"), rows_after_first);
}

#[test]
fn empty_selection_clears_all_mirror_rows_on_pull() {
    let (store, now, window_start, window_end) = deselection_test_store();
    seed_cal_b_event(&store, now, window_start, window_end);

    let sync = pull_with_selection(&store, "[]", now);

    assert_eq!(count_rows(&store, "external_events"), 0);
    assert_eq!(sync.recorded_calls(), []);
}

#[test]
fn selected_calendar_rows_not_touched_on_pull() {
    let store = test_store_with_config(default_config());

    let now = test_now();
    let window_start = now - Duration::days(HISTORICAL_OFFSET_DAYS);
    let window_end = now - Duration::days(HISTORICAL_WINDOW_END_DAYS);
    // Seed a historical event outside the pull window, so the pull below does not remove it.
    let ev_a = ext_event_record(
        "hist-a",
        "cal-a",
        "hist-ev",
        "Historical",
        false,
        now - Duration::days(HISTORICAL_EVENT_DAYS_BACK),
    );
    store
        .replace_external_events_in_window("cal-a", window_start, window_end, &[ev_a])
        .expect("seed hist event");

    select_pull_calendars(&store, r#"["cal-a"]"#);

    assert_empty_pull_preserves_count(
        &store,
        now,
        EXPECTED_SINGLE_ROW,
        "selected calendar historical row must not be removed by cleanup",
    );
}

#[test]
fn pull_and_reschedule_mirrors_events() {
    let store = std::sync::Arc::new(test_store());
    select_pull_calendars(&store, r#"["cal-a"]"#);

    let now = test_now();
    let events = single_cal_events("cal-a", &[("ev-1", "Event 1", true)], now);
    let sync = MockCalendarSync::new(true, events);
    let scheduler = DefaultScheduler;
    let trigger = make_trigger(&store);

    let result = pull_and_reschedule(store.as_ref(), &sync, &scheduler, &trigger, now, &TestClock);

    assert!(
        result.is_ok(),
        "pull_and_reschedule must succeed: {result:?}"
    );

    assert_eq!(
        count_rows(&store, "external_events"),
        EXPECTED_SINGLE_ROW,
        "mirror row must exist after pull_and_reschedule"
    );
}

#[test]
fn pull_and_reschedule_pull_error_propagates() {
    let store = std::sync::Arc::new(test_store());
    select_pull_calendars(&store, r#"["cal-err"]"#);

    let now = test_now();
    let sync = MockCalendarSync::new(true, HashMap::new())
        .with_calendar_error("cal-err", AppError::CalendarSync("network timeout".into()));
    let scheduler = DefaultScheduler;
    let trigger = make_trigger(&store);

    let err = pull_and_reschedule(store.as_ref(), &sync, &scheduler, &trigger, now, &TestClock)
        .unwrap_err();
    assert!(
        matches!(err, AppError::CalendarSync(_)),
        "expected CalendarSync error, got: {err:?}"
    );

    assert_eq!(
        count_rows(&store, "external_events"),
        0,
        "no mirror rows must exist when pull errors"
    );
}

#[test]
fn pull_events_outside_window_retained() {
    let store = store_with_pull_calendars(r#"["cal-a"]"#);

    let now = test_now();

    // see selected_calendar_rows_not_touched_on_pull
    let hist_start = now - Duration::days(HISTORICAL_OFFSET_DAYS);
    let hist_end = hist_start + Duration::hours(TEST_EVENT_LEN_HOURS);
    let window_start = hist_start - Duration::hours(TEST_WINDOW_PAD_HOURS);
    let window_end = hist_end + Duration::hours(TEST_WINDOW_PAD_HOURS);
    let historical = ext_event_record(
        "hist-row",
        "cal-a",
        "hist-ev",
        "Ancient event",
        false,
        hist_start,
    );
    store
        .replace_external_events_in_window("cal-a", window_start, window_end, &[historical])
        .expect("seed historical event");

    assert_empty_pull_preserves_count(
        &store,
        now,
        EXPECTED_SINGLE_ROW,
        "historical event outside pull window must be retained",
    );
    let rows = store
        .get_external_events_in_range(window_start, window_end)
        .expect("get historical");
    assert_eq!(rows.len(), EXPECTED_HISTORICAL_ROWS);
    assert_eq!(rows[0].event_id, "hist-ev");
}
