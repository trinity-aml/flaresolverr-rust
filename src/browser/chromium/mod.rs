//! What the two Chromium backends share: the command line, the profile and the
//! page. They differ only in how they reach the browser, which [`Engine`]
//! describes.

mod chromedriver;
mod direct;
mod patcher;
mod solver;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{
    client::Backend,
    common::{blocked_urls, chrome_arg_value, post_form_url, scrub_user_agent},
    orphan, proxy,
    resolve::Page,
    scripts,
    targets::ClickTarget,
    transient,
    types::{BrowserConfig, Cookie, DocumentResponse, Proxy, Request, Solution},
};

/// chromedriver with a patched binary: the default.
pub fn with_driver(config: BrowserConfig, proxy: Option<Proxy>) -> impl Backend {
    Chromium::new(chromedriver::Chromedriver::new(config, proxy))
}

/// The DevTools protocol without a driver, for when there is none.
pub fn direct(config: BrowserConfig, proxy: Option<Proxy>) -> impl Backend {
    Chromium::new(direct::Direct::new(config, proxy))
}

/// The way to a running browser.
#[async_trait]
trait Engine: Send + Sync + 'static {
    async fn start(&mut self) -> Result<()>;
    /// See [`Backend::set_budget`].
    async fn set_budget(&self, _: Duration) {}
    async fn tidy(&self);
    async fn close(&mut self);
    fn config(&self) -> &BrowserConfig;
    /// Whether the browser runs in its own headless mode.
    fn headless(&self) -> bool;

    /// The value of a JavaScript expression in the top-level page.
    async fn evaluate(&self, expression: &str) -> Result<Value>;
    /// A DevTools command for the page.
    async fn cdp(&self, method: &str, params: Value) -> Result<Value>;
    /// Returns once the page has loaded.
    async fn navigate(&self, url: &str) -> Result<()>;
    async fn cookies(&self, url: &str) -> Result<Vec<Cookie>>;
    async fn set_cookies(&self, url: &str, cookies: &[Cookie]) -> Result<()>;
    async fn document_response(&self, url: &str) -> Result<Option<DocumentResponse>>;

    /// The iframe of a Turnstile widget. It sits in a closed shadow root, where
    /// page JavaScript cannot see it.
    async fn challenge_frame(&self) -> Result<Option<ClickTarget>>;
    /// Ticks the widget's checkbox itself; `false` if that did not work or
    /// there is none.
    async fn tick_checkbox(&self) -> Result<bool>;
}

struct Chromium<E> {
    engine: E,
    user_agent: Option<String>,
}

impl<E: Engine> Chromium<E> {
    fn new(engine: E) -> Chromium<E> {
        Chromium {
            engine,
            user_agent: None,
        }
    }
}

async fn evaluate<T: DeserializeOwned>(engine: &dyn Engine, expression: &str) -> Result<T> {
    let value = engine.evaluate(expression).await?;
    serde_json::from_value(value).context("unexpected value of a script")
}

/// Gives a browser in headless mode the identity of a normal one.
///
/// The user agent is replaced together with the client hints. Without them
/// Chrome stops sending the hints, and Cloudflare compares the two. The hints
/// are the browser's own; only a page with a secure origin can read them.
///
/// Nothing is replaced in a browser with a window. Even the same user agent,
/// set again, makes Cloudflare's managed challenge loop.
async fn hide_headless(engine: &dyn Engine) -> Result<()> {
    const HINTS: &str = "navigator.userAgentData ? navigator.userAgentData.getHighEntropyValues([\
        'architecture', 'bitness', 'formFactors', 'fullVersionList', 'model', 'platformVersion', \
        'wow64']) : null";
    engine.navigate("chrome://version/").await?;
    let user_agent: String = evaluate(engine, "navigator.userAgent").await?;
    let hints = engine.evaluate(HINTS).await?;
    engine.navigate("about:blank").await?;

    let mut identity = json!({"userAgent": scrub_user_agent(&user_agent)});
    if hints.is_object() {
        let hints = hints.to_string().replace("HeadlessChrome", "Google Chrome");
        identity["userAgentMetadata"] = serde_json::from_str(&hints)?;
    }
    engine
        .cdp("Emulation.setUserAgentOverride", identity)
        .await?;
    Ok(())
}

#[async_trait]
impl<E: Engine> Backend for Chromium<E> {
    async fn start(&mut self) -> Result<()> {
        self.engine.start().await?;
        self.engine
            .cdp(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": scripts::STEALTH}),
            )
            .await?;
        if self.engine.headless()
            && self.engine.config().startup_user_agent.trim().is_empty()
            && let Err(err) = hide_headless(&self.engine).await
        {
            tracing::warn!(
                err = format!("{err:#}"),
                "could not hide the headless mode; challenges may not clear"
            );
        }
        Ok(())
    }

    async fn set_budget(&mut self, budget: Duration) {
        self.engine.set_budget(budget).await;
    }

    async fn tidy(&mut self) {
        self.engine.tidy().await;
    }

