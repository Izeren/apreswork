// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! HTML page that the loopback listener serves after the OAuth redirect.

/// Returns the HTML page that the browser shows after the redirect. `success` selects the success
/// or the failure page.
///
/// Must be served with an explicit UTF-8 charset (header + meta) — without it
/// browsers fall back to Latin-1 and mangle the non-ASCII text. The phrase
/// "close this tab" is asserted by the loopback tests.
pub(super) fn redirect_page(success: bool) -> String {
    const SUCCESS_COLOR: &str = "#10b981";
    const ERROR_COLOR: &str = "#ef4444";
    const ICON_FONT_SIZE: &str = "2rem";
    const HEADING_FONT_SIZE: &str = "1.25rem";
    const CARD_RADIUS: &str = "12px";
    const PAGE_MIN_HEIGHT: &str = "100vh";
    const CARD_PADDING: &str = "2.5rem 3rem";
    const CARD_BORDER: &str = "1px solid";
    const CARD_SHADOW: &str = "0 1px 3px rgba(0,0,0,0.08)";
    const HEADING_MARGIN: &str = "0.5rem 0";
    const PAGE_BACKGROUND_COLOR: &str = "#f5f5f4";
    const PAGE_TEXT_COLOR: &str = "#1c1917";
    const CARD_BACKGROUND_COLOR: &str = "#fff";
    const CARD_BORDER_COLOR: &str = "#e7e5e4";
    const DETAIL_TEXT_COLOR: &str = "#57534e";
    let (mark, mark_color, heading, detail) = if success {
        (
            "✓",
            SUCCESS_COLOR,
            "Connected to Google Calendar",
            "Authorization received — you can close this tab and return to Après Work.",
        )
    } else {
        (
            "✕",
            ERROR_COLOR,
            "Sign-in didn't complete",
            "Authorization failed — you can close this tab and retry from Après Work's settings.",
        )
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Après Work</title>
</head>
<body style="margin:0;min-height:{PAGE_MIN_HEIGHT};display:flex;align-items:center;justify-content:center;font-family:system-ui,sans-serif;background:{PAGE_BACKGROUND_COLOR};color:{PAGE_TEXT_COLOR}">
<main style="text-align:center;padding:{CARD_PADDING};background:{CARD_BACKGROUND_COLOR};border:{CARD_BORDER} {CARD_BORDER_COLOR};border-radius:{CARD_RADIUS};box-shadow:{CARD_SHADOW}">
<div style="font-size:{ICON_FONT_SIZE};color:{mark_color}" aria-hidden="true">{mark}</div>
<h1 style="font-size:{HEADING_FONT_SIZE};margin:{HEADING_MARGIN}">{heading}</h1>
<p style="margin:0;color:{DETAIL_TEXT_COLOR}">{detail}</p>
</main>
</body>
</html>"#
    )
}
