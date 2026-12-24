use std::{io, net::TcpListener, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    browser::{
        common::{cookie_path, first_non_empty},
        scripts,
        types::Cookie,
    },
    json::from_browser,
};

/// The last resort for one command, not its operative deadline: that is the
/// request's `maxTimeout`, which cancels the command from outside. It must stay
/// well above any `maxTimeout` a client sets. At 30 seconds it cut solves short
/// on a loaded machine.
pub const COMMAND_BACKSTOP: Duration = Duration::from_secs(5 * 60);

/// An error reply of the driver. The code tells an expected outcome ("no such
/// element") from a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DriverError {}

impl DriverError {
    pub fn has_code(err: &anyhow::Error, codes: &[&str]) -> bool {
        err.downcast_ref::<DriverError>()
            .is_some_and(|err| codes.contains(&err.code.as_str()))
    }
}

/// A session on one driver process. The driver handles one command at a time,
/// and so do the callers.
pub struct Session {
    http: reqwest::Client,
    base_url: String,
    /// Names the driver in errors that carry no message of their own.
    driver: &'static str,
    id: String,
}

impl Session {
    pub fn new(driver: &'static str, port: u16) -> Result<Session> {
        let http = reqwest::Client::builder()
            // The driver is on this machine, whatever HTTP_PROXY says.
            .no_proxy()
            .timeout(COMMAND_BACKSTOP)
            .build()?;
        Ok(Session {
            http,
            base_url: format!("http://127.0.0.1:{port}"),
            driver,
            id: String::new(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_open(&self) -> bool {
        !self.id.is_empty()
    }

    /// Sends a command and unwraps its `{"value": …}` envelope.
    pub async fn command(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base_url))
            // geckodriver refuses a POST without it.
            .header("Content-Type", "application/json");
        if let Some(payload) = payload {
            request = request.body(serde_json::to_vec(payload)?);
        }
        let response = request.send().await?;
        let status = response.status();
        let data = response.bytes().await?;
        let failed = status.is_client_error() || status.is_server_error();

        let mut reply: Value = match from_browser(&data) {
            Ok(reply) => reply,
            Err(_) if data.is_empty() => Value::Null,
            Err(_) if failed => bail!(
                "{} http {}: {}",
                self.driver,
                status.as_u16(),
                String::from_utf8_lossy(&data).trim()
            ),
            Err(err) => return Err(err).context(format!("read {} reply", self.driver)),
        };
        let value = reply.get_mut("value").map(Value::take).unwrap_or_default();
        if !failed {
            return Ok(value);
        }

        let field = |name: &str| value[name].as_str().unwrap_or_default().trim().to_string();
        let (code, mut message) = (field("error"), field("message"));
        if message.is_empty() {
            message = format!("{} http {}", self.driver, status.as_u16());
            // Firefox reports a missing shadow root with an empty message.
            if !code.is_empty() {
                message = format!("{message}: {code}");
            }
        }
        Err(DriverError { code, message }.into())
    }

    /// The path of an endpoint of this session.
    fn path(&self, path: &str) -> String {
        format!("/session/{}{path}", self.id)
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let value = self.command(Method::GET, &self.path(path), None).await?;
        serde_json::from_value(value)
            .with_context(|| format!("unexpected {} reply to {path}", self.driver))
    }

    pub async fn post(&self, path: &str, payload: Value) -> Result<Value> {
        self.command(Method::POST, &self.path(path), Some(&payload))
            .await
    }

    /// Asks for a session with these capabilities and returns the ones the
    /// driver granted.
    pub async fn create(&mut self, capabilities: &Value) -> Result<Value> {
        let payload = json!({"capabilities": {"alwaysMatch": capabilities}});
        let mut value = self
            .command(Method::POST, "/session", Some(&payload))
            .await?;
        match value["sessionId"].as_str() {
            Some(id) if !id.trim().is_empty() => self.id = id.to_string(),
            _ => bail!("{} returned an empty session id", self.driver),
        }
        Ok(value["capabilities"].take())
    }

    /// Ends the session, which makes the driver close the browser. Returns
    /// whether the driver confirmed it. Bound the call: a wedged driver would
    /// hold up the teardown.
    pub async fn delete(&mut self) -> bool {
        if !self.is_open() {
            return true;
        }
        let path = self.path("");
        self.id.clear();
        self.command(Method::DELETE, &path, None).await.is_ok()
    }

    /// Whether the driver accepts commands.
    pub async fn status(&self) -> Result<()> {
        self.command(Method::GET, "/status", None).await.map(drop)
    }

    /// The value of a JavaScript expression.
    pub async fn evaluate<T: DeserializeOwned>(&self, expression: &str) -> Result<T> {
        let expression = expression.trim().trim_end_matches(';');
        let payload = json!({"script": format!("return ({expression})"), "args": []});
        let value = self.post("/execute/sync", payload).await?;
        serde_json::from_value(value)
            .with_context(|| format!("unexpected value of a script from {}", self.driver))
    }

    pub async fn title(&self) -> Result<String> {
        self.get("/title").await
    }

    pub async fn url(&self) -> Result<String> {
        self.get("/url").await
    }

    /// A PNG of the viewport in base64.
    pub async fn screenshot(&self) -> Result<String> {
        self.get("/screenshot").await
    }

    pub async fn html(&self) -> Result<String> {
        self.evaluate(scripts::DOCUMENT_HTML).await
    }

    pub async fn user_agent(&self) -> Result<String> {
        self.evaluate("navigator.userAgent").await
    }

    pub async fn selector_exists(&self, selector: &str) -> Result<bool> {
        self.evaluate(&scripts::selector_exists(selector)).await
    }

    pub async fn navigate(&self, url: &str) -> Result<()> {
        self.post("/url", json!({"url": url})).await.map(drop)
    }

    /// Limits how long the driver works on a navigation. It does one command at
    /// a time, so one that the request has given up on would block the next.
    pub async fn set_page_load_timeout(&self, limit: Duration) -> Result<()> {
        let limit = limit.as_millis() as u64;
        self.post("/timeouts", json!({"pageLoad": limit}))
            .await
            .map(drop)
    }

    /// Goes back to the top of the main window and closes every other one.
    ///
    /// We only ever use one window, so the others were opened by pages. Each
    /// keeps its document and therefore its renderer alive: a session that
    /// solved challenges for an hour had seven such tabs at 230 MB each.
    pub async fn tidy(&self) -> Result<()> {
        self.switch_to_default_content().await?;
        let handles: Vec<String> = self.get("/window/handles").await?;
        if handles.len() < 2 {
            return Ok(());
        }
        let current: String = self.get("/window").await.unwrap_or_default();
        let keep = handles
            .iter()
            .find(|h| **h == current)
            .unwrap_or(&handles[0]);
        let mut closed = 0;
        for handle in handles.iter().filter(|handle| *handle != keep) {
            // It may have closed by itself meanwhile.
            if self.switch_to_window(handle).await.is_ok() {
                closed += usize::from(self.close_window().await.is_ok());
            }
        }
        // After closing a window the session has no current one.
        self.switch_to_window(keep).await?;
        tracing::info!(closed, "closed windows that pages opened");
        Ok(())
    }

    async fn switch_to_window(&self, handle: &str) -> Result<()> {
        self.post("/window", json!({"handle": handle}))
            .await
            .map(drop)
    }

    async fn close_window(&self) -> Result<()> {
        let path = self.path("/window");
        self.command(Method::DELETE, &path, None).await.map(drop)
    }

    /// The cookies of the current page. On a `data:` page there are none, so
    /// navigate and let the page settle first.
    pub async fn cookies(&self) -> Result<Vec<Cookie>> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Entry {
            name: String,
            value: String,
            domain: Option<String>,
            path: Option<String>,
            #[serde(rename = "httpOnly")]
            http_only: bool,
            secure: bool,
            #[serde(rename = "sameSite")]
            same_site: Option<String>,
            expiry: Option<f64>,
        }
        let entries: Vec<Entry> = self.get("/cookie").await?;
        let cookies = entries.into_iter().map(|entry| Cookie {
            name: entry.name,
            value: entry.value,
            domain: entry.domain.unwrap_or_default(),
            path: entry.path.unwrap_or_default(),
            http_only: entry.http_only,
            secure: entry.secure,
            same_site: entry.same_site.unwrap_or_default(),
            expires: entry.expiry.unwrap_or_default(),
            ..Cookie::default()
        });
        Ok(cookies.collect())
    }

    /// Sets cookies for the page at `url`, which must be the current one.
    pub async fn set_cookies(&self, url: &str, cookies: &[Cookie]) -> Result<()> {
        let url = Url::parse(url)?;
        let host = url.host_str().unwrap_or_default();
        for cookie in cookies.iter().filter(|cookie| !cookie.name.is_empty()) {
            let mut payload = Map::new();
            payload.insert("name".into(), cookie.name.as_str().into());
            payload.insert("value".into(), cookie.value.as_str().into());
            payload.insert("path".into(), cookie_path(&cookie.path).into());
            payload.insert(
                "domain".into(),
                first_non_empty(&[&cookie.domain, host]).into(),
            );
            payload.insert(
                "secure".into(),
                (cookie.secure || url.scheme() == "https").into(),
            );
            payload.insert("httpOnly".into(), cookie.http_only.into());
            if !cookie.same_site.trim().is_empty() {
                payload.insert("sameSite".into(), cookie.same_site.as_str().into());
            }
            if cookie.expires > 0.0 {
                payload.insert("expiry".into(), (cookie.expires as i64).into());
            }
            self.post("/cookie", json!({"cookie": payload}))
                .await
                .map_err(|err| anyhow!("cookie {:?}: {err:#}", cookie.name))?;
        }
        Ok(())
    }
}

/// A port nobody listens on, for a driver to bind.
pub fn free_local_port() -> io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

#[cfg(test)]
pub mod testing {
    use std::sync::{Arc, Mutex};