    async fn close(&mut self) {
        self.engine.close().await;
    }

    fn log_html(&self) -> bool {
        self.engine.config().log_html
    }
}

#[async_trait]
impl<E: Engine> Page for Chromium<E> {
    async fn set_media_blocked(&mut self, blocked: bool) -> Result<()> {
        let urls = if blocked { blocked_urls() } else { Vec::new() };
        self.engine.cdp("Network.enable", json!({})).await?;
        self.engine
            .cdp("Network.setBlockedURLs", json!({"urls": urls}))
            .await?;
        Ok(())
    }

    async fn navigate(&mut self, req: &Request) -> Result<()> {
        if req.post {
            let form = post_form_url(&req.url, &req.post_data);
            return self.engine.navigate(&form).await;
        }
        self.engine.navigate(&req.url).await
    }

    async fn set_cookies(&mut self, url: &str, cookies: &[Cookie]) -> Result<()> {
        self.engine.set_cookies(url, cookies).await
    }

    async fn title(&mut self) -> Result<String> {
        evaluate(&self.engine, "document.title").await
    }

    async fn selector_exists(&mut self, selector: &str) -> Result<bool> {
        evaluate(&self.engine, &scripts::selector_exists(selector)).await
    }

    async fn html(&mut self) -> Result<String> {
        evaluate(&self.engine, scripts::DOCUMENT_HTML).await
    }

    /// From the history, not from `location`: that one is
    /// `chrome-error://chromewebdata/` when a page failed to load.
    async fn current_url(&mut self) -> Result<String> {
        let history = self
            .engine
            .cdp("Page.getNavigationHistory", json!({}))
            .await?;
        let index = history["currentIndex"].as_u64().unwrap_or_default() as usize;
        let url = history["entries"][index]["url"].as_str();
        url.map(str::to_string).context("the page has no address")
    }

    async fn user_agent(&mut self) -> Result<String> {
        if let Some(user_agent) = &self.user_agent {
            return Ok(user_agent.clone());
        }
        let raw: String = evaluate(&self.engine, "navigator.userAgent").await?;
        Ok(self.user_agent.insert(scrub_user_agent(&raw)).clone())
    }

    async fn cookies(&mut self, url: &str) -> Result<Vec<Cookie>> {
        self.engine.cookies(url).await
    }

    async fn screenshot(&mut self) -> Result<String> {
        let shot = self
            .engine
            .cdp("Page.captureScreenshot", json!({"format": "png"}))
            .await?;
        let data = shot["data"].as_str();
        data.map(str::to_string).context("empty screenshot")
    }

    async fn challenge_present(&mut self) -> Result<bool> {
        solver::present(&self.engine).await
    }

    async fn solve_challenge(&mut self, _: Option<&[Cookie]>) -> Result<()> {
        solver::solve(&self.engine).await
    }

    async fn document_ready(&mut self) -> Result<bool> {
        evaluate(&self.engine, scripts::DOCUMENT_READY).await
    }

    async fn document_response(&mut self, url: &str) -> Result<Option<DocumentResponse>> {
        self.engine.document_response(url).await
    }

    async fn apply_turnstile_token(&mut self, req: &Request, out: &mut Solution) -> Result<()> {
        if let Some(tabs) = req.tabs_till_verify {
            out.turnstile_token = solver::turnstile_token(&self.engine, tabs.max(1)).await?;
        }
        Ok(())
    }

    async fn evaluate(&mut self, expression: &str) -> Result<Value> {
        self.engine.evaluate(expression).await
    }

    async fn click_widget(&mut self) -> Result<()> {
        solver::click_widget(&self.engine).await
    }
}

