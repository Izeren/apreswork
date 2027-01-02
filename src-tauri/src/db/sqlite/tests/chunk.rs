// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for the `ChunkStore` implementation and chunk conversion helpers.

use chrono::{DateTime, Duration, Utc};
use test_case::test_case;

use super::{
    create_labeled_task, make_chunk_for_task, make_chunk_with_stored_task, make_test_task,
    FIXTURE_CHUNK_DURATION_MINUTES,
};
use crate::db::sqlite::chunk::{chunk_status_from_str, chunk_status_to_str};
use crate::db::sqlite::SqliteStore;
use crate::domain::enums::ChunkStatus;
use crate::domain::inputs::AgendaItem;
use crate::domain::models::Chunk;
use crate::test_support::fixture_base;
use crate::traits::storage::{ChunkStore, Store, TaskStore};

const HALF_CHUNK: i64 = FIXTURE_CHUNK_DURATION_MINUTES / 2;
const ONE_MINUTE: i64 = 1;
const EXPECTED_ONE_ROW: usize = 1;
const EXPECTED_TWO_ROWS: usize = 2;
const EXPECTED_THREE_ROWS: usize = 3;

#[test]
fn get_chunk_not_found() {
    let store = SqliteStore::new_in_memory();
    let result = store.get_chunk("nonexistent-id").expect("get_chunk");
    assert!(result.is_none());
}

#[test]
fn update_chunk_roundtrip() {
    let store = SqliteStore::new_in_memory();
    let mut chunk = make_chunk_with_stored_task(&store);
    store.create_chunk(&chunk).expect("create_chunk");

    chunk.status = ChunkStatus::Completed;
    chunk.is_fixed = true;
    chunk.logged_minutes = Some(LOGGED_MINUTES_FIXTURE);
    chunk.completed_at = Some(completed_at_fixture());
    chunk.google_event_id = Some(GCAL_EVENT_FIXTURE.to_owned());
    chunk.start_time = after_start(-FIXTURE_CHUNK_DURATION_MINUTES);
    chunk.end_time = fixture_base();
    store.update_chunk(&chunk).expect("update_chunk");

    let loaded = store
        .get_chunk(&chunk.id)
        .expect("get_chunk")
        .expect("chunk should exist");
    assert_eq!(loaded.status, ChunkStatus::Completed);
    assert!(loaded.is_fixed);
    assert_eq!(loaded.logged_minutes, Some(LOGGED_MINUTES_FIXTURE));
    assert_eq!(loaded.completed_at, chunk.completed_at);
    assert_eq!(loaded.google_event_id, Some(GCAL_EVENT_FIXTURE.to_owned()));
    assert_eq!(loaded.start_time, chunk.start_time);
    assert_eq!(loaded.end_time, chunk.end_time);
}

#[test]
fn delete_chunk_removes_chunk() {
    let store = SqliteStore::new_in_memory();
    let chunk = make_chunk_with_stored_task(&store);
    store.create_chunk(&chunk).expect("create_chunk");

    store.delete_chunk(&chunk.id).expect("delete_chunk");

    let loaded = store.get_chunk(&chunk.id).expect("get_chunk");
    assert!(loaded.is_none());
}

#[test]
fn get_chunks_for_task_filters_by_task() {
    let store = SqliteStore::new_in_memory();

    let chunk_a1 = make_chunk_with_stored_task(&store);
    store.create_chunk(&chunk_a1).expect("create chunk_a1");

    let chunk_a2 = Chunk {
        id: uuid::Uuid::new_v4().to_string(),
        start_time: after_start(FIXTURE_AGENDA_WINDOW_MINUTES),
        end_time: after_start(FIXTURE_AGENDA_WINDOW_MINUTES + FIXTURE_CHUNK_DURATION_MINUTES),
        ..chunk_a1
    };
    store.create_chunk(&chunk_a2).expect("create chunk_a2");

    let other_task_chunk = make_chunk_with_stored_task(&store);
    store
        .create_chunk(&other_task_chunk)
        .expect("create other_task_chunk");

    let chunks_a = store
        .get_chunks_for_task(&chunk_a2.task_id)
        .expect("get_chunks_for_task A");
    assert_eq!(chunks_a.len(), EXPECTED_TWO_ROWS);

    let chunks_other = store
        .get_chunks_for_task(&other_task_chunk.task_id)
        .expect("get_chunks_for_task other");
    assert_eq!(chunks_other.len(), EXPECTED_ONE_ROW);
}

