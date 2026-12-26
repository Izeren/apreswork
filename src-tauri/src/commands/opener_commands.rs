// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Tauri command thin wrapper for opening links in the system browser or mail client.

// Tauri command signatures require by-value `String` params;
// the `#[tauri::command]` macro handles extraction from IPC.
#![allow(clippy::needless_pass_by_value)]

use crate::domain::external_url::validate_external_url;
use crate::error::AppError;

/// Open `url` with the operating system's default handler; never navigates the webview.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if [`validate_external_url`] rejects the URL.
/// Returns [`AppError::Internal`] if the operating system cannot start the handler.
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), AppError> {
    let url = validate_external_url(&url)?;
    open::that_detached(url.as_str())
        .map_err(|e| AppError::Internal(format!("could not open the link: {e}")))
}
