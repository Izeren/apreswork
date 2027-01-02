// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Token persistence for the Google provider.
//!
//! Refresh tokens are stored in the OS keyring (Secret Service on Linux,
//! Keychain on macOS, Credential Manager on Windows) via [`KeyringStore`].
//! Access tokens are memory-only in production code. The test-only `TokenFile`
//! is the one exception: it writes them to a test file.
//! Token contents are NEVER logged or included in error messages.
//!
//! [`StoredToken`] is the transient token returned by the OAuth exchange worker
//! (production code).

use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// OS keyring service name shared by all keyring entries in this app.
///
/// Every call site must use this constant — never a string literal.
pub(crate) const KEYRING_SERVICE: &str = "com.apreswork.app";

/// Text before the profile id in the keyring username of a profile.
pub(crate) const KEYRING_USERNAME_PREFIX: &str = "google-oauth:";

/// Keyring username for the app-wide Google OAuth client credentials entry.
pub(crate) const CLIENT_CREDS_KEY: &str = "google-client-creds";

#[cfg(all(unix, test))]
const UNIX_TOKEN_FILE_MODE: u32 = 0o600;

/// Serialized as a JSON blob stored under the (service, username) keyring key.
/// The `access_token` field of the legacy `google_auth.json` format is absent.
///
/// # Security
///
/// No `Debug` derive — avoids accidental exposure via `{:?}` in log macros.
#[derive(Serialize, Deserialize, Clone)]
pub struct PersistedCredential {
    /// Long-lived refresh token (Google sometimes omits it on re-consent).
    pub refresh_token: Option<String>,
    /// Absolute expiry of the most recently issued access token (UTC).
    pub expires_at: DateTime<Utc>,
}

/// OS keyring handle for the Google refresh token.
///
/// Production instances come from [`KeyringStore::for_token_path`]; test
/// instances from [`KeyringStore::with_mock_entry`].
#[derive(Clone)]
pub struct KeyringStore {
    entry: Arc<keyring::Entry>,
}

/// Profile id of the keyring key when the token path gives no profile id.
const DEFAULT_PROFILE_ID: &str = "default";

/// Derive the (service, username) keyring key from a token file path.
///
/// The profile id is the parent directory's basename, giving each profile its
/// own keyring entry without threading the profile id through the call stack.
/// A path with no parent basename, or with one that is not UTF-8, uses
/// `DEFAULT_PROFILE_ID`.
/// **This is the single key-derivation policy — all call sites must use it.**
pub(crate) fn keyring_key(path: &Path) -> (String, String) {
    let profile_id = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        // `DEFAULT_PROFILE_ID` is unreachable with the current profile path structure
        // (profiles/<uuid>/google_auth.json always has a usable parent basename).
        .unwrap_or(DEFAULT_PROFILE_ID);
    (
        KEYRING_SERVICE.to_owned(),
        format!("{KEYRING_USERNAME_PREFIX}{profile_id}"),
    )
}

/// Message for a keyring that the app cannot use.
pub(crate) const KEYRING_UNAVAILABLE_MESSAGE: &str =
    "keyring unavailable — ensure Secret Service / kwallet (Linux), \
     Keychain (macOS), or Credential Manager (Windows) is running \
     and this app has permission to access it";

/// Message for a keyring error that does not show an unavailable keyring.
pub(crate) const KEYRING_DETAILS_OMITTED_MESSAGE: &str =
    "keyring error (details omitted to protect credentials)";

pub(crate) const STORED_CREDENTIAL_UNREADABLE_MESSAGE: &str =
    "stored credential is unreadable — disconnect and reconnect Google Calendar";

#[cfg(test)]
const TOKEN_FILE_UNREADABLE_MESSAGE: &str =
    "stored token file is unreadable — disconnect and reconnect";

/// The text that the user sees for `err`.
/// `NoStorageAccess` and `PlatformFailure` give [`KEYRING_UNAVAILABLE_MESSAGE`].
/// Every other variant gives [`KEYRING_DETAILS_OMITTED_MESSAGE`].
///
/// The underlying OS error is discarded — it can contain storage-layer details
/// that might reveal credential context in adversarial scenarios.
fn keyring_error_message(err: &keyring::Error) -> String {
    match err {
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_) => {
            KEYRING_UNAVAILABLE_MESSAGE.to_owned()
        }
        _ => KEYRING_DETAILS_OMITTED_MESSAGE.to_owned(),
    }
}

