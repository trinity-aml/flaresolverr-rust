//! Firefox and Camoufox through geckodriver.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{
    client::Backend,
    common::{has_new_clearance, post_form_url, scrub_user_agent},
    display::Display,
    orphan::kill_by_profile,
    proxy,
    proxy_auth::ProxyAuth,
    resolve::Page,
    scripts,
    targets::WIGGLE,
    transient,
    types::{BrowserConfig, Cookie, DocumentResponse, Proxy, Request, Solution},
    w3c::{Checkbox, Driver, DriverSpec, Session, free_local_port},
};

const DELETE_BUDGET: Duration = Duration::from_secs(3);

const SOLVE_SECONDS: usize = 30;
/// A managed challenge often clears by itself, and a click before the widget
/// has started does nothing.
const FIRST_CLICK: usize = 3;
const CLICK_EVERY: usize = 6;

/// Downloads of these types are saved without asking. The dialog is one that
/// WebDriver cannot close, so it would block the session.
const SAVE_WITHOUT_ASKING: &str = "application/x-bittorrent,application/octet-stream,application/x-msdownload,application/zip,application/x-zip-compressed";

pub struct Geckodriver {
    config: BrowserConfig,
    /// From the config, not from a request: it goes into the profile.
    disable_media: bool,
    proxy: Option<Proxy>,
    profile: Option<PathBuf>,
    display: Option<Display>,
    log_dir: Option<PathBuf>,
    driver: Option<Driver>,
    session: Option<Session>,
    proxy_auth: Option<ProxyAuth>,
    user_agent: Option<String>,
    media_warned: bool,
}

impl Geckodriver {
    pub fn new(config: BrowserConfig, disable_media: bool, proxy: Option<Proxy>) -> Geckodriver {
        Geckodriver {
            config,
            disable_media,
            proxy,
            profile: None,
            display: None,
            log_dir: None,
            driver: None,
            session: None,
            proxy_auth: None,
            user_agent: None,
            media_warned: false,
        }
    }

    fn session(&self) -> Result<&Session> {
        self.session.as_ref().context("geckodriver is not running")
    }

    async fn start_driver(&mut self, envs: Vec<(String, String)>) -> Result<()> {
        let port = free_local_port().context("reserve geckodriver port")?;
        // By default every geckodriver uses 9222 for this.
        let bidi_port = free_local_port().context("reserve geckodriver websocket port")?;
        let args = [
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--websocket-port",
            &bidi_port.to_string(),
            "--binary",
            &self.config.browser_path,
        ];
        let mut spec = DriverSpec {
            name: "geckodriver",
            path: self.config.driver_path.clone().into(),
            args: args.map(str::to_string).to_vec(),
            envs,
            log_path: None,
            redirect_output: true,
        };
        if self.config.debug_logging {
            let dir = tokio::task::spawn_blocking(|| transient::create("geckodriver"))
                .await?
                .context("create geckodriver log dir")?;
            spec.log_path = Some(self.log_dir.insert(dir).join("geckodriver.log"));
            spec.args.extend(["--log".into(), "trace".into()]);
        }
        let session = self.session.insert(Session::new("geckodriver", port)?);
        let driver = self.driver.insert(Driver::spawn(&spec)?);
        driver.wait_ready(session).await
    }