#[test]
fn get_chunks_for_task_empty() {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);
    store.create_task(&task).expect("create_task");

    let chunks = store
        .get_chunks_for_task(&task.id)
        .expect("get_chunks_for_task");
    assert!(chunks.is_empty());
}

const FIXTURE_AGENDA_WINDOW_MINUTES: i64 = 2 * FIXTURE_CHUNK_DURATION_MINUTES;

fn after_start(minutes: i64) -> DateTime<Utc> {
    fixture_base() + Duration::minutes(minutes)
}

#[test_case(-HALF_CHUNK, HALF_CHUNK, EXPECTED_ONE_ROW ; "overlap from left")]
#[test_case(-3 * FIXTURE_CHUNK_DURATION_MINUTES, -2 * FIXTURE_CHUNK_DURATION_MINUTES, 0 ; "no overlap before")]
#[test_case(-FIXTURE_CHUNK_DURATION_MINUTES, 0, 0 ; "adjacent before exclusive")]
#[test_case(-FIXTURE_CHUNK_DURATION_MINUTES - ONE_MINUTE, -ONE_MINUTE, 0 ; "one minute before chunk start excluded")]
#[test_case(FIXTURE_CHUNK_DURATION_MINUTES, 2 * FIXTURE_CHUNK_DURATION_MINUTES, 0 ; "adjacent after exclusive")]
#[test_case(FIXTURE_CHUNK_DURATION_MINUTES + ONE_MINUTE, 2 * FIXTURE_CHUNK_DURATION_MINUTES, 0 ; "one minute after chunk end excluded")]
#[test_case(HALF_CHUNK, FIXTURE_CHUNK_DURATION_MINUTES + HALF_CHUNK, EXPECTED_ONE_ROW ; "overlap from right")]
#[test_case(-FIXTURE_CHUNK_DURATION_MINUTES, ONE_MINUTE, EXPECTED_ONE_ROW ; "one minute overlap from left")]
#[test_case(FIXTURE_CHUNK_DURATION_MINUTES - ONE_MINUTE, 2 * FIXTURE_CHUNK_DURATION_MINUTES, EXPECTED_ONE_ROW ; "one minute overlap from right")]
fn get_chunks_in_range_cases(start_offset: i64, end_offset: i64, expected_count: usize) {
    let store = SqliteStore::new_in_memory();
    let chunk = make_chunk_with_stored_task(&store);
    store.create_chunk(&chunk).expect("create_chunk");
    let result = store
        .get_chunks_in_range(after_start(start_offset), after_start(end_offset))
        .expect("get_chunks_in_range");
    assert_eq!(result.len(), expected_count);
}

/// Seeds the store with four chunks and returns them as (auto, fixed, completed, fixed and
/// completed), in that order. Panics when a chunk cannot be created.
fn seed_chunk_variants(store: &SqliteStore) -> (Chunk, Chunk, Chunk, Chunk) {
    let auto_chunk = make_chunk_with_stored_task(store);
    store.create_chunk(&auto_chunk).expect("create auto");

    let mut fixed_chunk = make_chunk_with_stored_task(store);
    fixed_chunk.is_fixed = true;
    store.create_chunk(&fixed_chunk).expect("create fixed");

    let mut completed_chunk = make_chunk_with_stored_task(store);
    completed_chunk.status = ChunkStatus::Completed;
    completed_chunk.completed_at = Some(completed_at_fixture());
    store
        .create_chunk(&completed_chunk)
        .expect("create completed");

    let mut fixed_completed = make_chunk_with_stored_task(store);
    fixed_completed.is_fixed = true;
    fixed_completed.status = ChunkStatus::Completed;
    fixed_completed.completed_at = Some(completed_at_fixture());
    store
        .create_chunk(&fixed_completed)
        .expect("create fixed+completed");

    (auto_chunk, fixed_chunk, completed_chunk, fixed_completed)
}

