// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! [`TaskStore`] and [`LabelStore`] implementations: mappers, query helpers,
//! and thin trait impls for both [`SqliteStore`] (mutex-guarded) and
//! [`TxStore`] (in-transaction).

use serde::de::value::{Error as DeError, StrDeserializer};
use serde::Deserialize as _;
use std::collections::{HashMap, HashSet};

use rusqlite::types::ToSql;
use rusqlite::Connection;

use super::{
    format_datetime, format_optional_datetime, optional_datetime, parse_datetime,
    priority_from_i64, priority_to_i64, SqliteStore, TxStore, NO_DATETIME,
};
use crate::domain::enums::TaskStatus;
use crate::domain::inputs::{LabelCount, TaskFilter};
use crate::domain::models::Task;
use crate::error::AppError;
use crate::traits::storage::{LabelStore, TaskStore};

/// Stored text of `s`, the lowercase serde name that `status_from_str` reads back.
pub(super) const fn status_to_str(s: TaskStatus) -> &'static str {
    match s {
        TaskStatus::Backlog => "backlog",
        TaskStatus::Pending => "pending",
        TaskStatus::Scheduled => "scheduled",
        TaskStatus::Completed => "completed",
        TaskStatus::Cancelled => "cancelled",
    }
}

/// Parses the lowercase serde name of a status, as `status_to_str` writes it, into a `TaskStatus`.
/// Text that is not a status name gives `AppError::Database`.
pub(super) fn status_from_str(s: &str) -> Result<TaskStatus, AppError> {
    // The derived `Deserialize` knows every variant.
    TaskStatus::deserialize(StrDeserializer::<DeError>::new(s))
        .map_err(|_| AppError::Database(format!("unknown task status: {s}")))
}

/// Gives `count` placeholders `?1, ?2, ...` joined by `, `. Zero gives an empty string.
fn numbered_placeholders(count: usize) -> String {
    let placeholders: Vec<String> = (1..=count).map(|i| format!("?{i}")).collect();
    placeholders.join(", ")
}

/// The `SELECT` of every `tasks` column, with no `WHERE` clause; callers append the filter.
fn select_tasks_sql() -> String {
    format!("SELECT {} FROM tasks", TASK_COLS.join(", "))
}

/// Declares [`TaskRow`], its reader and `TASK_COLS` from one field list.
macro_rules! task_row {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        /// The order of the columns is the `?N` order of every task write.
        const TASK_COLS: &[&str] = &[$(stringify!($field)),+];

        /// A `tasks` row before the conversions that fail with [`AppError`],
        /// which cannot escape the rusqlite row closure.
        struct TaskRow {
            $($field: $ty,)+
        }

        impl TaskRow {
            fn read(row: &rusqlite::Row<'_>) -> Result<Self, rusqlite::Error> {
                Ok(Self {
                    $($field: row.get(stringify!($field))?,)+
                })
            }
        }
    };
}

task_row!(
    id: String,
    title: String,
    description: Option<String>,
    duration_minutes: i64,
    time_logged_minutes: i64,
    priority: i64,
    status: String,
    start_date: Option<String>,
    deadline: Option<String>,
    schedule_id: String,
    min_chunk_minutes: i64,
    no_split: bool,
    recurring_template_id: Option<String>,
    expire_at: Option<String>,
    created_at: String,
    updated_at: String,
    is_pinned: bool,
);

impl TaskRow {
    /// Converts the row to a `Task` with `labels`. A status, priority or datetime column that
    /// does not parse gives `AppError::Database`.
    fn into_task(self, labels: Vec<String>) -> Result<Task, AppError> {
        Ok(Task {
            id: self.id,
            title: self.title,
            description: self.description,
            duration_minutes: self.duration_minutes,
            time_logged_minutes: self.time_logged_minutes,
            priority: priority_from_i64(self.priority)?,
            status: status_from_str(&self.status)?,
            start_date: optional_datetime(self.start_date.as_deref(), "start_date")?,
            deadline: optional_datetime(self.deadline.as_deref(), "deadline")?,
            schedule_id: self.schedule_id,
            min_chunk_minutes: self.min_chunk_minutes,
            no_split: self.no_split,
            recurring_template_id: self.recurring_template_id,
            expire_at: optional_datetime(self.expire_at.as_deref(), "expire_at")?,
            is_pinned: self.is_pinned,
            labels,
            created_at: parse_datetime(&self.created_at, "created_at")?,
            updated_at: parse_datetime(&self.updated_at, "updated_at")?,
        })
    }
}

