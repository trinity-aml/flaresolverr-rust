//! The payload of `/api/settings`.

use anyhow::{Context, Result, bail};
use axum::http::{HeaderMap, header};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    browser::{Proxy, locale::accept_language},
    config::{Backend, Config, DEFAULT_CHROME_FOR_TESTING_URL, LogLevel, is_auto},
};

pub const PAGE: &str = include_str!("settings.html");

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub host: String,
    pub port: i64,
    pub browser_backend: String,
    pub browser_path: String,
    pub driver_path: String,
    pub driver_cache_dir: String,
    pub driver_auto_download: bool,
    #[serde(rename = "chromeForTestingURL")]
    pub chrome_for_testing_url: String,
    pub headless: bool,
    pub startup_user_agent: String,
    pub browser_timezone: String,
    pub browser_language: String,
    pub log_level: String,
    #[serde(rename = "logHTML")]
    pub log_html: bool,
    pub disable_media: bool,
    pub prometheus_enabled: bool,
    pub prometheus_port: i64,
    #[serde(rename = "proxyURL")]
    pub proxy_url: String,
    pub proxy_username: String,
    pub proxy_password: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsResponse {
    pub status: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub message: &'static str,
    pub config: Settings,
    pub config_path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restart_required: Vec<&'static str>,
}

impl From<&Config> for Settings {
    fn from(config: &Config) -> Settings {
        let proxy = config.proxy.clone().unwrap_or_default();
        Settings {
            host: config.host.clone(),
            port: config.port.into(),
            browser_backend: config.browser_backend.name().into(),
            browser_path: config.browser_path.clone(),
            driver_path: config.driver_path.clone(),
            driver_cache_dir: config.driver_cache_dir.clone(),
            driver_auto_download: config.driver_auto_download,
            chrome_for_testing_url: config.chrome_for_testing_url.clone(),
            headless: config.headless,
            startup_user_agent: config.startup_user_agent.clone(),
            browser_timezone: config.browser_timezone.clone(),
            browser_language: config.browser_language.clone(),
            log_level: config.log_level.name().into(),
            log_html: config.log_html,
            disable_media: config.disable_media,
            prometheus_enabled: config.prometheus_enabled,
            prometheus_port: config.prometheus_port.into(),
            proxy_url: proxy.url,
            proxy_username: proxy.username,
            proxy_password: proxy.password,
        }
    }
}

impl Settings {
    pub fn to_config(&self) -> Result<Config> {
        let text = |value: &str| value.trim().to_string();
        let port = |value: i64, name: &str| match u16::try_from(value) {
            Ok(port @ 1..) => Ok(port),
            _ => bail!("{name} must be between 1 and 65535"),
        };
        if self.host.trim().is_empty() {
            bail!("host is required");
        }
        let (own_port, prometheus_port) = (
            port(self.port, "port")?,
            port(self.prometheus_port, "prometheus port")?,
        );
        if own_port == prometheus_port {
            bail!("prometheus port must differ from the server port");
        }

        // What comes from there is executed, so nobody on the way may be able
        // to change it.
        let mut chrome_for_testing_url = text(&self.chrome_for_testing_url);
        if chrome_for_testing_url.is_empty() {
            chrome_for_testing_url = DEFAULT_CHROME_FOR_TESTING_URL.into();
        }
        let is_https = |url: Url| url.scheme() == "https" && url.has_host();
        if !Url::parse(&chrome_for_testing_url).is_ok_and(is_https) {
            bail!("chrome for testing url must be an absolute https URL");
        }

        // Browsers take a name they do not know for UTC and say nothing.
        let browser_timezone = text(&self.browser_timezone);
        let is_name = |name: &str| {
            name.split('/').all(|part| {
                let allowed = |c: char| c.is_ascii_alphanumeric() || "_-+".contains(c);
                !part.is_empty() && part.chars().all(allowed)
            })
        };
        if !browser_timezone.is_empty() && !is_name(&browser_timezone) {
            bail!("browser timezone must be a name like Europe/Berlin, or auto");
        }
        let browser_language = text(&self.browser_language);
        if !browser_language.is_empty()
            && !is_auto(&browser_language)
            && accept_language(&browser_language).is_none()
        {
            bail!("browser language must be a tag like de-DE, or auto");
        }

        let mut proxy = None;
        if !self.proxy_url.trim().is_empty() {
            let url = text(&self.proxy_url);
            if !url.contains("://") {
                bail!("proxy url must be an absolute URL");
            }
            // The check every browser start makes; better to fail it now.
            crate::browser::proxy::parse(&url)?;
            proxy = Some(Proxy {
                url,
                username: text(&self.proxy_username),
                // Spaces may belong to it.
                password: self.proxy_password.clone(),
            });
        }

        Ok(Config {
            host: text(&self.host),
            port: own_port,
            browser_backend: Backend::parse(&self.browser_backend)
                .context("unsupported browser backend")?,
            browser_path: text(&self.browser_path),
            driver_path: text(&self.driver_path),
            driver_cache_dir: text(&self.driver_cache_dir),
            driver_auto_download: self.driver_auto_download,
            chrome_for_testing_url,
            headless: self.headless,
            startup_user_agent: text(&self.startup_user_agent),
            browser_timezone,
            browser_language,
            log_level: LogLevel::parse(&self.log_level).context("unsupported log level")?,
            log_html: self.log_html,
            disable_media: self.disable_media,
            prometheus_enabled: self.prometheus_enabled,
            prometheus_port,
            proxy,
        })
    }
}