#[test]
fn get_fixed_or_completed_chunks_returns_correct_set() {
    let store = SqliteStore::new_in_memory();
    seed_chunk_variants(&store);

    let result = store
        .get_fixed_or_completed_chunks()
        .expect("get_fixed_or_completed_chunks");
    assert_eq!(result.len(), EXPECTED_THREE_ROWS);
}

#[test_case(0, false, false, true ; "auto")]
#[test_case(1, true, true, false ; "fixed")]
#[test_case(2, true, false, false ; "completed")]
#[test_case(3, true, false, false ; "fixed and completed")]
fn fixed_chunk_query_membership(
    variant_index: usize,
    in_fixed_or_completed: bool,
    in_fixed_scheduled: bool,
    in_auto: bool,
) {
    let store = SqliteStore::new_in_memory();
    let (auto_chunk, fixed_chunk, completed_chunk, fixed_completed) = seed_chunk_variants(&store);
    let variants = [auto_chunk, fixed_chunk, completed_chunk, fixed_completed];
    let id = &variants[variant_index].id;

    let auto = store.get_auto_chunks().expect("get_auto_chunks");
    assert_eq!(auto.iter().any(|c| &c.id == id), in_auto);

    let fixed_or_completed = store
        .get_fixed_or_completed_chunks()
        .expect("get_fixed_or_completed_chunks");
    assert_eq!(
        fixed_or_completed.iter().any(|c| &c.id == id),
        in_fixed_or_completed
    );

    let fixed_scheduled = store
        .get_fixed_scheduled_chunks()
        .expect("get_fixed_scheduled_chunks");
    assert_eq!(
        fixed_scheduled.iter().any(|c| &c.id == id),
        in_fixed_scheduled
    );
}

#[test_case(ChunkStatus::Scheduled, "scheduled" ; "scheduled")]
#[test_case(ChunkStatus::Completed, "completed" ; "completed")]
fn chunk_status_to_str_maps_variant(variant: ChunkStatus, expected_str: &str) {
    assert_eq!(chunk_status_to_str(variant), expected_str);
}

#[test_case("scheduled", Some(ChunkStatus::Scheduled) ; "scheduled parses")]
#[test_case("completed", Some(ChunkStatus::Completed) ; "completed parses")]
#[test_case("bogus", None ; "unknown rejected")]
#[test_case("Scheduled", None ; "uppercase rejected")]
#[test_case("", None ; "empty rejected")]
fn chunk_status_from_str_cases(input: &str, expected: Option<ChunkStatus>) {
    assert_eq!(chunk_status_from_str(input).ok(), expected);
}

/// Agenda items in the fixture window, which starts at `fixture_base()` and lasts
/// `FIXTURE_AGENDA_WINDOW_MINUTES`. Panics when the agenda query fails.
fn agenda_for_fixture_day(store: &SqliteStore) -> Vec<AgendaItem> {
    store
        .get_agenda_in_range(fixture_base(), after_start(FIXTURE_AGENDA_WINDOW_MINUTES))
        .expect("get_agenda_in_range")
}

#[test]
fn get_agenda_in_range_labels_no_cross_contamination() {
    let store = SqliteStore::new_in_memory();

    let task_a = create_labeled_task(&store, &["foo"]);
    let task_b = create_labeled_task(&store, &["bar"]);

    store
        .create_chunk(&make_chunk_for_task(&task_a.id))
        .expect("create chunk_a");
    store
        .create_chunk(&make_chunk_for_task(&task_b.id))
        .expect("create chunk_b");

    let items = agenda_for_fixture_day(&store);
    assert_eq!(items.len(), EXPECTED_TWO_ROWS);

    let item_a = items
        .iter()
        .find(|i| i.chunk.task_id == task_a.id)
        .expect("item for task_a");
    let item_b = items
        .iter()
        .find(|i| i.chunk.task_id == task_b.id)
        .expect("item for task_b");

    assert_eq!(item_a.task_labels, vec!["foo"]);
    assert_eq!(item_b.task_labels, vec!["bar"]);
}