    fn preferences(&self) -> Value {
        let mut prefs = json!({
            "dom.webdriver.enabled": false,
            "useAutomationExtension": false,
            "dom.webnotifications.enabled": false,
            "app.update.enabled": false,
            "datareporting.healthreport.uploadEnabled": false,
            "datareporting.policy.dataSubmissionEnabled": false,
            "browser.startup.homepage_override.mstone": "ignore",
            "browser.startup.page": 0,
            "browser.newtabpage.enabled": false,
            "browser.shell.checkDefaultBrowser": false,
            "network.cookie.cookieBehavior": 0,
            "privacy.trackingprotection.enabled": false,
            "security.OCSP.enabled": 0,
            "browser.download.folderList": 2,
            "browser.download.useDownloadDir": true,
            "browser.download.manager.showWhenStarting": false,
            "browser.download.alwaysOpenPanel": false,
            "browser.helperApps.alwaysAsk.force": false,
            "browser.helperApps.neverAsk.saveToDisk": SAVE_WITHOUT_ASKING,
            "pdfjs.disabled": true,
        });
        if let Some(profile) = &self.profile {
            let downloads = profile.join("downloads");
            prefs["browser.download.dir"] = downloads.to_string_lossy().into();
        }
        let user_agent = self.config.startup_user_agent.trim();
        if !user_agent.is_empty() {
            prefs["general.useragent.override"] = user_agent.into();
        }
        if self.disable_media {
            prefs["permissions.default.image"] = 2.into();
            prefs["media.autoplay.default"] = 5.into();
        }
        if let Some(language) = &self.config.language {
            prefs["intl.accept_languages"] = language.as_str().into();
        }
        if self.proxy.as_ref().is_some_and(Proxy::is_set) {
            // WebRTC would go past the proxy over UDP and tell any page the
            // real IP.
            prefs["media.peerconnection.ice.proxy_only"] = true.into();
        }
        prefs
    }

    fn capabilities(&self, headless: bool, extra: &str) -> Result<Value> {
        let mut args: Vec<String> = Vec::new();
        if let Some(profile) = &self.profile {
            args.extend(["-profile".into(), profile.to_string_lossy().into_owned()]);
        }
        if headless {
            args.push("-headless".into());
        }
        args.extend(extra.split_whitespace().map(str::to_string));
        let mut capabilities = json!({
            "browserName": "firefox",
            "acceptInsecureCerts": true,
            // Not "normal": Firefox reports no load event for an address that
            // turns out to be a download, and the request would hang.
            "pageLoadStrategy": "eager",
            "unhandledPromptBehavior": "dismiss and notify",
            "moz:firefoxOptions": {
                "binary": self.config.browser_path,
                "args": args,
                "prefs": self.preferences(),
            },
        });
        if let Some(proxy) = self.proxy.as_ref().filter(|proxy| proxy.is_set()) {
            capabilities["proxy"] = proxy_capability(proxy)?;
            if proxy.has_credentials() {
                capabilities["webSocketUrl"] = true.into();
            }
        }
        Ok(capabilities)
    }

    async fn tick_checkbox(&self) -> bool {
        match self.session() {
            Ok(session) => match session.tick_turnstile_checkbox().await {
                Ok(checkbox) => {
                    tracing::debug!(?checkbox, "looked for the checkbox");
                    checkbox == Checkbox::Ticked
                }
                Err(err) => {
                    tracing::debug!(err = format!("{err:#}"), "ticking the checkbox failed");
                    false
                }
            },
            Err(_) => false,
        }
    }

    async fn wiggle_mouse(&self) {
        let Ok(session) = self.session() else { return };
        let moves: Vec<Value> = WIGGLE
            .iter()
            .flat_map(|(x, y)| {
                [
                    json!({"type": "pointerMove", "duration": 40, "x": x, "y": y, "origin": "viewport"}),
                    json!({"type": "pause", "duration": 40}),
                ]
            })
            .collect();
        let mouse = json!([{
            "id": "mouse",
            "type": "pointer",
            "parameters": {"pointerType": "mouse"},
            "actions": moves,
        }]);
        if let Err(err) = session.perform_actions(mouse).await {
            tracing::debug!(err = format!("{err:#}"), "moving the mouse failed");
        }
        let _ = session.release_actions().await;
    }

    async fn turnstile_token(&self) -> Result<Option<String>> {
        self.session()?.evaluate(&scripts::TURNSTILE_TOKEN).await
    }
}

