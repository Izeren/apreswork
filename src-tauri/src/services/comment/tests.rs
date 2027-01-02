// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Comment service tests: CRUD validation, M12.3 ownership rules, and the
//! M12.5 system-comment content builders.

use chrono::{DateTime, Utc};
use test_case::test_case;

use super::{
    chunk_completed_content, chunk_reopened_content, create_comment, delete_comment,
    format_minutes, list_comments, system_comment, update_comment, DEFAULT_AUTHOR, SYSTEM_AUTHOR,
};
use crate::db::sqlite::SqliteStore;
use crate::domain::inputs::{CreateCommentInput, UpdateCommentInput};
use crate::domain::models::{Comment, Task};
use crate::error::AppError;
use crate::test_support::{seed_task, test_store, utc};
use crate::traits::storage::CommentStore;

fn fixed_day(hour: u32, minute: u32) -> DateTime<Utc> {
    utc(FIXTURE_YEAR, FIXTURE_MONTH, FIXTURE_DAY, hour, minute)
}

const TASK_ID: &str = "task-1";
const MISSING_TASK_ID: &str = "no-such-task";
const MISSING_COMMENT_ID: &str = "ghost";
const SYSTEM_CONTENT: &str = "Chunk completed";
const FIXTURE_YEAR: i32 = 2026;
const FIXTURE_MONTH: u32 = 7;
const FIXTURE_DAY: u32 = 13;
const SYSTEM_COMMENT_HOUR: u32 = 18;
const SYSTEM_COMMENT_MINUTE: u32 = 45;
const OLDEST_HOUR: u32 = 8;
const MIDDLE_HOUR: u32 = 10;
const NEWEST_HOUR: u32 = 12;
const SEED_HOUR: u32 = 9;
const EDIT_HOUR: u32 = 12;
const EDIT_MINUTE: u32 = 30;
const LOGGED_MINUTES: i64 = 45;
const SPENT_MINUTES: i64 = 75;
const REMAINING_MINUTES: i64 = 30;
const TOTAL_MINUTES: i64 = 120;

fn store_with_task() -> (SqliteStore, String) {
    let store = test_store();
    let task = Task::test_default().with_id(TASK_ID);
    seed_task(&store, &task);
    (store, task.id)
}

fn create_input(task_id: &str, content: &str, author: Option<&str>) -> CreateCommentInput {
    CreateCommentInput {
        task_id: task_id.to_owned(),
        content: content.to_owned(),
        author: author.map(str::to_owned),
    }
}

fn content_patch(content: &str) -> UpdateCommentInput {
    UpdateCommentInput {
        content: Some(content.to_owned()),
    }
}

fn assert_validation(err: &AppError, expected: &str) {
    assert!(
        matches!(err, AppError::Validation(msg) if msg == expected),
        "expected Validation({expected:?}), got: {err}"
    );
}

#[test]
fn create_persists_comment_with_now_timestamps() {
    let (store, task_id) = store_with_task();
    let now = fixed_day(MIDDLE_HOUR, 0);

    let comment = create_comment(&store, create_input(&task_id, "First!", Some("Alice")), now)
        .expect("create");

    assert_eq!(comment.task_id, task_id);
    assert_eq!(comment.author, "Alice");
    assert_eq!(comment.content, "First!");
    assert_eq!(comment.created_at, now);
    assert_eq!(comment.updated_at, now);
    assert_ne!(comment.id, "");
    let fetched = store.get_comment(&comment.id).expect("get").expect("row");
    assert_eq!(fetched, comment);
}

#[test]
fn create_defaults_author_to_user_when_none() {
    let (store, task_id) = store_with_task();
    let comment = create_comment(
        &store,
        create_input(&task_id, "hi", None),
        fixed_day(MIDDLE_HOUR, 0),
    )
    .expect("create");
    assert_eq!(comment.author, DEFAULT_AUTHOR);
}

#[test]
fn create_trims_author_but_preserves_content_verbatim() {
    // Content is Markdown — leading whitespace can be intentional
    // (indented code blocks), so only the author is normalized.
    let (store, task_id) = store_with_task();
    let comment = create_comment(
        &store,
        create_input(&task_id, "    indented code\n", Some("  Alice  ")),
        fixed_day(MIDDLE_HOUR, 0),
    )
    .expect("create");
    assert_eq!(comment.author, "Alice");
    assert_eq!(comment.content, "    indented code\n");
}

#[test_case("" ; "empty")]
#[test_case("   \n\t" ; "whitespace only")]
fn create_rejects_blank_content(content: &str) {
    let (store, task_id) = store_with_task();
    let err = create_comment(
        &store,
        create_input(&task_id, content, None),
        fixed_day(MIDDLE_HOUR, 0),
    )
    .expect_err("must reject");
    assert_validation(&err, "Comment content must not be empty");
}