/// Tasks with no labels are absent from the returned map.
///
/// SQL injection safety: only the placeholder count is constructed via string formatting;
/// actual `task_id` values are always bound through rusqlite's parameterized API.
/// Propagates the SQL errors of the query.
pub(super) fn fetch_labels_for_tasks(
    conn: &Connection,
    task_ids: &[&str],
) -> Result<HashMap<String, Vec<String>>, AppError> {
    if task_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let sql = format!(
        "SELECT task_id, label FROM task_labels WHERE task_id IN ({})",
        numbered_placeholders(task_ids.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let param_refs: Vec<&dyn ToSql> = task_ids.iter().map(|id| id as &dyn ToSql).collect();
    let rows = stmt.query_map(param_refs.as_slice(), |row| {
        let task_id: String = row.get(0)?;
        let label: String = row.get(1)?;
        Ok((task_id, label))
    })?;

    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (task_id, label) = row?;
        map.entry(task_id).or_default().push(label);
    }
    Ok(map)
}

/// Runs `stmt` with the fields of `task` as positional parameters, in the order of
/// [`TASK_COLS`]. INSERT and UPDATE share this positional binding. A SQL error from the
/// statement gives `Err`.
fn execute_task_write(stmt: &mut rusqlite::Statement<'_>, task: &Task) -> Result<(), AppError> {
    stmt.execute(rusqlite::params![
        task.id,
        task.title,
        task.description,
        task.duration_minutes,
        task.time_logged_minutes,
        priority_to_i64(task.priority),
        status_to_str(task.status),
        format_optional_datetime(task.start_date.as_ref()),
        format_optional_datetime(task.deadline.as_ref()),
        task.schedule_id,
        task.min_chunk_minutes,
        task.no_split,
        task.recurring_template_id,
        format_optional_datetime(task.expire_at.as_ref()),
        format_datetime(&task.created_at),
        format_datetime(&task.updated_at),
        task.is_pinned,
    ])?;
    Ok(())
}

/// Callers updating an existing row clear `task_labels` first.
/// Propagates the SQL errors of the insert, such as a `task_id` with no row in `tasks`.
fn insert_task_labels(conn: &Connection, task: &Task) -> Result<(), AppError> {
    let mut label_stmt =
        conn.prepare("INSERT INTO task_labels (task_id, label) VALUES (?1, ?2)")?;
    for label in &task.labels {
        label_stmt.execute(rusqlite::params![task.id, label])?;
    }
    Ok(())
}

/// Reads the rows for `params` and gives each one as a `Task` with its labels. A task with no
/// labels gets an empty list. A row or label that cannot be read or converted gives an error.
fn collect_tasks(
    conn: &Connection,
    stmt: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
) -> Result<Vec<Task>, AppError> {
    let rows = stmt
        .query_map(params, TaskRow::read)?
        .collect::<Result<Vec<_>, _>>()?;
    let task_ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    let mut labels_map = fetch_labels_for_tasks(conn, &task_ids)?;
    rows.into_iter()
        .map(|row| {
            let labels = labels_map.remove(&row.id).unwrap_or_default();
            row.into_task(labels)
        })
        .collect()
}

/// Writes the row and the labels of `task` on `conn`, with no transaction of its own.
/// `SqliteStore` wraps the call in `in_tx`, and `TxStore` uses the caller's transaction.
/// Propagates SQL errors from the prepare, and the errors of `execute_task_write` and
/// `insert_task_labels`.
fn create_task(conn: &Connection, task: &Task) -> Result<(), AppError> {
    let mut stmt = conn.prepare(&format!(
        "INSERT INTO tasks ({}) VALUES ({})",
        TASK_COLS.join(", "),
        numbered_placeholders(TASK_COLS.len())
    ))?;
    execute_task_write(&mut stmt, task)?;
    insert_task_labels(conn, task)
}

/// Returns the task with `id`, or `None` when no row has that id.
/// Propagates SQL errors from the prepare, and the errors of `collect_tasks`.
fn get_task(conn: &Connection, id: &str) -> Result<Option<Task>, AppError> {
    let sql = format!("{} WHERE id = ?1", select_tasks_sql());
    let mut stmt = conn.prepare(&sql)?;
    Ok(collect_tasks(conn, &mut stmt, rusqlite::params![id])?
        .into_iter()
        .next())
}

/// Writes `task`, then replaces its labels: deletes its `task_labels` rows and inserts
/// `task.labels`. An `id` with no row updates no row, and `task.labels` that are not empty then give
/// `Err` from the foreign key of `task_labels`. A SQL error from any write gives `Err`.
fn update_task(conn: &Connection, task: &Task) -> Result<(), AppError> {
    // `id` is the first column and binds `?1` in the `WHERE` clause.
    let assignments: Vec<String> = TASK_COLS
        .iter()
        .zip(1..)
        .skip(1)
        .map(|(column, index): (_, usize)| format!("{column} = ?{index}"))
        .collect();
    let mut stmt = conn.prepare(&format!(
        "UPDATE tasks SET {} WHERE id = ?1",
        assignments.join(", ")
    ))?;
    execute_task_write(&mut stmt, task)?;

    conn.execute(
        "DELETE FROM task_labels WHERE task_id = ?1",
        rusqlite::params![task.id],
    )?;
    insert_task_labels(conn, task)
}

fn delete_task(conn: &Connection, id: &str) -> Result<(), AppError> {
    conn.execute("DELETE FROM tasks WHERE id = ?1", rusqlite::params![id])?;
    Ok(())
}

/// The `AND` clauses of a task query and the values they bind.
struct Filters {
    sql: String,
    params: Vec<Box<dyn ToSql>>,
}

impl Filters {
    /// Stores `value` as the next parameter and gives its `?N` placeholder.
    fn bind(&mut self, value: impl ToSql + 'static) -> String {
        self.params.push(Box::new(value));
        format!("?{}", self.params.len())
    }

    fn bind_list<T: ToSql + 'static>(&mut self, values: impl IntoIterator<Item = T>) -> String {
        let placeholders: Vec<String> = values.into_iter().map(|v| self.bind(v)).collect();
        placeholders.join(", ")
    }

    /// Appends the term `column IN (…)` and stores each value as a parameter. `column` is raw
    /// SQL: never pass user input. An empty `values` gives `IN ()`, which matches no row.
    fn and_in<T: ToSql + 'static>(&mut self, column: &str, values: impl IntoIterator<Item = T>) {
        let list = self.bind_list(values);
        self.and(&format!("{column} IN ({list})"));
    }

    /// Appends `clause` as an `AND` term to the query. The clause is raw SQL: never pass user
    /// text, and bind values with `Filters::bind`.
    fn and(&mut self, clause: &str) {
        self.sql.push_str(" AND ");
        self.sql.push_str(clause);
    }
}