pub(crate) fn map_keyring_error(err: &keyring::Error) -> AppError {
    AppError::CalendarSync(keyring_error_message(err))
}

/// Load and deserialize a blob from the OS keyring entry.
///
/// Returns `Ok(None)` when the entry does not exist yet. Returns
/// [`AppError::CalendarSync`] when the keyring fails, for example when it is
/// unavailable, or with the text `corrupt_msg` when the stored blob cannot be
/// deserialized. The raw blob is never included in the error message.
pub(crate) fn load_blob<T: DeserializeOwned>(
    entry: &keyring::Entry,
    corrupt_msg: &str,
) -> Result<Option<T>, AppError> {
    let raw = match entry.get_password() {
        Ok(s) => s,
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(e) => return Err(map_keyring_error(&e)),
    };
    serde_json::from_str::<T>(&raw)
        .map(Some)
        .map_err(|_| AppError::CalendarSync(corrupt_msg.to_owned()))
}

/// Serialize a value and write it to the OS keyring entry.
///
/// Returns [`AppError::CalendarSync`] when the keyring fails, for example when it
/// is unavailable, or with the text `serialize_err_msg` when `data` cannot be
/// serialized.
pub(crate) fn save_blob<T: Serialize>(
    entry: &keyring::Entry,
    data: &T,
    serialize_err_msg: &str,
) -> Result<(), AppError> {
    let json = serde_json::to_string(data)
        .map_err(|_| AppError::CalendarSync(serialize_err_msg.to_owned()))?;
    entry.set_password(&json).map_err(|e| map_keyring_error(&e))
}

/// Opens the handle of the keyring entry for `service` and `username`, without a
/// read of the stored value. Returns [`AppError::CalendarSync`] when the platform
/// keyring rejects `service` or `username` (for example, a length limit).
fn keyring_entry(service: &str, username: &str) -> Result<Arc<keyring::Entry>, AppError> {
    keyring::Entry::new(service, username)
        .map(Arc::new)
        .map_err(|e| map_keyring_error(&e))
}

impl KeyringStore {
    /// Production constructor: derives the keyring key from `token_path`.
    ///
    /// See [`keyring_key`] for the key-derivation policy.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] if the platform keyring rejects the
    /// service or username values (e.g., exceeds length limits).
    pub fn for_token_path(token_path: &Path) -> Result<Self, AppError> {
        let (service, username) = keyring_key(token_path);
        Ok(Self {
            entry: keyring_entry(&service, &username)?,
        })
    }

    /// Test constructor: accepts a pre-built [`keyring::Entry`] (typically
    /// wrapping a [`keyring::mock::MockCredential`]).
    ///
    /// Sharing the same `Arc` across multiple store instances gives
    /// cross-instance persistence: a save via one store is visible to a load
    /// via another, mirroring how the OS keyring works in production.
    #[cfg(test)]
    pub(crate) fn with_mock_entry(entry: Arc<keyring::Entry>) -> Self {
        Self { entry }
    }

    /// Returns `Ok(None)` when no credential has been stored yet.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] when the keyring fails, for example
    /// when it is unavailable, or the stored blob cannot be deserialized.
    pub fn load(&self) -> Result<Option<PersistedCredential>, AppError> {
        load_blob(&self.entry, STORED_CREDENTIAL_UNREADABLE_MESSAGE)
    }

    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] when the keyring fails, for example when
    /// it is unavailable, or the credential cannot be serialized.
    pub fn save(&self, cred: &PersistedCredential) -> Result<(), AppError> {
        save_blob(&self.entry, cred, "cannot serialize credential")
    }

    /// Idempotent: returns `Ok(())` when no credential exists.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] when the keyring fails, for example when
    /// it is unavailable.
    pub fn delete(&self) -> Result<(), AppError> {
        match self.entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(map_keyring_error(&e)),
        }
    }
}

/// A single app-wide entry stores `client_id` and `client_secret` as a JSON
/// blob. Profile-scoped entries are not used because client credentials are
/// shared across all profiles.
///
/// The typed `load` and `save` methods live in `calendar::google_client_creds`
/// to stay within the per-file line limit without creating a circular import.
#[derive(Clone)]
pub struct ClientCredentialStore {
    pub(crate) entry: Arc<keyring::Entry>,
}

impl ClientCredentialStore {
    /// Production constructor: builds the fixed app-wide keyring entry.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] if the platform keyring rejects the
    /// key values (for example, exceeds length limits).
    pub fn new() -> Result<Self, AppError> {
        Ok(Self {
            entry: keyring_entry(KEYRING_SERVICE, CLIENT_CREDS_KEY)?,
        })
    }

