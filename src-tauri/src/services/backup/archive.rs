// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Backup archive plumbing: consistent snapshots, the single-entry zip
//! format, verify-before-swap, and the pre-open database peeks used by the
//! restore check.
//!
//! The archive format is deliberately rigid (Decision 2): the database is the
//! only file ever read from the profile directory into an archive — in
//! particular never `google_auth.json` (M11.6).

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::error::AppError;
use crate::traits::storage::Store;

/// The only entry a backup archive may contain.
pub const DB_ENTRY_NAME: &str = "apreswork.db";

/// Scratch name for the `VACUUM INTO` snapshot during export.
pub(crate) const SNAPSHOT_TMP: &str = "apreswork.db.export-snapshot";

/// Scratch name for the extracted database while it is being verified.
pub(crate) const RESTORE_TMP: &str = "apreswork.db.restore-verify";

/// Marks the replaced database that a restore keeps.
pub(crate) const PRE_RESTORE_SUFFIX: &str = ".pre-restore";
pub(super) const WAL_SUFFIX: &str = "-wal";
pub(super) const SHM_SUFFIX: &str = "-shm";

/// A verified database staged by a manual import, applied (swapped in) at
/// the next profile activation before the store opens.
pub const PENDING_IMPORT: &str = "apreswork.db.pending-import";

/// # Errors
///
/// Returns [`AppError::Database`] when the snapshot fails and
/// [`AppError::Backup`] when the archive cannot be built.
pub fn build_backup_zip(store: &dyn Store, work_dir: &Path) -> Result<Vec<u8>, AppError> {
    let snapshot = work_dir.join(SNAPSHOT_TMP);
    remove_if_exists(&snapshot, "stale snapshot")?;
    store.vacuum_into(&snapshot)?;
    let result = zip_single_file(&snapshot);
    // Best-effort cleanup on both paths; the next export clears leftovers.
    let _ = fs::remove_file(&snapshot);
    result
}

fn remove_if_exists(path: &Path, what: &str) -> Result<(), AppError> {
    if path.exists() {
        fs::remove_file(path).map_err(|e| backup_err(&format!("could not clear {what}"), e))?;
    }
    Ok(())
}

fn backup_err(context: &str, e: impl std::fmt::Display) -> AppError {
    AppError::Backup(format!("{context}: {e}"))
}

fn zip_single_file(path: &Path) -> Result<Vec<u8>, AppError> {
    let bytes = fs::read(path).map_err(|e| backup_err("could not read snapshot", e))?;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer
        .start_file(DB_ENTRY_NAME, options)
        .map_err(|e| backup_err("could not build backup archive", e))?;
    writer
        .write_all(&bytes)
        .map_err(|e| backup_err("could not write backup archive", e))?;
    let cursor = writer
        .finish()
        .map_err(|e| backup_err("could not finalize backup archive", e))?;
    Ok(cursor.into_inner())
}

/// On any failure the local database is untouched.
///
/// # Errors
///
/// Returns [`AppError::Backup`] describing the first check that failed.
pub fn extract_and_verify(
    zip_bytes: &[u8],
    work_dir: &Path,
    max_schema_version: i64,
) -> Result<PathBuf, AppError> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| backup_err("not a valid backup archive", e))?;
    if archive.len() != 1 {
        return Err(AppError::Backup(format!(
            "backup archive must contain exactly one entry, found {}",
            archive.len()
        )));
    }
    let mut entry = archive
        .by_index(0)
        .map_err(|e| backup_err("could not read backup archive entry", e))?;
    // Raw bytes: the decoded name is never an error, so there is nothing to handle.
    let name = entry.name_raw();
    if name != DB_ENTRY_NAME.as_bytes() {
        return Err(AppError::Backup(format!(
            "unexpected backup archive entry '{}' (expected '{DB_ENTRY_NAME}')",
            String::from_utf8_lossy(name)
        )));
    }

    let out = work_dir.join(RESTORE_TMP);
    remove_if_exists(&out, "stale restore file")?;
    let extracted =
        extract_to(&mut entry, &out).and_then(|()| verify_restored_db(&out, max_schema_version));
    if let Err(e) = extracted {
        let _ = fs::remove_file(&out);
        return Err(e);
    }
    Ok(out)
}

