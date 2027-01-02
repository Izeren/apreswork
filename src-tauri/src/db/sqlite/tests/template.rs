// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for the `RecurringTemplateStore` implementation and cadence helpers.

use chrono::Weekday;
use test_case::test_case;

use super::make_test_template;
use crate::db::sqlite::template::{cadence_from_db, cadence_to_db};
use crate::db::sqlite::SqliteStore;
use crate::domain::cadence::{Cadence, Period, Window, DAYS_PER_WEEK, MONTHLY_MAX_OFFSET};
use crate::domain::enums::Priority;
use crate::traits::storage::RecurringTemplateStore;

const UPDATED_DURATION_MINUTES: i64 = 60;
const UPDATED_MONTH_DAY: u8 = 15;
const UPDATED_START_RFC3339: &str = "2026-07-01T00:00:00Z";
const MID_WEEK_DAY: u8 = 3;

#[test]
fn create_and_get_template_roundtrip() {
    let store = SqliteStore::new_in_memory();
    let template = make_test_template(&store);
    assert_eq!(template.labels, [] as [String; 0]);

    store.create_template(&template).expect("create_template");
    let loaded = store
        .get_template(&template.id)
        .expect("get_template")
        .expect("template should exist");

    assert_eq!(loaded.id, template.id);
    assert_eq!(loaded.title, template.title);
    assert_eq!(loaded.description, template.description);
    assert_eq!(loaded.duration_minutes, template.duration_minutes);
    assert_eq!(loaded.priority, template.priority);
    assert_eq!(loaded.schedule_id, template.schedule_id);
    assert_eq!(loaded.cadence, template.cadence);
    assert_eq!(loaded.is_active, template.is_active);
    assert_eq!(loaded.start_date, template.start_date);
    assert_eq!(loaded.created_at, template.created_at);
    assert_eq!(loaded.updated_at, template.updated_at);
    assert_eq!(loaded.labels, [] as [String; 0]);
}

#[test]
fn get_template_not_found() {
    let store = SqliteStore::new_in_memory();
    let result = store.get_template("nonexistent-id").expect("get_template");
    assert!(result.is_none());
}

#[test_case(&["fitness", "weekly"] ; "two labels")]
#[test_case(&[] ; "no labels")]
fn create_template_persists_labels(expected: &[&str]) {
    let store = SqliteStore::new_in_memory();
    let mut template = make_test_template(&store);
    template.labels = expected.iter().map(|&l| l.to_owned()).collect();

    store.create_template(&template).expect("create_template");
    let loaded = store
        .get_template(&template.id)
        .expect("get_template")
        .expect("template should exist");

    let mut labels = loaded.labels;
    labels.sort();
    assert_eq!(labels, expected);
}

#[test_case(Priority::Low ; "low")]
#[test_case(Priority::Medium ; "medium")]
#[test_case(Priority::High ; "high")]
#[test_case(Priority::Critical ; "critical")]
fn update_template_persists_priority(priority: Priority) {
    let store = SqliteStore::new_in_memory();
    let mut template = make_test_template(&store);
    store.create_template(&template).expect("create_template");

    template.priority = priority;
    store.update_template(&template).expect("update_template");

    let loaded = store
        .get_template(&template.id)
        .expect("get_template")
        .expect("template should exist");
    assert_eq!(loaded.priority, priority);
}

#[test]
fn update_template_roundtrip() {
    let store = SqliteStore::new_in_memory();
    let mut template = make_test_template(&store);
    store.create_template(&template).expect("create_template");

    template.title = "Updated Template".to_owned();
    template.description = None;
    template.duration_minutes = UPDATED_DURATION_MINUTES;
    template.priority = Priority::High;
    template.cadence = Cadence::monthly(UPDATED_MONTH_DAY);
    template.is_active = false;
    template.start_date = UPDATED_START_RFC3339.parse().expect("RFC3339 fixture");
    store.update_template(&template).expect("update_template");

    let loaded = store
        .get_template(&template.id)
        .expect("get_template")
        .expect("template should exist");
    assert_eq!(loaded.title, "Updated Template");
    assert!(loaded.description.is_none());
    assert_eq!(loaded.duration_minutes, UPDATED_DURATION_MINUTES);
    assert_eq!(loaded.priority, Priority::High);
    assert_eq!(loaded.cadence, Cadence::monthly(UPDATED_MONTH_DAY));
    assert!(!loaded.is_active);
    assert_eq!(loaded.start_date, template.start_date);
}

