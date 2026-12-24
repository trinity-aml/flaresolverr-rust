use std::collections::BTreeMap;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize};

use crate::ctx::Ctx;

/// What a backend needs to start a browser.
#[derive(Clone, Debug, Default)]
pub struct BrowserConfig {
    pub browser_path: String,
    pub driver_path: String,
    pub headless: bool,
    /// Only a value the operator configured. The user agent observed on an
    /// earlier browser must never get here: passing `--user-agent` marks the
    /// agent as overridden even when the value is the browser's own, and
    /// Cloudflare's managed challenge then loops.
    pub startup_user_agent: String,
    /// An IANA name like `Europe/Berlin`. Empty for that of the system.
    pub timezone: String,
    /// A tag like `de-DE`.
    pub language: Option<String>,
    pub log_html: bool,
    pub debug_logging: bool,
}

impl BrowserConfig {
    /// For the environment of the browser or its driver.
    pub fn envs(&self) -> Vec<(String, String)> {
        let mut envs = Vec::new();
        if !self.timezone.is_empty() {
            envs.push(("TZ".into(), self.timezone.clone()));
        }
        // Chrome takes the language of its interface from here, and `Intl` in a
        // page tells it. It should be the one that `navigator` tells.
        if let Some(language) = &self.language {
            envs.push(("LANGUAGE".into(), language.replace('-', "_")));
        }
        envs
    }
}

/// `null` in a request means "not set", as it does for every other client of
/// this API.
fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Proxy {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub url: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub username: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub password: String,
}

impl Proxy {
    pub fn is_set(&self) -> bool {
        !self.url.trim().is_empty()
    }

    pub fn has_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }
}

/// Neither the credentials nor a URL that may contain them reach a log.
impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy")
            .field("set", &self.is_set())
            .field("credentials", &self.has_credentials())
            .finish()
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn is_zero_float(value: &f64) -> bool {
    *value == 0.0
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cookie {
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(deserialize_with = "null_default")]
    pub value: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub domain: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub path: String,
    #[serde(
        skip_serializing_if = "is_zero_float",
        serialize_with = "whole_number",
        deserialize_with = "null_default"
    )]
    pub expires: f64,
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub size: i64,
    #[serde(
        rename = "httpOnly",
        skip_serializing_if = "is_false",
        deserialize_with = "null_default"
    )]
    pub http_only: bool,
    #[serde(skip_serializing_if = "is_false", deserialize_with = "null_default")]
    pub secure: bool,
    #[serde(skip_serializing_if = "is_false", deserialize_with = "null_default")]
    pub session: bool,
    #[serde(
        rename = "sameSite",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub same_site: String,
}

/// Cookie values are credentials, so they stay out of logs.
impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Writes `1799999999`, not `1799999999.0`: typed clients read `expires` into
/// an integer.
fn whole_number<S: serde::Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// The `solution` object of a `/v1` response.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Solution {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub status: i64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub response: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<Cookie>,
    #[serde(rename = "userAgent", skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub screenshot: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub turnstile_token: String,
}

/// A Turnstile widget to solve on its own.
#[derive(Clone, Debug, Default)]
pub struct Widget {
    pub sitekey: String,
    pub action: String,
    pub cdata: String,
    /// Another address of the widget's script, for tests.
    pub api: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub url: String,
    pub post: bool,
    pub post_data: String,
    pub cookies: Vec<Cookie>,
    pub max_timeout_ms: i64,
    pub return_only_cookies: bool,
    pub return_screenshot: bool,
    pub wait_in_seconds: i64,
    pub disable_media: bool,
    pub tabs_till_verify: Option<i64>,
    pub log_html: bool,
    /// Solve this at the address instead of visiting it.
    pub widget: Option<Widget>,
}

#[derive(Clone, Debug, Default)]
pub struct Resolved {
    pub solution: Solution,
    pub message: String,
}

/// The status and headers of the page's main document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentResponse {
    pub url: String,
    pub status: i64,
    pub headers: BTreeMap<String, String>,
}

/// One running browser. Calls are serialised inside the implementation.
#[async_trait]
pub trait Client: Send + Sync {
    async fn user_agent(&self, ctx: &Ctx) -> Result<String>;

    /// Applies `req.max_timeout_ms` itself, on top of `ctx`.
    async fn resolve(&self, ctx: &Ctx, req: Request) -> Result<Resolved>;

    /// Idempotent. Waits for a resolve that is still running.
    async fn close(&self);
}