/// A new in-memory store that holds one task with one chunk from `make_chunk_for_task`.
/// Panics when an insert fails.
fn store_with_one_chunk() -> SqliteStore {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);
    store.create_task(&task).expect("create task");
    store
        .create_chunk(&make_chunk_for_task(&task.id))
        .expect("create chunk");
    store
}

#[test]
fn get_agenda_in_range_no_labels_returns_empty_vec() {
    let store = store_with_one_chunk();

    let items = agenda_for_fixture_day(&store);
    assert_eq!(items.len(), EXPECTED_ONE_ROW);
    assert_eq!(items[0].task_labels, [] as [String; 0]);
}

#[test]
fn get_agenda_in_range_two_chunks_same_task_both_get_labels() {
    let store = SqliteStore::new_in_memory();

    let task = create_labeled_task(&store, &["shared"]);

    let chunk1 = Chunk {
        end_time: after_start(HALF_CHUNK),
        ..make_chunk_for_task(&task.id)
    };
    let chunk2 = Chunk {
        start_time: after_start(HALF_CHUNK),
        ..make_chunk_for_task(&task.id)
    };
    store.create_chunk(&chunk1).expect("create chunk1");
    store.create_chunk(&chunk2).expect("create chunk2");

    let items = agenda_for_fixture_day(&store);
    assert_eq!(items.len(), EXPECTED_TWO_ROWS);
    let labels: Vec<&[String]> = items.iter().map(|i| i.task_labels.as_slice()).collect();
    assert_eq!(
        labels,
        [["shared"]; EXPECTED_TWO_ROWS],
        "both agenda items must carry the task label"
    );
}

#[test_case(-2 * FIXTURE_CHUNK_DURATION_MINUTES, 0, 0 ; "range ends at chunk start exclusive")]
#[test_case(-2 * FIXTURE_CHUNK_DURATION_MINUTES - ONE_MINUTE, -ONE_MINUTE, 0 ; "one minute before chunk start excluded")]
#[test_case(FIXTURE_CHUNK_DURATION_MINUTES, 2 * FIXTURE_CHUNK_DURATION_MINUTES, 0 ; "range starts at chunk end exclusive")]
#[test_case(FIXTURE_CHUNK_DURATION_MINUTES + ONE_MINUTE, 2 * FIXTURE_CHUNK_DURATION_MINUTES, 0 ; "one minute after chunk end excluded")]
#[test_case(-2 * FIXTURE_CHUNK_DURATION_MINUTES, ONE_MINUTE, EXPECTED_ONE_ROW ; "one minute overlap from left")]
#[test_case(FIXTURE_CHUNK_DURATION_MINUTES - ONE_MINUTE, 2 * FIXTURE_CHUNK_DURATION_MINUTES, EXPECTED_ONE_ROW ; "one minute overlap from right")]
fn get_agenda_in_range_boundary_cases(start_offset: i64, end_offset: i64, expected_count: usize) {
    let store = store_with_one_chunk();

    let items = store
        .get_agenda_in_range(after_start(start_offset), after_start(end_offset))
        .expect("get_agenda_in_range");
    assert_eq!(items.len(), expected_count);
}

