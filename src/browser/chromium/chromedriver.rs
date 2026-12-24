use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Engine, Profile, patcher};
use crate::browser::{
    common::{normalize_headers, urls_equivalent},
    display::Display,
    proxy_auth::ProxyAuth,
    targets::ClickTarget,
    transient,
    types::{BrowserConfig, Cookie, DocumentResponse, Proxy},
    w3c::{CHALLENGE_FRAME, Checkbox, Driver, DriverSpec, Session, free_local_port},
};

const DELETE_BUDGET: Duration = Duration::from_secs(3);

pub struct Chromedriver {
    config: BrowserConfig,
    proxy: Option<Proxy>,
    headless: bool,
    profile: Option<Profile>,
    display: Option<Display>,
    log_dir: Option<std::path::PathBuf>,
    driver: Option<Driver>,
    session: Option<Session>,
    proxy_auth: Option<ProxyAuth>,
}

impl Chromedriver {
    pub fn new(config: BrowserConfig, proxy: Option<Proxy>) -> Chromedriver {
        Chromedriver {
            config,
            proxy,
            headless: false,
            profile: None,
            display: None,
            log_dir: None,
            driver: None,
            session: None,
            proxy_auth: None,
        }
    }

    fn session(&self) -> Result<&Session> {
        self.session.as_ref().context("chromedriver is not running")
    }

    async fn start_driver(&mut self, driver: &Path, envs: Vec<(String, String)>) -> Result<()> {
        let port = free_local_port().context("reserve chromedriver port")?;
        let mut spec = DriverSpec {
            name: "chromedriver",
            path: driver.to_path_buf(),
            args: vec![format!("--port={port}"), "--allowed-origins=*".into()],
            envs,
            log_path: None,
            // It writes the log file itself.
            redirect_output: false,
        };
        if self.config.debug_logging {
            let dir = tokio::task::spawn_blocking(|| transient::create("webdriver"))
                .await?
                .context("create chromedriver log dir")?;
            let log = self.log_dir.insert(dir).join("chromedriver.log");
            spec.args.push("--verbose".into());
            spec.args.push(format!("--log-path={}", log.display()));
            spec.log_path = Some(log);
        }
        let session = self.session.insert(Session::new("chromedriver", port)?);
        let driver = self.driver.insert(Driver::spawn(&spec)?);
        driver.wait_ready(session).await
    }

    fn capabilities(&self, args: &[String]) -> Value {
        let mut options = json!({
            "args": args,
            "excludeSwitches": ["enable-automation"],
            "useAutomationExtension": false,
        });
        if !self.config.browser_path.is_empty() {
            options["binary"] = self.config.browser_path.as_str().into();
        }
        json!({
            "browserName": "chrome",
            "acceptInsecureCerts": true,
            "pageLoadStrategy": "normal",
            "unhandledPromptBehavior": "ignore",
            // The only source of the document's status and headers.
            "goog:loggingPrefs": {"performance": "ALL"},
            "goog:chromeOptions": options,
        })
    }
}

#[async_trait]
impl Engine for Chromedriver {
    async fn start(&mut self) -> Result<()> {
        if self.config.driver_path.trim().is_empty() {
            bail!("chromedriver executable not found");
        }
        let original = self.config.driver_path.clone();
        let driver =
            tokio::task::spawn_blocking(move || patcher::patched(Path::new(&original))).await??;
        let profile = Profile::prepare().await?;
        let profile = self.profile.insert(profile);
        let display = Display::prepare(self.config.headless).await?;
        let display = self.display.insert(display);
        self.headless = display.headless;
        let mut envs = display.envs();
        envs.extend(self.config.envs());
        let args = profile.args(&self.config, self.proxy.as_ref(), self.headless)?;
        self.start_driver(&driver, envs).await?;

        tracing::debug!(
            browser = self.config.browser_path,
            headless = self.headless,
            ?args,
            "starting the browser"
        );
        let capabilities = self.capabilities(&args);
        let session = self
            .session
            .as_mut()
            .context("chromedriver is not running")?;
        let granted = match session.create(&capabilities).await {
            Ok(granted) => granted,
            Err(err) => {
                let log = self.driver.as_ref().map(Driver::log_tail);
                let err = err.context("create webdriver session");
                return Err(match log.unwrap_or_default() {
                    log if log.is_empty() => err,
                    log => anyhow::anyhow!("{err:#} | chromedriver log: {log}"),
                });
            }
        };

        // Before anything navigates: the first request is the one that gets
        // the 407.
        if let Some(proxy) = self.proxy.as_ref().filter(|proxy| proxy.has_credentials()) {
            let address = granted["goog:chromeOptions"]["debuggerAddress"].as_str();
            let address = address.context(
                "chromedriver reported no debuggerAddress, so proxy credentials cannot be supplied",
            )?;
            let auth = ProxyAuth::chromium(address, proxy).await;
            self.proxy_auth = Some(auth.context("proxy authentication")?);
        }
        Ok(())
    }

    async fn set_budget(&self, budget: Duration) {
        // Slightly later than our own deadline, which has the better message.
        let limit = budget + Duration::from_millis(500);
        if let Ok(session) = self.session()
            && let Err(err) = session.set_page_load_timeout(limit).await
        {
            tracing::debug!(err = format!("{err:#}"), "set page load timeout");
        }
    }

    async fn tidy(&self) {
        if let Ok(session) = self.session()
            && let Err(err) = session.tidy().await
        {
            tracing::debug!(err = format!("{err:#}"), "tidy up after a request");
        }
    }