#[test_case(SYSTEM_AUTHOR ; "exact")]
#[test_case("  SYSTEM  " ; "padded")]
fn create_rejects_reserved_system_author(author: &str) {
    let (store, task_id) = store_with_task();
    let err = create_comment(
        &store,
        create_input(&task_id, "hi", Some(author)),
        fixed_day(MIDDLE_HOUR, 0),
    )
    .expect_err("must reject");
    assert_validation(&err, "Author \"SYSTEM\" is reserved for system comments");
}

#[test]
fn create_rejects_blank_author() {
    let (store, task_id) = store_with_task();
    let err = create_comment(
        &store,
        create_input(&task_id, "hi", Some("   ")),
        fixed_day(MIDDLE_HOUR, 0),
    )
    .expect_err("must reject");
    assert_validation(&err, "Comment author must not be empty");
}

#[test]
fn create_for_missing_task_returns_not_found() {
    let (store, _task_id) = store_with_task();
    let err = create_comment(
        &store,
        create_input(MISSING_TASK_ID, "hi", None),
        fixed_day(MIDDLE_HOUR, 0),
    )
    .expect_err("must reject");
    assert!(
        matches!(err, AppError::NotFound { ref entity, ref id } if entity == "Task" && id == MISSING_TASK_ID),
        "got: {err}"
    );
}

fn seeded_comment(store: &SqliteStore, task_id: &str, author: &str) -> Comment {
    create_comment(
        store,
        create_input(task_id, "original", Some(author)),
        fixed_day(SEED_HOUR, 0),
    )
    .expect("seed comment")
}

/// Seed a SYSTEM comment directly through the store (the service refuses).
fn seeded_system_comment(store: &SqliteStore, task_id: &str) -> Comment {
    let comment = system_comment(task_id, SYSTEM_CONTENT.to_owned(), fixed_day(SEED_HOUR, 0));
    store.create_comment(&comment).expect("seed system comment");
    comment
}

#[test]
fn update_replaces_content_and_bumps_updated_at() {
    let (store, task_id) = store_with_task();
    let original = seeded_comment(&store, &task_id, DEFAULT_AUTHOR);
    let later = fixed_day(EDIT_HOUR, EDIT_MINUTE);

    let updated = update_comment(
        &store,
        &original.id,
        &content_patch("edited"),
        DEFAULT_AUTHOR,
        later,
    )
    .expect("update");

    assert_eq!(updated.content, "edited");
    assert_eq!(updated.updated_at, later);
    assert_eq!(updated.created_at, original.created_at);
    let fetched = store.get_comment(&original.id).expect("get").expect("row");
    assert_eq!(fetched, updated);
}

#[test]
fn update_with_none_content_is_a_noop() {
    let (store, task_id) = store_with_task();
    let original = seeded_comment(&store, &task_id, DEFAULT_AUTHOR);

    let result = update_comment(
        &store,
        &original.id,
        &UpdateCommentInput::default(),
        DEFAULT_AUTHOR,
        fixed_day(EDIT_HOUR, EDIT_MINUTE),
    )
    .expect("no-op update");

    assert_eq!(result, original);
    let fetched = store.get_comment(&original.id).expect("get").expect("row");
    assert_eq!(fetched, original);
}

#[test]
fn update_rejects_blank_content() {
    let (store, task_id) = store_with_task();
    let original = seeded_comment(&store, &task_id, DEFAULT_AUTHOR);
    let err = update_comment(
        &store,
        &original.id,
        &content_patch("  \n"),
        DEFAULT_AUTHOR,
        fixed_day(EDIT_HOUR, EDIT_MINUTE),
    )
    .expect_err("must reject");
    assert_validation(&err, "Comment content must not be empty");
}

#[test]
fn update_missing_comment_returns_not_found() {
    let (store, _task_id) = store_with_task();
    let err = update_comment(
        &store,
        MISSING_COMMENT_ID,
        &content_patch("x"),
        DEFAULT_AUTHOR,
        fixed_day(EDIT_HOUR, EDIT_MINUTE),
    )
    .expect_err("must reject");
    assert!(
        matches!(err, AppError::NotFound { ref entity, ref id } if entity == "Comment" && id == MISSING_COMMENT_ID),
        "got: {err}"
    );
}

#[test]
fn update_rejects_system_comment() {
    let (store, task_id) = store_with_task();
    let system = seeded_system_comment(&store, &task_id);
    let err = update_comment(
        &store,
        &system.id,
        &content_patch("x"),
        SYSTEM_AUTHOR,
        fixed_day(EDIT_HOUR, EDIT_MINUTE),
    )
    .expect_err("must reject");
    assert_validation(&err, "System comments cannot be edited");
}