/// Adds the label conditions of `filter` to `filters`. `labels` keeps only tasks that have every
/// listed label, and an empty label list adds no condition.
/// `excluded_labels` drops each task that has one of those labels. `unlabeled: Some(true)` keeps only
/// tasks with no label, and `Some(false)` keeps only tasks with a label.
fn add_label_filters(filters: &mut Filters, filter: &TaskFilter) {
    if let Some(labels) = filter.labels.as_ref().filter(|l| !l.is_empty()) {
        // Dedup first so repeated labels cannot inflate the required count.
        let distinct: HashSet<&String> = labels.iter().collect();
        let list = filters.bind_list(distinct.iter().map(|l| (*l).clone()));
        // Label lists are tiny. On overflow, the filter matches no task.
        let count = filters.bind(i64::try_from(distinct.len()).unwrap_or(i64::MAX));
        filters.and(&format!(
            "(SELECT COUNT(DISTINCT label) FROM task_labels \
             WHERE task_labels.task_id = tasks.id AND label IN ({list})) = {count}"
        ));
    }

    if let Some(excluded) = filter.excluded_labels.as_ref().filter(|l| !l.is_empty()) {
        // IN handles duplicates naturally, so no dedup is needed here.
        let list = filters.bind_list(excluded.iter().cloned());
        filters.and(&format!(
            "NOT EXISTS (SELECT 1 FROM task_labels \
             WHERE task_labels.task_id = tasks.id AND label IN ({list}))"
        ));
    }

    if let Some(unlabeled) = filter.unlabeled {
        let negation = if unlabeled { "NOT " } else { "" };
        filters.and(&format!(
            "{negation}EXISTS (SELECT 1 FROM task_labels WHERE task_labels.task_id = tasks.id)"
        ));
    }
}