/// Refuses a request that a web page made the operator's browser send.
///
/// There is no login, on purpose. But the settings name programs to run, and any
/// page can send a `text/plain` POST to this address without asking: that would
/// be remote code execution. A JSON content type makes the browser ask first,
/// and other programs send no `Origin`.
pub fn check_origin(headers: &HeaderMap) -> Result<()> {
    let get = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let content_type = get(header::CONTENT_TYPE.as_str()).unwrap_or_default();
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case("application/json") {
        bail!("Content-Type must be application/json");
    }
    let site = get("sec-fetch-site").unwrap_or_default();
    let mut allowed = matches!(site, "" | "same-origin" | "none");
    if let Some(origin) = headers.get(header::ORIGIN) {
        let host = origin
            .to_str()
            .ok()
            .and_then(|origin| origin.split_once("://"));
        let own = get(header::HOST.as_str()).unwrap_or_default();
        allowed &= host.is_some_and(|(_, host)| host.eq_ignore_ascii_case(own));
    }
    if !allowed {
        bail!("cross-origin request rejected");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> Settings {
        Settings::from(&Config::default())
    }

    #[test]
    fn everything_survives_the_round_trip() {
        let settings = Settings {
            browser_backend: "geckodriver".into(),
            browser_path: "/usr/bin/camoufox".into(),
            driver_path: "/usr/bin/geckodriver".into(),
            driver_cache_dir: "/var/cache".into(),
            driver_auto_download: false,
            startup_user_agent: "UA/1".into(),
            browser_timezone: "auto".into(),
            browser_language: "de-DE".into(),
            log_level: "debug".into(),
            log_html: true,
            disable_media: true,
            prometheus_enabled: true,
            proxy_url: "http://proxy:3128".into(),
            proxy_username: "user".into(),
            proxy_password: "  pass  ".into(),
            ..valid()
        };
        let config = settings.to_config().unwrap();
        assert_eq!(Settings::from(&config), settings);
        assert_eq!(config.proxy.unwrap().password, "  pass  ");
        assert_eq!(valid().to_config().unwrap(), Config::default());
    }

    #[test]
    fn the_names_the_page_uses() {
        let json = serde_json::to_value(valid()).unwrap();
        for name in json.as_object().unwrap().keys() {
            assert!(PAGE.contains(name), "the page does not know {name}");
        }
    }

    #[test]
    fn invalid_settings_are_refused() {
        type Change = fn(&mut Settings);
        let cases: [(Change, &str); 17] = [
            (|s| s.host = "  ".into(), "host is required"),
            (|s| s.port = 0, "port must be between"),
            (|s| s.port = -1, "port must be between"),
            (|s| s.port = 70_000, "port must be between"),
            (|s| s.prometheus_port = 0, "prometheus port must be between"),
            (|s| s.prometheus_port = 8191, "must differ"),
            (
                |s| s.chrome_for_testing_url = "http://x.test/".into(),
                "https",
            ),
            (|s| s.chrome_for_testing_url = "/relative".into(), "https"),
            (|s| s.browser_timezone = "Europe Berlin".into(), "timezone"),
            (|s| s.browser_timezone = "/etc/passwd".into(), "timezone"),
            (|s| s.browser_language = "german".into(), "language"),
            (|s| s.log_level = "chatty".into(), "log level"),
            (|s| s.browser_backend = "webkit".into(), "browser backend"),
            (|s| s.proxy_url = "proxy:3128".into(), "absolute URL"),
            (|s| s.proxy_url = "ftp://proxy:3128".into(), "scheme"),
            (|s| s.proxy_url = "http://proxy".into(), "host and port"),
            (
                |s| s.proxy_url = "http://u:secret@proxy".into(),
                "host and port",
            ),
        ];
        for (change, want) in cases {
            let mut settings = valid();
            change(&mut settings);
            let err = settings.to_config().unwrap_err().to_string();
            assert!(err.contains(want), "{err:?} does not mention {want:?}");
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn only_our_own_page_may_change_settings() {
        let json = "application/json";
        let own = "http://127.0.0.1:8191";
        for (content_type, origin, site, allowed) in [
            (json, "", "", true),
            ("application/json; charset=utf-8", "", "", true),
            (json, own, "same-origin", true),
            (json, "", "none", true),
            // These need no permission from us before they are sent.
            ("text/plain", "", "", false),
            ("application/x-www-form-urlencoded", "", "", false),
            ("multipart/form-data; boundary=x", "", "", false),
            ("", "", "", false),
            (json, "", "cross-site", false),
            (json, "", "same-site", false),
            (json, "http://evil.example", "", false),
            (json, "http://127.0.0.1:9999", "", false),
            (json, "null", "", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "127.0.0.1:8191".parse().unwrap());
            for (name, value) in [
                ("content-type", content_type),
                ("origin", origin),
                ("sec-fetch-site", site),
            ] {
                if !value.is_empty() {
                    headers.insert(name, value.parse().unwrap());
                }
            }
            let got = check_origin(&headers).is_ok();
            assert_eq!(got, allowed, "{content_type:?} {origin:?} {site:?}");
        }
    }
}
