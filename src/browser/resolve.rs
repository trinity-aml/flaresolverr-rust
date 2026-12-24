//! The pipeline every backend runs, from navigation to the answer.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::Value;

use super::{
    common::{ACCESS_DENIED_SELECTORS, ACCESS_DENIED_TITLES, has_new_clearance},
    types::{Cookie, DocumentResponse, Request, Resolved, Solution, Widget},
    widget,
};

/// What the pipeline needs from a backend.
///
/// Every method may be cancelled at any `await`, so an implementation that
/// leaves something behind (a selected frame, a stray window) has to undo it
/// outside the pipeline.
#[async_trait]
pub trait Page: Send {
    /// Applies or clears the image, style and font block list. Called for every
    /// request: a list left in place would stick to the rest of the session.
    async fn set_media_blocked(&mut self, blocked: bool) -> Result<()>;
    async fn navigate(&mut self, req: &Request) -> Result<()>;
    async fn set_cookies(&mut self, url: &str, cookies: &[Cookie]) -> Result<()>;
    async fn title(&mut self) -> Result<String>;
    async fn selector_exists(&mut self, selector: &str) -> Result<bool>;
    async fn html(&mut self) -> Result<String>;
    async fn current_url(&mut self) -> Result<String>;
    async fn user_agent(&mut self) -> Result<String>;
    async fn cookies(&mut self, current_url: &str) -> Result<Vec<Cookie>>;
    /// A PNG in base64.
    async fn screenshot(&mut self) -> Result<String>;
    async fn challenge_present(&mut self) -> Result<bool>;
    /// Returns once the challenge is gone. With `before`, the cookies from before
    /// it, it may give up as soon as there is a new clearance but no page: then
    /// the caller wants nothing else.
    async fn solve_challenge(&mut self, before: Option<&[Cookie]>) -> Result<()>;
    /// Whether the page has finished parsing; one probe, no waiting.
    async fn document_ready(&mut self) -> Result<bool>;
    /// `None` when the backend cannot tell; the status then stays 200.
    async fn document_response(&mut self, current_url: &str) -> Result<Option<DocumentResponse>>;
    /// Fills in the Turnstile token (and may refresh the cookies) if the
    /// request asked for it.
    async fn apply_turnstile_token(&mut self, req: &Request, solution: &mut Solution)
    -> Result<()>;
    /// The value of a JavaScript expression in the page.
    async fn evaluate(&mut self, expression: &str) -> Result<Value>;
    /// Clicks the checkbox of the Turnstile widget on the page, if it has one.
    async fn click_widget(&mut self) -> Result<()>;
}

/// The wording of the Python original; clients match on it.
const ACCESS_DENIED: &str = "Cloudflare has blocked this request. Probably your IP is banned for this site, check in your web browser.";

pub const MESSAGE_SOLVED: &str = "Challenge solved!";
pub const MESSAGE_NOT_DETECTED: &str = "Challenge not detected!";

const DOCUMENT_READY_BUDGET: Duration = Duration::from_secs(10);
const FORM_BUDGET: Duration = Duration::from_secs(30);
const DOCUMENT_READY_POLL: Duration = Duration::from_millis(200);

/// Only improves what the caller reads next, so nothing here is an error.
async fn await_document_ready(page: &mut dyn Page) {
    let poll = async {
        loop {
            match page.document_ready().await {
                Ok(true) => return,
                Ok(false) => tokio::time::sleep(DOCUMENT_READY_POLL).await,
                Err(err) => {
                    tracing::debug!(err = format!("{err:#}"), "document readiness probe failed");
                    return;
                }
            }
        }
    };
    if tokio::time::timeout(DOCUMENT_READY_BUDGET, poll)
        .await
        .is_err()
    {
        tracing::debug!(
            waited = ?DOCUMENT_READY_BUDGET,
            "page still loading when the pipeline was ready to read it"
        );
    }
}

