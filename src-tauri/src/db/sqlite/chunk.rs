// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! [`ChunkStore`] implementation: mappers, query helpers, and thin trait impls
//! for both [`SqliteStore`] (mutex-guarded) and [`TxStore`] (in-transaction).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::task::fetch_labels_for_tasks;
use super::{
    format_optional_datetime, optional_datetime, parse_datetime, priority_from_i64, SqliteStore,
    TxStore,
};
use crate::domain::enums::ChunkStatus;
use crate::domain::inputs::AgendaItem;
use crate::domain::models::Chunk;
use crate::error::AppError;
use crate::traits::storage::ChunkStore;

/// Text stored in the `status` column for each status. Must stay in sync with
/// `chunk_status_from_str`.
pub(super) const fn chunk_status_to_str(s: ChunkStatus) -> &'static str {
    match s {
        ChunkStatus::Scheduled => "scheduled",
        ChunkStatus::Completed => "completed",
    }
}

/// Reads the text stored in the `status` column. Gives `AppError::Database` for any text other
/// than `scheduled` or `completed`. Must stay in sync with `chunk_status_to_str`.
pub(super) fn chunk_status_from_str(s: &str) -> Result<ChunkStatus, AppError> {
    match s {
        "scheduled" => Ok(ChunkStatus::Scheduled),
        "completed" => Ok(ChunkStatus::Completed),
        other => Err(AppError::Database(format!("unknown chunk status: {other}"))),
    }
}

const CHUNK_SELECT_COLS: &str = "id, task_id, start_time, end_time, status, is_fixed, \
     logged_minutes, completed_at, google_event_id, created_at, updated_at";

/// The column names of `CHUNK_SELECT_COLS`.
fn chunk_cols() -> impl Iterator<Item = &'static str> {
    CHUNK_SELECT_COLS.split(',').map(str::trim)
}

