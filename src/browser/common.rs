//! Page markers and small helpers shared by the backends.

use std::{collections::BTreeMap, sync::LazyLock};

use regex::Regex;
use serde_json::Value;
use url::Url;

use super::types::Cookie;

pub const ACCESS_DENIED_TITLES: [&str; 2] = ["Access denied", "Attention Required! | Cloudflare"];

pub const ACCESS_DENIED_SELECTORS: [&str; 2] = [
    "div.cf-error-title span.cf-code-label span",
    "#cf-error-details div.cf-error-overview h1",
];

/// A fallback, not the detector: Cloudflare serves the interstitial in the
/// browser's own language. Do not "fix" a locale by adding its title here; the
/// language-independent markers are [`CHALLENGE_SELECTORS`] and the variable
/// that [`super::scripts::CHALLENGE_PRESENT`] looks for.
pub const CHALLENGE_TITLES: [&str; 2] = ["Just a moment...", "DDoS-Guard"];

/// Every entry must be present on the challenge page and **absent once the
/// challenge clears**, because the check is also the loop condition of the
/// solvers. `/cdn-cgi/challenge-platform/` fails the second half: cleared
/// pages load a telemetry script from it.
pub const CHALLENGE_SELECTORS: [&str; 12] = [
    "#cf-challenge-running",
    ".ray_id",
    ".ray-id",
    ".attack-box",
    "#cf-please-wait",
    "#challenge-spinner",
    "#challenge-error-text",
    "#trk_jschal_js",
    "#turnstile-wrapper",
    ".lds-ring",
    "td.info #js_info",
    "div.vc div.text-box h2",
];

pub const TURNSTILE_SELECTOR: &str = "input[name='cf-turnstile-response']";

const BLOCKED_EXTENSIONS: [&str; 21] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "tiff", "tif", "jpe", "apng", "avif",
    "heic", "heif", "css", "woff", "woff2", "ttf", "otf", "eot",
];

/// What `disableMedia` blocks, as `*.ext`, in both letter cases: the browser
/// matches these case-sensitively.
pub fn blocked_urls() -> Vec<String> {
    BLOCKED_EXTENSIONS
        .iter()
        .flat_map(|ext| [format!("*.{ext}"), format!("*.{}", ext.to_uppercase())])
        .collect()
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A form that submits itself, so that a browser replays `post_data` as a real
/// POST. Values are HTML-escaped and nothing else: the browser percent-encodes
/// them on submit, and encoding them here as well would send `P%2540ss`.
pub fn post_form_html(target_url: &str, post_data: &str) -> String {
    let query = post_data.strip_prefix('?').unwrap_or(post_data);
    let mut fields = String::new();
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        // A field called "submit" would shadow the form's submit() method.
        if name == "submit" {
            continue;
        }
        fields.push_str(&format!(
            r#"<input type="text" name="{}" value="{}"><br>"#,
            escape_html(&name),
            escape_html(&value)
        ));
    }
    format!(
        r#"<!DOCTYPE html><html><body><form id="hackForm" action="{}" method="POST">{fields}</form><script>document.getElementById("hackForm").submit();</script></body></html>"#,
        escape_html(target_url)
    )
}

/// [`post_form_html`] as an address to navigate to.
pub fn post_form_url(target_url: &str, post_data: &str) -> String {
    let html = post_form_html(target_url, post_data);
    let body = percent_encoding::utf8_percent_encode(&html, percent_encoding::NON_ALPHANUMERIC);
    format!("data:text/html;charset=utf-8,{body}")
}

/// The value of `--name=value` or `--name value` in a command line fragment.
pub fn chrome_arg_value(raw: &str, name: &str) -> Option<String> {
    let flag = format!("--{name}");
    let mut fields = raw.split_whitespace();
    while let Some(field) = fields.next() {
        if field == flag {
            return fields.next().map(str::to_string);
        }
        if let Some(value) = field
            .strip_prefix(&flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value.to_string());
        }
    }
    None
}

/// Lowercases the names and joins repeated values, dropping empty ones.
pub fn normalize_headers(headers: &Value) -> BTreeMap<String, String> {
    fn text(value: &Value) -> String {
        match value {
            Value::Null => String::new(),
            Value::String(s) => s.trim().to_string(),
            Value::Array(items) => items
                .iter()
                .map(text)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            other => other.to_string(),
        }
    }
    let Some(headers) = headers.as_object() else {
        return BTreeMap::new();
    };
    headers
        .iter()
        .map(|(name, value)| (name.trim().to_lowercase(), text(value)))
        .filter(|(name, value)| !name.is_empty() && !value.is_empty())
        .collect()
}