#[test]
fn update_template_replaces_labels() {
    let store = SqliteStore::new_in_memory();
    let mut template = make_test_template(&store);
    template.labels = vec!["a".to_owned(), "b".to_owned()];
    store.create_template(&template).expect("create_template");

    template.labels = vec!["c".to_owned()];
    store.update_template(&template).expect("update_template");

    let loaded = store
        .get_template(&template.id)
        .expect("get_template")
        .expect("template should exist");
    assert_eq!(loaded.labels, vec!["c"]);
}

#[test]
fn delete_template_removes_template_and_labels() {
    let store = SqliteStore::new_in_memory();
    let mut template = make_test_template(&store);
    template.labels = vec!["label1".to_owned()];
    store.create_template(&template).expect("create_template");

    store
        .delete_template(&template.id)
        .expect("delete_template");

    let loaded = store.get_template(&template.id).expect("get_template");
    assert!(loaded.is_none());

    let conn = store.conn.lock().expect("lock");
    let label_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM template_labels WHERE template_id = ?1",
            [&template.id],
            |row| row.get(0),
        )
        .expect("count labels");
    assert_eq!(label_count, 0);
}

#[test]
fn list_templates_includes_all() {
    let store = SqliteStore::new_in_memory();
    let mut t1 = make_test_template(&store);
    t1.title = "Template 1".to_owned();
    t1.labels = vec!["label-a".to_owned()];
    store.create_template(&t1).expect("create t1");

    let mut t2 = make_test_template(&store);
    t2.title = "Template 2".to_owned();
    t2.labels = vec!["label-b".to_owned()];
    store.create_template(&t2).expect("create t2");

    let all = store.list_templates().expect("list_templates");
    let mut found: Vec<(&str, &[String])> = all
        .iter()
        .map(|t| (t.title.as_str(), t.labels.as_slice()))
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            (t1.title.as_str(), t1.labels.as_slice()),
            (t2.title.as_str(), t2.labels.as_slice()),
        ]
    );
}

#[test_case(Cadence::weekly(vec![Weekday::Tue]), "Weekly" ; "weekly single day")]
#[test_case(Cadence::weekly(vec![Weekday::Mon, Weekday::Wed, Weekday::Fri]), "Weekly" ; "weekly multi day")]
#[test_case(Cadence::weekly_every(2, vec![Weekday::Tue]), "Weekly" ; "biweekly")]
#[test_case(Cadence::monthly(1), "Monthly" ; "monthly cadence roundtrips")]
#[test_case(Cadence::monthly_every(3, 1), "Monthly" ; "quarterly cadence roundtrips")]
#[test_case(Cadence::new(Period::Weekly, 1, vec![Window { start: 0, end: DAYS_PER_WEEK - 1 }]).expect("valid"), "Weekly" ; "weekly last day Sunday")]
#[test_case(Cadence::new(Period::Monthly, 1, vec![Window { start: 0, end: MONTHLY_MAX_OFFSET }]).expect("valid"), "Monthly" ; "monthly last guaranteed day")]
#[test_case(Cadence::new(Period::Weekly, 1, vec![Window { start: 0, end: 1 }, Window { start: 2, end: 3 }]).expect("valid"), "Weekly" ; "adjacent windows")]
// test_case macro generates callers that pass by value.
#[allow(clippy::needless_pass_by_value)]
fn cadence_helpers_roundtrip(cadence: Cadence, expected_type: &str) {
    let (ctype, cdata) = cadence_to_db(&cadence).expect("to_db");
    assert_eq!(ctype, expected_type);
    let restored = cadence_from_db(&ctype, &cdata).expect("from_db");
    assert_eq!(restored, cadence);
}

