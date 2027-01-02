// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Registry-mutating operations behind the profile commands.
//!
//! Free functions over `&mut ProfilesRegistry` + the data dir so the command
//! layer stays thin and everything is testable without a Tauri runtime.
//! Every mutating function persists the registry (atomic save) before
//! returning `Ok`.

use std::path::Path;

use chrono::{DateTime, Utc};

use crate::error::AppError;
use crate::profiles::registry::{self, ProfileEntry, ProfilesRegistry};

/// Trims `name` and returns the trimmed text.
/// Gives `AppError::Validation` when the trimmed name is empty.
fn validate_profile_name(name: &str) -> Result<&str, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::Validation(
            "Profile name must not be empty.".into(),
        ));
    }
    Ok(name)
}

/// Gives `AppError::Validation` when another profile has the same name, ignoring ASCII case.
/// The profile with id `exclude_id` is skipped, so a profile keeps its own name.
fn check_name_not_duplicate(
    registry: &ProfilesRegistry,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<(), AppError> {
    let duplicate = registry
        .profiles
        .iter()
        .any(|p| exclude_id.is_none_or(|ex| p.id != ex) && p.name.eq_ignore_ascii_case(name));
    if duplicate {
        return Err(AppError::Validation(format!(
            "A profile named '{name}' already exists."
        )));
    }
    Ok(())
}

/// A time-ordered id stamped from the caller's `now`, never the wall clock.
/// A `now` before the Unix epoch uses 0 seconds.
pub(crate) fn profile_id_at(now: DateTime<Utc>) -> uuid::Uuid {
    let seconds = u64::try_from(now.timestamp()).unwrap_or_default();
    let stamp = uuid::Timestamp::from_unix(uuid::NoContext, seconds, now.timestamp_subsec_nanos());
    uuid::Uuid::new_v7(stamp)
}

/// Returns the index, not the entry, because callers mutate or remove in place.
/// Gives `AppError::NotFound` with entity `Profile` when no profile has `id`.
fn find_profile_index(registry: &ProfilesRegistry, id: &str) -> Result<usize, AppError> {
    registry
        .profiles
        .iter()
        .position(|p| p.id == id)
        .ok_or_else(|| AppError::NotFound {
            entity: "Profile".to_owned(),
            id: id.to_owned(),
        })
}

/// Adds a profile named `name` with an id stamped from `now`, and returns it with the trimmed name.
/// Creates the profile directory and saves the registry.
/// When the save fails, `registry` keeps the new entry and the directory stays on disk.
///
/// # Errors
///
/// Returns [`AppError::Validation`] for an empty or duplicate name (ignoring ASCII case) and
/// [`AppError::Internal`] on filesystem or serialization failure.
pub fn create_profile(
    registry: &mut ProfilesRegistry,
    data_dir: &Path,
    name: &str,
    now: DateTime<Utc>,
) -> Result<ProfileEntry, AppError> {
    let name = validate_profile_name(name)?;
    check_name_not_duplicate(registry, name, None)?;
    let entry = ProfileEntry {
        id: profile_id_at(now).to_string(),
        name: name.to_owned(),
        created_at: now,
    };
    std::fs::create_dir_all(registry::profile_dir(data_dir, &entry.id))
        .map_err(|e| AppError::Internal(format!("failed to create profile directory: {e}")))?;
    registry.profiles.push(entry.clone());
    registry::save(data_dir, registry)?;
    Ok(entry)
}

/// Same name validation as [`create_profile`], with the
/// profile itself excluded from the duplicate check (so a pure case change
/// like "default" → "Default" is allowed).
/// When the save fails, `registry` keeps the new name.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for an unknown id,
/// [`AppError::Validation`] for an empty or duplicate name, and
/// [`AppError::Internal`] when the registry cannot be saved.
pub fn rename_profile(
    registry: &mut ProfilesRegistry,
    data_dir: &Path,
    id: &str,
    new_name: &str,
) -> Result<ProfileEntry, AppError> {
    let new_name = validate_profile_name(new_name)?;
    let idx = find_profile_index(registry, id)?;
    check_name_not_duplicate(registry, new_name, Some(id))?;
    new_name.clone_into(&mut registry.profiles[idx].name);
    registry::save(data_dir, registry)?;
    Ok(registry.profiles[idx].clone())
}

/// Removes the profile and its directory, if the directory exists.
/// Clears `last_used` when it names this profile.
/// The UI confirms before calling this.
/// When the save fails, the directory is already removed and `registry` is already changed.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for an unknown id and
/// [`AppError::Internal`] on filesystem or serialization failure.
pub fn delete_profile(
    registry: &mut ProfilesRegistry,
    data_dir: &Path,
    id: &str,
) -> Result<(), AppError> {
    let idx = find_profile_index(registry, id)?;
    let profile_dir = registry::profile_dir(data_dir, id);
    if profile_dir.is_dir() {
        std::fs::remove_dir_all(&profile_dir)
            .map_err(|e| AppError::Internal(format!("failed to remove profile directory: {e}")))?;
    }
    registry.profiles.remove(idx);
    if registry.last_used.as_deref() == Some(id) {
        registry.last_used = None;
    }
    registry::save(data_dir, registry)
}

/// Record `id` as the profile to target on the next startup and save.
///
/// # Errors
///
/// Returns [`AppError::NotFound`] for an unknown id and
/// [`AppError::Internal`] when the registry cannot be saved.
pub fn mark_last_used(
    registry: &mut ProfilesRegistry,
    data_dir: &Path,
    id: &str,
) -> Result<(), AppError> {
    find_profile_index(registry, id)?;
    registry.last_used = Some(id.to_owned());
    registry::save(data_dir, registry)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};
    use tempfile::{tempdir, TempDir};
    use test_case::test_case;

    use super::{create_profile, delete_profile, mark_last_used, rename_profile};
    use crate::error::AppError;
    use crate::profiles::registry::{self, ProfileEntry, ProfilesRegistry};

    /// A fixed instant, so tests do not read the wall clock.
    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 12, 12, 0, 0).unwrap()
    }

    /// Returns a temp data dir and an empty registry.
    /// The directory is deleted when the returned `TempDir` drops, so the caller keeps it alive.
    /// Panics when the temp dir cannot be created.
    fn empty_registry() -> (TempDir, ProfilesRegistry) {
        (
            tempdir().expect("tempdir"),
            ProfilesRegistry {
                version: registry::REGISTRY_VERSION,
                last_used: None,
                profiles: vec![],
            },
        )
    }

    /// Returns a temp data dir, a registry with one profile that is marked as last used, and that
    /// profile. The directory is deleted when the returned `TempDir` drops, so the caller keeps it
    /// alive. Panics when the temp dir or the profile cannot be created, or the mark fails.
    fn registry_with_marked_profile() -> (TempDir, ProfilesRegistry, ProfileEntry) {
        let (dir, mut registry) = empty_registry();
        let created = create_profile(&mut registry, dir.path(), "Bob", now()).expect("create");
        mark_last_used(&mut registry, dir.path(), &created.id).expect("mark");
        (dir, registry, created)
    }

    #[test]
    fn create_profile_persists_and_creates_dir() {
        let (dir, mut registry) = empty_registry();
        let created = create_profile(&mut registry, dir.path(), "  Bob  ", now()).expect("create");

        assert_eq!(created.name, "Bob", "name is trimmed");
        assert!(registry::profile_dir(dir.path(), &created.id).is_dir());
        let persisted = registry::load(dir.path()).expect("load").expect("present");
        assert_eq!(persisted, registry);
        assert_eq!(persisted.profiles.len(), 1);
    }

    #[test_case("" ; "empty_name")]
    #[test_case("   " ; "blank_name")]
    fn create_profile_rejects_empty_names(name: &str) {
        let (dir, mut registry) = empty_registry();
        let err = create_profile(&mut registry, dir.path(), name, now()).expect_err("must reject");
        assert!(matches!(err, AppError::Validation(_)));
        assert!(registry.profiles.is_empty(), "nothing may be appended");
    }

    #[test_case("Bob" ; "exact_duplicate")]
    #[test_case("bob" ; "case_insensitive_duplicate")]
    fn create_profile_rejects_duplicate_names(duplicate: &str) {
        let (dir, mut registry) = empty_registry();
        create_profile(&mut registry, dir.path(), "Bob", now()).expect("first");
        let err =
            create_profile(&mut registry, dir.path(), duplicate, now()).expect_err("must reject");
        assert!(err.to_string().contains("already exists"), "got: {err}");
    }

    #[test]
    fn rename_profile_trims_persists_and_keeps_id() {
        let (dir, mut registry) = empty_registry();
        let created = create_profile(&mut registry, dir.path(), "Default", now()).expect("create");

        let renamed =
            rename_profile(&mut registry, dir.path(), &created.id, "  Alice  ").expect("rename");
        assert_eq!(renamed.name, "Alice", "name is trimmed");
        assert_eq!(renamed.id, created.id);

        let persisted = registry::load(dir.path()).expect("load").expect("present");
        assert_eq!(persisted.profiles[0].name, "Alice");
    }

    #[test]
    fn rename_profile_allows_pure_case_change_of_itself() {
        let (dir, mut registry) = empty_registry();
        let created = create_profile(&mut registry, dir.path(), "default", now()).expect("create");
        let renamed =
            rename_profile(&mut registry, dir.path(), &created.id, "Default").expect("rename");
        assert_eq!(renamed.name, "Default");
    }

    #[test_case("" ; "empty_name")]
    #[test_case("   " ; "blank_name")]
    fn rename_profile_rejects_empty_names(name: &str) {
        let (dir, mut registry) = empty_registry();
        let created = create_profile(&mut registry, dir.path(), "Default", now()).expect("create");
        let err =
            rename_profile(&mut registry, dir.path(), &created.id, name).expect_err("must reject");
        assert!(matches!(err, AppError::Validation(_)));
        assert_eq!(registry.profiles[0].name, "Default", "name unchanged");
    }

    #[test_case("Bob" ; "exact_duplicate")]
    #[test_case("bob" ; "case_insensitive_duplicate")]
    fn rename_profile_rejects_other_profiles_names(duplicate: &str) {
        let (dir, mut registry) = empty_registry();
        let target = create_profile(&mut registry, dir.path(), "Default", now()).expect("first");
        create_profile(&mut registry, dir.path(), "Bob", now()).expect("second");
        let err = rename_profile(&mut registry, dir.path(), &target.id, duplicate)
            .expect_err("must reject");
        assert!(err.to_string().contains("already exists"), "got: {err}");
    }

    #[test]
    fn rename_profile_rejects_unknown_id() {
        let (dir, mut registry) = empty_registry();
        let err = rename_profile(&mut registry, dir.path(), "ghost", "Anything")
            .expect_err("must reject");
        assert!(matches!(err, AppError::NotFound { .. }));
    }

    #[test]
    fn delete_profile_removes_entry_directory_and_last_used() {
        let (dir, mut registry, created) = registry_with_marked_profile();

        delete_profile(&mut registry, dir.path(), &created.id).expect("delete");

        assert_eq!(registry.profiles, []);
        assert_eq!(registry.last_used, None, "stale pointer cleared");
        assert!(!registry::profile_dir(dir.path(), &created.id).exists());
        let persisted = registry::load(dir.path()).expect("load").expect("present");
        assert_eq!(persisted, registry);
    }

    #[test]
    fn delete_profile_keeps_other_profiles_and_their_last_used() {
        let (dir, mut registry) = empty_registry();
        let keep = create_profile(&mut registry, dir.path(), "Keep", now()).expect("keep");
        let doomed = create_profile(&mut registry, dir.path(), "Doomed", now()).expect("doomed");
        mark_last_used(&mut registry, dir.path(), &keep.id).expect("mark");

        delete_profile(&mut registry, dir.path(), &doomed.id).expect("delete");

        assert_eq!(registry.profiles.len(), 1);
        assert_eq!(registry.profiles[0].id, keep.id);
        assert_eq!(
            registry.last_used,
            Some(keep.id.clone()),
            "unrelated pointer kept"
        );
        assert!(registry::profile_dir(dir.path(), &keep.id).is_dir());
    }

    #[test]
    fn delete_profile_tolerates_missing_directory() {
        let (dir, mut registry) = empty_registry();
        let created = create_profile(&mut registry, dir.path(), "Bob", now()).expect("create");
        std::fs::remove_dir_all(registry::profile_dir(dir.path(), &created.id))
            .expect("pre-remove");
        delete_profile(&mut registry, dir.path(), &created.id).expect("delete");
        assert_eq!(registry.profiles, []);
    }

    #[test]
    fn delete_profile_rejects_unknown_id() {
        let (dir, mut registry) = empty_registry();
        let err = delete_profile(&mut registry, dir.path(), "ghost").expect_err("must reject");
        assert!(matches!(err, AppError::NotFound { .. }));
    }

    #[test]
    fn mark_last_used_persists_selection() {
        let (dir, _registry, created) = registry_with_marked_profile();
        let persisted = registry::load(dir.path()).expect("load").expect("present");
        assert_eq!(persisted.last_used, Some(created.id));
    }

    #[test]
    fn mark_last_used_rejects_unknown_id() {
        let (dir, mut registry) = empty_registry();
        let err = mark_last_used(&mut registry, dir.path(), "ghost").expect_err("must reject");
        assert!(matches!(err, AppError::NotFound { .. }));
    }
}