/// The command line of the browser. `extra` is `CHROME_ARGS`.
fn chrome_args(
    config: &BrowserConfig,
    proxy: Option<&Proxy>,
    headless: bool,
    profile: &Path,
    extra: &str,
) -> Result<Vec<String>> {
    // Never add --no-zygote. The zygote is what reaps renderers when their page
    // is gone; without it a long session keeps every one it ever started, at
    // some 230 MB each.
    let mut args: Vec<String> = [
        "--no-sandbox",
        "--window-size=1920,1080",
        "--disable-search-engine-choice-screen",
        "--disable-setuid-sandbox",
        "--disable-dev-shm-usage",
        // A challenge takes two renderers: the page's and the widget's.
        "--renderer-process-limit=4",
        "--ignore-certificate-errors",
        "--ignore-ssl-errors",
        "--disable-blink-features=AutomationControlled",
        "--remote-allow-origins=*",
        "--start-maximized",
        // Patched builds show closed shadow roots as `el.fakeShadowRoot` with
        // this; a regular Chrome ignores it.
        "--enable-blink-features=FakeShadowRoot",
    ]
    .map(str::to_string)
    .to_vec();
    if headless {
        args.push("--headless=new".into());
    } else if !cfg!(windows) {
        args.push("--window-position=-2400,-2400".into());
    }
    if let Some(language) = &config.language {
        args.push(format!("--accept-lang={language}"));
        args.push(format!("--lang={language}"));
    }
    let user_agent = config.startup_user_agent.trim();
    if !user_agent.is_empty() {
        args.push(format!("--user-agent={user_agent}"));
    }
    args.push(format!("--user-data-dir={}", profile.display()));
    if let Some(proxy) = proxy.filter(|proxy| proxy.is_set()) {
        // Whether or not there are credentials: without this flag the traffic
        // leaves over the real IP, and nothing in the answer shows it.
        let address = proxy::parse(&proxy.url)?;
        args.push(format!(
            "--proxy-server={}://{}",
            address.scheme,
            address.host_port()
        ));
        // WebRTC would go past the proxy over UDP and tell any page the real
        // IP. `--force-webrtc-ip-handling-policy` is ignored by Chrome.
        args.push("--webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    let extra = extra.split_whitespace().filter(|arg| arg.starts_with("--"));
    args.extend(extra.map(str::to_string));
    Ok(args)
}

fn extra_args() -> String {
    std::env::var("CHROME_ARGS").unwrap_or_default()
}

/// The browser's profile directory.
struct Profile {
    dir: PathBuf,
    /// The operator chose it with `CHROME_ARGS`, so it is not ours to delete.
    keep: bool,
}

impl Profile {
    async fn prepare() -> Result<Profile> {
        if let Some(dir) = chrome_arg_value(&extra_args(), "user-data-dir") {
            return Ok(Profile {
                dir: dir.into(),
                keep: true,
            });
        }
        let dir = tokio::task::spawn_blocking(|| transient::create("profile"))
            .await?
            .context("create browser profile dir")?;
        Ok(Profile { dir, keep: false })
    }

    fn args(
        &self,
        config: &BrowserConfig,
        proxy: Option<&Proxy>,
        headless: bool,
    ) -> Result<Vec<String>> {
        chrome_args(config, proxy, headless, &self.dir, &extra_args())
    }

    /// Kills whatever uses the profile, if it is ours; `false` if nothing did.
    async fn kill_browser(&self) -> bool {
        if self.keep {
            return false;
        }
        let killed = orphan::kill_by_profile(&self.dir).await;
        if killed > 0 {
            tracing::debug!(killed, dir = %self.dir.display(), "killed browser processes");
        }
        killed > 0
    }

    /// Only once the browser had its chance to stop.
    async fn remove(self) {
        self.kill_browser().await;
        if !self.keep {
            transient::remove(self.dir).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(
        config: &BrowserConfig,
        proxy: Option<&Proxy>,
        headless: bool,
        extra: &str,
    ) -> Vec<String> {
        chrome_args(config, proxy, headless, Path::new("/p"), extra).unwrap()
    }

    fn has(args: &[String], arg: &str) -> bool {
        args.iter().any(|own| own == arg)
    }

    #[test]
    fn renderers_are_limited_and_reaped() {
        for headless in [true, false] {
            let args = args(&BrowserConfig::default(), None, headless, "");
            assert!(has(&args, "--renderer-process-limit=4"));
            assert!(!args.iter().any(|arg| arg.contains("no-zygote")));
            assert_eq!(has(&args, "--headless=new"), headless);
            assert!(!args.iter().any(|arg| arg.starts_with("--user-agent")));
            assert!(!args.iter().any(|arg| arg.starts_with("--proxy-server")));
            assert!(!args.iter().any(|arg| arg.contains("webrtc")));
        }
    }

    #[test]
    fn settings_become_arguments() {
        let config = BrowserConfig {
            startup_user_agent: " UA/1 ".into(),
            language: Some("de-DE".into()),
            ..BrowserConfig::default()
        };
        let args = args(&config, None, false, "--foo=1 bar  --baz");
        for expected in [
            "--accept-lang=de-DE",
            "--lang=de-DE",
            "--user-agent=UA/1",
            "--user-data-dir=/p",
        ] {
            assert!(has(&args, expected), "{expected}");
        }
        assert_eq!(args[args.len() - 2..], ["--foo=1", "--baz"]);
    }

    #[test]
    fn a_proxy_is_passed_with_and_without_credentials() {
        let config = BrowserConfig::default();
        let mut proxy = Proxy {
            url: "socks5://[::1]:1080".into(),
            ..Proxy::default()
        };
        for username in ["", "user"] {
            proxy.username = username.into();
            let args = args(&config, Some(&proxy), false, "");
            assert!(has(&args, "--proxy-server=socks5://[::1]:1080"), "{args:?}");
            let webrtc = "--webrtc-ip-handling-policy=disable_non_proxied_udp";
            assert!(has(&args, webrtc), "{args:?}");
        }
        // Chrome would drop an address it cannot read and go without a proxy.
        proxy.url = "nonsense".into();
        let bad = chrome_args(&config, Some(&proxy), false, Path::new("/p"), "");
        assert!(bad.is_err());
    }
}
