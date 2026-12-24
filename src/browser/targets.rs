//! Which elements of a challenge page to click, and where.

use std::{collections::HashSet, time::Duration};

use serde::Deserialize;

/// An element collected by [`super::scripts::CLICK_TARGETS`].
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ClickTarget {
    pub kind: String,
    pub tag: String,
    #[serde(rename = "type")]
    pub input_type: String,
    pub text: String,
    pub id: String,
    pub name: String,
    pub title: String,
    pub aria_label: String,
    pub role: String,
    /// Turnstile sets this to `true` the moment the click lands, well before
    /// the page navigates away.
    pub aria_checked: String,
    pub class_name: String,
    pub tab_index: i64,
    pub disabled: bool,
    pub src: String,
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
    pub visible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A mouse path across the page. A challenge wants to see some movement.
pub const WIGGLE: [(i32, i32); 8] = [
    (120, 180),
    (260, 240),
    (400, 300),
    (540, 340),
    (620, 280),
    (480, 220),
    (340, 260),
    (200, 320),
];

const FOCUS_HELPER_ID: &str = "__flaresolverr-focus";

/// The smallest challenge iframe that can hold something to click. Cloudflare
/// serves the invisible managed challenge as a 1x1 iframe in the page corner;
/// the interactive widget is 300x65.
const MIN_CHALLENGE_BOX: f64 = 16.0;

fn joined_lowercase(parts: &[&str]) -> String {
    parts.join(" ").to_lowercase()
}

pub fn is_verify_button(target: &ClickTarget) -> bool {
    if !target.visible {
        return false;
    }
    let text = joined_lowercase(&[
        &target.text,
        &target.aria_label,
        &target.title,
        &target.name,
        &target.id,
    ]);
    text.contains("verify") && text.contains("human")
}

pub fn is_challenge_iframe(target: &ClickTarget) -> bool {
    if target.kind != "iframe" || !target.visible {
        return false;
    }
    // Before the name match: a collapsed widget has a matching `src` too. As a
    // target it would send every click to the page corner and, because the list
    // of targets is then not empty, disarm the "nothing to click" bail-out.
    if target.width < MIN_CHALLENGE_BOX || target.height < MIN_CHALLENGE_BOX {
        return false;
    }
    let text = joined_lowercase(&[
        &target.src,
        &target.title,
        &target.name,
        &target.id,
        &target.aria_label,
    ]);
    let named = [
        "cloudflare",
        "challenge",
        "turnstile",
        "cf-chl",
        "captcha",
        "widget",
    ]
    .iter()
    .any(|needle| text.contains(needle));
    named || (240.0..=420.0).contains(&target.width) && (40.0..=120.0).contains(&target.height)
}

/// The element a Turnstile challenge actually wants clicked. No size bound: the
/// checkbox is small by construction, and tag plus type identify it exactly.
pub fn is_turnstile_checkbox(target: &ClickTarget) -> bool {
    target.visible
        && !target.disabled
        && target.width > 0.0
        && target.height > 0.0
        && target.tag == "input"
        && target.input_type.trim().eq_ignore_ascii_case("checkbox")
}

pub fn already_checked(target: &ClickTarget) -> bool {
    target.aria_checked.trim().eq_ignore_ascii_case("true")
}

/// The targets worth clicking, most specific first: checkboxes, then verify
/// buttons and challenge iframes. The caller clicks in this order and stops as
/// soon as the challenge clears.
pub fn relevant(targets: &[ClickTarget]) -> Vec<ClickTarget> {
    let checkboxes = targets.iter().filter(|t| is_turnstile_checkbox(t));
    let others = targets
        .iter()
        .filter(|t| !is_turnstile_checkbox(t) && (is_verify_button(t) || is_challenge_iframe(t)));
    checkboxes.chain(others).cloned().collect()
}

pub fn fallback(targets: &[ClickTarget]) -> Vec<ClickTarget> {
    let fits = |t: &ClickTarget, width: std::ops::RangeInclusive<f64>, height: f64| {
        width.contains(&t.width) && (20.0..=height).contains(&t.height)
    };
    targets
        .iter()
        .filter(|t| t.visible && t.id != FOCUS_HELPER_ID)
        .filter(|t| match t.kind.as_str() {
            "iframe" => fits(t, 20.0..=900.0, 400.0),
            // A 24x24 checkbox fails the window that rejects page furniture.
            "button" | "input" | "role_button" => {
                is_turnstile_checkbox(t) || fits(t, 40.0..=500.0, 180.0)
            }
            _ => false,
        })
        .cloned()
        .collect()
}

/// The elements a Tab key could reach.
///
/// Anchors are excluded even though the DOM reports `tabIndex` 0 for them: the
/// only link on a Cloudflare interstitial is its branding, which opens
/// www.cloudflare.com in a new tab. A link acting as a control still qualifies
/// through `role="button"`.
pub fn tabbable(targets: &[ClickTarget]) -> Vec<ClickTarget> {
    let mut seen = HashSet::new();
    targets
        .iter()
        .filter(|t| t.visible && !t.disabled && t.id != FOCUS_HELPER_ID)
        .filter(|t| t.width > 0.0 && t.height > 0.0)
        .filter(|t| {
            if t.role == "button" {
                return true;
            }
            if t.tag == "a" || t.kind == "anchor" {
                return false;
            }
            t.tab_index >= 0
                || matches!(
                    t.tag.as_str(),
                    "iframe" | "button" | "input" | "textarea" | "select"
                )
        })
        .filter(|t| {
            seen.insert(format!(
                "{}|{}|{}|{}|{:.1}|{:.1}|{:.1}|{:.1}",
                t.kind, t.tag, t.id, t.name, t.left, t.top, t.width, t.height
            ))
        })
        .cloned()
        .collect()
}

/// How long to idle between attempts. With nothing to click the page is
/// expected to clear by itself, so it gets longer.
pub fn auto_wait(relevant: &[ClickTarget]) -> Duration {
    Duration::from_millis(if relevant.is_empty() { 1500 } else { 1000 })
}

/// Where to click a target, in order. The checkbox of a challenge iframe is
/// near its left edge, so an iframe is not clicked in the centre first. It is
/// near the right one if the iframe is `mirrored`, for a language written from
/// right to left; links are on the left then.
pub fn click_points(target: &ClickTarget, mirrored: bool) -> Vec<Point> {
    let (left, top, width, height) = (target.left, target.top, target.width, target.height);
    let center = Point {
        x: left + width / 2.0,
        y: top + height / 2.0,
    };
    if target.kind != "iframe" {
        let nudged = Point {
            x: center.x + (width * 0.05).min(8.0),
            y: center.y + (height * 0.05).min(6.0),
        };
        return vec![center, nudged];
    }
    let from_edge = |distance: f64| match mirrored {
        true => left + width - distance,
        false => left + distance,
    };
    vec![
        Point {
            x: from_edge((width * 0.2).clamp(18.0, 42.0)),
            y: center.y,
        },
        center,
        Point {
            x: from_edge((width * 0.33).max(28.0).min((width - 10.0).max(10.0))),
            y: top + (height * 0.5).max(18.0).min((height - 6.0).max(6.0)),
        },
    ]
}

pub fn summarize(target: &ClickTarget) -> String {
    format!(
        "{}/{} text={:?} role={:?} title={:?} src={:?} tabIndex={} rect=({:.1},{:.1} {:.1}x{:.1})",
        target.kind,
        target.tag,
        target.text,
        target.role,
        target.title,
        target.src,
        target.tab_index,
        target.left,
        target.top,
        target.width,
        target.height
    )
}

pub fn summarize_all(targets: &[ClickTarget]) -> Vec<String> {
    targets.iter().take(6).map(summarize).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(kind: &str, tag: &str, width: f64, height: f64) -> ClickTarget {
        ClickTarget {
            kind: kind.into(),
            tag: tag.into(),
            width,
            height,
            visible: true,
            ..ClickTarget::default()
        }
    }

    fn checkbox() -> ClickTarget {
        ClickTarget {
            input_type: "checkbox".into(),
            ..target("input", "input", 24.0, 24.0)
        }
    }

    fn widget(width: f64, height: f64) -> ClickTarget {
        ClickTarget {
            src: "https://challenges.cloudflare.com/turnstile/x".into(),
            ..target("iframe", "iframe", width, height)
        }
    }

    #[test]
    fn the_branding_link_is_never_clickable() {
        let branding = ClickTarget {
            text: "Cloudflare".into(),
            // What the DOM reports for a focusable link.
            tab_index: 0,
            ..target("anchor", "a", 80.0, 16.0)
        };
        let all = [branding];
        assert!(tabbable(&all).is_empty());
        assert!(fallback(&all).is_empty());
        assert!(relevant(&all).is_empty());
    }

    #[test]
    fn a_link_acting_as_a_button_stays_clickable() {
        let control = ClickTarget {
            role: "button".into(),
            ..target("role_button", "a", 120.0, 40.0)
        };
        assert_eq!(tabbable(&[control]).len(), 1);
    }

    #[test]
    fn the_checkbox_is_the_first_target_whatever_the_document_order() {
        let found = relevant(&[widget(300.0, 65.0), checkbox()]);
        assert_eq!(found.len(), 2);
        assert!(is_turnstile_checkbox(&found[0]));
        assert_eq!(fallback(&[checkbox()]).len(), 1);
    }

    #[test]
    fn a_disabled_checkbox_is_not_a_target() {
        let disabled = ClickTarget {
            disabled: true,
            ..checkbox()
        };
        assert!(!is_turnstile_checkbox(&disabled));
    }

    #[test]
    fn a_ticked_checkbox_says_so() {
        for (value, want) in [("true", true), ("false", false), ("", false)] {
            let target = ClickTarget {
                aria_checked: value.into(),
                ..checkbox()
            };
            assert_eq!(already_checked(&target), want, "{value:?}");
        }
        assert!(super::super::scripts::CLICK_TARGETS.contains("ariaChecked"));
    }

    #[test]
    fn verify_buttons() {
        let button = |text: &str, label: &str, visible| ClickTarget {
            text: text.into(),
            aria_label: label.into(),
            visible,
            ..ClickTarget::default()
        };
        assert!(is_verify_button(&button("Verify you are human", "", true)));
        assert!(is_verify_button(&button(
            "",
            "please verify that you are a human",
            true
        )));
        assert!(!is_verify_button(&button(
            "Verify you are human",
            "",
            false
        )));
        assert!(!is_verify_button(&button("Sign in", "", true)));
        assert!(!is_verify_button(&button("Verify email", "", true)));
    }

    #[test]
    fn challenge_iframes() {
        assert!(is_challenge_iframe(&widget(300.0, 65.0)));
        assert!(!is_challenge_iframe(&widget(1.0, 1.0)));
        assert!(!is_challenge_iframe(&widget(0.0, 0.0)));
        // Unnamed, but with the size of the widget.
        assert!(is_challenge_iframe(&target(
            "iframe", "iframe", 300.0, 65.0
        )));
        assert!(!is_challenge_iframe(&target(
            "iframe", "iframe", 1200.0, 800.0
        )));
        let button = ClickTarget {
            src: "cloudflare".into(),
            ..target("button", "button", 300.0, 65.0)
        };
        assert!(!is_challenge_iframe(&button));
        let hidden = ClickTarget {
            visible: false,
            ..widget(300.0, 65.0)
        };
        assert!(!is_challenge_iframe(&hidden));
    }

    /// The invisible managed challenge. While it counted as a target, a solve
    /// with nothing to click used up its whole budget.
    #[test]
    fn a_collapsed_widget_leaves_nothing_to_click() {
        let collapsed = ClickTarget {
            left: 0.1,
            tab_index: -1,
            ..widget(1.0, 1.0)
        };
        assert!(relevant(std::slice::from_ref(&collapsed)).is_empty());
        assert!(fallback(&[collapsed]).is_empty());
    }

    #[test]
    fn tabbable_drops_duplicates_and_what_cannot_be_reached() {
        let button = ClickTarget {
            role: "button".into(),
            ..target("button", "button", 100.0, 40.0)
        };
        assert_eq!(tabbable(&[button.clone(), button]).len(), 1);

        let plain = target("button", "button", 10.0, 10.0);
        let unreachable = [
            ClickTarget {
                id: FOCUS_HELPER_ID.into(),
                ..plain.clone()
            },
            ClickTarget {
                visible: false,
                ..plain.clone()
            },
            ClickTarget {
                disabled: true,
                ..plain.clone()
            },
            ClickTarget {
                width: 0.0,
                ..plain
            },
        ];
        assert!(tabbable(&unreachable).is_empty());
    }

    #[test]
    fn a_passive_challenge_waits_longer() {
        assert_eq!(auto_wait(&[]), Duration::from_millis(1500));
        assert_eq!(auto_wait(&[checkbox()]), Duration::from_secs(1));
    }

    #[test]
    fn an_iframe_is_clicked_near_its_edge_first() {
        let frame = ClickTarget {
            left: 100.0,
            top: 200.0,
            ..widget(300.0, 65.0)
        };
        let points = click_points(&frame, false);
        assert_eq!(points.len(), 3);
        assert_eq!(points[0], Point { x: 142.0, y: 232.5 });
        assert_eq!(points[1], Point { x: 250.0, y: 232.5 });
        assert_eq!(points[2], Point { x: 199.0, y: 232.5 });
        let points = click_points(&frame, true);
        assert_eq!(points[0], Point { x: 358.0, y: 232.5 });
        assert_eq!(points[2], Point { x: 301.0, y: 232.5 });
        for mirrored in [false, true] {
            let points = click_points(&checkbox(), mirrored);
            assert_eq!(points[0], Point { x: 12.0, y: 12.0 });
        }
    }

    #[test]
    fn the_collector_output_is_readable() {
        let raw = r#"[{"kind":"input","tag":"input","type":"checkbox","ariaLabel":"a","ariaChecked":"","className":"c","tabIndex":-1,"disabled":false,"left":1.5,"top":2,"width":24,"height":24,"visible":true,"extra":1}]"#;
        let parsed: Vec<ClickTarget> = serde_json::from_str(raw).unwrap();
        assert!(is_turnstile_checkbox(&parsed[0]));
        assert_eq!(parsed[0].tab_index, -1);
        assert_eq!(parsed[0].left, 1.5);
    }
}