    /// Test constructor: accepts a pre-built [`keyring::Entry`].
    #[cfg(test)]
    pub(crate) fn with_mock_entry(entry: Arc<keyring::Entry>) -> Self {
        Self { entry }
    }
}

/// See `PersistedCredential` for the no-`Debug` safety rationale.
/// `Clone` is provided so the caller can capture the refresh token before
/// moving the struct into `finish_flow`.
#[derive(Serialize, Deserialize, Clone)]
pub struct StoredToken {
    pub access_token: String,
    /// See `PersistedCredential::refresh_token`.
    pub refresh_token: Option<String>,
    /// Absolute expiry (UTC). Compare against `Utc::now() + 60s` margin.
    pub expires_at: DateTime<Utc>,
}

#[cfg(test)]
#[derive(Clone)]
pub struct TokenFile {
    pub(crate) path: std::path::PathBuf,
}

#[cfg(test)]
impl TokenFile {
    #[must_use]
    pub fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    /// Returns `Ok(None)` when the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] when the file exists but cannot be
    /// read or contains invalid JSON. The error message for invalid JSON gives
    /// the path. The error message for a read failure gives the path and the
    /// error kind. No token content is included.
    pub fn load(&self) -> Result<Option<StoredToken>, AppError> {
        match std::fs::read_to_string(&self.path) {
            Ok(contents) => serde_json::from_str::<StoredToken>(&contents)
                .map(Some)
                .map_err(|_| {
                    AppError::CalendarSync(format!(
                        "{TOKEN_FILE_UNREADABLE_MESSAGE} (path: {})",
                        self.path.display()
                    ))
                }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(token_file_io_error("read", &self.path, &e)),
        }
    }

    /// Writes `token` to the token file.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] when the token cannot be serialized or
    /// the write fails (a write failure gives the path and the kind only).
    pub fn save(&self, token: &StoredToken) -> Result<(), AppError> {
        let contents = serde_json::to_string(token)
            .map_err(|e| AppError::CalendarSync(format!("cannot serialize token: {e}")))?;
        self.write_contents(contents.as_bytes())
    }

    /// Idempotent: returns `Ok(())` when the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::CalendarSync`] for any deletion failure other than
    /// `NotFound`.
    pub fn delete(&self) -> Result<(), AppError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(token_file_io_error("delete", &self.path, &e)),
        }
    }

    /// Replaces the contents of the token file with `data`. A new file gets mode
    /// `UNIX_TOKEN_FILE_MODE`, and an existing file keeps its mode. The mode is
    /// set at open time, because a later chmod leaves a moment with the default
    /// mode. Returns [`AppError::CalendarSync`] when the open or the write fails.
    #[cfg(unix)]
    fn write_contents(&self, data: &[u8]) -> Result<(), AppError> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(UNIX_TOKEN_FILE_MODE)
            .open(&self.path)
            .map_err(|e| {
                AppError::CalendarSync(format!(
                    "cannot open token file {} for writing: {}",
                    self.path.display(),
                    e.kind()
                ))
            })?;
        file.write_all(data)
            .map_err(|e| token_file_io_error("write", &self.path, &e))
    }

    /// Replaces the contents of the token file with `data`. Per-user `%APPDATA%`
    /// ACLs protect the directory (DESIGN.md §8.3). Returns
    /// [`AppError::CalendarSync`] when the write fails.
    #[cfg(not(unix))]
    fn write_contents(&self, data: &[u8]) -> Result<(), AppError> {
        std::fs::write(&self.path, data).map_err(|e| token_file_io_error("write", &self.path, &e))
    }
}

/// Error for a failed `action` (a verb, for example `read`) on the token file at
/// `path`. The message holds only the path and the error kind.
#[cfg(test)]
fn token_file_io_error(action: &str, path: &Path, e: &std::io::Error) -> AppError {
    AppError::CalendarSync(format!(
        "cannot {action} token file {}: {}",
        path.display(),
        e.kind()
    ))
}

