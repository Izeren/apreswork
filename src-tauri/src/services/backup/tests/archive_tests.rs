// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Archive plumbing tests: build/verify round-trip, malformed-archive
//! rejection, swap-in with safety copy + rollback, and the pre-open peeks.

use tempfile::tempdir;
use test_case::test_case;

use super::{seed_profile_db, set_last_mutation, valid_backup_zip, zip_with_entries};
use crate::db::migrations;
use crate::services::backup::archive::KEY_LAST_MUTATION;
use crate::services::backup::archive::{
    self, DB_ENTRY_NAME, PRE_RESTORE_SUFFIX, SHM_SUFFIX, WAL_SUFFIX,
};
use crate::services::backup::KEY_BACKUP_ENABLED;
use crate::test_support::{test_store, utc};

/// A schema ceiling no fixture reaches, for cases rejected for another reason.
const ANY_SCHEMA_MAX: i64 = 99;

fn snapshot_mutation() -> chrono::DateTime<chrono::Utc> {
    utc(2026, 7, 12, 10, 0)
}

fn seed_mutation() -> chrono::DateTime<chrono::Utc> {
    utc(2026, 7, 12, 9, 30)
}

const ZIP_LOCAL_FLAGS_OFFSET: usize = 6;
const ZIP_CENTRAL_FLAGS_OFFSET: usize = 8;
const ZIP_CENTRAL_SIGNATURE: &[u8] = b"PK\x01\x02";
const ZIP_FLAG_ENCRYPTED: u8 = 1;
const INVALID_UTF8_BYTE: u8 = 0xFF;

/// The swap moves that file, so it no longer exists afterwards.
fn stage_and_swap(dir: &std::path::Path) -> std::path::PathBuf {
    let verified = dir.join("incoming.db");
    std::fs::write(&verified, "new").expect("stage");
    archive::swap_in_database(dir, &verified).expect("swap");
    verified
}

#[test]
fn backup_zip_round_trips_through_verify() {
    let store = test_store();
    set_last_mutation(&store, Some(snapshot_mutation()));
    let work = tempdir().expect("workdir");

    let zip_bytes = archive::build_backup_zip(&store, work.path()).expect("build");
    let verified =
        archive::extract_and_verify(&zip_bytes, work.path(), migrations::current_version())
            .expect("verify");

    assert_eq!(
        archive::read_local_last_mutation(&verified),
        Some(snapshot_mutation()),
        "snapshot carries the live database state"
    );
}

#[test]
fn backup_zip_contains_only_the_database_never_the_token_file() {
    let store = test_store();
    let work = tempdir().expect("workdir");
    std::fs::write(work.path().join("google_auth.json"), b"{\"secret\":1}").expect("token file");

    let zip_bytes = archive::build_backup_zip(&store, work.path()).expect("build");

    let reader = std::io::Cursor::new(zip_bytes);
    let zip = zip::ZipArchive::new(reader).expect("open zip");
    assert_eq!(zip.len(), 1, "exactly one entry");
    let first = zip.file_names().next().map(|n| n.expect("entry name"));
    assert_eq!(first.as_deref(), Some(DB_ENTRY_NAME));
}

fn encrypted_entry_zip() -> Vec<u8> {
    let mut zip = zip_with_entries(&[(DB_ENTRY_NAME, b"x")]);
    let central = zip
        .windows(ZIP_CENTRAL_SIGNATURE.len())
        .position(|w| w == ZIP_CENTRAL_SIGNATURE)
        .expect("central directory header");
    zip[ZIP_LOCAL_FLAGS_OFFSET] |= ZIP_FLAG_ENCRYPTED;
    zip[central + ZIP_CENTRAL_FLAGS_OFFSET] |= ZIP_FLAG_ENCRYPTED;
    zip
}

/// A one-entry archive whose name is flagged as UTF-8 but is not valid UTF-8.
fn undecodable_name_zip() -> Vec<u8> {
    let mut zip = zip_with_entries(&[("\u{e9}.db", b"x")]);
    let marker = "\u{e9}".as_bytes();
    for start in 0..=zip.len() - marker.len() {
        if &zip[start..start + marker.len()] == marker {
            zip[start..start + marker.len()].fill(INVALID_UTF8_BYTE);
        }
    }
    zip
}

