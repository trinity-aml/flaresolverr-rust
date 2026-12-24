//! From the config to a running browser.

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use super::{
    chromium,
    client::launch,
    country::Countries,
    drivers, find,
    geckodriver::Geckodriver,
    proxy,
    types::{BrowserConfig, Client, Proxy},
};
use crate::{
    config::{Backend, Config, is_auto},
    ctx::Ctx,
};

/// Starts browsers. Tests replace it.
#[async_trait]
pub trait Factory: Send + Sync {
    async fn create(
        &self,
        ctx: &Ctx,
        config: &Config,
        proxy: Option<&Proxy>,
    ) -> Result<Arc<dyn Client>>;
}

#[derive(Default)]
pub struct Browsers {
    countries: Countries,
}

impl Browsers {
    /// The settings of a browser, with the time zone and the language of its
    /// address if the config leaves them to it.
    async fn settings(&self, config: &Config, proxy: Option<&Proxy>) -> BrowserConfig {
        let mut browser = config.browser();
        let timezone = is_auto(&config.browser_timezone);
        let language = is_auto(&config.browser_language);
        if (timezone || language)
            && let Some(country) = self.countries.of(proxy).await
        {
            if timezone {
                browser.timezone = country.timezone.into();
            }
            if language {
                browser.language = Some(country.language.into());
            }
        }
        browser
    }
}

#[async_trait]
impl Factory for Browsers {
    async fn create(
        &self,
        ctx: &Ctx,
        config: &Config,
        proxy: Option<&Proxy>,
    ) -> Result<Arc<dyn Client>> {
        // Here for all backends: none may go on without the proxy.
        if let Err(err) = proxy::validate(proxy) {
            bail!("unusable proxy: {err:#} (refusing to fall back to a direct connection)");
        }
        let backend = choose_backend(
            config,
            || find::chrome().is_some(),
            || find::firefox().is_some(),
        );
        tracing::debug!(backend = backend.name(), "selected browser backend");
        let browser = ctx.run(self.settings(config, proxy)).await?;
        match backend {
            Backend::Geckodriver => firefox(ctx, config, browser, proxy.cloned()).await,
            _ => chrome(ctx, config, browser, proxy.cloned()).await,
        }
    }
}

/// Never [`Backend::Auto`].
fn choose_backend(
    config: &Config,
    has_chrome: impl Fn() -> bool,
    has_firefox: impl Fn() -> bool,
) -> Backend {
    let configured = config.browser_path.trim();
    match config.browser_backend {
        Backend::Auto if find::is_firefox_name(configured) => Backend::Geckodriver,
        Backend::Auto if configured.is_empty() && !has_chrome() && has_firefox() => {
            Backend::Geckodriver
        }
        Backend::Auto => Backend::Chromedriver,
        chosen => chosen,
    }
}

/// The configured browser or, if there is none, the one found.
fn browser_path(config: &Config, find: fn() -> Option<PathBuf>) -> String {
    let configured = config.browser_path.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    let found = find().unwrap_or_default();
    found.to_string_lossy().into_owned()
}

async fn firefox(
    ctx: &Ctx,
    config: &Config,
    mut browser: BrowserConfig,
    proxy: Option<Proxy>,
) -> Result<Arc<dyn Client>> {
    browser.browser_path = browser_path(config, find::firefox);
    if browser.browser_path.is_empty() {
        bail!("firefox/camoufox binary not found; set browser_path or install camoufox");
    }
    let driver = ctx.run(drivers::geckodriver(config)).await?;
    let driver = driver
        .context("geckodriver")?
        .context("geckodriver not found; set driver_path or enable driver_auto_download")?;
    browser.driver_path = driver.to_string_lossy().into_owned();
    launch(ctx, Geckodriver::new(browser, config.disable_media, proxy)).await
}

async fn chrome(
    ctx: &Ctx,
    config: &Config,
    mut browser: BrowserConfig,
    proxy: Option<Proxy>,
) -> Result<Arc<dyn Client>> {
    browser.browser_path = browser_path(config, find::chrome);
    match ctx
        .run(drivers::chromedriver(config, &browser.browser_path))
        .await?
    {
        Ok(Some(driver)) => {
            browser.driver_path = driver.to_string_lossy().into_owned();
            return launch(ctx, chromium::with_driver(browser, proxy)).await;
        }
        Ok(None) => tracing::warn!("chromedriver not found; using the DevTools protocol directly"),
        Err(err) => tracing::warn!(
            err = format!("{err:#}"),
            "chromedriver not available; using the DevTools protocol directly"
        ),
    }
    launch(ctx, chromium::direct(browser, proxy)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_follows_the_browser_unless_it_is_configured() {
        let choose = |backend, path: &str, chrome: bool, firefox: bool| {
            let config = Config {
                browser_backend: backend,
                browser_path: path.into(),
                ..Config::default()
            };
            choose_backend(&config, || chrome, || firefox).name()
        };
        for (backend, path, chrome, firefox, want) in [
            (Backend::Auto, "", true, true, "chromedriver"),
            (Backend::Auto, "", false, true, "geckodriver"),
            (Backend::Auto, "", false, false, "chromedriver"),
            (Backend::Auto, "/opt/camoufox", true, true, "geckodriver"),
            (Backend::Auto, "/opt/chrome", false, true, "chromedriver"),
            (
                Backend::Geckodriver,
                "/opt/chrome",
                true,
                false,
                "geckodriver",
            ),
            (
                Backend::Chromedriver,
                "/opt/firefox",
                false,
                true,
                "chromedriver",
            ),
        ] {
            assert_eq!(
                choose(backend, path, chrome, firefox),
                want,
                "{backend:?} {path}"
            );
        }
    }

    #[tokio::test]
    async fn an_unusable_proxy_is_never_ignored() {
        let proxy = Proxy {
            url: "proxy.example".into(),
            ..Proxy::default()
        };
        let created = Browsers::default()
            .create(&Ctx::background(), &Config::default(), Some(&proxy))
            .await;
        let err = format!("{:#}", created.err().unwrap());
        assert!(
            err.contains("refusing to fall back") && err.contains("host and port"),
            "{err}"
        );
    }
}
