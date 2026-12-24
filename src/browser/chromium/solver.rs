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

/// Clicks the widget's checkbox once and does not wait for what follows.
pub async fn click_widget(engine: &dyn Engine) -> Result<()> {
    wiggle_mouse(engine).await?;
    match engine.tick_checkbox().await {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        // A patched Chrome sometimes finds the checkbox and cannot click it.
        Err(err) => log_failure("checkbox", &err),
    }
    let Some(frame) = engine.challenge_frame().await? else {
        tracing::debug!("the widget has not started yet");
        return Ok(());
    };
    tracing::debug!(target = summarize(&frame), "clicking the widget");
    let points = click_points(&frame, mirrored(engine).await);
    click_at(engine, points[0]).await
}

/// Whether the challenge is in a language that is written from right to left. It
/// takes the browser's; these are the ones that Cloudflare has a translation for.
async fn mirrored(engine: &dyn Engine) -> bool {
    let script = "/^(ar|fa|he)\\b/.test(navigator.language)";
    evaluate(engine, script).await.unwrap_or(false)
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

/// Whether the challenge has given way to another page, or is just doing so.
async fn passed(engine: &dyn Engine) -> bool {
    !present(engine).await.unwrap_or(false)
}

/// One round of clicking, most specific target first. It stops when the
/// challenge clears, and does not touch anything else once the widget's
/// checkbox is ticked: a second click would untick it.
///
/// A challenge may also pass by itself at any moment. What is on screen then is
/// the site's own page, where a click could follow a link or submit a form.
async fn click_verify(engine: &dyn Engine, tabs: i64) {
    let challenged = present(engine).await.unwrap_or(false);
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
    if challenged && passed(engine).await {
        return;
    }
    let mirrored = mirrored(engine).await;
    for (step, wanted) in [
        ("page checkbox", unticked as fn(&ClickTarget) -> bool),
        ("iframe", is_challenge_iframe),
        ("button", is_verify_button),
    ] {
        for target in targets.iter().filter(|target| wanted(target)) {
            tracing::debug!(step, target = summarize(target), "clicking");
            for point in click_points(target, mirrored) {
                match click_at(engine, point).await {
                    Ok(()) if cleared(engine, CLEAR_WAIT).await => return,
                    Ok(()) => {}
                    Err(err) => log_failure(step, &err),
                }
            }
        }
    }
    // These two aim at whatever can have the focus, hence last.
    match click_tabbable(engine, tabs, challenged).await {
        Ok(true) if cleared(engine, CLEAR_WAIT).await => return,
        Ok(_) => {}
        Err(err) => log_failure("tab stop", &err),
    }
    if let Err(err) = press_keys(engine, tabs, challenged).await {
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
async fn click_tabbable(engine: &dyn Engine, tabs: i64, challenged: bool) -> Result<bool> {
    let stops = tabbable(&collect_targets(engine).await?);
    if challenged && passed(engine).await {
        return Ok(false);
    }
    let index = (tabs.max(1) as usize - 1).min(stops.len().saturating_sub(1));
    let Some(target) = stops.get(index) else {
        return Ok(false);
    };
    tracing::debug!(target = summarize(target), "clicking a tab stop");
    if let Err(err) = engine.evaluate(&scripts::focus_target(target)).await {
        log_failure("focus", &err);
    }
    let points = click_points(target, mirrored(engine).await);
    click_at(engine, points[0]).await?;
    Ok(true)
}

/// Tab up to the control, then Space.
async fn press_keys(engine: &dyn Engine, tabs: i64, challenged: bool) -> Result<()> {
    if challenged && passed(engine).await {
        return Ok(());
    }
    engine.cdp("Page.bringToFront", json!({})).await?;
    engine
        .cdp(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": true}),
        )
        .await?;
    engine.evaluate(FOCUS_PAGE).await?;
    sleep(Duration::from_secs(5)).await;
    if challenged && passed(engine).await {
        return Ok(());
    }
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::Value;

    use super::*;
    use crate::browser::{
        chromium::DocumentResponse,
        types::{BrowserConfig, Cookie},
    };

    /// A challenge that passes by itself while the solver looks for a checkbox,
    /// or a page without a challenge. The page then has a link to click.
    struct FakePage {
        challenge: Mutex<bool>,
        /// The DevTools commands that press something.
        pressed: Mutex<Vec<String>>,
        /// The widget, whose checkbox the driver then cannot click.
        frame: Option<ClickTarget>,
    }

    impl FakePage {
        fn new(challenge: bool) -> FakePage {
            FakePage {
                challenge: Mutex::new(challenge),
                pressed: Mutex::default(),
                frame: None,
            }
        }
    }

    #[async_trait]
    impl Engine for FakePage {
        async fn evaluate(&self, expression: &str) -> Result<Value> {
            let challenge = *self.challenge.lock().unwrap();
            Ok(if expression == *scripts::CHALLENGE_PRESENT {
                challenge.into()
            } else if expression == scripts::CLICK_TARGETS && !challenge {
                json!([{"kind": "a", "tag": "a", "text": "Forum", "tabIndex": 0,
                        "left": 10, "top": 10, "width": 100, "height": 20, "visible": true}])
            } else if expression == scripts::CLICK_TARGETS {
                json!([])
            } else {
                Value::Null
            })
        }

        async fn cdp(&self, method: &str, params: Value) -> Result<Value> {
            let kind = params["type"].as_str().unwrap_or_default();
            if ["mousePressed", "keyDown"].contains(&kind) {
                self.pressed.lock().unwrap().push(method.to_owned());
            }
            Ok(Value::Null)
        }

        async fn tick_checkbox(&self) -> Result<bool> {
            *self.challenge.lock().unwrap() = false;
            anyhow::ensure!(self.frame.is_none(), "no element reference");
            Ok(false)
        }

        async fn challenge_frame(&self) -> Result<Option<ClickTarget>> {
            Ok(self.frame.clone())
        }

        async fn start(&mut self) -> Result<()> {
            unimplemented!()
        }
        async fn tidy(&self) {}
        async fn close(&mut self) {}
        fn config(&self) -> &BrowserConfig {
            unimplemented!()
        }
        fn headless(&self) -> bool {
            false
        }
        async fn navigate(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn cookies(&self, _: &str) -> Result<Vec<Cookie>> {
            unimplemented!()
        }
        async fn set_cookies(&self, _: &str, _: &[Cookie]) -> Result<()> {
            unimplemented!()
        }
        async fn document_response(&self, _: &str) -> Result<Option<DocumentResponse>> {
            unimplemented!()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn leaves_the_page_behind_a_challenge_alone() {
        let page = FakePage::new(true);
        click_verify(&page, 1).await;
        assert!(page.pressed.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn clicks_a_widget_whose_checkbox_the_driver_cannot_click() {
        let mut page = FakePage::new(false);
        page.frame = Some(ClickTarget::default());
        click_widget(&page).await.unwrap();
        assert_eq!(page.pressed.lock().unwrap().len(), 1);
    }

    /// The widget of a form is no challenge, and has to be clicked all the same.
    #[tokio::test(start_paused = true)]
    async fn clicks_a_page_without_a_challenge() {
        let page = FakePage::new(false);
        click_verify(&page, 1).await;
        assert!(!page.pressed.lock().unwrap().is_empty());
    }
}