/// Whether two addresses name the same page: the fragment, the case of the host
/// and a trailing slash do not count.
pub fn urls_equivalent(left: &str, right: &str) -> bool {
    fn canonical(raw: &str) -> String {
        let raw = raw.trim();
        match Url::parse(raw) {
            Ok(mut url) => {
                url.set_fragment(None);
                if !url.cannot_be_a_base() {
                    let path = url.path().trim_end_matches('/').to_string();
                    url.set_path(&path);
                }
                url.to_string()
            }
            Err(_) => raw.to_string(),
        }
    }
    canonical(left) == canonical(right)
}

/// Removes the marker headless Chrome puts in its user agent.
pub fn scrub_user_agent(value: &str) -> String {
    static HEADLESS: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)headless").unwrap());
    HEADLESS.replace_all(value, "").trim().to_string()
}

/// The first value that is not blank.
pub fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    values
        .iter()
        .find(|value| !value.trim().is_empty())
        .copied()
        .unwrap_or_default()
}

pub fn cookie_path(path: &str) -> &str {
    first_non_empty(&[path, "/"])
}

/// Whether a cookie of this name proves a solved challenge. Cloudflare's others
/// come without one.
pub fn proves_clearance(name: &str) -> bool {
    name == "cf_clearance" || name.starts_with("__ddg")
}

