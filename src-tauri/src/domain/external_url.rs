// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Allowlist for URLs handed to the operating system's default handler.
//!
//! Links come from user-authored and imported content (task notes, comments)
//! and from the OAuth consent flow, so the frontend input is untrusted.

use url::Url;

use crate::error::AppError;

/// Parse `raw` and accept it only as an `http`/`https` URL with a host, or a
/// `mailto:` URL with a recipient.
///
/// Returns the parsed URL: callers pass on its normalized serialization, never
/// the raw input.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if `raw` does not parse as a URL, uses any
/// other scheme (for example `file:`, `javascript:` or a custom app scheme), or
/// has no host or recipient.
pub fn validate_external_url(raw: &str) -> Result<Url, AppError> {
    let url = Url::parse(raw.trim())
        .map_err(|e| AppError::Validation(format!("link is not a valid URL: {e}")))?;
    let has_target = match url.scheme() {
        "http" | "https" => url.host_str().is_some_and(|h| !h.is_empty()),
        "mailto" => !url.path().is_empty(),
        other => {
            return Err(AppError::Validation(format!(
                "links with the '{other}:' scheme cannot be opened"
            )))
        }
    };
    if !has_target {
        return Err(AppError::Validation(
            "link has no host or recipient".to_owned(),
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case("https://example.com/a?b=c#d", "https://example.com/a?b=c#d" ; "https with path query fragment")]
    #[test_case("http://example.com", "http://example.com/" ; "http is normalized")]
    #[test_case("  https://example.com  ", "https://example.com/" ; "surrounding whitespace trimmed")]
    #[test_case("HTTPS://Example.COM/X", "https://example.com/X" ; "scheme and host lowercased")]
    #[test_case("mailto:someone@example.com", "mailto:someone@example.com" ; "mailto with recipient")]
    fn accepts_allowed_urls(raw: &str, expected: &str) {
        let url = validate_external_url(raw).expect("accepted");
        assert_eq!(url.as_str(), expected);
    }

    #[test_case("file:///etc/passwd" ; "file scheme")]
    #[test_case("javascript:alert(1)" ; "javascript scheme")]
    #[test_case("data:text/html,<script>alert(1)</script>" ; "data scheme")]
    #[test_case("tauri://localhost/index.html" ; "app scheme")]
    #[test_case("tel:+441234567890" ; "tel scheme")]
    #[test_case("smb://server/share" ; "network share scheme")]
    #[test_case("mailto:" ; "mailto without recipient")]
    #[test_case("/relative/path" ; "relative path")]
    #[test_case("-a /Applications/Calculator.app" ; "option-like input")]
    #[test_case("" ; "empty")]
    fn rejects_disallowed_urls(raw: &str) {
        let err = validate_external_url(raw).expect_err("rejected");
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    }
}
