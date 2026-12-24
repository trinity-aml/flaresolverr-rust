//! Getting a Cloudflare or DDoS-Guard challenge out of the way.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::json;
use tokio::time::{Instant, sleep};

use super::{Engine, evaluate};
use crate::browser::{
    scripts,
    targets::{
        ClickTarget, Point, WIGGLE, already_checked, click_points, fallback, is_challenge_iframe,
        is_turnstile_checkbox, is_verify_button, relevant, summarize, summarize_all, tabbable,
    },
};

const PRESENCE_POLL: Duration = Duration::from_millis(100);
const CLEAR_WAIT: Duration = Duration::from_millis(1500);
const TICKED_WAIT: Duration = Duration::from_secs(5);

/// How many times in a row a challenge may have nothing to click before we give
/// up. The client can then fall back instead of waiting out its timeout.
const PASSIVE_ATTEMPTS: usize = 3;
const PASSIVE_WAIT: Duration = Duration::from_secs(3);

const FOCUS_PAGE: &str = "(() => {
    try { window.focus(); } catch (_) {}
    try { if (document.body) document.body.focus(); } catch (_) {}
})()";

pub async fn present(engine: &dyn Engine) -> Result<bool> {
    evaluate(engine, &scripts::CHALLENGE_PRESENT).await
}

pub async fn solve(engine: &dyn Engine) -> Result<()> {
    log_state(engine, "challenge detected").await;
    // A managed challenge does not clear by itself without mouse movement.
    let _ = wiggle_mouse(engine).await;

    let mut passive = 0;
    loop {
        if wait_gone(engine, Duration::from_secs(1)).await? {
            return Ok(());
        }
        let targets = collect_targets(engine).await.unwrap_or_default();
        if !relevant(&targets).is_empty() || !fallback(&targets).is_empty() {
            passive = 0;
            click_verify(engine, 1).await;
            continue;
        }
        passive += 1;
        tracing::debug!(passive, "the challenge has nothing to click");
        if passive >= PASSIVE_ATTEMPTS {
            bail!(
                "managed challenge still present after {passive} attempts with no interactive controls"
            );
        }
        // Clicking the page's links instead would only reload it.
        let _ = wiggle_mouse(engine).await;
        sleep(PASSIVE_WAIT).await;
    }
}

/// Clicks until the page's Turnstile field has a token. Empty if there is no
/// such field; otherwise only the caller's deadline ends it.
pub async fn turnstile_token(engine: &dyn Engine, tabs: i64) -> Result<String> {
    loop {
        match evaluate::<Option<String>>(engine, &scripts::TURNSTILE_TOKEN).await? {
            None => return Ok(String::new()),
            Some(token) if !token.is_empty() => return Ok(token),
            Some(_) => {}
        }
        click_verify(engine, tabs).await;
        engine.evaluate(scripts::FOCUS_HELPER).await?;
        sleep(Duration::from_secs(1)).await;
    }
}

async fn wait_gone(engine: &dyn Engine, budget: Duration) -> Result<bool> {
    let deadline = Instant::now() + budget;
    loop {
        if !present(engine).await? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        sleep(PRESENCE_POLL).await;
    }
}

/// After a click. An error means the page is just changing, so the caller will
/// look again.
async fn cleared(engine: &dyn Engine, budget: Duration) -> bool {
    wait_gone(engine, budget).await.unwrap_or(false)
}

/// One round of clicking, most specific target first. It stops when the
/// challenge clears, and does not touch anything else once the widget's
/// checkbox is ticked: a second click would untick it.
async fn click_verify(engine: &dyn Engine, tabs: i64) {
    log_state(engine, "before clicking").await;

    match engine.tick_checkbox().await {
        Ok(true) => {
            cleared(engine, TICKED_WAIT).await;
            return;
        }
        Ok(false) => {}
        Err(err) => log_failure("checkbox", &err),
    }
    let targets = match collect_targets(engine).await {
        Ok(targets) => targets,
        Err(err) => return log_failure("collecting targets", &err),
    };
    for (step, wanted) in [
        ("page checkbox", unticked as fn(&ClickTarget) -> bool),
        ("iframe", is_challenge_iframe),
        ("button", is_verify_button),
    ] {
        for target in targets.iter().filter(|target| wanted(target)) {
            tracing::debug!(step, target = summarize(target), "clicking");
            for point in click_points(target) {
                match click_at(engine, point).await {
                    Ok(()) if cleared(engine, CLEAR_WAIT).await => return,
                    Ok(()) => {}
                    Err(err) => log_failure(step, &err),
                }
            }
        }
    }
    // These two aim at whatever can have the focus, hence last.
    match click_tabbable(engine, tabs).await {
        Ok(true) if cleared(engine, CLEAR_WAIT).await => return,
        Ok(_) => {}
        Err(err) => log_failure("tab stop", &err),
    }
    if let Err(err) = press_keys(engine, tabs).await {
        log_failure("keyboard", &err);
    }
    log_state(engine, "after clicking").await;
    sleep(Duration::from_secs(2)).await;
}