    async fn close(&mut self) {
        // Ending the session is what makes chromedriver close the browser.
        let mut ended = self.driver.is_none();
        if let Some(mut session) = self.session.take()
            && session.is_open()
        {
            let delete = tokio::time::timeout(DELETE_BUDGET, session.delete());
            ended = delete.await.unwrap_or(false);
        }
        self.proxy_auth = None;
        // A driver that waits for a page to load hears nothing until then.
        if let (false, Some(profile)) = (ended, &self.profile) {
            ended = profile.kill_browser().await;
        }
        if let Some(driver) = self.driver.take() {
            driver.stop(ended).await;
        }
        if let Some(dir) = self.log_dir.take() {
            transient::remove(dir).await;
        }
        if let Some(profile) = self.profile.take() {
            profile.remove().await;
        }
        if let Some(display) = self.display.take() {
            display.stop().await;
        }
    }

    fn config(&self) -> &BrowserConfig {
        &self.config
    }

    fn headless(&self) -> bool {
        self.headless
    }

    async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.session()?.evaluate(expression).await
    }

    async fn cdp(&self, method: &str, params: Value) -> Result<Value> {
        self.session()?
            .post(
                "/goog/cdp/execute",
                json!({"cmd": method, "params": params}),
            )
            .await
            .with_context(|| method.to_string())
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        self.session()?.navigate(url).await
    }

    async fn cookies(&self, _: &str) -> Result<Vec<Cookie>> {
        self.session()?.cookies().await
    }

    async fn set_cookies(&self, url: &str, cookies: &[Cookie]) -> Result<()> {
        self.session()?.set_cookies(url, cookies).await
    }

    async fn document_response(&self, url: &str) -> Result<Option<DocumentResponse>> {
        // Reading the log also empties it.
        let log = self
            .session()?
            .post("/se/log", json!({"type": "performance"}))
            .await?;
        let entries = log.as_array().map(Vec::as_slice).unwrap_or_default();
        Ok(last_document(entries, url))
    }

    async fn challenge_frame(&self) -> Result<Option<ClickTarget>> {
        let session = self.session()?;
        let search = session.find_through_shadow_dom(CHALLENGE_FRAME).await?;
        let Some(frame) = search.element else {
            return Ok(None);
        };
        let rect = session.element_rect(&frame).await?;
        let mut target = ClickTarget {
            kind: "iframe".into(),
            tag: "iframe".into(),
            left: rect.x,
            top: rect.y,
            width: rect.width,
            height: rect.height,
            visible: rect.width > 0.0 && rect.height > 0.0,
            ..ClickTarget::default()
        };
        for (field, name) in [
            (&mut target.id, "id"),
            (&mut target.title, "title"),
            (&mut target.src, "src"),
        ] {
            let value = session.element_attribute(&frame, name).await;
            *field = value.ok().flatten().unwrap_or_default();
        }
        tracing::debug!(
            probed = search.probed,
            ?rect,
            "found the widget in a closed shadow root"
        );
        Ok(Some(target))
    }

    async fn tick_checkbox(&self) -> Result<bool> {
        let checkbox = self.session()?.tick_turnstile_checkbox().await?;
        tracing::debug!(?checkbox, "looked for the checkbox");
        Ok(checkbox == Checkbox::Ticked)
    }
}

/// The response of the page's main document: the last one that belongs to the
/// top frame, whose id is that of the `webview`, or that has the page's address.
/// Iframes are documents too.
fn last_document(entries: &[Value], url: &str) -> Option<DocumentResponse> {
    entries.iter().rev().find_map(|entry| {
        let text = entry["message"].as_str()?;
        // A cheap test first: a page logs thousands of events.
        if !text.contains("Network.responseReceived\"") {
            return None;
        }
        let entry: Value = serde_json::from_str(text).ok()?;
        let params = &entry["message"]["params"];
        if entry["message"]["method"] != "Network.responseReceived" || params["type"] != "Document"
        {
            return None;
        }
        let response = &params["response"];
        let address = response["url"].as_str().unwrap_or_default();
        let is_top = params["frameId"].is_string() && params["frameId"] == entry["webview"];
        if !is_top && !urls_equivalent(url, address) {
            return None;
        }
        Some(DocumentResponse {
            url: address.to_string(),
            status: response["status"].as_i64().unwrap_or_default(),
            headers: normalize_headers(&response["headers"]),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(method: &str, kind: &str, frame: &str, url: &str, status: i64) -> Value {
        let message = json!({"webview": "TOP", "message": {"method": method, "params": {
            "type": kind, "frameId": frame,
            "response": {"url": url, "status": status, "headers": {"Server": "x"}},
        }}});
        json!({"level": "INFO", "message": message.to_string()})
    }

    #[test]
    fn the_status_is_that_of_the_top_document() {
        let received = "Network.responseReceived";
        let page = "https://a.test/page";
        let entries = [
            entry(received, "Document", "TOP", page, 403),
            entry(received, "Document", "TOP", page, 200),
            entry(received, "Document", "CHILD", "https://ads.test/", 404),
            entry(received, "Image", "TOP", page, 500),
            entry(
                "Network.responseReceivedExtraInfo",
                "Document",
                "TOP",
                page,
                501,
            ),
            json!({"message": "garbage"}),
        ];
        let found = last_document(&entries, page).unwrap();
        assert_eq!((found.status, found.url.as_str()), (200, page));
        assert_eq!(found.headers["server"], "x");
        // The page may have changed its own address.
        let found = last_document(&entries, "https://a.test/other").unwrap();
        assert_eq!(found.status, 200);
        assert_eq!(last_document(&entries[2..], page), None);
    }
}