#[test_case("Weekly", "not valid json{{{" ; "weekly rejects invalid json")]
#[test_case("Monthly", "not valid json{{{" ; "monthly rejects invalid json")]
#[test_case("Yearly", "{}" ; "rejects unknown type")]
#[test_case("Weekly", r#"{"interval":0,"windows":[{"start":0,"end":0}]}"# ; "weekly rejects zero interval")]
#[test_case("Monthly", r#"{"interval":0,"windows":[{"start":0,"end":0}]}"# ; "monthly rejects zero interval")]
#[test_case("Weekly", r#"{"interval":1,"windows":[]}"# ; "weekly rejects empty windows")]
#[test_case("Monthly", r#"{"interval":1,"windows":[]}"# ; "monthly rejects empty windows")]
#[test_case("Weekly", r#"{"interval":1,"windows":[{"start":1,"end":0}]}"# ; "weekly rejects start after end")]
#[test_case("Monthly", r#"{"interval":1,"windows":[{"start":1,"end":0}]}"# ; "monthly rejects start after end")]
#[test_case("Weekly", r#"{"interval":1,"windows":[{"start":0,"end":2},{"start":2,"end":4}]}"# ; "weekly rejects overlapping windows")]
#[test_case("Monthly", r#"{"interval":1,"windows":[{"start":0,"end":2},{"start":2,"end":4}]}"# ; "monthly rejects overlapping windows")]
fn cadence_from_db_error_cases(ctype: &str, cdata: &str) {
    assert!(cadence_from_db(ctype, cdata).is_err());
}

#[test_case("Weekly", 0, DAYS_PER_WEEK, false ; "weekly end past Sunday")]
#[test_case("Monthly", 0, MONTHLY_MAX_OFFSET + 1, false ; "monthly end past the 28th")]
#[test_case("Weekly", 0, DAYS_PER_WEEK - 1, true ; "weekly last valid end")]
#[test_case("Monthly", 0, MONTHLY_MAX_OFFSET, true ; "monthly last valid end")]
#[test_case("Weekly", MID_WEEK_DAY, MID_WEEK_DAY, true ; "weekly start equal to end")]
#[test_case("Weekly", MID_WEEK_DAY, MID_WEEK_DAY + 1, true ; "weekly start before end")]
#[test_case("Weekly", MID_WEEK_DAY + 1, MID_WEEK_DAY, false ; "weekly start after end")]
#[test_case("Monthly", MID_WEEK_DAY, MID_WEEK_DAY, true ; "monthly start equal to end")]
#[test_case("Monthly", MID_WEEK_DAY + 1, MID_WEEK_DAY, false ; "monthly start after end")]
fn cadence_from_db_window_bounds(ctype: &str, start: u8, end: u8, expect_ok: bool) {
    let cdata = format!(r#"{{"interval":1,"windows":[{{"start":{start},"end":{end}}}]}}"#);
    assert_eq!(cadence_from_db(ctype, &cdata).is_ok(), expect_ok);
}

#[test]
fn list_templates_empty() {
    let store = SqliteStore::new_in_memory();
    let all = store.list_templates().expect("list_templates");
    assert_eq!(all, []);
}

#[test]
fn template_null_start_date_coalesces_to_created_at() {
    let store = SqliteStore::new_in_memory();
    let template = make_test_template(&store);
    store.create_template(&template).expect("create");

    let conn = store.conn.lock().expect("lock");
    conn.execute(
        "UPDATE recurring_templates SET start_date = NULL WHERE id = ?1",
        rusqlite::params![template.id],
    )
    .expect("null out start_date");
    drop(conn);

    let loaded = store
        .get_template(&template.id)
        .expect("get")
        .expect("exists");
    assert_eq!(loaded.start_date, loaded.created_at);
}