/// A POST starts from a `data:` page with a form that submits itself. Waits until
/// the answer has replaced it: its cookies, address and title are not the ones
/// we want, and a challenge would go unnoticed.
async fn leave_form_page(page: &mut dyn Page) {
    let poll = async {
        while page
            .current_url()
            .await
            .is_ok_and(|url| url.starts_with("data:"))
        {
            tokio::time::sleep(DOCUMENT_READY_POLL).await;
        }
    };
    if tokio::time::timeout(FORM_BUDGET, poll).await.is_err() {
        tracing::debug!(waited = ?FORM_BUDGET, "no page came in answer to the form");
    }
    await_document_ready(page).await;
}

async fn navigate(page: &mut dyn Page, req: &Request) -> Result<()> {
    page.navigate(req).await?;
    if req.post {
        leave_form_page(page).await;
    }
    Ok(())
}

async fn solve_widget(page: &mut dyn Page, req: &Request, widget: &Widget) -> Result<Resolved> {
    if let Err(err) = page.set_media_blocked(false).await {
        tracing::debug!(err = format!("{err:#}"), "clear media block list failed");
    }
    let solution = Solution {
        turnstile_token: widget::token(page, &req.url, widget).await?,
        url: req.url.clone(),
        status: 200,
        user_agent: page.user_agent().await.context("read user agent")?,
        cookies: page.cookies(&req.url).await.context("read cookies")?,
        ..Solution::default()
    };
    Ok(Resolved {
        solution,
        message: MESSAGE_SOLVED.to_string(),
    })
}

/// Navigates, solves a challenge if there is one, and reads the page.
/// `log_html` is the backend's own setting; the request can also ask for it.
pub async fn resolve_page(page: &mut dyn Page, req: &Request, log_html: bool) -> Result<Resolved> {
    if let Some(widget) = &req.widget {
        return solve_widget(page, req, widget).await;
    }
    if let Err(err) = page.set_media_blocked(req.disable_media).await {
        tracing::debug!(err = format!("{err:#}"), "apply media block list failed");
    }

    navigate(page, req).await.context("navigate")?;
    if !req.cookies.is_empty() {
        page.set_cookies(&req.url, &req.cookies)
            .await
            .context("set cookies")?;
        navigate(page, req).await.context("reload after cookies")?;
    }

    if req.log_html || log_html {
        match page.html().await {
            Ok(html) => tracing::debug!(html, "response html"),
            Err(err) => tracing::debug!(err = format!("{err:#}"), "response html read failed"),
        }
    }

    let title = page.title().await.context("read page title")?;
    if ACCESS_DENIED_TITLES.iter().any(|t| title.starts_with(t)) {
        bail!(ACCESS_DENIED);
    }
    for selector in ACCESS_DENIED_SELECTORS {
        let denied = page
            .selector_exists(selector)
            .await
            .with_context(|| format!("check access denied selector {selector:?}"))?;
        if denied {
            bail!(ACCESS_DENIED);
        }
    }

    let mut message = MESSAGE_NOT_DETECTED;
    if page.challenge_present().await.context("detect challenge")? {
        let before = match req.return_only_cookies {
            true => Some(page.cookies(&req.url).await.unwrap_or_default()),
            false => None,
        };
        if let Err(err) = page.solve_challenge(before.as_deref()).await {
            // Behind it may be a file. Then the browser saves that and goes on
            // showing the challenge, though it has passed.
            let has_passed = match &before {
                Some(before) => {
                    let now = page.cookies(&req.url).await.unwrap_or_default();
                    has_new_clearance(before, &now)
                }
                None => false,
            };
            if !has_passed {
                return Err(err.context("solve challenge"));
            }
            tracing::debug!("the challenge has passed, but there is no page behind it");
        }
        message = MESSAGE_SOLVED;
    }

    // A challenge stops being detectable as soon as the navigation to the real
    // page starts, so without this the snapshot can catch a document that ends
    // at </head>. It runs even when no challenge was seen: a passive one can
    // redirect without being noticed.
    await_document_ready(page).await;

    // Before the snapshot, not after it: the point of waiting is that the page
    // may still change.
    if let Ok(seconds @ 1..) = u64::try_from(req.wait_in_seconds) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }

    let url = page.current_url().await.context("read current url")?;
    let mut solution = Solution {
        status: 200,
        user_agent: page.user_agent().await.context("read user agent")?,
        cookies: page.cookies(&url).await.context("read cookies")?,
        ..Solution::default()
    };
    match page.document_response(&url).await {
        Ok(Some(response)) if response.status > 0 => {
            solution.status = response.status;
            solution.headers = response.headers;
        }
        Ok(_) => {}
        Err(err) => tracing::debug!(
            err = format!("{err:#}"),
            "read document response headers failed"
        ),
    }
    solution.url = url;

    page.apply_turnstile_token(req, &mut solution)
        .await
        .context("read turnstile token")?;
    if !req.return_only_cookies {
        solution.response = page.html().await.context("read response html")?;
    }
    if req.return_screenshot {
        solution.screenshot = page.screenshot().await.context("capture screenshot")?;
    }

    Ok(Resolved {
        solution,
        message: message.to_string(),
    })
}