#[test]
fn update_rejects_foreign_author() {
    let (store, task_id) = store_with_task();
    let original = seeded_comment(&store, &task_id, "Alice");
    let err = update_comment(
        &store,
        &original.id,
        &content_patch("x"),
        DEFAULT_AUTHOR,
        fixed_day(EDIT_HOUR, EDIT_MINUTE),
    )
    .expect_err("must reject");
    assert_validation(&err, "Comments can only be edited by their author");
}

#[test]
fn delete_removes_own_comment() {
    let (store, task_id) = store_with_task();
    let comment = seeded_comment(&store, &task_id, DEFAULT_AUTHOR);

    delete_comment(&store, &comment.id, DEFAULT_AUTHOR).expect("delete");
    assert_eq!(store.get_comment(&comment.id).expect("get"), None);
}

#[test]
fn delete_missing_comment_returns_not_found() {
    let (store, _task_id) = store_with_task();
    let err = delete_comment(&store, MISSING_COMMENT_ID, DEFAULT_AUTHOR).expect_err("must reject");
    assert!(
        matches!(err, AppError::NotFound { ref entity, .. } if entity == "Comment"),
        "got: {err}"
    );
}

#[test]
fn delete_rejects_system_comment() {
    let (store, task_id) = store_with_task();
    let system = seeded_system_comment(&store, &task_id);
    let err = delete_comment(&store, &system.id, SYSTEM_AUTHOR).expect_err("must reject");
    assert_validation(&err, "System comments cannot be deleted");
}

#[test]
fn delete_rejects_foreign_author() {
    let (store, task_id) = store_with_task();
    let comment = seeded_comment(&store, &task_id, "Alice");
    let err = delete_comment(&store, &comment.id, DEFAULT_AUTHOR).expect_err("must reject");
    assert_validation(&err, "Comments can only be deleted by their author");
    assert!(store.get_comment(&comment.id).expect("get").is_some());
}

#[test]
fn list_returns_newest_first() {
    let (store, task_id) = store_with_task();
    for (content, hour) in [
        ("oldest", OLDEST_HOUR),
        ("newest", NEWEST_HOUR),
        ("middle", MIDDLE_HOUR),
    ] {
        create_comment(
            &store,
            create_input(&task_id, content, None),
            fixed_day(hour, 0),
        )
        .expect("create");
    }

    let contents: Vec<String> = list_comments(&store, &task_id)
        .expect("list")
        .into_iter()
        .map(|c| c.content)
        .collect();
    assert_eq!(contents, vec!["newest", "middle", "oldest"]);
}

#[test]
fn list_for_missing_task_returns_not_found() {
    let (store, _task_id) = store_with_task();
    let err = list_comments(&store, MISSING_TASK_ID).expect_err("must reject");
    assert!(
        matches!(err, AppError::NotFound { ref entity, .. } if entity == "Task"),
        "got: {err}"
    );
}

#[test]
fn system_comment_uses_reserved_author_and_now() {
    let now = fixed_day(SYSTEM_COMMENT_HOUR, SYSTEM_COMMENT_MINUTE);
    let comment = system_comment(TASK_ID, SYSTEM_CONTENT.to_owned(), now);

    assert_eq!(comment.author, SYSTEM_AUTHOR);
    assert_eq!(comment.task_id, TASK_ID);
    assert_eq!(comment.content, SYSTEM_CONTENT);
    assert_eq!(comment.created_at, now);
    assert_eq!(comment.updated_at, now);
    assert_ne!(comment.id, "");
}

#[test_case(0, "0m" ; "zero")]
#[test_case(45, "45m" ; "minutes only")]
#[test_case(60, "1h" ; "exact hour")]
#[test_case(75, "1h 15m" ; "hours and minutes")]
#[test_case(120, "2h" ; "exact hours")]
fn format_minutes_renders_compact_duration(minutes: i64, expected: &str) {
    assert_eq!(format_minutes(minutes), expected);
}

#[test]
fn chunk_completed_content_matches_m12_format() {
    assert_eq!(
        chunk_completed_content(LOGGED_MINUTES, SPENT_MINUTES, TOTAL_MINUTES),
        "Chunk completed: +45m logged (1h 15m / 2h total)"
    );
}

#[test]
fn chunk_reopened_content_matches_m12_format() {
    assert_eq!(
        chunk_reopened_content(LOGGED_MINUTES, REMAINING_MINUTES, TOTAL_MINUTES),
        "Chunk reopened: -45m logged (30m / 2h total)"
    );
}