fn safety_copy(suffix: &str) -> String {
    format!("{DB_ENTRY_NAME}{PRE_RESTORE_SUFFIX}{suffix}")
}

/// A valid SQLite database that has no `schema_version` table.
fn bare_database_zip() -> Vec<u8> {
    let work = tempdir().expect("workdir");
    let raw = work.path().join("bare.db");
    let conn = rusqlite::Connection::open(&raw).expect("open");
    conn.execute("CREATE TABLE misc (id INTEGER)", [])
        .expect("create");
    drop(conn);
    zip_with_entries(&[(DB_ENTRY_NAME, &std::fs::read(&raw).expect("read"))])
}

#[test_case(&zip_with_entries(&[("evil.db", b"x")]), "unexpected backup archive entry" ; "wrong_entry_name")]
#[test_case(&zip_with_entries(&[(DB_ENTRY_NAME, b"x"), ("extra.txt", b"y")]), "exactly one entry" ; "two_entries")]
#[test_case(b"not a zip", "not a valid backup archive" ; "garbage_bytes")]
#[test_case(&encrypted_entry_zip(), "could not read backup archive entry: " ; "encrypted_entry")]
#[test_case(&undecodable_name_zip(), "unexpected backup archive entry" ; "undecodable_name")]
#[test_case(&zip_with_entries(&[(DB_ENTRY_NAME, b"this is not sqlite")]), "backup database" ; "not_a_database")]
#[test_case(&bare_database_zip(), "no readable schema version" ; "no_schema_version")]
fn verify_rejects_invalid_archives(zip_bytes: &[u8], expected: &str) {
    let work = tempdir().expect("workdir");
    let err = archive::extract_and_verify(zip_bytes, work.path(), ANY_SCHEMA_MAX)
        .expect_err("must reject");
    assert!(err.to_string().contains(expected), "got: {err}");
    let leftovers = std::fs::read_dir(work.path()).expect("dir").count();
    assert_eq!(leftovers, 0, "scratch file must be removed on failure");
}

#[test]
fn build_backup_zip_clears_a_stale_snapshot_scratch_file() {
    // A crash between snapshot and cleanup leaves the scratch file behind.
    let store = test_store();
    let work = tempdir().expect("workdir");
    std::fs::write(work.path().join(archive::SNAPSHOT_TMP), b"crashed export").expect("stale");

    let zip_bytes = archive::build_backup_zip(&store, work.path()).expect("build");
    assert!(
        !work.path().join(archive::SNAPSHOT_TMP).exists(),
        "stale snapshot scratch must be cleared"
    );
    archive::extract_and_verify(&zip_bytes, work.path(), migrations::current_version())
        .expect("archive built over the stale scratch must verify");
}

#[test]
fn extract_and_verify_clears_a_stale_restore_scratch_file() {
    let work = tempdir().expect("workdir");
    std::fs::write(work.path().join(archive::RESTORE_TMP), b"crashed restore").expect("stale");

    archive::extract_and_verify(
        &valid_backup_zip(None),
        work.path(),
        migrations::current_version(),
    )
    .expect("stale scratch must not block a restore");
}

#[test_case(1, true ; "older_schema_accepted")]
#[test_case(0, true ; "equal_schema_accepted")]
#[test_case(-1, false ; "newer_schema_rejected")]
fn verify_schema_version_cutoff(max_minus_archive: i64, accepted: bool) {
    let zip_bytes = valid_backup_zip(None);
    let work = tempdir().expect("workdir");
    let max = migrations::current_version() + max_minus_archive;

    match archive::extract_and_verify(&zip_bytes, work.path(), max) {
        Ok(_) => assert!(accepted, "must reject"),
        Err(err) => {
            assert!(!accepted, "must accept, got: {err}");
            assert!(err.to_string().contains("newer app"), "got: {err}");
        }
    }
}