#[cfg(test)]
pub mod testing {
    use std::sync::{Arc, atomic::AtomicUsize};

    use anyhow::anyhow;

    use super::*;

    /// Records the calls in order: several steps are where they are for
    /// reasons that are not obvious.
    #[derive(Default)]
    pub struct FakePage {
        pub calls: Vec<&'static str>,
        pub title: String,
        pub denied: Option<&'static str>,
        pub challenge: bool,
        pub solve_fails: bool,
        /// The name and value of the only cookie, and what it is after solving.
        pub cookie: (&'static str, &'static str),
        pub solved_cookie: Option<(&'static str, &'static str)>,
        pub response: Option<DocumentResponse>,
        pub response_fails: bool,
        pub not_ready_for: usize,
        pub ready_fails: bool,
        pub media_blocked: Vec<bool>,
        pub on_form_page_for: usize,
        /// Where the browser ends up, and the state of the widget there.
        pub host: &'static str,
        pub widget: Value,
        /// For a page that is a whole backend, see `client`.
        pub start_time: Duration,
        pub solve_time: Duration,
        pub tidy_time: Duration,
        pub closed: Arc<AtomicUsize>,
    }

    impl FakePage {
        pub fn count(&self, name: &str) -> usize {
            self.calls.iter().filter(|call| **call == name).count()
        }

        pub fn at(&self, name: &str) -> usize {
            let at = self.calls.iter().position(|call| *call == name);
            at.unwrap_or_else(|| panic!("{name} was not called: {:?}", self.calls))
        }
    }