/// Returns the tasks that match every set field of `filter`. `search_text` keeps the tasks whose
/// title or description contains it. An empty list or an unset field adds no condition.
/// Propagates SQL errors from the prepare, and the errors of `collect_tasks`.
fn list_tasks(conn: &Connection, filter: &TaskFilter) -> Result<Vec<Task>, AppError> {
    let mut filters = Filters {
        sql: format!("{} WHERE 1=1", select_tasks_sql()),
        params: Vec::new(),
    };

    if let Some(statuses) = filter.statuses.as_ref().filter(|s| !s.is_empty()) {
        filters.and_in("status", statuses.iter().map(|s| status_to_str(*s)));
    }

    add_label_filters(&mut filters, filter);

    if let Some(ref text) = filter.search_text {
        // `LIKE` wildcards in user text must match only themselves.
        let literal = text
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = filters.bind(format!("%{literal}%"));
        // SQLite ?N parameters may appear multiple times.
        filters.and(&format!(
            "(title LIKE {pattern} ESCAPE '\\' \
             OR description LIKE {pattern} ESCAPE '\\')"
        ));
    }

    if let Some(priorities) = filter.priorities.as_ref().filter(|p| !p.is_empty()) {
        filters.and_in("priority", priorities.iter().map(|p| priority_to_i64(*p)));
    }

    // A missing deadline is stored as `NO_DATETIME`, which sorts before every timestamp and would
    // match `deadline <`.
    if filter.deadline_before.is_some() {
        filters.and(&format!("deadline <> '{NO_DATETIME}'"));
    }

    let comparisons = [
        (
            "deadline <",
            filter.deadline_before.map(|d| format_datetime(&d)),
        ),
        (
            "deadline >",
            filter.deadline_after.map(|d| format_datetime(&d)),
        ),
        ("schedule_id =", filter.schedule_id.clone()),
        (
            "recurring_template_id =",
            filter.recurring_template_id.clone(),
        ),
    ];
    for (comparison, value) in comparisons {
        if let Some(value) = value {
            let placeholder = filters.bind(value);
            filters.and(&format!("{comparison} {placeholder}"));
        }
    }

    let param_refs: Vec<&dyn ToSql> = filters.params.iter().map(AsRef::as_ref).collect();
    let mut stmt = conn.prepare(&filters.sql)?;
    collect_tasks(conn, &mut stmt, param_refs.as_slice())
}

/// Returns the tasks that can still be scheduled: status Pending or Scheduled, with time logged
/// below the duration.
/// Propagates SQL errors from the prepare, and the errors of `collect_tasks`.
fn get_schedulable_tasks(conn: &Connection) -> Result<Vec<Task>, AppError> {
    let sql = format!(
        "{} WHERE status IN ('{}', '{}') \
         AND time_logged_minutes < duration_minutes",
        select_tasks_sql(),
        status_to_str(TaskStatus::Pending),
        status_to_str(TaskStatus::Scheduled),
    );
    let mut stmt = conn.prepare(&sql)?;
    collect_tasks(conn, &mut stmt, ())
}

/// Lists each label of a task or a template, sorted by label, with its task count.
/// The union over `task_labels` and `template_labels` keeps template-only
/// labels visible; the `LEFT JOIN` back onto `task_labels` keeps the count
/// task-centric (`0` for template-only labels).
/// Propagates SQL errors from the prepare, the query and the row collection.
fn list_labels(conn: &Connection) -> Result<Vec<LabelCount>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT all_labels.label, COUNT(task_labels.task_id) AS task_count \
         FROM (SELECT label FROM task_labels \
               UNION SELECT label FROM template_labels) AS all_labels \
         LEFT JOIN task_labels ON task_labels.label = all_labels.label \
         GROUP BY all_labels.label \
         ORDER BY all_labels.label",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(LabelCount {
            label: row.get(0)?,
            task_count: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

impl LabelStore for SqliteStore {
    fn list_labels(&self) -> Result<Vec<LabelCount>, AppError> {
        list_labels(&*self.lock()?)
    }
}

impl LabelStore for TxStore<'_> {
    fn list_labels(&self) -> Result<Vec<LabelCount>, AppError> {
        list_labels(self.conn)
    }
}

impl TaskStore for SqliteStore {
    fn create_task(&self, task: &Task) -> Result<(), AppError> {
        self.in_tx(|conn| create_task(conn, task))
    }

    fn get_task(&self, id: &str) -> Result<Option<Task>, AppError> {
        get_task(&*self.lock()?, id)
    }

    fn update_task(&self, task: &Task) -> Result<(), AppError> {
        self.in_tx(|conn| update_task(conn, task))
    }

    fn delete_task(&self, id: &str) -> Result<(), AppError> {
        delete_task(&*self.lock()?, id)
    }

    fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>, AppError> {
        list_tasks(&*self.lock()?, filter)
    }

    fn get_schedulable_tasks(&self) -> Result<Vec<Task>, AppError> {
        get_schedulable_tasks(&*self.lock()?)
    }
}

impl TaskStore for TxStore<'_> {
    fn create_task(&self, task: &Task) -> Result<(), AppError> {
        create_task(self.conn, task)
    }

    fn get_task(&self, id: &str) -> Result<Option<Task>, AppError> {
        get_task(self.conn, id)
    }

    fn update_task(&self, task: &Task) -> Result<(), AppError> {
        update_task(self.conn, task)
    }

    fn delete_task(&self, id: &str) -> Result<(), AppError> {
        delete_task(self.conn, id)
    }

    fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>, AppError> {
        list_tasks(self.conn, filter)
    }

    fn get_schedulable_tasks(&self) -> Result<Vec<Task>, AppError> {
        get_schedulable_tasks(self.conn)
    }
}