#[test]
fn swap_keeps_the_replaced_database_as_the_safety_copy() {
    let dir = tempdir().expect("dir");
    for (name, content) in [
        (DB_ENTRY_NAME.to_owned(), "old"),
        (format!("{DB_ENTRY_NAME}{WAL_SUFFIX}"), "old-wal"),
        (format!("{DB_ENTRY_NAME}{SHM_SUFFIX}"), "old-shm"),
    ] {
        std::fs::write(dir.path().join(name), content).expect("seed");
    }
    let verified = stage_and_swap(dir.path());

    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).expect("read");
    assert_eq!(read(DB_ENTRY_NAME), "new");
    assert_eq!(read(&safety_copy("")), "old");
    assert_eq!(read(&safety_copy(WAL_SUFFIX)), "old-wal");
    assert!(!dir
        .path()
        .join(format!("{DB_ENTRY_NAME}{WAL_SUFFIX}"))
        .exists());
    assert!(!verified.exists(), "staged file was moved, not copied");
}

#[test]
fn swap_never_mixes_two_safety_copy_generations() {
    let dir = tempdir().expect("dir");
    // A previous restore left a stale -wal safety copy.
    std::fs::write(dir.path().join(DB_ENTRY_NAME), "old2").expect("seed");
    std::fs::write(dir.path().join(safety_copy("")), "ancient").expect("seed");
    std::fs::write(dir.path().join(safety_copy(WAL_SUFFIX)), "ancient-wal").expect("seed");
    stage_and_swap(dir.path());

    let safety = std::fs::read_to_string(dir.path().join(safety_copy(""))).expect("read");
    assert_eq!(safety, "old2");
    assert!(
        !dir.path().join(safety_copy(WAL_SUFFIX)).exists(),
        "stale sidecar safety copy must be removed"
    );
}

#[test]
fn swap_rolls_the_originals_back_when_the_final_rename_fails() {
    let dir = tempdir().expect("dir");
    std::fs::write(dir.path().join(DB_ENTRY_NAME), "old").expect("seed");
    std::fs::write(
        dir.path().join(format!("{DB_ENTRY_NAME}{WAL_SUFFIX}")),
        "old-wal",
    )
    .expect("seed");
    // The final rename fails after the current database was already moved aside.
    let missing = dir.path().join("incoming.db");

    let err = archive::swap_in_database(dir.path(), &missing).expect_err("must fail");

    assert!(err.to_string().contains("restored database"), "got: {err}");
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).expect("read");
    assert_eq!(read(DB_ENTRY_NAME), "old", "rollback restores the main db");
    assert_eq!(read(&format!("{DB_ENTRY_NAME}{WAL_SUFFIX}")), "old-wal");
}

#[test]
fn read_local_config_value_reads_none_for_every_failure_mode() {
    let dir = tempdir().expect("dir");
    let absent = dir.path().join("missing.db");
    assert_eq!(
        archive::read_local_config_value(&absent, "k"),
        None,
        "absent db"
    );

    let no_table = dir.path().join("bare.db");
    let conn = rusqlite::Connection::open(&no_table).expect("open");
    conn.execute("CREATE TABLE misc (id INTEGER)", [])
        .expect("create");
    drop(conn);
    assert_eq!(
        archive::read_local_config_value(&no_table, "k"),
        None,
        "no config table"
    );

    seed_profile_db(dir.path(), true, None);
    let db = dir.path().join(DB_ENTRY_NAME);
    assert_eq!(
        archive::read_local_config_value(&db, KEY_BACKUP_ENABLED).as_deref(),
        Some("true"),
        "present key"
    );
    assert_eq!(
        archive::read_local_config_value(&db, "ghost-key"),
        None,
        "missing key"
    );
}

#[test]
fn read_local_last_mutation_parses_and_tolerates_garbage() {
    let dir = tempdir().expect("dir");
    seed_profile_db(dir.path(), false, Some(seed_mutation()));
    let db = dir.path().join(DB_ENTRY_NAME);
    assert_eq!(
        archive::read_local_last_mutation(&db),
        Some(seed_mutation())
    );

    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute(
        "UPDATE config SET value = \'not-a-date\' WHERE key = ?1",
        [KEY_LAST_MUTATION],
    )
    .expect("corrupt");
    drop(conn);
    assert_eq!(
        archive::read_local_last_mutation(&db),
        None,
        "garbage reads as None"
    );
}
