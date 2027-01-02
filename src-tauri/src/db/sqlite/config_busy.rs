// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Query helpers take a plain `&Connection` and are shared by the
//! mutex-guarded [`SqliteStore`] impls and the transaction-scoped
//! [`TxStore`] impls.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};

use super::{format_optional_datetime, parse_optional_datetime, SqliteStore, TxStore};
use crate::domain::models::AppConfig;
use crate::error::AppError;
use crate::traits::storage::ConfigStore;

const KEY_PLANNING_HORIZON_DAYS: &str = "planning_horizon_days";
const KEY_TIMEZONE: &str = "timezone";
const KEY_MAX_CONTINUOUS_MINUTES: &str = "max_continuous_minutes";
const KEY_MIN_BREAK_MINUTES: &str = "min_break_minutes";
const KEY_LAST_RESCHEDULE: &str = "last_reschedule";
const KEY_LAST_MUTATION: &str = "last_mutation";
const KEY_LAST_SYNC: &str = "last_sync";
const KEY_LAST_BUSY_SYNC: &str = "last_busy_sync";
pub(crate) const UPSERT_CONFIG_SQL: &str =
    "INSERT OR REPLACE INTO config (key, value) VALUES (?1, ?2)";
const SELECT_ALL_CONFIG_SQL: &str = "SELECT key, value FROM config";
const SELECT_CONFIG_VALUE_SQL: &str = "SELECT value FROM config WHERE key = ?1";

/// A `None` value gives `AppError::Database` that names the missing key.
fn required<T>(value: Option<T>, key: &str) -> Result<T, AppError> {
    value.ok_or_else(|| AppError::Database(format!("missing config key: {key}")))
}

/// Parses `value` as `i64`. Text that is not an integer gives `AppError::Database` that names
/// `key`.
fn parse_config_int(value: &str, key: &str) -> Result<i64, AppError> {
    value
        .parse::<i64>()
        .map_err(|e| AppError::Database(format!("invalid {key}: {e}")))
}

/// Reads every config row into an `AppConfig`. A missing key or an unparsable value gives
/// `AppError::Database`. A failed query gives the database error as `AppError`.
fn get_config(conn: &Connection) -> Result<AppConfig, AppError> {
    let mut stmt = conn.prepare(SELECT_ALL_CONFIG_SQL)?;
    let values = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<HashMap<_, _>, _>>()?;

    let text = |key: &str| required(values.get(key), key);
    let int = |key: &str| parse_config_int(text(key)?, key);
    let datetime = |key: &str| parse_optional_datetime(text(key)?, key);

    Ok(AppConfig {
        planning_horizon_days: int(KEY_PLANNING_HORIZON_DAYS)?,
        timezone: text(KEY_TIMEZONE)?.clone(),
        max_continuous_minutes: int(KEY_MAX_CONTINUOUS_MINUTES)?,
        min_break_minutes: int(KEY_MIN_BREAK_MINUTES)?,
        last_reschedule: datetime(KEY_LAST_RESCHEDULE)?,
        last_mutation: datetime(KEY_LAST_MUTATION)?,
        last_sync: datetime(KEY_LAST_SYNC)?,
        last_busy_sync: datetime(KEY_LAST_BUSY_SYNC)?,
    })
}

/// Upserts all eight config keys, so each stored value is replaced. Does not open a
/// transaction; the caller owns it.
/// A failed statement gives the database error as `AppError`. The function does not undo the
/// keys stored before it.
fn update_config(conn: &Connection, config: &AppConfig) -> Result<(), AppError> {
    let datetime = |value: &Option<DateTime<Utc>>| format_optional_datetime(value.as_ref());
    // No `..`: a new `AppConfig` field fails to compile until its pair is added.
    let AppConfig {
        planning_horizon_days,
        timezone,
        max_continuous_minutes,
        min_break_minutes,
        last_reschedule,
        last_mutation,
        last_sync,
        last_busy_sync,
    } = config;
    let pairs: &[(&str, String)] = &[
        (KEY_PLANNING_HORIZON_DAYS, planning_horizon_days.to_string()),
        (KEY_TIMEZONE, timezone.clone()),
        (
            KEY_MAX_CONTINUOUS_MINUTES,
            max_continuous_minutes.to_string(),
        ),
        (KEY_MIN_BREAK_MINUTES, min_break_minutes.to_string()),
        (KEY_LAST_RESCHEDULE, datetime(last_reschedule)),
        (KEY_LAST_MUTATION, datetime(last_mutation)),
        (KEY_LAST_SYNC, datetime(last_sync)),
        (KEY_LAST_BUSY_SYNC, datetime(last_busy_sync)),
    ];

    let mut stmt = conn.prepare(UPSERT_CONFIG_SQL)?;
    for (key, value) in pairs {
        stmt.execute(rusqlite::params![key, value])?;
    }
    Ok(())
}

/// Reads one config value. Gives `None` when `key` is absent. A failed query gives the database
/// error as `AppError`.
fn get_config_value(conn: &Connection, key: &str) -> Result<Option<String>, AppError> {
    conn.query_row(SELECT_CONFIG_VALUE_SQL, rusqlite::params![key], |row| {
        row.get::<_, String>(0)
    })
    .optional()
    .map_err(AppError::from)
}

fn set_config_value(conn: &Connection, key: &str, value: &str) -> Result<(), AppError> {
    conn.execute(UPSERT_CONFIG_SQL, rusqlite::params![key, value])?;
    Ok(())
}

impl ConfigStore for SqliteStore {
    fn get_config(&self) -> Result<AppConfig, AppError> {
        get_config(&*self.lock()?)
    }

    fn update_config(&self, config: &AppConfig) -> Result<(), AppError> {
        self.in_tx(|conn| update_config(conn, config))
    }

    fn get_config_value(&self, key: &str) -> Result<Option<String>, AppError> {
        get_config_value(&*self.lock()?, key)
    }

    fn set_config_value(&self, key: &str, value: &str) -> Result<(), AppError> {
        set_config_value(&*self.lock()?, key, value)
    }
}

impl ConfigStore for TxStore<'_> {
    fn get_config(&self) -> Result<AppConfig, AppError> {
        get_config(self.conn)
    }

    fn update_config(&self, config: &AppConfig) -> Result<(), AppError> {
        update_config(self.conn, config)
    }

    fn get_config_value(&self, key: &str) -> Result<Option<String>, AppError> {
        get_config_value(self.conn, key)
    }

    fn set_config_value(&self, key: &str, value: &str) -> Result<(), AppError> {
        set_config_value(self.conn, key, value)
    }
}
