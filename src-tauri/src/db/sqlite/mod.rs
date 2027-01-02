// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! SQLite-backed implementation of all storage traits.
//!
//! Each entity helper takes a plain `&Connection`, so the same code path serves
//! [`SqliteStore`] and [`TxStore`].

mod chunk;
mod comment;
mod config_busy;
pub(crate) use config_busy::UPSERT_CONFIG_SQL;
mod schedule;
mod sync_state;
mod task;
mod template;

#[cfg(test)]
mod tests;

use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::domain::enums::Priority;
use crate::error::AppError;
use crate::traits::storage::Store;

/// SQLite-backed storage backend.
///
/// All access is serialized through a [`Mutex`].
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Open (or create) a `SQLite` database at `path`, enable WAL mode and
    /// foreign keys, and run pending migrations.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Database`] if the connection cannot be opened,
    /// pragmas fail, or migrations fail.
    pub fn new(path: &str) -> Result<Self, AppError> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        Self::with_schema(conn)
    }

    /// Enables foreign keys on `conn` and runs the pending migrations.
    /// A failed pragma or migration gives `AppError::Database`.
    fn with_schema(conn: Connection) -> Result<Self, AppError> {
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        crate::db::migrations::run_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens an in-memory store with foreign keys on and the migrations applied.
    ///
    /// # Panics
    ///
    /// Panics if the in-memory connection cannot be opened, foreign keys
    /// cannot be enabled, or migrations fail.
    #[cfg(test)]
    #[must_use]
    pub fn new_in_memory() -> Self {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        Self::with_schema(conn).expect("set up in-memory db")
    }

    /// A poisoned mutex gives `AppError::Internal`.
    /// The connection stays locked until the returned guard drops.
    fn lock(&self) -> Result<MutexGuard<'_, Connection>, AppError> {
        self.conn
            .lock()
            .map_err(|e| AppError::Internal(format!("mutex poisoned: {e}")))
    }

    /// Execute `f` against the raw connection for test-only seeding and row
    /// counting.
    ///
    /// # Panics
    ///
    /// Panics if the connection mutex is poisoned.
    #[cfg(test)]
    pub fn with_conn_for_test<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let conn = self.conn.lock().expect("lock");
        f(&conn)
    }

    /// Run `f` on the locked connection inside a fresh transaction.
    ///
    /// Commits on `Ok`; on `Err` the transaction is dropped un-committed,
    /// which rolls it back. This is the single per-method transaction wrapper
    /// for multi-statement [`SqliteStore`] mutations — [`TxStore`] methods
    /// never call it because they already run inside a [`Store::with_tx`]
    /// transaction.
    fn in_tx(&self, f: impl FnOnce(&Connection) -> Result<(), AppError>) -> Result<(), AppError> {
        let conn = self.lock()?;
        let tx = conn.unchecked_transaction()?;
        f(&conn)?;
        tx.commit()?;
        Ok(())
    }
}

/// Transaction-scoped storage view handed to [`Store::with_tx`] closures.
///
/// Borrows the already-locked connection, so every trait method executes its
/// statements inside the transaction open on that connection without touching
/// the [`SqliteStore`] mutex (which the enclosing `with_tx` call still holds).
struct TxStore<'a> {
    conn: &'a Connection,
}

impl Store for SqliteStore {
    fn with_tx(
        &self,
        f: &mut dyn FnMut(&dyn Store) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        self.in_tx(|conn| f(&TxStore { conn }))
    }

    fn vacuum_into(&self, dest: &std::path::Path) -> Result<(), AppError> {
        let dest_str = dest.to_str().ok_or_else(|| {
            AppError::Database("snapshot destination path contains invalid UTF-8".into())
        })?;
        let conn = self.lock()?;
        // VACUUM INTO writes a compact, consistent snapshot even while the
        // source runs in WAL mode; it fails if `dest` already exists.
        conn.execute("VACUUM INTO ?1", [dest_str])?;
        Ok(())
    }
}

impl Store for TxStore<'_> {
    fn with_tx(
        &self,
        f: &mut dyn FnMut(&dyn Store) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        // Already inside a transaction — a nested call joins it.
        f(self)
    }
}

// ── Shared conversion helpers (used across entity modules) ──────────────

/// Parse a required RFC 3339 datetime column and convert it to UTC.
/// Text that is not RFC 3339 gives `AppError::Database` that names `field`.
fn parse_datetime(value: &str, field: &str) -> Result<DateTime<Utc>, AppError> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| AppError::Database(format!("invalid {field}: {e}")))
}

/// Parses an optional RFC 3339 datetime column and converts it to UTC.
/// An empty string gives `Ok(None)`.
/// Text that is not RFC 3339 gives `AppError::Database`.
fn parse_optional_datetime(value: &str, field: &str) -> Result<Option<DateTime<Utc>>, AppError> {
    if value == NO_DATETIME {
        return Ok(None);
    }
    parse_datetime(value, field).map(Some)
}

/// A NULL column and an empty string both read as `None`.
/// Text that is not RFC 3339 gives `AppError::Database` that names `field`.
fn optional_datetime(value: Option<&str>, field: &str) -> Result<Option<DateTime<Utc>>, AppError> {
    match value {
        None => Ok(None),
        Some(text) => parse_optional_datetime(text, field),
    }
}

pub(super) fn format_datetime(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339()
}

/// `None` gives an empty string, which `parse_optional_datetime` reads back as `None`.
fn format_optional_datetime(dt: Option<&DateTime<Utc>>) -> String {
    match dt {
        Some(d) => format_datetime(d),
        None => NO_DATETIME.to_owned(),
    }
}

/// The stored text of an absent datetime.
pub(super) const NO_DATETIME: &str = "";

const PRIORITY_LOW_CODE: i64 = 0;
const PRIORITY_MEDIUM_CODE: i64 = 1;
const PRIORITY_HIGH_CODE: i64 = 2;
const PRIORITY_CRITICAL_CODE: i64 = 3;

/// Database code of `p`.
/// The codes are stored in the database, so a value must not change and must stay
/// in sync with `priority_from_i64`.
const fn priority_to_i64(p: Priority) -> i64 {
    match p {
        Priority::Low => PRIORITY_LOW_CODE,
        Priority::Medium => PRIORITY_MEDIUM_CODE,
        Priority::High => PRIORITY_HIGH_CODE,
        Priority::Critical => PRIORITY_CRITICAL_CODE,
    }
}

/// Any code other than the four `PRIORITY_*_CODE` values gives `AppError::Database`.
fn priority_from_i64(v: i64) -> Result<Priority, AppError> {
    match v {
        PRIORITY_LOW_CODE => Ok(Priority::Low),
        PRIORITY_MEDIUM_CODE => Ok(Priority::Medium),
        PRIORITY_HIGH_CODE => Ok(Priority::High),
        PRIORITY_CRITICAL_CODE => Ok(Priority::Critical),
        other => Err(AppError::Database(format!(
            "unknown priority value: {other}"
        ))),
    }
}
