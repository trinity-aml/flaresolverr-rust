//! The requests and responses of `/v1`.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::browser::{Cookie, Proxy, Solution};

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// `60000.0` is an integer to many JSON writers.
fn whole<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    let number: Option<f64> = Option::deserialize(deserializer)?;
    match number {
        Some(number) if number.fract() != 0.0 => {
            Err(serde::de::Error::custom("expected a whole number"))
        }
        number => Ok(number.map(|number| number as i64)),
    }
}

fn whole_default<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    Ok(whole(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct V1Request {
    #[serde(deserialize_with = "null_default")]
    pub cmd: String,
    #[serde(deserialize_with = "null_default")]
    pub url: String,
    #[serde(deserialize_with = "null_default")]
    pub post_data: String,
    #[serde(deserialize_with = "null_default")]
    pub session: String,
    #[serde(rename = "session_ttl_minutes", deserialize_with = "whole_default")]
    pub session_ttl_minutes: i64,
    #[serde(deserialize_with = "whole_default")]
    pub max_timeout: i64,
    #[serde(deserialize_with = "null_default")]
    pub cookies: Vec<Cookie>,
    pub proxy: Option<Proxy>,
    #[serde(deserialize_with = "null_default")]
    pub return_only_cookies: bool,
    #[serde(deserialize_with = "null_default")]
    pub return_screenshot: bool,
    #[serde(deserialize_with = "whole_default")]
    pub wait_in_seconds: i64,
    pub disable_media: Option<bool>,
    #[serde(rename = "tabs_till_verify", deserialize_with = "whole")]
    pub tabs_till_verify: Option<i64>,

    // Ours, not FlareSolverr's.
    /// Start with the cookies of a challenge that was solved before.
    #[serde(deserialize_with = "null_default")]
    pub use_cache: bool,
    /// The widget of `turnstile.solve`.
    #[serde(alias = "siteKey", deserialize_with = "null_default")]
    pub sitekey: String,
    #[serde(deserialize_with = "null_default")]
    pub action: String,
    #[serde(alias = "cData", deserialize_with = "null_default")]
    pub cdata: String,

    // Removed from FlareSolverr; they only produce a warning.
    pub headers: Option<Value>,
    pub user_agent: Option<Value>,
    pub download: Option<Value>,
    pub return_raw_html: Option<Value>,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Response {
    pub status: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session: String,
    /// Only `sessions.list` has it, and then even when it is empty: clients
    /// index into it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "is_zero")]
    pub start_timestamp: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub end_timestamp: i64,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solution: Option<Solution>,
}

/// Reads the first JSON value of a body and ignores what follows. `null` is an
/// empty request.
pub fn parse_request(body: &[u8]) -> Option<V1Request> {
    let body = String::from_utf8_lossy(body);
    // serde would take a list for the fields in their order.
    if body.trim_start().starts_with('[') {
        return None;
    }
    let mut values = serde_json::Deserializer::from_str(&body).into_iter::<Option<V1Request>>();
    Some(values.next()?.ok()?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_full_request() {
        let body = json!({
            "cmd": "request.post", "url": "https://x.test/", "postData": "a=1",
            "session": "s", "session_ttl_minutes": 5, "maxTimeout": 60000.0,
            "cookies": [{"name": "a", "value": "b"}], "proxy": {"url": "http://p:1"},
            "returnOnlyCookies": true, "returnScreenshot": true, "waitInSeconds": 3,
            "disableMedia": false, "tabs_till_verify": 2, "unknown": {}, "headers": {},
        });
        let request = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(
            (request.cmd.as_str(), request.post_data.as_str()),
            ("request.post", "a=1")
        );
        assert_eq!(
            (request.session_ttl_minutes, request.max_timeout),
            (5, 60000)
        );
        assert_eq!(
            (request.wait_in_seconds, request.tabs_till_verify),
            (3, Some(2))
        );
        assert_eq!(request.cookies[0].name, "a");
        assert_eq!(request.proxy.unwrap().url, "http://p:1");
        assert!(request.return_only_cookies && request.return_screenshot);
        assert_eq!(request.disable_media, Some(false));
        assert!(request.headers.is_some());
    }

    #[test]
    fn forgiving_where_go_was_and_strict_where_it_was() {
        let nulls =
            br#"{"cmd":"x","session":null,"maxTimeout":null,"cookies":null,"proxy":null} trailing"#;
        let request = parse_request(nulls).unwrap();
        assert_eq!((request.cmd.as_str(), request.max_timeout), ("x", 0));
        assert_eq!(parse_request(b"null").unwrap().cmd, "");
        assert_eq!(
            parse_request(b"{\"cmd\":\"\xff\"}").unwrap().cmd,
            "\u{fffd}"
        );
        for bad in [
            &b""[..],
            b"{\"cmd\":",
            b"[]",
            b"{\"maxTimeout\":\"many\"}",
            b"{\"maxTimeout\":1.5}",
        ] {
            assert!(
                parse_request(bad).is_none(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn empty_fields_are_left_out_of_a_response() {
        let response = V1Response {
            status: "ok",
            ..V1Response::default()
        };
        let text = serde_json::to_string(&response).unwrap();
        assert_eq!(text, r#"{"status":"ok","message":""}"#);
    }
}