/// The W3C form of a proxy. It has no place for credentials.
fn proxy_capability(proxy: &Proxy) -> Result<Value> {
    let address = proxy::parse(&proxy.url).context("configure proxy")?;
    let host_port = address.host_port();
    let mut capability = json!({
        "proxyType": "manual",
        "noProxy": ["localhost", "127.0.0.1"],
    });
    match address.scheme.as_str() {
        "socks4" | "socks5" => {
            capability["socksProxy"] = host_port.into();
            capability["socksVersion"] = if address.scheme == "socks4" { 4 } else { 5 }.into();
        }
        _ => {
            capability["httpProxy"] = host_port.as_str().into();
            capability["sslProxy"] = host_port.into();
        }
    }
    Ok(capability)
}

#[async_trait]
impl Backend for Geckodriver {
    async fn start(&mut self) -> Result<()> {
        if self.config.driver_path.trim().is_empty() {
            bail!("geckodriver executable not found");
        }
        if self.config.browser_path.trim().is_empty() {
            bail!("firefox/camoufox binary not configured");
        }
        // Our own profile, because geckodriver leaves its own ones behind.
        let profile = tokio::task::spawn_blocking(|| transient::create("geckoprofile"))
            .await?
            .context("create firefox profile dir")?;
        let _ = tokio::fs::create_dir(profile.join("downloads")).await;
        self.profile = Some(profile);

        let display = Display::prepare(self.config.headless).await?;
        let (headless, mut envs) = (display.headless, display.envs());
        envs.extend(self.config.envs());
        self.display = Some(display);
        self.start_driver(envs).await?;

        let extra = std::env::var("FIREFOX_ARGS").unwrap_or_default();
        let capabilities = self.capabilities(headless, &extra)?;
        tracing::debug!(
            browser = self.config.browser_path,
            headless,
            args = %capabilities["moz:firefoxOptions"]["args"],
            "starting the browser"
        );
        let session = self
            .session
            .as_mut()
            .context("geckodriver is not running")?;
        let granted = match session.create(&capabilities).await {
            Ok(granted) => granted,
            Err(err) => {
                let log = self.driver.as_ref().map(Driver::log_tail);
                let err = err.context("create geckodriver session");
                return Err(match log.unwrap_or_default() {
                    log if log.is_empty() => err,
                    log => anyhow::anyhow!("{err:#} | geckodriver log: {log}"),
                });
            }
        };

        // Before anything navigates: the first request is the one that gets
        // the 407.
        if let Some(proxy) = self.proxy.as_ref().filter(|proxy| proxy.has_credentials()) {
            let url = granted["webSocketUrl"].as_str().context(
                "geckodriver did not return a webSocketUrl, so proxy credentials cannot be supplied",
            )?;
            let auth = ProxyAuth::firefox(url, proxy).await;
            self.proxy_auth = Some(auth.context("proxy authentication")?);
        }
        Ok(())
    }

    async fn set_budget(&mut self, budget: Duration) {
        // Slightly later than our own deadline, which has the better message.
        let limit = budget + Duration::from_millis(500);
        if let Ok(session) = self.session()
            && let Err(err) = session.set_page_load_timeout(limit).await
        {
            tracing::debug!(err = format!("{err:#}"), "set page load timeout");
        }
    }

    async fn tidy(&mut self) {
        if let Ok(session) = self.session()
            && let Err(err) = session.tidy().await
        {
            tracing::debug!(err = format!("{err:#}"), "tidy up after a request");
        }
    }

    async fn close(&mut self) {
        self.proxy_auth = None;
        // Ending the session makes geckodriver close Firefox properly.
        let mut ended = self.driver.is_none();
        if let Some(mut session) = self.session.take()
            && session.is_open()
        {
            let delete = tokio::time::timeout(DELETE_BUDGET, session.delete());
            ended = delete.await.unwrap_or(false);
        }
        // A driver that waits for a page to load hears nothing until then.
        if let (false, Some(dir)) = (ended, &self.profile) {
            ended = kill_by_profile(dir).await > 0;
        }
        if let Some(driver) = self.driver.take() {
            driver.stop(ended).await;
        }
        if let Some(dir) = self.log_dir.take() {
            transient::remove(dir).await;
        }
        if let Some(dir) = self.profile.take() {
            kill_by_profile(&dir).await;
            transient::remove(dir).await;
        }
        if let Some(display) = self.display.take() {
            display.stop().await;
        }
    }

