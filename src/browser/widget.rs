//! Solving a Turnstile widget without the page it belongs to.
//!
//! A widget checks the name of the host it runs on and nothing else of the page.
//! So we open some address of that host and replace the document by one with just
//! the widget.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use tokio::time::{Instant, sleep};
use url::Url;

use super::{
    resolve::Page,
    types::{Request, Widget},
};

pub const API: &str = "https://challenges.cloudflare.com/turnstile/v0/api.js";

/// On a site behind Cloudflare this is plain text from Cloudflare itself, without
/// a challenge and without a content policy.
const QUIET_PATH: &str = "/cdn-cgi/trace";

const SHOW: &str = include_str!("js/widget.js");
const STATE: &str = "window.widgetState || null";

/// Our own error, for a script that a content policy forbids.
const NO_SCRIPT: &str = "no script";

const POLL: Duration = Duration::from_millis(200);
/// Most widgets want no click, and one before the widget has started is lost.
const FIRST_CLICK: Duration = Duration::from_secs(2);
const CLICK_EVERY: Duration = Duration::from_secs(4);
/// A widget repeats a failed challenge by itself.
const MAX_ERRORS: u32 = 3;

#[derive(Debug, Default, Deserialize)]
struct State {
    token: String,
    error: String,
    errors: u32,
}

impl State {
    /// What is wrong if another attempt cannot help. The codes are listed at
    /// <https://developers.cloudflare.com/turnstile/troubleshooting/client-side-errors/error-codes/>.
    fn failure(&self) -> Option<&'static str> {
        match self.error.as_str() {
            "110100" | "110110" | "400020" => Some("no such sitekey"),
            "110200" => Some("the sitekey is not meant for this host"),
            "400070" => Some("the sitekey is disabled"),
            NO_SCRIPT => Some("the site does not let the widget load; is it on this very page?"),
            _ if self.errors >= MAX_ERRORS => Some("the challenge failed"),
            _ => None,
        }
    }
}

fn show(widget: &Widget) -> String {
    let mut options = json!({"sitekey": widget.sitekey});
    for (name, value) in [("action", &widget.action), ("cData", &widget.cdata)] {
        if !value.is_empty() {
            options[name] = value.as_str().into();
        }
    }
    let api = json!(widget.api.as_deref().unwrap_or(API));
    // The options last: they come from outside and may contain anything.
    SHOW.replace("__API__", &api.to_string())
        .replace("__OPTIONS__", &options.to_string())
}

/// Only the caller's deadline ends the waiting for a widget that neither passes
/// nor fails.
pub async fn token(page: &mut dyn Page, url: &str, widget: &Widget) -> Result<String> {
    let mut quiet = Url::parse(url)?;
    quiet.set_path(QUIET_PATH);
    quiet.set_query(None);
    quiet.set_fragment(None);
    // Elsewhere it is an error page, and its policy may forbid everything. The
    // page that has the widget allows it.
    for (address, is_last) in [(quiet.as_str(), false), (url, true)] {
        if let Some(token) = solve_at(page, address, widget, is_last).await? {
            return Ok(token);
        }
        tracing::debug!(address, "no widgets here; trying the page itself");
    }
    unreachable!("the last address gives a token or an error")
}

/// `None` if the widget cannot load there, unless it `is_last`.
async fn solve_at(
    page: &mut dyn Page,
    address: &str,
    widget: &Widget,
    is_last: bool,
) -> Result<Option<String>> {
    let open = Request {
        url: address.into(),
        ..Request::default()
    };
    page.navigate(&open).await.context("navigate")?;
    let host = page.evaluate(&show(widget)).await;
    let host = host.context("show the widget")?;
    let host = host.as_str().unwrap_or_default();
    let wanted = Url::parse(address)?;
    let wanted = wanted.host_str().unwrap_or_default();
    if host != wanted {
        bail!("{wanted} leads to {host:?} instead, where its widgets do not work");
    }

    let mut next_click = Instant::now() + FIRST_CLICK;
    loop {
        let state = page.evaluate(STATE).await.context("read the widget")?;
        let state: Option<State> = serde_json::from_value(state)?;
        let state = state.context("the page of the widget is gone")?;
        if !state.token.is_empty() {
            return Ok(Some(state.token));
        }
        if state.error == NO_SCRIPT && !is_last {
            return Ok(None);
        }
        if let Some(reason) = state.failure() {
            bail!("turnstile error {}: {reason}", state.error);
        }
        if Instant::now() >= next_click {
            if let Err(err) = page.click_widget().await {
                tracing::debug!(err = format!("{err:#}"), "clicking the widget failed");
            }
            next_click = Instant::now() + CLICK_EVERY;
        }
        sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_stay_values() {
        let widget = Widget {
            sitekey: "0x1\"}, alert(1), {\"__API__".into(),
            cdata: "a\"b".into(),
            ..Widget::default()
        };
        let script = show(&widget);
        let call = script.trim_end().rsplit_once("})(").unwrap().1;
        let arguments: serde_json::Value =
            serde_json::from_str(&format!("[{}]", call.strip_suffix(')').unwrap())).unwrap();
        assert_eq!(
            arguments,
            json!([{"sitekey": widget.sitekey, "cData": "a\"b"}, API])
        );
    }

    #[test]
    fn what_cannot_be_helped_ends_the_waiting() {
        let failure = |error: &str, errors| {
            let state = State {
                error: error.into(),
                errors,
                ..State::default()
            };
            state.failure()
        };
        assert_eq!(failure("", 0), None);
        assert_eq!(failure("300030", 1), None);
        assert!(failure("300030", 3).is_some());
        assert!(failure("110200", 1).unwrap().contains("host"));
    }
}