#[test_case(ChunkStatus::Scheduled, FIXTURE_CHUNK_DURATION_MINUTES - ONE_MINUTE, 0 ; "cutoff one minute before chunk end excluded")]
#[test_case(ChunkStatus::Scheduled, FIXTURE_CHUNK_DURATION_MINUTES, 0 ; "cutoff equal to chunk end excluded")]
#[test_case(ChunkStatus::Scheduled, FIXTURE_CHUNK_DURATION_MINUTES + ONE_MINUTE, EXPECTED_ONE_ROW ; "cutoff one minute after chunk end included")]
#[test_case(ChunkStatus::Completed, FIXTURE_CHUNK_DURATION_MINUTES + ONE_MINUTE, 0 ; "completed chunk past cutoff excluded")]
fn get_past_due_scheduled_chunks_cutoff_cases(
    status: ChunkStatus,
    cutoff_offset: i64,
    expected_count: usize,
) {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);
    store.create_task(&task).expect("create task");
    let mut chunk = make_chunk_for_task(&task.id);
    chunk.status = status;
    store.create_chunk(&chunk).expect("create chunk");

    let cutoff = after_start(cutoff_offset);
    let result = store
        .get_past_due_scheduled_chunks(cutoff)
        .expect("get_past_due_scheduled_chunks");
    assert_eq!(result.len(), expected_count);
}

const LOGGED_MINUTES_FIXTURE: i64 = 55;
const COMPLETED_AT_OFFSET_MINUTES: i64 = 5;
const GCAL_EVENT_FIXTURE: &str = "gcal-abc-123";

#[test_case(false, false, false ; "none set")]
#[test_case(true, false, false ; "logged only")]
#[test_case(false, true, false ; "completed only")]
#[test_case(false, false, true ; "gcal only")]
#[test_case(true, true, false ; "logged and completed")]
#[test_case(true, false, true ; "logged and gcal")]
#[test_case(false, true, true ; "completed and gcal")]
#[test_case(true, true, true ; "all set")]
fn create_chunk_optional_fields_roundtrip(has_logged: bool, has_completed: bool, has_gcal: bool) {
    let store = SqliteStore::new_in_memory();
    let mut chunk = make_chunk_with_stored_task(&store);
    chunk.logged_minutes = has_logged.then_some(LOGGED_MINUTES_FIXTURE);
    chunk.completed_at = has_completed.then(completed_at_fixture);
    chunk.google_event_id = has_gcal.then(|| GCAL_EVENT_FIXTURE.to_owned());
    store.create_chunk(&chunk).expect("create_chunk");
    let loaded = store
        .get_chunk(&chunk.id)
        .expect("get_chunk")
        .expect("chunk should exist");
    assert_eq!(loaded.id, chunk.id);
    assert_eq!(loaded.task_id, chunk.task_id);
    assert_eq!(loaded.start_time, chunk.start_time);
    assert_eq!(loaded.end_time, chunk.end_time);
    assert_eq!(loaded.status, chunk.status);
    assert_eq!(loaded.is_fixed, chunk.is_fixed);
    assert_eq!(loaded.logged_minutes, chunk.logged_minutes);
    assert_eq!(loaded.completed_at, chunk.completed_at);
    assert_eq!(loaded.google_event_id, chunk.google_event_id);
}

fn completed_at_fixture() -> DateTime<Utc> {
    after_start(FIXTURE_CHUNK_DURATION_MINUTES + COMPLETED_AT_OFFSET_MINUTES)
}

#[test]
fn get_fixed_scheduled_chunks_via_tx_store_visible_in_transaction() {
    let store = SqliteStore::new_in_memory();
    let (_, fixed_chunk, ..) = seed_chunk_variants(&store);

    store
        .with_tx(&mut |tx| {
            let result = tx.get_fixed_scheduled_chunks()?;
            assert_eq!(result.len(), EXPECTED_ONE_ROW);
            assert_eq!(result[0].id, fixed_chunk.id);
            Ok(())
        })
        .expect("with_tx");
}

#[test]
fn delete_task_cascades_to_chunks() {
    let store = SqliteStore::new_in_memory();
    let chunk = make_chunk_with_stored_task(&store);
    store.create_chunk(&chunk).expect("create_chunk");

    assert!(store.get_chunk(&chunk.id).expect("get").is_some());

    store.delete_task(&chunk.task_id).expect("delete_task");

    let loaded = store.get_chunk(&chunk.id).expect("get_chunk after delete");
    assert!(
        loaded.is_none(),
        "chunk should be cascade-deleted with task"
    );
}