    use axum::{
        Router,
        body::Bytes,
        http::{Method, StatusCode, Uri, header::CONTENT_TYPE},
    };

    use super::*;

    #[derive(Clone, Debug)]
    pub struct Recorded {
        /// Like `POST /session/S/url`.
        pub call: String,
        pub body: Value,
    }

    pub type Log = Arc<Mutex<Vec<Recorded>>>;

    /// A session `S` on a fake driver. `reply` returns the HTTP status and the
    /// JSON for the `value` field.
    pub async fn fake_session<F>(reply: F) -> (Session, Log)
    where
        F: Fn(&Recorded) -> (u16, String) + Clone + Send + Sync + 'static,
    {
        let log = Log::default();
        let seen = log.clone();
        let app = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| async move {
            let recorded = Recorded {
                call: format!("{method} {}", uri.path()),
                body: serde_json::from_slice(&body).unwrap_or_default(),
            };
            let (status, value) = reply(&recorded);
            seen.lock().unwrap().push(recorded);
            (
                StatusCode::from_u16(status).unwrap(),
                [(CONTENT_TYPE, "application/json")],
                format!(r#"{{"value":{value}}}"#),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut session = Session::new("testdriver", port).unwrap();
        session.id = "S".into();
        (session, log)
    }

    pub async fn answering(status: u16, value: &'static str) -> (Session, Log) {
        fake_session(move |_| (status, value.to_string())).await
    }

    pub fn calls(log: &Log) -> Vec<String> {
        log.lock().unwrap().iter().map(|r| r.call.clone()).collect()
    }

    pub fn body(log: &Log, at: usize) -> Value {
        log.lock().unwrap()[at].body.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};
    use crate::ctx::{Ctx, is_deadline};

    #[tokio::test]
    async fn a_reply_is_unwrapped() {
        let (session, log) = answering(200, r#""hello \ud83d""#).await;
        let value = session.command(Method::GET, "/x", None).await.unwrap();
        assert_eq!(value, "hello \u{fffd}");
        assert_eq!(calls(&log), ["GET /x"]);
    }

    #[tokio::test]
    async fn a_driver_error_keeps_its_message_and_code() {
        for (value, code, message) in [
            (
                r#"{"error":"invalid selector","message":"selector is not valid"}"#,
                "invalid selector",
                "selector is not valid",
            ),
            (
                r#"{"error":"no such shadow root","message":""}"#,
                "no such shadow root",
                "testdriver http 500: no such shadow root",
            ),
            ("{}", "", "testdriver http 500"),
            ("null", "", "testdriver http 500"),
        ] {
            let (session, _) = answering(500, value).await;
            let err = session.command(Method::GET, "/x", None).await.unwrap_err();
            assert_eq!(err.to_string(), message);
            assert!(DriverError::has_code(&err, &["other", code]), "{value}");
            assert!(!DriverError::has_code(&err, &["other"]));
        }
    }

    #[tokio::test]
    async fn the_deadline_of_the_request_cancels_a_command() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let session = Session::new("testdriver", port).unwrap();
        let ctx = Ctx::background().with_timeout(Duration::from_millis(50));
        let err = ctx.run(session.status()).await.unwrap_err();
        assert!(is_deadline(&err.into()));
        // Three times the largest budget known to be in use.
        assert!(COMMAND_BACKSTOP >= Duration::from_secs(270));
    }

    #[tokio::test]
    async fn expressions_are_wrapped() {
        let (session, log) = answering(200, r#""Example""#).await;
        let title: String = session.evaluate(" document.title; ").await.unwrap();
        assert_eq!(title, "Example");
        assert_eq!(calls(&log), ["POST /session/S/execute/sync"]);
        assert_eq!(
            body(&log, 0),
            json!({"script": "return (document.title)", "args": []})
        );
        assert!(session.evaluate::<bool>("1").await.is_err());
    }

    #[tokio::test]
    async fn selectors_are_quoted_into_the_script() {
        let (session, log) = answering(200, "false").await;
        assert!(!session.selector_exists(r#"div[data-x="1"]"#).await.unwrap());
        let body = body(&log, 0);
        let script = body["script"].as_str().unwrap();
        assert!(
            script.contains(r#"document.querySelector("div[data-x=\"1\"]")"#),
            "{script}"
        );
    }

    #[tokio::test]
    async fn cookies_are_read() {
        let (session, _) = answering(
            200,
            r#"[{"name":"cf","value":"v","domain":".x.com","path":"/","httpOnly":true,"secure":true,"sameSite":"Lax","expiry":1893456000},{"name":"s","value":""}]"#,
        )
        .await;
        let cookies = session.cookies().await.unwrap();
        assert_eq!(
            serde_json::to_string(&cookies).unwrap(),
            r#"[{"name":"cf","value":"v","domain":".x.com","path":"/","expires":1893456000,"httpOnly":true,"secure":true,"sameSite":"Lax"},{"name":"s","value":""}]"#
        );
    }

    #[tokio::test]
    async fn cookies_are_written() {
        let (session, log) = answering(200, "null").await;
        let cookie = |name: &str, value: &str| Cookie {
            name: name.into(),
            value: value.into(),
            ..Cookie::default()
        };
        let explicit = Cookie {
            path: "/sub".into(),
            domain: "other.example".into(),
            same_site: "Strict".into(),
            expires: 123.9,
            ..cookie("b", "2")
        };
        let cookies = [cookie("a", "1"), cookie("", "skipped"), explicit];
        session
            .set_cookies("https://target.example/path", &cookies)
            .await
            .unwrap();
        assert_eq!(calls(&log).len(), 2);
        assert_eq!(
            body(&log, 0)["cookie"],
            json!({"name": "a", "value": "1", "path": "/", "domain": "target.example", "secure": true, "httpOnly": false})
        );
        assert_eq!(
            body(&log, 1)["cookie"],
            json!({"name": "b", "value": "2", "path": "/sub", "domain": "other.example", "secure": true, "httpOnly": false, "sameSite": "Strict", "expiry": 123})
        );
    }

    #[tokio::test]
    async fn a_session_is_created_and_deleted_once() {
        let (mut session, log) = answering(
            200,
            r#"{"sessionId":"new","capabilities":{"browserName":"x"}}"#,
        )
        .await;
        let granted = session.create(&json!({"a": 1})).await.unwrap();
        assert_eq!(granted, json!({"browserName": "x"}));
        assert_eq!(
            body(&log, 0),
            json!({"capabilities": {"alwaysMatch": {"a": 1}}})
        );
        assert!(session.delete().await);
        assert!(!session.is_open());
        assert!(session.delete().await);
        assert_eq!(calls(&log), ["POST /session", "DELETE /session/new"]);
    }

    #[tokio::test]
    async fn an_unconfirmed_delete_is_reported() {
        let (mut session, _) = answering(500, "null").await;
        assert!(!session.delete().await);
        let (mut session, _) = answering(200, "{}").await;
        assert!(session.create(&json!({})).await.is_err());
    }

    #[tokio::test]
    async fn commands_use_the_right_endpoints() {
        let (session, log) = answering(200, "null").await;
        session.navigate("https://example.com/x").await.unwrap();
        session
            .set_page_load_timeout(Duration::from_millis(1500))
            .await
            .unwrap();
        session.status().await.unwrap();
        assert_eq!(
            calls(&log),
            [
                "POST /session/S/url",
                "POST /session/S/timeouts",
                "GET /status"
            ]
        );
        assert_eq!(body(&log, 0), json!({"url": "https://example.com/x"}));
        assert_eq!(body(&log, 1), json!({"pageLoad": 1500}));
    }

    #[tokio::test]
    async fn windows_that_a_page_opened_are_closed() {
        let (session, log) = fake_session(|recorded| match recorded.call.as_str() {
            "GET /session/S/window/handles" => (200, r#"["stray","main","gone"]"#.into()),
            "GET /session/S/window" => (200, r#""main""#.into()),
            _ if recorded.body == json!({"handle": "gone"}) => {
                (404, r#"{"error":"no such window","message":"gone"}"#.into())
            }
            _ => (200, "null".into()),
        })
        .await;
        session.tidy().await.unwrap();
        let steps: Vec<String> = log.lock().unwrap()[3..]
            .iter()
            .map(|r| format!("{} {}", r.call, r.body["handle"]))
            .collect();
        assert_eq!(
            steps,
            [
                r#"POST /session/S/window "stray""#,
                "DELETE /session/S/window null",
                r#"POST /session/S/window "gone""#,
                // Without this the session has no window at all.
                r#"POST /session/S/window "main""#,
            ]
        );
        assert_eq!(calls(&log)[0], "POST /session/S/frame");
    }

    #[tokio::test]
    async fn a_single_window_is_left_alone() {
        let (session, log) = answering(200, r#"["main"]"#).await;
        session.tidy().await.unwrap();
        assert_eq!(
            calls(&log),
            ["POST /session/S/frame", "GET /session/S/window/handles"]
        );
    }

    #[test]
    fn a_free_port_can_be_bound() {
        assert!(TcpListener::bind(("127.0.0.1", free_local_port().unwrap())).is_ok());
    }
}
