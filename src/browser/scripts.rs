//! Page-side scripts shared by the backends.
//!
//! The walkers follow `el.fakeShadowRoot` before `el.shadowRoot`: Cloudflare
//! renders Turnstile inside a closed shadow root, which page JavaScript sees
//! only in a patched Chromium. Everywhere else the backends reach it through
//! the driver or the DevTools protocol.

use std::sync::LazyLock;

use serde_json::json;

use super::{
    common::{CHALLENGE_SELECTORS, CHALLENGE_TITLES, TURNSTILE_SELECTOR},
    targets::ClickTarget,
};

/// Every plausibly clickable element, through open and fake shadow roots.
/// Returns an array of [`ClickTarget`].
pub const CLICK_TARGETS: &str = include_str!("js/click_targets.js");

/// Plants a button at the top left of the viewport and focuses it, so that the
/// next Tab starts from a known position.
pub const FOCUS_HELPER: &str = include_str!("js/focus_helper.js");

/// Describes `document.activeElement` for the debug log.
pub const ACTIVE_ELEMENT: &str = include_str!("js/active_element.js");

pub const HAS_FOCUS: &str = "document.hasFocus ? document.hasFocus() : true";

/// `document.body` is checked beside `readyState` because a navigation that has
/// started but not committed still reports the previous document's `complete`.
/// That is exactly the state right after a challenge clears.
pub const DOCUMENT_READY: &str = "document.readyState === 'complete' && !!document.body";

/// The HTTP status of the document, or 0 if the browser does not tell.
pub const RESPONSE_STATUS: &str =
    "performance.getEntriesByType('navigation')[0]?.responseStatus ?? 0";

/// Whether a challenge is on the page. Also the loop condition of the solvers,
/// so it must turn false once the challenge has cleared.
pub static CHALLENGE_PRESENT: LazyLock<String> = LazyLock::new(|| {
    let titles = CHALLENGE_TITLES.map(str::to_lowercase);
    include_str!("js/challenge_probe.js")
        .replace("__TITLES__", &json!(titles).to_string())
        .replace(
            "__SELECTORS__",
            &json!(CHALLENGE_SELECTORS.join(", ")).to_string(),
        )
        .replace("__TURNSTILE__", &json!(TURNSTILE_SELECTOR).to_string())
});

/// The token of the page's Turnstile field, or `null` without such a field.
pub static TURNSTILE_TOKEN: LazyLock<String> = LazyLock::new(|| {
    let selector = json!(TURNSTILE_SELECTOR);
    format!(
        "(() => {{ const el = document.querySelector({selector}); return el ? (el.value || '') : null; }})()"
    )
});

/// Hides the traces of automation. Runs before the scripts of every page.
pub const STEALTH: &str = include_str!("js/stealth.js");

/// Without unpaired surrogates: no JSON can carry them, and chromedriver fails
/// the whole call.
pub const DOCUMENT_HTML: &str = r"(() => {
    const html = document.documentElement ? document.documentElement.outerHTML : '';
    return html.toWellFormed ? html.toWellFormed() : html;
})()";

const FOCUS_TARGET: &str = include_str!("js/focus_target.js");

/// Finds a previously collected target again by tag, attributes and geometry
/// (within 2px, since the page may have reflowed) and focuses it.
pub fn focus_target(target: &ClickTarget) -> String {
    let want = json!({
        "tag": target.tag,
        "id": target.id,
        "name": target.name,
        "title": target.title,
        "role": target.role,
        "ariaLabel": target.aria_label,
        "className": target.class_name,
        "left": target.left,
        "top": target.top,
        "width": target.width,
        "height": target.height,
    });
    FOCUS_TARGET.replace("__TARGET__", &want.to_string())
}

pub fn selector_exists(selector: &str) -> String {
    format!(
        "document.querySelector({}) !== null",
        serde_json::Value::from(selector)
    )
}