/// Exposes the parameterized credential double and its factory so that other
/// test modules (e.g. `google::tests`) can reuse them without duplicating the
/// implementation.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    /// Parameterized [`keyring::credential::CredentialApi`] double.
    ///
    /// - `fail_load`: `get_secret` returns `NoStorageAccess`; otherwise `NoEntry`.
    /// - `fail_save`: `set_secret` returns `NoStorageAccess`; otherwise `Ok(())`.
    /// - `fail_delete`: `delete_credential` returns `NoStorageAccess`; otherwise `NoEntry`.
    pub(crate) struct FailCredential {
        pub(crate) fail_load: bool,
        pub(crate) fail_save: bool,
        pub(crate) fail_delete: bool,
    }

    impl keyring::credential::CredentialApi for FailCredential {
        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            if self.fail_load {
                Err(keyring::Error::NoStorageAccess(Box::new(
                    std::io::Error::other("test: keyring unavailable"),
                )))
            } else {
                Err(keyring::Error::NoEntry)
            }
        }

        fn set_secret(&self, _secret: &[u8]) -> keyring::Result<()> {
            if self.fail_save {
                Err(keyring::Error::NoStorageAccess(Box::new(
                    std::io::Error::other("test: keyring unavailable"),
                )))
            } else {
                Ok(())
            }
        }

        fn delete_credential(&self) -> keyring::Result<()> {
            if self.fail_delete {
                Err(keyring::Error::NoStorageAccess(Box::new(
                    std::io::Error::other("test: keyring unavailable"),
                )))
            } else {
                Err(keyring::Error::NoEntry)
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    pub(crate) fn make_mock_entry() -> Arc<keyring::Entry> {
        Arc::new(keyring::Entry::new_with_credential(Box::new(
            keyring::mock::MockCredential::default(),
        )))
    }

    /// Build a [`keyring::Entry`] backed by a [`FailCredential`].
    pub(crate) fn fail_entry(
        fail_load: bool,
        fail_save: bool,
        fail_delete: bool,
    ) -> Arc<keyring::Entry> {
        Arc::new(keyring::Entry::new_with_credential(Box::new(
            FailCredential {
                fail_load,
                fail_save,
                fail_delete,
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::TimeZone as _;
    use tempfile::tempdir;

    use super::test_support::{fail_entry, make_mock_entry};
    #[cfg(unix)]
    use super::UNIX_TOKEN_FILE_MODE;
    use super::{
        keyring_error_message, keyring_key, ClientCredentialStore, KeyringStore,
        PersistedCredential, StoredToken, TokenFile,
    };
    use crate::error::AppError;

    #[cfg(unix)]
    const PERMISSION_BITS: u32 = 0o777;
    #[cfg(unix)]
    const SHARED_READ_MODE: u32 = 0o644;
    const KEY_LENGTH_LIMIT: u32 = 10;

    /// Fixture credential with a refresh token and a fixed expiry.
    fn sample_cred() -> PersistedCredential {
        PersistedCredential {
            refresh_token: Some("rt-test".to_owned()),
            expires_at: chrono::Utc.with_ymd_and_hms(2026, 12, 31, 0, 0, 0).unwrap(),
        }
    }

    #[test]
    fn keyring_save_then_load_roundtrip() {
        let entry = make_mock_entry();
        let writer = KeyringStore::with_mock_entry(Arc::clone(&entry));
        let reader = KeyringStore::with_mock_entry(Arc::clone(&entry));

        writer.save(&sample_cred()).expect("save");
        let loaded = reader.load().expect("load").expect("Some");

        assert_eq!(loaded.refresh_token, sample_cred().refresh_token);
        assert_eq!(loaded.expires_at, sample_cred().expires_at);
    }

    #[test]
    fn keyring_load_missing_returns_none() {
        let store = KeyringStore::with_mock_entry(make_mock_entry());
        assert!(store.load().expect("load").is_none());
    }

    #[test]
    fn keyring_delete_clears_and_is_idempotent() {
        let entry = make_mock_entry();
        let s1 = KeyringStore::with_mock_entry(Arc::clone(&entry));
        let s2 = KeyringStore::with_mock_entry(Arc::clone(&entry));

        s1.save(&sample_cred()).expect("save");
        s1.delete().expect("first delete");
        assert!(s2.load().expect("load after delete").is_none());
        s1.delete().expect("second delete must be idempotent");
    }

    #[test]
    fn keyring_error_message_actionable_no_inner_details() {
        let sentinel = "INNER_ERROR_SENTINEL_MUST_NOT_LEAK";
        let inner_err = || -> Box<dyn std::error::Error + Send + Sync> {
            Box::new(std::io::Error::other(sentinel))
        };

        for err in [
            keyring::Error::NoStorageAccess(inner_err()),
            keyring::Error::PlatformFailure(inner_err()),
        ] {
            let msg = keyring_error_message(&err);
            assert!(
                msg.contains(super::KEYRING_UNAVAILABLE_MESSAGE),
                "message should name platform keyring services: {msg}"
            );
            assert!(
                !msg.contains(sentinel),
                "inner error details must not appear in output: {msg}"
            );
        }
    }

    #[test]
    fn different_parent_dirs_produce_different_usernames() {
        let dir1 = tempdir().expect("tempdir 1");
        let dir2 = tempdir().expect("tempdir 2");
        let path1 = dir1.path().join("token.json");
        let path2 = dir2.path().join("token.json");
        let (_, u1) = keyring_key(&path1);
        let (_, u2) = keyring_key(&path2);
        assert_ne!(
            u1, u2,
            "different parent dirs must produce different usernames"
        );
    }

    #[test]
    fn keyring_error_message_unknown_variant_arm() {
        let msg =
            keyring_error_message(&keyring::Error::TooLong("key".to_owned(), KEY_LENGTH_LIMIT));
        assert_eq!(msg, super::KEYRING_DETAILS_OMITTED_MESSAGE, "_ arm");
    }

    #[test]
    fn for_token_path_derives_key_and_constructs_store() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("google_auth.json");
        let (svc, user) = keyring_key(&path);
        let _store = KeyringStore::for_token_path(&path).expect("keyring entry");
        assert_eq!(svc, super::KEYRING_SERVICE);
        assert!(
            user.starts_with(super::KEYRING_USERNAME_PREFIX),
            "username: {user}"
        );
    }

    #[test]
    fn client_credential_store_new_constructs_entry() {
        // Entry::new constructs the handle only — no keyring daemon connection.
        // Same safety property as KeyringStore::for_token_path above.
        let _store = ClientCredentialStore::new().expect("entry construction must succeed");
    }

    #[test]
    fn keyring_load_corrupt_raw_data_returns_err() {
        let entry = make_mock_entry();
        entry
            .set_password("not-valid-json")
            .expect("seed invalid json");
        let store = KeyringStore::with_mock_entry(Arc::clone(&entry));
        // PersistedCredential has no Debug, so use .err().expect() instead of .expect_err().
        let err = store
            .load()
            .err()
            .expect("expected Err for corrupt raw data");
        match err {
            AppError::CalendarSync(msg) => {
                assert_eq!(msg, super::STORED_CREDENTIAL_UNREADABLE_MESSAGE);
            }
            other => panic!("expected CalendarSync error, got: {other:?}"),
        }
    }

    #[test]
    fn fail_credential_nonfailing_paths_behave_as_empty_store() {
        let store = KeyringStore::with_mock_entry(fail_entry(false, false, false));
        store
            .save(&sample_cred())
            .expect("save on FailCredential should succeed");
        assert!(store.load().expect("load after save").is_none());
        store
            .delete()
            .expect("delete on FailCredential should succeed");
    }

    #[test]
    fn keyring_delete_keyring_error_returns_err() {
        let store = KeyringStore::with_mock_entry(fail_entry(false, false, true));
        let err = store.delete().expect_err("expected Err");
        assert!(matches!(err, AppError::CalendarSync(_)));
    }

    #[test]
    fn fail_load_credential_propagates_calendar_sync_err() {
        let store = KeyringStore::with_mock_entry(fail_entry(true, false, false));
        let err = store.load().err().expect("expected Err from load");
        assert!(matches!(err, AppError::CalendarSync(_)));
    }

    /// Fixture token with an access token, a refresh token, and a fixed expiry.
    fn sample_token() -> StoredToken {
        StoredToken {
            access_token: "at-test".to_owned(),
            refresh_token: Some("rt-test".to_owned()),
            expires_at: chrono::Utc.with_ymd_and_hms(2026, 12, 31, 0, 0, 0).unwrap(),
        }
    }

    #[test]
    fn save_then_load_roundtrip() {
        let dir = tempdir().expect("tempdir");
        let tf = TokenFile::new(dir.path().join("token.json"));
        let tok = sample_token();
        tf.save(&tok).expect("save");
        let loaded = tf.load().expect("load").expect("Some");
        assert_eq!(loaded.access_token, tok.access_token);
        assert_eq!(loaded.refresh_token, tok.refresh_token);
        assert_eq!(loaded.expires_at, tok.expires_at);
    }

    #[test]
    fn load_missing_returns_none() {
        let dir = tempdir().expect("tempdir");
        let tf = TokenFile::new(dir.path().join("no_such_file.json"));
        assert!(tf.load().expect("load missing").is_none());
    }

    #[test]
    fn corrupt_json_returns_err_without_token_content() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("corrupt.json");
        std::fs::write(&path, b"CORRUPT_MARKER_XYZ").expect("write corrupt");
        let tf = TokenFile::new(path);
        // see keyring_load_corrupt_raw_data_returns_err
        let err = tf.load().err().expect("expected Err for corrupt JSON");
        match &err {
            AppError::CalendarSync(msg) => {
                assert!(
                    !msg.contains("CORRUPT_MARKER_XYZ"),
                    "error must NOT contain token file contents: {msg}"
                );
                assert!(
                    msg.contains(super::TOKEN_FILE_UNREADABLE_MESSAGE),
                    "error should name the unreadable token file: {msg}"
                );
            }
            other => panic!("expected CalendarSync error, got: {other:?}"),
        }
    }

    #[test]
    fn delete_idempotent() {
        let dir = tempdir().expect("tempdir");
        let tf = TokenFile::new(dir.path().join("token.json"));
        tf.save(&sample_token()).expect("save");
        tf.delete().expect("first delete");
        tf.delete().expect("second delete — must be idempotent");
        let tf2 = TokenFile::new(dir.path().join("never_created.json"));
        tf2.delete().expect("delete of non-existent file");
    }

    #[test]
    fn save_overwrites_existing() {
        let dir = tempdir().expect("tempdir");
        let tf = TokenFile::new(dir.path().join("token.json"));
        let first = StoredToken {
            access_token: "first-token".to_owned(),
            refresh_token: None,
            expires_at: chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        };
        let second = StoredToken {
            access_token: "second-token".to_owned(),
            refresh_token: Some("rt-2".to_owned()),
            expires_at: chrono::Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap(),
        };
        tf.save(&first).expect("save first");
        tf.save(&second).expect("save second (overwrite)");
        let loaded = tf.load().expect("load after overwrite").expect("Some");
        assert_eq!(loaded.access_token, "second-token");
        assert_eq!(loaded.refresh_token, Some("rt-2".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn save_creates_file_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("token.json");
        let tf = TokenFile::new(path.clone());
        tf.save(&sample_token()).expect("save");
        let meta = std::fs::metadata(&path).expect("metadata");
        let mode = meta.permissions().mode() & PERMISSION_BITS;
        assert_eq!(
            mode, UNIX_TOKEN_FILE_MODE,
            "expected mode 0600, got {mode:#o}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_mode_of_existing_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("token.json");
        std::fs::write(&path, b"").expect("create file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SHARED_READ_MODE))
            .expect("set mode");
        TokenFile::new(path.clone())
            .save(&sample_token())
            .expect("save");
        let meta = std::fs::metadata(&path).expect("metadata");
        assert_eq!(
            meta.permissions().mode() & PERMISSION_BITS,
            SHARED_READ_MODE
        );
    }

    /// A `TokenFile` whose path is a directory, so file operations on it fail with a kind other
    /// than `NotFound`. The directory exists while the returned `TempDir` lives. Panics when the
    /// temporary directory or the directory at the path cannot be created.
    fn token_file_at_directory() -> (tempfile::TempDir, TokenFile) {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("dir_not_a_file");
        std::fs::create_dir(&path).expect("create dir");
        (dir, TokenFile::new(path))
    }

    #[test]
    fn load_non_notfound_error_returns_err() {
        // Fallthrough Err branch of load: see token_file_at_directory.
        let (_dir, tf) = token_file_at_directory();
        let err = tf.load().err().expect("expected Err");
        assert!(matches!(err, AppError::CalendarSync(_)));
    }

    #[test]
    fn delete_non_notfound_error_returns_err() {
        // Fallthrough Err branch of delete (EISDIR on Linux, EPERM on macOS):
        // see token_file_at_directory.
        let (_dir, tf) = token_file_at_directory();
        let err = tf.delete().expect_err("expected Err");
        assert!(matches!(err, AppError::CalendarSync(_)));
    }

    #[test]
    fn save_missing_parent_dir_returns_err() {
        // A token path whose parent directory does not exist causes
        // OpenOptions::open to fail, exercising the open map_err branch.
        let tf = TokenFile::new(std::path::PathBuf::from("/nonexistent/dir/token.json"));
        let err = tf.save(&sample_token()).expect_err("expected Err");
        assert!(matches!(err, AppError::CalendarSync(_)));
    }
}