    #[async_trait]
    impl Page for FakePage {
        async fn set_media_blocked(&mut self, blocked: bool) -> Result<()> {
            self.calls.push("media");
            self.media_blocked.push(blocked);
            Ok(())
        }
        async fn navigate(&mut self, _: &Request) -> Result<()> {
            self.calls.push("navigate");
            Ok(())
        }
        async fn set_cookies(&mut self, _: &str, _: &[Cookie]) -> Result<()> {
            self.calls.push("set_cookies");
            Ok(())
        }
        async fn title(&mut self) -> Result<String> {
            self.calls.push("title");
            Ok(self.title.clone())
        }
        async fn selector_exists(&mut self, selector: &str) -> Result<bool> {
            self.calls.push("selector");
            Ok(self.denied == Some(selector))
        }
        async fn html(&mut self) -> Result<String> {
            self.calls.push("html");
            Ok("<html>ok</html>".into())
        }
        async fn current_url(&mut self) -> Result<String> {
            self.calls.push("url");
            Ok(match self.count("url") > self.on_form_page_for {
                true => "https://example.com/".into(),
                false => "data:text/html,form".into(),
            })
        }
        async fn user_agent(&mut self) -> Result<String> {
            self.calls.push("user_agent");
            Ok("UA/1.0".into())
        }
        async fn cookies(&mut self, _: &str) -> Result<Vec<Cookie>> {
            self.calls.push("cookies");
            Ok(vec![Cookie {
                name: self.cookie.0.into(),
                value: self.cookie.1.into(),
                ..Cookie::default()
            }])
        }
        async fn screenshot(&mut self) -> Result<String> {
            self.calls.push("screenshot");
            Ok("c2hvdA==".into())
        }
        async fn challenge_present(&mut self) -> Result<bool> {
            self.calls.push("challenge_present");
            Ok(self.challenge)
        }
        async fn solve_challenge(&mut self, _: Option<&[Cookie]>) -> Result<()> {
            self.calls.push("solve");
            tokio::time::sleep(self.solve_time).await;
            self.cookie = self.solved_cookie.unwrap_or(self.cookie);
            match self.solve_fails {
                true => Err(anyhow!("boom")),
                false => Ok(()),
            }
        }
        async fn document_ready(&mut self) -> Result<bool> {
            self.calls.push("ready");
            match self.ready_fails {
                true => Err(anyhow!("driver went away")),
                false => Ok(self.count("ready") > self.not_ready_for),
            }
        }
        async fn document_response(&mut self, _: &str) -> Result<Option<DocumentResponse>> {
            self.calls.push("response");
            match self.response_fails {
                true => Err(anyhow!("no log")),
                false => Ok(self.response.clone()),
            }
        }
        async fn apply_turnstile_token(&mut self, _: &Request, s: &mut Solution) -> Result<()> {
            self.calls.push("turnstile");
            s.turnstile_token = "tok".into();
            Ok(())
        }
        async fn evaluate(&mut self, script: &str) -> Result<Value> {
            self.calls.push("evaluate");
            Ok(match script.contains("renderWidget") {
                true => self.host.into(),
                false => self.widget.clone(),
            })
        }
        async fn click_widget(&mut self) -> Result<()> {
            self.calls.push("click_widget");
            self.widget["token"] = "widget-token".into();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{testing::FakePage, *};

    async fn run(page: &mut FakePage, req: Request) -> Result<Resolved> {
        resolve_page(page, &req, false).await
    }

    fn widget() -> (FakePage, Request) {
        let page = FakePage {
            host: "example.com",
            widget: json!({"token": "", "error": "", "errors": 0}),
            ..FakePage::default()
        };
        let request = Request {
            url: "https://example.com/login?next=1".into(),
            widget: Some(Widget::default()),
            ..Request::default()
        };
        (page, request)
    }

    #[tokio::test(start_paused = true)]
    async fn a_widget_gets_a_click_if_it_does_not_pass_by_itself() {
        let (mut page, request) = widget();
        let got = run(&mut page, request.clone()).await.unwrap();
        assert_eq!(got.solution.turnstile_token, "widget-token");
        assert_eq!(got.solution.url, request.url);
        assert_eq!(
            (got.message.as_str(), page.count("click_widget")),
            (MESSAGE_SOLVED, 1)
        );
        // The site itself is not what the caller asked for.
        assert_eq!((page.count("navigate"), page.count("html")), (1, 0));

        page.calls.clear();
        run(&mut page, request).await.unwrap();
        assert_eq!(page.count("click_widget"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_widget_that_cannot_work_is_an_error_at_once() {
        let (mut page, request) = widget();
        page.widget["error"] = "110200".into();
        let err = run(&mut page, request.clone()).await.unwrap_err();
        assert!(format!("{err:#}").contains("110200"), "{err:#}");
        page.host = "www.example.com";
        let err = run(&mut page, request).await.unwrap_err();
        assert!(format!("{err:#}").contains("www.example.com"), "{err:#}");
        assert_eq!(page.count("click_widget"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_widget_that_may_not_load_is_tried_on_its_own_page() {
        let (mut page, request) = widget();
        page.widget["error"] = "no script".into();
        let err = run(&mut page, request).await.unwrap_err();
        assert!(format!("{err:#}").contains("does not let"), "{err:#}");
        assert_eq!(page.count("navigate"), 2);
    }

    #[tokio::test]
    async fn cookies_are_enough_when_a_file_is_behind_the_challenge() {
        let old = ("cf_clearance", "old");
        for (cookie, return_only_cookies, passes) in [
            (("cf_clearance", "new"), true, true),
            (("cf_clearance", "new"), false, false),
            (("__cf_bm", "new"), true, false),
            // The site has just refused this one.
            (old, true, false),
        ] {
            let mut page = FakePage {
                challenge: true,
                solve_fails: true,
                cookie: old,
                solved_cookie: Some(cookie),
                ..FakePage::default()
            };
            let request = Request {
                return_only_cookies,
                ..Request::default()
            };
            let got = run(&mut page, request).await;
            assert_eq!(got.is_ok(), passes, "{cookie:?} {return_only_cookies}");
        }
    }

    #[tokio::test]
    async fn a_page_without_a_challenge() {
        let mut page = FakePage {
            response: Some(DocumentResponse {
                status: 418,
                headers: [("x".to_string(), "y".to_string())].into(),
                ..DocumentResponse::default()
            }),
            ..FakePage::default()
        };
        let got = run(&mut page, Request::default()).await.unwrap();
        assert_eq!(got.message, "Challenge not detected!");
        assert_eq!(got.solution.url, "https://example.com/");
        assert_eq!(got.solution.user_agent, "UA/1.0");
        assert_eq!(got.solution.status, 418);
        assert_eq!(got.solution.headers["x"], "y");
        assert_eq!(got.solution.response, "<html>ok</html>");
        assert_eq!(got.solution.cookies.len(), 1);
        assert_eq!(got.solution.turnstile_token, "tok");
        assert_eq!(got.solution.screenshot, "");
        assert_eq!(page.count("navigate"), 1);
        for absent in ["solve", "set_cookies", "screenshot"] {
            assert_eq!(page.count(absent), 0, "{absent}");
        }
    }

    #[tokio::test]
    async fn the_page_is_read_after_the_challenge_and_after_parsing() {
        let mut page = FakePage {
            challenge: true,
            not_ready_for: 2,
            ..FakePage::default()
        };
        let got = run(&mut page, Request::default()).await.unwrap();
        assert_eq!(got.message, "Challenge solved!");
        assert_eq!(page.count("ready"), 3);
        assert!(page.at("solve") < page.at("ready"));
        let last_ready = page
            .calls
            .iter()
            .rposition(|call| *call == "ready")
            .unwrap();
        for after in ["url", "cookies", "user_agent", "html"] {
            assert!(page.at(after) > last_ready, "{after}: {:?}", page.calls);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_the_document_is_bounded_and_never_fatal() {
        let mut stuck = FakePage {
            not_ready_for: usize::MAX,
            ..FakePage::default()
        };
        let started = tokio::time::Instant::now();
        assert!(run(&mut stuck, Request::default()).await.is_ok());
        assert_eq!(started.elapsed(), DOCUMENT_READY_BUDGET);

        let mut gone = FakePage {
            ready_fails: true,
            ..FakePage::default()
        };
        assert!(run(&mut gone, Request::default()).await.is_ok());
        assert_eq!(gone.count("ready"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_extra_wait_comes_before_the_snapshot() {
        let mut page = FakePage::default();
        let req = Request {
            wait_in_seconds: 7,
            ..Request::default()
        };
        let started = tokio::time::Instant::now();
        let ctx = crate::ctx::Ctx::background().with_timeout(Duration::from_secs(5));
        assert!(ctx.run(run(&mut page, req.clone())).await.is_err());
        assert_eq!(page.count("url"), 0);

        assert!(run(&mut page, req).await.is_ok());
        assert_eq!(started.elapsed(), Duration::from_secs(12));
    }

    #[tokio::test]
    async fn the_media_block_list_is_applied_first_and_always() {
        for blocked in [true, false] {
            let mut page = FakePage::default();
            let req = Request {
                disable_media: blocked,
                ..Request::default()
            };
            run(&mut page, req).await.unwrap();
            assert_eq!(page.media_blocked, [blocked]);
            assert_eq!(page.at("media"), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_post_is_read_only_after_the_form_page_is_gone() {
        let mut page = FakePage {
            on_form_page_for: 3,
            ..FakePage::default()
        };
        let req = Request {
            post: true,
            ..Request::default()
        };
        let got = run(&mut page, req.clone()).await.unwrap();
        assert_eq!(got.solution.url, "https://example.com/");
        assert_eq!(page.calls[2..6], ["url"; 4]);
        assert!(page.at("title") > 5, "{:?}", page.calls);

        // An answer that is not a page must not cost the whole timeout.
        let mut stuck = FakePage {
            on_form_page_for: usize::MAX,
            ..FakePage::default()
        };
        let started = tokio::time::Instant::now();
        assert!(run(&mut stuck, req).await.is_ok());
        assert!(started.elapsed() < Duration::from_secs(31));
    }

    #[tokio::test]
    async fn cookies_are_followed_by_a_reload() {
        let mut page = FakePage::default();
        let req = Request {
            cookies: vec![Cookie::default()],
            ..Request::default()
        };
        run(&mut page, req).await.unwrap();
        assert_eq!(page.count("navigate"), 2);
        assert!(page.at("set_cookies") < page.at("title"));
    }

    #[tokio::test]
    async fn a_blocked_ip_is_reported_before_looking_for_a_challenge() {
        let by_title = FakePage {
            title: format!("{} — extra", ACCESS_DENIED_TITLES[0]),
            ..FakePage::default()
        };
        let by_selector = FakePage {
            denied: Some(ACCESS_DENIED_SELECTORS[1]),
            ..FakePage::default()
        };
        for mut page in [by_title, by_selector] {
            let err = run(&mut page, Request::default()).await.unwrap_err();
            assert_eq!(format!("{err:#}"), ACCESS_DENIED);
            assert_eq!(page.count("challenge_present"), 0);
        }
    }

    #[tokio::test]
    async fn a_failed_solve_is_an_error() {
        let mut page = FakePage {
            challenge: true,
            solve_fails: true,
            ..FakePage::default()
        };
        let err = run(&mut page, Request::default()).await.unwrap_err();
        assert_eq!(format!("{err:#}"), "solve challenge: boom");
    }

    #[tokio::test]
    async fn html_is_read_only_when_somebody_wants_it() {
        let only_cookies = Request {
            return_only_cookies: true,
            ..Request::default()
        };
        let mut page = FakePage::default();
        let got = run(&mut page, only_cookies.clone()).await.unwrap();
        assert_eq!(got.solution.response, "");
        assert_eq!(page.count("html"), 0);

        // Either switch turns the logging on, and it comes before the checks.
        for (configured, requested) in [(true, false), (false, true)] {
            let mut page = FakePage::default();
            let req = Request {
                log_html: requested,
                ..only_cookies.clone()
            };
            resolve_page(&mut page, &req, configured).await.unwrap();
            assert!(page.at("html") < page.at("title"));
        }
    }

    #[tokio::test]
    async fn a_screenshot_on_request() {
        let mut page = FakePage::default();
        let req = Request {
            return_screenshot: true,
            ..Request::default()
        };
        let got = run(&mut page, req).await.unwrap();
        assert_eq!(got.solution.screenshot, "c2hvdA==");
    }

    #[tokio::test]
    async fn an_unknown_status_stays_200() {
        for response_fails in [true, false] {
            let mut page = FakePage {
                response_fails,
                ..FakePage::default()
            };
            let got = run(&mut page, Request::default()).await.unwrap();
            assert_eq!(got.solution.status, 200);
        }
    }
}