/// Gives the INSERT statement for `chunks`, with one `:column` bind for each column of
/// `CHUNK_SELECT_COLS`. The bind names must match `execute_chunk_write`.
fn insert_chunk_sql() -> String {
    let placeholders = chunk_cols()
        .map(|col| format!(":{col}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO chunks ({CHUNK_SELECT_COLS}) VALUES ({placeholders})")
}

/// The first column is the key: the other columns are set where it equals `:id`. The bind names
/// are the column names and must match `execute_chunk_write`.
fn update_chunk_sql() -> String {
    let assignments = chunk_cols()
        .skip(1)
        .map(|col| format!("{col} = :{col}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("UPDATE chunks SET {assignments} WHERE id = :id")
}

/// Build a [`Chunk`] from a row of the `chunks` table.
///
/// Placeholders are filled by [`finalize_chunk`]; see [`RawChunkFields`].
/// Gives `rusqlite::Error` when a column is missing or a value has another type.
fn row_to_chunk(row: &rusqlite::Row<'_>) -> Result<Chunk, rusqlite::Error> {
    Ok(Chunk {
        id: row.get("id")?,
        task_id: row.get("task_id")?,
        start_time: DateTime::<Utc>::UNIX_EPOCH,
        end_time: DateTime::<Utc>::UNIX_EPOCH,
        status: ChunkStatus::Scheduled,
        is_fixed: row.get("is_fixed")?,
        logged_minutes: row.get("logged_minutes")?,
        completed_at: None,
        google_event_id: row.get("google_event_id")?,
        created_at: DateTime::<Utc>::UNIX_EPOCH,
        updated_at: DateTime::<Utc>::UNIX_EPOCH,
    })
}

/// Raw DB column values for chunk fields that need conversion outside the rusqlite closure.
///
/// [`row_to_chunk`] holds placeholders for them until [`finalize_chunk`] runs.
///
/// Fields: (`start_time`, `end_time`, status, `completed_at`, `created_at`, `updated_at`)
type RawChunkFields = (String, String, String, Option<String>, String, String);

/// Reads the six raw columns that `finalize_raw` converts later, by column name.
/// Gives `rusqlite::Error` when a column is missing or a value has another type.
fn row_to_raw_chunk_fields(row: &rusqlite::Row<'_>) -> Result<RawChunkFields, rusqlite::Error> {
    Ok((
        row.get("start_time")?,
        row.get("end_time")?,
        row.get("status")?,
        row.get("completed_at")?,
        row.get("created_at")?,
        row.get("updated_at")?,
    ))
}

fn read_chunk_row(row: &rusqlite::Row<'_>) -> Result<(Chunk, RawChunkFields), rusqlite::Error> {
    Ok((row_to_chunk(row)?, row_to_raw_chunk_fields(row)?))
}

const OVERLAPS_RANGE: &str = "WHERE start_time < ?1 AND end_time > ?2";

fn range_params(start: DateTime<Utc>, end: DateTime<Utc>) -> [String; 2] {
    [end.to_rfc3339(), start.to_rfc3339()]
}

/// Parses the raw column text into the placeholder fields of `chunk`. Each datetime text must be
/// RFC 3339, except that `completed_at_str` also accepts `NO_DATETIME`. Gives `AppError` when a
/// datetime or the status text is invalid. An absent `completed_at_str` or a `NO_DATETIME` text
/// gives `completed_at` of `None`.
fn finalize_chunk(
    mut chunk: Chunk,
    start_time_str: &str,
    end_time_str: &str,
    status_str: &str,
    completed_at_str: Option<&str>,
    created_at_str: &str,
    updated_at_str: &str,
) -> Result<Chunk, AppError> {
    chunk.start_time = parse_datetime(start_time_str, "start_time")?;
    chunk.end_time = parse_datetime(end_time_str, "end_time")?;
    chunk.status = chunk_status_from_str(status_str)?;
    chunk.completed_at = optional_datetime(completed_at_str, "completed_at")?;
    chunk.created_at = parse_datetime(created_at_str, "created_at")?;
    chunk.updated_at = parse_datetime(updated_at_str, "updated_at")?;
    Ok(chunk)
}

/// Fills the placeholder fields of `chunk` from the raw column values in `raw`. Gives `AppError`
/// when a datetime or the status text in `raw` is invalid, as [`finalize_chunk`] does.
fn finalize_raw(chunk: Chunk, raw: &RawChunkFields) -> Result<Chunk, AppError> {
    let (start, end, status, completed, created, updated) = raw;
    finalize_chunk(
        chunk,
        start,
        end,
        status,
        completed.as_deref(),
        created,
        updated,
    )
}

/// Finalizes each row into a `Chunk`, in row order. Stops at the first row or parse error and
/// returns that error.
fn collect_chunks(
    rows: rusqlite::MappedRows<
        '_,
        impl FnMut(&rusqlite::Row<'_>) -> Result<(Chunk, RawChunkFields), rusqlite::Error>,
    >,
) -> Result<Vec<Chunk>, AppError> {
    let mut result = Vec::new();
    for row in rows {
        let (chunk, raw) = row?;
        result.push(finalize_raw(chunk, &raw)?);
    }
    Ok(result)
}

/// Bind a chunk's columns by name and run a prepared write. INSERT and UPDATE share this
/// binding. The bind names must match the column names of `CHUNK_SELECT_COLS`. Gives `AppError`
/// when the statement fails to run.
fn execute_chunk_write(stmt: &mut rusqlite::Statement<'_>, chunk: &Chunk) -> Result<(), AppError> {
    stmt.execute(rusqlite::named_params! {
        ":id": chunk.id,
        ":task_id": chunk.task_id,
        ":start_time": chunk.start_time.to_rfc3339(),
        ":end_time": chunk.end_time.to_rfc3339(),
        ":status": chunk_status_to_str(chunk.status),
        ":is_fixed": chunk.is_fixed,
        ":logged_minutes": chunk.logged_minutes,
        ":completed_at": format_optional_datetime(chunk.completed_at.as_ref()),
        ":google_event_id": chunk.google_event_id,
        ":created_at": chunk.created_at.to_rfc3339(),
        ":updated_at": chunk.updated_at.to_rfc3339(),
    })?;
    Ok(())
}

/// `tail` is a static WHERE/order clause; `params` supplies its binds. Gives the chunks that
/// match in row order. Gives `AppError` when the query fails or a stored value is invalid.
fn query_chunks(
    conn: &Connection,
    tail: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Chunk>, AppError> {
    let sql = format!("SELECT {CHUNK_SELECT_COLS} FROM chunks {tail}");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params, read_chunk_row)?;
    collect_chunks(rows)
}

/// `tail` is a static WHERE clause with two binds: `?1` takes `is_fixed`, and `?2` takes the
/// stored text of `status`.
fn query_chunks_with_fixed_status(
    conn: &Connection,
    tail: &str,
    is_fixed: bool,
    status: ChunkStatus,
) -> Result<Vec<Chunk>, AppError> {
    query_chunks(
        conn,
        tail,
        rusqlite::params![is_fixed, chunk_status_to_str(status)],
    )
}

/// Gives `AppError` when the insert breaks a constraint, such as a stored `id` or a `task_id`
/// with no task.
fn create_chunk(conn: &Connection, chunk: &Chunk) -> Result<(), AppError> {
    let mut stmt = conn.prepare(&insert_chunk_sql())?;
    execute_chunk_write(&mut stmt, chunk)
}

fn get_chunk(conn: &Connection, id: &str) -> Result<Option<Chunk>, AppError> {
    Ok(query_chunks(conn, "WHERE id = ?1", rusqlite::params![id])?
        .into_iter()
        .next())
}

/// Overwrites the row whose id is `chunk.id`. An id that is not stored updates no row and gives
/// `Ok(())`. Gives `AppError` when the update breaks a constraint, such as a `task_id` with no
/// task.
fn update_chunk(conn: &Connection, chunk: &Chunk) -> Result<(), AppError> {
    let mut stmt = conn.prepare(&update_chunk_sql())?;
    execute_chunk_write(&mut stmt, chunk)
}

fn delete_chunk(conn: &Connection, id: &str) -> Result<(), AppError> {
    conn.execute("DELETE FROM chunks WHERE id = ?1", rusqlite::params![id])?;
    Ok(())
}

fn get_chunks_for_task(conn: &Connection, task_id: &str) -> Result<Vec<Chunk>, AppError> {
    query_chunks(conn, "WHERE task_id = ?1", rusqlite::params![task_id])
}

fn get_chunks_in_range(
    conn: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<Chunk>, AppError> {
    query_chunks(conn, OVERLAPS_RANGE, range_params(start, end))
}

type RawAgendaRow = (
    Chunk,
    RawChunkFields,
    String,
    i64,
    Option<String>,
    Option<String>,
);

/// Builds an `AgendaItem` from one joined row and the labels of its task. A task with no entry
/// in `labels_map` gets no labels. Gives `AppError` when the chunk, the priority number or the
/// deadline text is invalid.
fn assemble_agenda_item(
    raw: RawAgendaRow,
    labels_map: &HashMap<String, Vec<String>>,
) -> Result<AgendaItem, AppError> {
    let (chunk, raw_fields, title, priority, template_id, deadline_str) = raw;
    let chunk = finalize_raw(chunk, &raw_fields)?;
    let task_priority = priority_from_i64(priority)?;
    let task_labels = labels_map.get(&chunk.task_id).cloned().unwrap_or_default();
    let task_deadline = optional_datetime(deadline_str.as_deref(), "deadline")?;
    Ok(AgendaItem {
        chunk,
        task_title: title,
        task_priority,
        task_labels,
        task_recurring_template_id: template_id,
        task_deadline,
    })
}

/// Agenda items for the chunks that overlap the range, each with its task fields and labels.
/// Chunks whose task is missing are left out. Gives `AppError` when a query or a stored value
/// is invalid.
fn get_agenda_in_range(
    conn: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<AgendaItem>, AppError> {
    let chunk_cols = chunk_cols()
        .map(|col| format!("c.{col}"))
        .collect::<Vec<_>>()
        .join(", ");
    // A foreign key forbids a chunk without a task.
    let sql = format!(
        "SELECT {chunk_cols}, \
         t.title, t.priority, t.recurring_template_id, t.deadline \
         FROM chunks c INNER JOIN tasks t ON c.task_id = t.id {OVERLAPS_RANGE}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(range_params(start, end), |row| {
        let (chunk, raw) = read_chunk_row(row)?;
        let title: String = row.get("title")?;
        let priority_i64: i64 = row.get("priority")?;
        let template_id: Option<String> = row.get("recurring_template_id")?;
        let deadline: Option<String> = row.get("deadline")?;
        Ok((chunk, raw, title, priority_i64, template_id, deadline))
    })?;

    // Collect all rows before the label fetch to avoid N+1 per-task queries.
    let mut raw_rows: Vec<RawAgendaRow> = Vec::new();
    for row in rows {
        raw_rows.push(row?);
    }

    let mut unique_task_ids: Vec<&str> =
        raw_rows.iter().map(|(c, ..)| c.task_id.as_str()).collect();
    unique_task_ids.sort_unstable();
    unique_task_ids.dedup();
    let labels_map = fetch_labels_for_tasks(conn, &unique_task_ids)?;

    let mut items = Vec::new();
    for raw in raw_rows {
        items.push(assemble_agenda_item(raw, &labels_map)?);
    }
    Ok(items)
}

fn get_auto_chunks(conn: &Connection) -> Result<Vec<Chunk>, AppError> {
    query_chunks_with_fixed_status(
        conn,
        "WHERE is_fixed = ?1 AND status != ?2",
        false,
        ChunkStatus::Completed,
    )
}

fn get_fixed_or_completed_chunks(conn: &Connection) -> Result<Vec<Chunk>, AppError> {
    query_chunks_with_fixed_status(
        conn,
        "WHERE is_fixed = ?1 OR status = ?2",
        true,
        ChunkStatus::Completed,
    )
}

fn get_fixed_scheduled_chunks(conn: &Connection) -> Result<Vec<Chunk>, AppError> {
    query_chunks_with_fixed_status(
        conn,
        "WHERE is_fixed = ?1 AND status = ?2",
        true,
        ChunkStatus::Scheduled,
    )
}

/// Scheduled chunks whose `end_time` is before `cutoff`. A chunk that ends exactly at `cutoff`
/// is not returned.
fn get_past_due_scheduled_chunks(
    conn: &Connection,
    cutoff: DateTime<Utc>,
) -> Result<Vec<Chunk>, AppError> {
    query_chunks(
        conn,
        "WHERE status = ?1 AND end_time < ?2",
        rusqlite::params![
            chunk_status_to_str(ChunkStatus::Scheduled),
            cutoff.to_rfc3339()
        ],
    )
}

/// The blanket `impl ChunkStore for C: WithConn` below removes all method duplication.
trait WithConn {
    /// Runs `f` with the connection. `SqliteStore` holds its mutex while `f` runs and gives
    /// `AppError` without running `f` when the lock fails.
    fn with_conn<F, R>(&self, f: F) -> Result<R, AppError>
    where
        F: FnOnce(&Connection) -> Result<R, AppError>;
}

impl WithConn for SqliteStore {
    fn with_conn<F, R>(&self, f: F) -> Result<R, AppError>
    where
        F: FnOnce(&Connection) -> Result<R, AppError>,
    {
        f(&*self.lock()?)
    }
}

impl WithConn for TxStore<'_> {
    fn with_conn<F, R>(&self, f: F) -> Result<R, AppError>
    where
        F: FnOnce(&Connection) -> Result<R, AppError>,
    {
        f(self.conn)
    }
}

impl<C: WithConn> ChunkStore for C {
    fn create_chunk(&self, chunk: &Chunk) -> Result<(), AppError> {
        self.with_conn(|conn| create_chunk(conn, chunk))
    }

    fn get_chunk(&self, id: &str) -> Result<Option<Chunk>, AppError> {
        self.with_conn(|conn| get_chunk(conn, id))
    }

    fn update_chunk(&self, chunk: &Chunk) -> Result<(), AppError> {
        self.with_conn(|conn| update_chunk(conn, chunk))
    }

    fn delete_chunk(&self, id: &str) -> Result<(), AppError> {
        self.with_conn(|conn| delete_chunk(conn, id))
    }

    fn get_chunks_for_task(&self, task_id: &str) -> Result<Vec<Chunk>, AppError> {
        self.with_conn(|conn| get_chunks_for_task(conn, task_id))
    }

    fn get_chunks_in_range(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<Chunk>, AppError> {
        self.with_conn(|conn| get_chunks_in_range(conn, start, end))
    }

    fn get_agenda_in_range(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<AgendaItem>, AppError> {
        self.with_conn(|conn| get_agenda_in_range(conn, start, end))
    }

    fn get_auto_chunks(&self) -> Result<Vec<Chunk>, AppError> {
        self.with_conn(get_auto_chunks)
    }

    fn get_fixed_or_completed_chunks(&self) -> Result<Vec<Chunk>, AppError> {
        self.with_conn(get_fixed_or_completed_chunks)
    }

    fn get_fixed_scheduled_chunks(&self) -> Result<Vec<Chunk>, AppError> {
        self.with_conn(get_fixed_scheduled_chunks)
    }

    fn get_past_due_scheduled_chunks(&self, cutoff: DateTime<Utc>) -> Result<Vec<Chunk>, AppError> {
        self.with_conn(|conn| get_past_due_scheduled_chunks(conn, cutoff))
    }
}
