// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! [`CommentStore`] tests: CRUD roundtrips, newest-first ordering, FK
//! integrity (cascade delete with the task), and transaction-scoped access.

use chrono::{DateTime, TimeZone, Utc};
use test_case::test_case;

use super::make_test_task;
use crate::db::sqlite::SqliteStore;
use crate::domain::models::Comment;
use crate::error::AppError;
use crate::traits::storage::{CommentStore, Store, TaskStore};

const COMMENT_FIXTURE_DAY: u32 = 13;
const COMMENT_EDIT_DAY: u32 = 14;
const COMMENT_FIXTURE_YEAR: i32 = 2026;
const COMMENT_FIXTURE_MONTH: u32 = 7;
const CREATED_HOUR: u32 = 10;
const UPDATED_HOUR: u32 = 11;
const EDITED_HOUR: u32 = 9;
const EARLY_HOUR: u32 = 8;
const LATE_HOUR: u32 = 12;

fn test_instant(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(COMMENT_FIXTURE_YEAR, COMMENT_FIXTURE_MONTH, day, hour, 0, 0)
        .unwrap()
}

fn store_with_task() -> (SqliteStore, String) {
    let store = SqliteStore::new_in_memory();
    let task = make_test_task(&store);
    store.create_task(&task).expect("create task");
    (store, task.id)
}

fn make_comment(task_id: &str, id: &str) -> Comment {
    Comment::test_default().with_id(id).with_task(task_id)
}

fn seed_and_list_ids(store: &SqliteStore, task_id: &str, entries: &[(&str, u32)]) -> Vec<String> {
    for (id, hour) in entries {
        let ts = test_instant(COMMENT_FIXTURE_DAY, *hour);
        store
            .create_comment(&make_comment(task_id, id).with_timestamps(ts, ts))
            .expect("create");
    }
    store
        .list_comments_for_task(task_id)
        .expect("list")
        .into_iter()
        .map(|c| c.id)
        .collect()
}

#[test]
fn create_and_get_roundtrip() {
    let (store, task_id) = store_with_task();
    let created = test_instant(COMMENT_FIXTURE_DAY, CREATED_HOUR);
    let updated = test_instant(COMMENT_FIXTURE_DAY, UPDATED_HOUR);
    let comment = make_comment(&task_id, "c-1")
        .with_author("User")
        .with_timestamps(created, updated);

    store.create_comment(&comment).expect("create comment");
    let fetched = store
        .get_comment("c-1")
        .expect("get comment")
        .expect("comment exists");

    assert_eq!(fetched, comment);
}

#[test]
fn get_missing_returns_none() {
    let (store, _task_id) = store_with_task();
    assert_eq!(store.get_comment("nope").expect("get"), None);
}

#[test]
fn update_writes_editable_fields_only() {
    let (store, task_id) = store_with_task();
    let comment = make_comment(&task_id, "c-1");
    store.create_comment(&comment).expect("create");

    let new_updated = test_instant(COMMENT_EDIT_DAY, EDITED_HOUR);
    let mut edited = comment.clone();
    edited.content = "Edited content".to_owned();
    edited.updated_at = new_updated;
    // A tampered author must NOT be persisted — immutable after creation (M12.3).
    edited.author = "Mallory".to_owned();
    store.update_comment(&edited).expect("update");

    let fetched = store.get_comment("c-1").expect("get").expect("exists");
    assert_eq!(fetched.content, "Edited content");
    assert_eq!(fetched.updated_at, new_updated);
    assert_eq!(fetched.created_at, comment.created_at);
    assert_eq!(fetched.author, comment.author);
}

#[test]
fn update_missing_returns_not_found() {
    let (store, task_id) = store_with_task();
    let ghost = make_comment(&task_id, "ghost");

    let err = store.update_comment(&ghost).expect_err("must fail");
    assert!(
        matches!(err, AppError::NotFound { ref entity, ref id } if entity == "Comment" && id == "ghost"),
        "got: {err}"
    );
}

#[test]
fn delete_removes_comment() {
    let (store, task_id) = store_with_task();
    store
        .create_comment(&make_comment(&task_id, "c-1"))
        .expect("create");

    store.delete_comment("c-1").expect("delete");
    assert_eq!(store.get_comment("c-1").expect("get"), None);
}

#[test]
fn delete_missing_is_ok() {
    let (store, _task_id) = store_with_task();
    store.delete_comment("nope").expect("idempotent delete");
}

#[test_case(&[("c-old", EARLY_HOUR), ("c-new", LATE_HOUR), ("c-mid", CREATED_HOUR)], &["c-new", "c-mid", "c-old"] ; "newest first")]
#[test_case(&[("c-a", CREATED_HOUR), ("c-b", CREATED_HOUR)], &["c-b", "c-a"] ; "ties by id descending")]
#[test_case(&[], &[] ; "empty task")]
fn list_orders_comments(entries: &[(&str, u32)], expected: &[&str]) {
    let (store, task_id) = store_with_task();
    let ids = seed_and_list_ids(&store, &task_id, entries);
    assert_eq!(ids, expected);
}

#[test]
fn list_excludes_other_tasks_comments() {
    let (store, task_id) = store_with_task();
    let other = make_test_task(&store);
    store.create_task(&other).expect("create other task");

    store
        .create_comment(&make_comment(&task_id, "c-mine"))
        .expect("create");
    store
        .create_comment(&make_comment(&other.id, "c-theirs"))
        .expect("create");

    let ids: Vec<String> = store
        .list_comments_for_task(&task_id)
        .expect("list")
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(ids, vec!["c-mine"]);
}

#[test]
fn create_for_missing_task_fails() {
    let (store, _task_id) = store_with_task();
    let orphan = make_comment("no-such-task", "c-orphan");

    let err = store.create_comment(&orphan).expect_err("FK must reject");
    assert!(matches!(err, AppError::Database(_)), "got: {err}");
}

#[test]
fn deleting_task_cascades_to_comments() {
    let (store, task_id) = store_with_task();
    store
        .create_comment(&make_comment(&task_id, "c-1"))
        .expect("create");

    store.delete_task(&task_id).expect("delete task");
    assert_eq!(store.get_comment("c-1").expect("get"), None);
}

#[test]
fn comment_crud_works_inside_with_tx() {
    let (store, task_id) = store_with_task();
    let comment = make_comment(&task_id, "c-tx");

    store
        .with_tx(&mut |tx| {
            tx.create_comment(&comment)?;
            let listed = tx.list_comments_for_task(&task_id)?;
            assert_eq!(listed.len(), 1);
            Ok(())
        })
        .expect("tx commits");

    assert!(store.get_comment("c-tx").expect("get").is_some());
}

#[test]
fn failed_tx_rolls_back_comment_insert() {
    let (store, task_id) = store_with_task();
    let comment = make_comment(&task_id, "c-rollback");

    let result = store.with_tx(&mut |tx| {
        tx.create_comment(&comment)?;
        Err(AppError::Validation("boom".to_owned()))
    });
    assert!(result.is_err());
    assert_eq!(store.get_comment("c-rollback").expect("get"), None);
}