/// Whether there is a proof now that was not there `before` the challenge. An old
/// one counts for nothing: the site has just refused it.
pub fn has_new_clearance(before: &[Cookie], now: &[Cookie]) -> bool {
    let same = |a: &Cookie, b: &Cookie| a.name == b.name && a.value == b.value;
    let mut proofs = now.iter().filter(|cookie| proves_clearance(&cookie.name));
    proofs.any(|cookie| !before.iter().any(|old| same(old, cookie)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn post_form_values_are_not_percent_encoded() {
        let html = post_form_html(
            "https://example.com/login",
            "username=bob&password=P@ss w/rd&next=a%26b+c&rate=100%",
        );
        for want in [
            r#"value="P@ss w/rd""#,
            r#"name="password""#,
            r#"name="username" value="bob""#,
            r#"action="https://example.com/login""#,
            r#"value="a&amp;b c""#,
            r#"value="100%""#,
        ] {
            assert!(html.contains(want), "missing {want} in {html}");
        }
    }

    #[test]
    fn post_form_keeps_the_order_and_every_repeated_field() {
        let html = post_form_html("https://example.com/", "?z=1&a=2&z=3&submit=Go");
        let names: Vec<_> = html
            .split("name=\"")
            .skip(1)
            .map(|rest| &rest[..1])
            .collect();
        assert_eq!(names, ["z", "a", "z"]);
        assert_eq!(html, post_form_html("https://example.com/", "z=1&a=2&z=3"));
    }

    #[test]
    fn post_form_escapes_markup() {
        let html = post_form_html("https://example.com/?a='", r#"q=<script>"x"</script>"#);
        assert!(!html.contains(r#"value="<script>"#));
        assert!(html.contains("&lt;script&gt;&#34;x&#34;"), "{html}");
        assert!(html.contains("a=&#39;"), "{html}");
    }

    #[test]
    fn post_form_url_survives_a_fragment_and_percent_signs() {
        let url = post_form_url("https://example.com/#x", "a=100%25&b=ы");
        let body = url.strip_prefix("data:text/html;charset=utf-8,").unwrap();
        assert!(!body.contains(['#', '?', ' ']));
        let decoded = percent_encoding::percent_decode_str(body)
            .decode_utf8()
            .unwrap();
        assert_eq!(
            decoded,
            post_form_html("https://example.com/#x", "a=100%25&b=ы")
        );
    }

    #[test]
    fn chrome_args() {
        for (raw, want) in [
            ("--foo --window-size=800,600 --bar", Some("800,600")),
            ("--window-size 800,600", Some("800,600")),
            ("--window-size-x=1 --bar", None),
            ("", None),
            ("--window-size", None),
        ] {
            assert_eq!(
                chrome_arg_value(raw, "window-size").as_deref(),
                want,
                "{raw}"
            );
        }
    }

    #[test]
    fn headers_are_lowercased_and_joined() {
        let got = normalize_headers(&json!({
            "Content-Type": " text/html ",
            "X-Many": ["a", "", "b"],
            "X-Number": 5,
            "X-Empty": "",
            "X-Null": null,
        }));
        let want = [
            ("content-type", "text/html"),
            ("x-many", "a, b"),
            ("x-number", "5"),
        ];
        assert_eq!(got, want.map(|(k, v)| (k.into(), v.into())).into());
        assert!(normalize_headers(&Value::Null).is_empty());
    }

    #[test]
    fn equivalent_urls() {
        for (left, right, want) in [
            ("https://a.com/x", "https://a.com/x", true),
            ("https://a.com", "https://a.com/", true),
            ("https://a.com/x/", "https://A.com/x#top", true),
            ("https://a.com/x?q=1", "https://a.com/x?q=2", false),
            ("https://a.com/x", "https://a.com/y", false),
            ("https://a.com/", "https://b.com/", false),
            ("data:text/html,a", "data:text/html,a", true),
            ("", "https://a.com/", false),
        ] {
            assert_eq!(urls_equivalent(left, right), want, "{left} {right}");
        }
    }

    #[test]
    fn the_headless_marker_is_removed_from_the_user_agent() {
        let ua = "Mozilla/5.0 (X11; Linux x86_64) HeadlessChrome/120.0.0.0 Safari/537.36";
        assert_eq!(
            scrub_user_agent(ua),
            "Mozilla/5.0 (X11; Linux x86_64) Chrome/120.0.0.0 Safari/537.36"
        );
    }

    #[test]
    fn media_is_blocked_in_both_cases() {
        let urls = blocked_urls();
        assert_eq!(urls.len(), 42);
        for want in ["*.png", "*.PNG", "*.css", "*.WOFF2"] {
            assert!(urls.iter().any(|url| url == want), "{want}");
        }
    }

    /// The markup that tells apart one real pair of pages: the interstitial
    /// Cloudflare serves to a ru-RU browser, and the listing behind it.
    const INTERSTITIAL: &str = r#"<html lang="ru-RU"><head><title>Один момент…</title>
<script>window._cf_chl_opt = {cFPWv: 'b'};</script></head>
<body><h2 class="h2"><span id="challenge-error-text">Выполнение проверки</span></h2>
<input type="hidden" name="cf-turnstile-response" id="cf-chl-widget-cybag_response">
<div class="ray-id">Ray ID: <code>a5b04f91</code></div>
<script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=a5b04f91"></script>"#;
    const CLEARED: &str = r#"<html lang="ru"><head><title>Торренты | Фильмы</title></head>
<body><div id="logo"></div><a href="details.php?id=123">раздача</a>
<script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js?ray=a5b05388"></script>"#;

    /// The simple selectors only; the compound ones are for other vendors.
    fn matching_selectors(doc: &str) -> Vec<&'static str> {
        CHALLENGE_SELECTORS
            .into_iter()
            .filter(|selector| {
                if selector.contains(' ') {
                    return false;
                }
                let wanted = match selector.split_at(1) {
                    ("#", id) => format!("id=\"{id}\""),
                    (".", class) => format!("class=\"{class}\""),
                    _ => unreachable!("{selector}"),
                };
                doc.contains(&wanted)
            })
            .collect()
    }

    #[test]
    fn a_translated_challenge_is_detected_without_its_title() {
        let found = matching_selectors(INTERSTITIAL);
        assert_eq!(found, [".ray-id", "#challenge-error-text"]);
        assert!(
            !CHALLENGE_TITLES
                .iter()
                .any(|title| INTERSTITIAL.contains(title))
        );
        assert!(INTERSTITIAL.contains("window._cf_chl_opt"));
        assert!(super::super::scripts::CHALLENGE_PRESENT.contains("window._cf_chl_opt"));
    }

    #[test]
    fn no_marker_survives_the_solve() {
        assert!(matching_selectors(CLEARED).is_empty());
        assert!(!CLEARED.contains("window._cf_chl_opt"));
        assert!(
            !CHALLENGE_SELECTORS
                .iter()
                .any(|s| s.contains("challenge-platform"))
        );
    }
}