fn extract_to(entry: &mut impl std::io::Read, out: &Path) -> Result<(), AppError> {
    let mut file =
        fs::File::create(out).map_err(|e| backup_err("could not write restore file", e))?;
    std::io::copy(entry, &mut file)
        .map_err(|e| backup_err("could not extract backup archive", e))?;
    Ok(())
}

fn verify_restored_db(path: &Path, max_schema_version: i64) -> Result<(), AppError> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| backup_err("backup database cannot be opened", e))?;
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|e| backup_err("backup database integrity check failed", e))?;
    if check != "ok" {
        return Err(AppError::Backup(
            "backup database failed its integrity check".into(),
        ));
    }
    let version: i64 = conn
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .map_err(|_| AppError::Backup("backup database has no readable schema version".into()))?;
    if version > max_schema_version {
        return Err(AppError::Backup(format!(
            "backup was written by a newer app (schema {version} > {max_schema_version}) — \
             update the app before restoring"
        )));
    }
    Ok(())
}

/// Stale sidecar copies are removed so the safety copy is never a mix of two
/// generations. `verified_db` must live on the same filesystem; callers stage
/// it in the profile dir. Even if a rollback rename
/// fails, the safety copy still holds the complete pre-swap data.
///
/// # Errors
///
/// Returns [`AppError::Backup`] on any filesystem failure.
pub fn swap_in_database(profile_dir: &Path, verified_db: &Path) -> Result<(), AppError> {
    let mut moved_aside: Vec<(PathBuf, PathBuf)> = Vec::new();
    let result = move_aside_and_swap(profile_dir, verified_db, &mut moved_aside);
    if result.is_err() {
        for (safety, current) in moved_aside.iter().rev() {
            let _ = fs::rename(safety, current);
        }
    }
    result
}

/// Fallible body of [`swap_in_database`], which rolls back the renames recorded
/// in `moved_aside`.
fn move_aside_and_swap(
    profile_dir: &Path,
    verified_db: &Path,
    moved_aside: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), AppError> {
    for suffix in ["", WAL_SUFFIX, SHM_SUFFIX] {
        let current = profile_dir.join(format!("{DB_ENTRY_NAME}{suffix}"));
        let safety = profile_dir.join(format!("{DB_ENTRY_NAME}{PRE_RESTORE_SUFFIX}{suffix}"));
        remove_if_exists(&safety, "previous safety copy")?;
        if current.exists() {
            fs::rename(&current, &safety)
                .map_err(|e| backup_err("could not move current database aside", e))?;
            moved_aside.push((safety, current));
        }
    }
    fs::rename(verified_db, profile_dir.join(DB_ENTRY_NAME))
        .map_err(|e| backup_err("could not move restored database in place", e))
}

/// The connection is opened read-write (WAL recovery after an unclean shutdown
/// may need write access). Any failure reads as
/// `None`: the caller treats the local side as having no comparable state.
#[must_use]
pub fn read_local_config_value(db_path: &Path, key: &str) -> Option<String> {
    if !db_path.exists() {
        return None;
    }
    let conn = Connection::open(db_path).ok()?;
    conn.query_row(
        "SELECT value FROM config WHERE key = ?1",
        rusqlite::params![key],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

pub(crate) const KEY_LAST_MUTATION: &str = "last_mutation";

/// Does not open the store. Empty or unparsable values read as `None` (mirrors the config store's
/// empty-string-is-`None` convention).
#[must_use]
pub fn read_local_last_mutation(db_path: &Path) -> Option<DateTime<Utc>> {
    let raw = read_local_config_value(db_path, KEY_LAST_MUTATION)?;
    DateTime::parse_from_rfc3339(&raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}