fn log_failure(step: &str, err: &anyhow::Error) {
    tracing::debug!(step, err = format!("{err:#}"), "challenge step failed");
}

/// A checkbox that page JavaScript sees: in a patched browser, or in a challenge
/// without shadow roots.
fn unticked(target: &ClickTarget) -> bool {
    is_turnstile_checkbox(target) && !already_checked(target)
}

/// What the page has to click. The widget's iframe is added separately, and
/// only while a challenge is on screen: looking for it is expensive.
async fn collect_targets(engine: &dyn Engine) -> Result<Vec<ClickTarget>> {
    let mut targets: Vec<ClickTarget> = evaluate(engine, scripts::CLICK_TARGETS).await?;
    if !targets.iter().any(is_challenge_iframe) && present(engine).await? {
        match engine.challenge_frame().await {
            Ok(frame) => targets.extend(frame),
            Err(err) => log_failure("looking for the widget", &err),
        }
    }
    Ok(targets)
}

/// Puts the focus on the `tabs`-th tab stop and clicks it.
async fn click_tabbable(engine: &dyn Engine, tabs: i64) -> Result<bool> {
    let stops = tabbable(&collect_targets(engine).await?);
    let index = (tabs.max(1) as usize - 1).min(stops.len().saturating_sub(1));
    let Some(target) = stops.get(index) else {
        return Ok(false);
    };
    tracing::debug!(target = summarize(target), "clicking a tab stop");
    if let Err(err) = engine.evaluate(&scripts::focus_target(target)).await {
        log_failure("focus", &err);
    }
    click_at(engine, click_points(target)[0]).await?;
    Ok(true)
}

/// Tab up to the control, then Space.
async fn press_keys(engine: &dyn Engine, tabs: i64) -> Result<()> {
    engine.cdp("Page.bringToFront", json!({})).await?;
    engine
        .cdp(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": true}),
        )
        .await?;
    engine.evaluate(FOCUS_PAGE).await?;
    sleep(Duration::from_secs(5)).await;
    for _ in 0..tabs.max(1) {
        press(engine, "Tab", "Tab", 9, "").await?;
        sleep(Duration::from_millis(100)).await;
    }
    sleep(Duration::from_secs(1)).await;
    press(engine, " ", "Space", 32, " ").await
}

async fn press(engine: &dyn Engine, key: &str, code: &str, number: u32, text: &str) -> Result<()> {
    let mut event = json!({
        "type": "keyDown",
        "key": key,
        "code": code,
        "windowsVirtualKeyCode": number,
        "nativeVirtualKeyCode": number,
        "text": text,
    });
    engine.cdp("Input.dispatchKeyEvent", event.clone()).await?;
    event["type"] = "keyUp".into();
    event["text"] = "".into();
    engine.cdp("Input.dispatchKeyEvent", event).await?;
    Ok(())
}

async fn mouse(engine: &dyn Engine, kind: &str, point: Point) -> Result<()> {
    let mut event = json!({"type": kind, "x": point.x, "y": point.y, "button": "none"});
    if kind != "mouseMoved" {
        event["button"] = "left".into();
        event["buttons"] = u8::from(kind == "mousePressed").into();
        event["clickCount"] = 1.into();
    }
    engine.cdp("Input.dispatchMouseEvent", event).await?;
    Ok(())
}

async fn click_at(engine: &dyn Engine, point: Point) -> Result<()> {
    mouse(engine, "mouseMoved", point).await?;
    sleep(Duration::from_millis(150)).await;
    mouse(engine, "mousePressed", point).await?;
    sleep(Duration::from_millis(50)).await;
    mouse(engine, "mouseReleased", point).await
}

async fn wiggle_mouse(engine: &dyn Engine) -> Result<()> {
    for (x, y) in WIGGLE {
        let (x, y) = (x.into(), y.into());
        mouse(engine, "mouseMoved", Point { x, y }).await?;
        sleep(Duration::from_millis(40)).await;
    }
    Ok(())
}

async fn log_state(engine: &dyn Engine, stage: &str) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let active: Result<String> = evaluate(engine, scripts::ACTIVE_ELEMENT).await;
    let has_focus: Result<bool> = evaluate(engine, scripts::HAS_FOCUS).await;
    let targets = collect_targets(engine).await.unwrap_or_default();
    tracing::debug!(
        active = active.unwrap_or_default(),
        has_focus = has_focus.unwrap_or_default(),
        targets = ?summarize_all(&relevant(&targets)),
        controls = ?summarize_all(&fallback(&targets)),
        tab_stops = ?summarize_all(&tabbable(&targets)),
        "challenge state: {stage}"
    );
}