    fn log_html(&self) -> bool {
        self.config.log_html
    }
}

#[async_trait]
impl Page for Geckodriver {
    /// Firefox can only do this for the whole profile.
    async fn set_media_blocked(&mut self, blocked: bool) -> Result<()> {
        if blocked && !self.disable_media && !self.media_warned {
            self.media_warned = true;
            tracing::warn!(
                "per-request disableMedia is not supported by the geckodriver backend; set disable_media in the config to block media for the whole profile"
            );
        }
        Ok(())
    }

    async fn navigate(&mut self, req: &Request) -> Result<()> {
        if req.post {
            let form = post_form_url(&req.url, &req.post_data);
            return self.session()?.navigate(&form).await;
        }
        self.session()?.navigate(&req.url).await
    }

    async fn set_cookies(&mut self, url: &str, cookies: &[Cookie]) -> Result<()> {
        self.session()?.set_cookies(url, cookies).await
    }

    async fn title(&mut self) -> Result<String> {
        self.session()?.title().await
    }

    async fn selector_exists(&mut self, selector: &str) -> Result<bool> {
        self.session()?.selector_exists(selector).await
    }

    async fn html(&mut self) -> Result<String> {
        self.session()?.html().await
    }

    async fn current_url(&mut self) -> Result<String> {
        self.session()?.url().await
    }

    async fn user_agent(&mut self) -> Result<String> {
        if let Some(user_agent) = &self.user_agent {
            return Ok(user_agent.clone());
        }
        let raw = self.session()?.user_agent().await?;
        Ok(self.user_agent.insert(scrub_user_agent(&raw)).clone())
    }

    async fn cookies(&mut self, _: &str) -> Result<Vec<Cookie>> {
        self.session()?.cookies().await
    }

    async fn screenshot(&mut self) -> Result<String> {
        self.session()?.screenshot().await
    }

    async fn challenge_present(&mut self) -> Result<bool> {
        self.session()?.evaluate(&scripts::CHALLENGE_PRESENT).await
    }

    /// Mostly waiting: Camoufox passes most checks by itself. The checkbox of
    /// an interactive challenge gets a click from time to time.
    async fn solve_challenge(&mut self, before: Option<&[Cookie]>) -> Result<()> {
        self.wiggle_mouse().await;
        let (mut clicks, mut passed) = (0, false);
        for attempt in 0..SOLVE_SECONDS {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !self.challenge_present().await? {
                return Ok(());
            }
            if attempt >= FIRST_CLICK && (attempt - FIRST_CLICK).is_multiple_of(CLICK_EVERY) {
                clicks += 1;
                self.tick_checkbox().await;
            }
            if attempt % 5 == 4 {
                if let Some(before) = before {
                    // Between passing and the next page there is a moment with
                    // both, but not two in a row.
                    let now = self.session()?.cookies().await.unwrap_or_default();
                    let has_passed = has_new_clearance(before, &now);
                    if passed && has_passed {
                        bail!("the challenge has passed, but no page has come after it");
                    }
                    passed = has_passed;
                }
                self.wiggle_mouse().await;
            }
        }
        bail!(
            "cloudflare challenge did not clear within {SOLVE_SECONDS} seconds ({clicks} checkbox click attempts)"
        )
    }

    async fn document_ready(&mut self) -> Result<bool> {
        self.session()?.evaluate(scripts::DOCUMENT_READY).await
    }

    /// Without headers: geckodriver has no way to read them.
    async fn document_response(&mut self, url: &str) -> Result<Option<DocumentResponse>> {
        let status = self.session()?.evaluate(scripts::RESPONSE_STATUS).await?;
        Ok(Some(DocumentResponse {
            url: url.to_owned(),
            status,
            ..DocumentResponse::default()
        }))
    }

