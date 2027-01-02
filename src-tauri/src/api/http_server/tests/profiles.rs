// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tests for profile-related REST endpoints and router state plumbing.

use axum::http::StatusCode;
use serde_json::json;
use test_case::test_case;

use super::{
    get_ok_array, get_request, memory_profiles_state, memory_state, profiles_state_with,
    TEST_PROFILE_ID, TEST_PROFILE_NAME,
};

async fn post_switch(
    state: impl Into<crate::state::ActiveState>,
    profiles: std::sync::Arc<crate::profiles::ProfilesState>,
    body: serde_json::Value,
) -> axum::response::Response {
    let app = super::super::build_router_with_profiles(state, profiles, None);
    super::json_request(app, axum::http::Method::POST, "/api/profile/switch", body).await
}

#[test_case("/api/health" ; "health_endpoint")]
#[test_case("/api/tasks" ; "tasks_endpoint")]
#[test_case("/api/profiles" ; "profiles_endpoint")]
#[tokio::test]
async fn build_router_with_profiles_serves_existing_routes(route: &str) {
    let state = memory_state();
    let profiles = memory_profiles_state();
    let app = super::super::build_router_with_profiles(state, profiles, None);
    let response = get_request(app, route).await;
    assert_eq!(response.status(), StatusCode::OK);
}

async fn list_profiles_json(
    profiles: std::sync::Arc<crate::profiles::ProfilesState>,
) -> Vec<serde_json::Value> {
    let app = super::super::build_router_with_profiles(memory_state(), profiles, None);
    get_ok_array(app, "/api/profiles").await
}

#[tokio::test]
async fn list_profiles_empty_registry_returns_empty_array() {
    assert_eq!(
        list_profiles_json(memory_profiles_state()).await,
        [] as [serde_json::Value; 0]
    );
}

#[tokio::test]
async fn list_profiles_returns_all_entries_with_id_name_created_at() {
    use crate::profiles::registry::test_support::entry;
    let json = list_profiles_json(profiles_state_with(vec![
        entry("p1", "Alice"),
        entry("p2", "Bob"),
    ]))
    .await;
    assert_eq!(json.len(), 2);
    assert_eq!(json[0]["id"], "p1");
    assert_eq!(json[0]["name"], "Alice");
    assert!(
        json[0]["created_at"].is_string(),
        "created_at must be an ISO 8601 string"
    );
    assert_eq!(json[1]["id"], "p2");
    assert_eq!(json[1]["name"], "Bob");
}

fn unlocked() -> crate::state::ActiveState {
    memory_state().into()
}

#[test_case(unlocked, json!({ "profile_id": "does-not-exist" }), StatusCode::NOT_FOUND, Some("not_found"), None ; "unknown_id_returns_404")]
#[test_case(unlocked, json!({ "profile_id": "any", "expected_profile_id": "wrong-id" }), StatusCode::CONFLICT, Some("profile_mismatch"), None ; "expected_id_mismatch_returns_409")]
#[test_case(crate::state::ActiveState::new, json!({ "profile_id": "any", "expected_profile_id": "some-id" }), StatusCode::BAD_REQUEST, None, Some("No profile") ; "expected_id_without_active_profile_returns_400")]
#[tokio::test]
async fn switch_profile_error_cases(
    state: fn() -> crate::state::ActiveState,
    body: serde_json::Value,
    expected_status: StatusCode,
    expected_error: Option<&str>,
    expected_message: Option<&str>,
) {
    let r = post_switch(state(), memory_profiles_state(), body).await;
    assert_eq!(r.status(), expected_status);
    if let Some(message) = expected_message {
        super::assert_validation_error(r, message).await;
        return;
    }
    let json = super::body_json(r).await;
    assert_eq!(json["error"].as_str(), expected_error);
}

#[tokio::test]
async fn switch_profile_same_id_is_noop() {
    let r = post_switch(
        memory_state(),
        memory_profiles_state(),
        json!({ "profile_id": TEST_PROFILE_ID }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let json = super::body_json(r).await;
    assert_eq!(json["id"], TEST_PROFILE_ID);
    assert_eq!(json["name"], TEST_PROFILE_NAME);
}

#[test_case(Some("p-one") ; "with_matching_expected_id")]
#[test_case(None ; "without_expected_id")]
#[tokio::test]
async fn switch_profile_happy_path_switches_slot(expected_profile_id: Option<&str>) {
    use crate::profiles::registry::{test_support::entry, ProfilesRegistry, REGISTRY_VERSION};
    use crate::profiles::ProfilesState;
    use crate::state::ActiveState;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let p_one = entry("p-one", "One");
    let p_two = entry("p-two", "Two");

    let active = ActiveState::new();
    crate::profiles::activate::switch_active_profile_direct(
        &active,
        dir.path(),
        &p_one,
        crate::test_support::test_now(),
        None,
    )
    .expect("activate p-one");

    let profiles = std::sync::Arc::new(ProfilesState::new(
        dir.path().to_path_buf(),
        ProfilesRegistry {
            version: REGISTRY_VERSION,
            last_used: None,
            profiles: vec![p_two],
        },
    ));
    let active_check = active.clone();
    let mut body = json!({ "profile_id": "p-two" });
    if let Some(expected) = expected_profile_id {
        body["expected_profile_id"] = json!(expected);
    }
    let r = post_switch(active, profiles, body).await;
    assert_eq!(r.status(), StatusCode::OK);
    let json = super::body_json(r).await;
    assert_eq!(json["id"], "p-two");
    assert_eq!(json["name"], "Two");
    assert_eq!(active_check.get().expect("switched").profile.id, "p-two");
}

#[test]
fn router_state_from_ref_projects_both_sub_states() {
    use axum::extract::FromRef;
    use std::sync::Arc;

    let state = memory_state();
    let profiles = memory_profiles_state();
    let router_state = super::super::RouterState {
        active: state.into(),
        profiles: profiles.clone(),
        creds: None,
    };

    let extracted_active: crate::state::ActiveState = FromRef::from_ref(&router_state);
    assert!(
        extracted_active.get().is_ok(),
        "ActiveState projection works"
    );

    let extracted_profiles: Arc<crate::profiles::ProfilesState> = FromRef::from_ref(&router_state);
    assert!(
        Arc::ptr_eq(&extracted_profiles, &profiles),
        "Arc<ProfilesState> projection returns the same Arc"
    );
}