    /// Takes a token that is already there even if the request did not ask for
    /// one, and clicks for it only if it did.
    async fn apply_turnstile_token(&mut self, req: &Request, out: &mut Solution) -> Result<()> {
        if let Ok(Some(token)) = self.turnstile_token().await
            && !token.is_empty()
        {
            out.turnstile_token = token;
            return Ok(());
        }
        if req.tabs_till_verify.is_none() || !self.tick_checkbox().await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        match self.turnstile_token().await {
            Ok(Some(token)) if !token.is_empty() => out.turnstile_token = token,
            _ => {
                tracing::info!("no turnstile token after the click");
                return Ok(());
            }
        }
        // The click may have brought new cookies.
        if let Ok(cookies) = self.session()?.cookies().await
            && !cookies.is_empty()
        {
            out.cookies = cookies;
        }
        Ok(())
    }

    async fn evaluate(&mut self, expression: &str) -> Result<Value> {
        self.session()?.evaluate(expression).await
    }

    async fn click_widget(&mut self) -> Result<()> {
        self.wiggle_mouse().await;
        self.tick_checkbox().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(proxy: Option<Proxy>) -> Geckodriver {
        let config = BrowserConfig {
            browser_path: "/opt/firefox".into(),
            language: Some("de-DE".into()),
            ..BrowserConfig::default()
        };
        let mut backend = Geckodriver::new(config, false, proxy);
        backend.profile = Some("/tmp/p".into());
        backend
    }

    #[test]
    fn the_profile_and_the_arguments() {
        let mut backend = backend(None);
        let options = |b: &Geckodriver| {
            b.capabilities(true, " -foo  bar ").unwrap()["moz:firefoxOptions"].clone()
        };
        let got = options(&backend);
        assert_eq!(
            got["args"],
            json!(["-profile", "/tmp/p", "-headless", "-foo", "bar"])
        );
        assert_eq!(got["prefs"]["browser.download.dir"], "/tmp/p/downloads");
        assert_eq!(got["prefs"]["intl.accept_languages"], "de-DE");
        assert!(got["prefs"]["permissions.default.image"].is_null());
        assert!(got["prefs"]["general.useragent.override"].is_null());
        assert!(got["prefs"]["media.peerconnection.ice.proxy_only"].is_null());

        backend.disable_media = true;
        backend.config.startup_user_agent = "UA/1".into();
        let got = options(&backend);
        assert_eq!(got["prefs"]["permissions.default.image"], 2);
        assert_eq!(got["prefs"]["general.useragent.override"], "UA/1");
    }

    #[test]
    fn a_proxy_never_gets_lost() {
        let mut proxy = Proxy {
            url: "http://p.test:3128".into(),
            ..Proxy::default()
        };
        let got = backend(Some(proxy.clone()))
            .capabilities(false, "")
            .unwrap();
        assert_eq!(got["proxy"]["httpProxy"], "p.test:3128");
        assert_eq!(got["proxy"]["sslProxy"], "p.test:3128");
        assert!(got["webSocketUrl"].is_null());
        let prefs = &got["moz:firefoxOptions"]["prefs"];
        assert_eq!(prefs["media.peerconnection.ice.proxy_only"], true);

        proxy.username = "user".into();
        let got = backend(Some(proxy.clone()))
            .capabilities(false, "")
            .unwrap();
        assert_eq!(got["webSocketUrl"], true);

        proxy.url = "socks4://p.test:1080".into();
        let got = proxy_capability(&proxy).unwrap();
        assert_eq!(
            (&got["socksProxy"], &got["socksVersion"]),
            (&json!("p.test:1080"), &json!(4))
        );
        assert!(got["httpProxy"].is_null());

        // Going on without it would use the real IP.
        proxy.url = "p.test".into();
        assert!(backend(Some(proxy)).capabilities(false, "").is_err());
    }
}
