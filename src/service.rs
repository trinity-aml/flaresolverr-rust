//! The commands of `/v1`.

use std::{
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use tokio_util::task::TaskTracker;
use url::Url;

use crate::{
    api::{V1Request, V1Response},
    browser::{
        Client, Proxy, Request, Resolved, Solution, Widget, client::Closed, factory::Factory,
    },
    buildinfo::VERSION,
    clearance::{Clearance, Clearances},
    config::{Config, choose_proxy},
    ctx::{Ctx, is_deadline},
    forward::Clients,
    sessions::{NO_SESSION, Sessions},
};

const SOLVE_TURNSTILE: &str = "turnstile.solve";
const MESSAGE_CACHED: &str = "Cookies from the cache.";

const DEFAULT_TIMEOUT_MS: i64 = 60_000;

/// What may pass between a deadline and the moment we see it.
const TIMEOUT_SLACK: Duration = Duration::from_secs(2);

pub struct Service {
    config: RwLock<Arc<Config>>,
    factory: Arc<dyn Factory>,
    sessions: Sessions,
    /// The user agent of the first browser, for `/`. Only for show: see
    /// [`crate::browser::BrowserConfig::startup_user_agent`].
    user_agent: Mutex<String>,
    /// Browsers of single requests that are still closing.
    closing: TaskTracker,
    pub(crate) clearances: Clearances,
    pub(crate) clients: Clients,
}

impl Service {
    pub fn new(config: Config, factory: Arc<dyn Factory>) -> Service {
        Service {
            config: RwLock::new(Arc::new(config)),
            sessions: Sessions::new(factory.clone()),
            factory,
            user_agent: Mutex::default(),
            closing: TaskTracker::new(),
            clearances: Clearances::default(),
            clients: Clients::default(),
        }
    }

    pub fn config(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    /// Ends every session: their browsers have the old settings.
    pub async fn apply_config(&self, config: Config) {
        *self.config.write().unwrap() = Arc::new(config);
        self.sessions.destroy_all().await;
        self.user_agent.lock().unwrap().clear();
        // Another browser would have another user agent.
        self.clearances.clear();
    }

    pub fn user_agent(&self) -> String {
        self.user_agent.lock().unwrap().clone()
    }

    /// Waits until every browser is closed.
    pub async fn close(&self) {
        self.sessions.destroy_all().await;
        self.closing.close();
        self.closing.wait().await;
    }

    /// Runs a command; also returns the HTTP status.
    ///
    /// Call it from a task of its own and cancel it through `ctx`. Dropping the
    /// future would leave a browser without its cleanup.
    pub async fn run(&self, ctx: &Ctx, request: &V1Request) -> (u16, V1Response) {
        let start_timestamp = unix_millis();
        let (status, mut response) = match self.command(ctx, request).await {
            Ok(response) => (200, response),
            Err(err) => {
                tracing::error!(err = format!("{err:#}"), "request failed");
                let message = format!("Error: {err:#}");
                let response = V1Response {
                    status: "error",
                    message,
                    ..V1Response::default()
                };
                (500, response)
            }
        };
        response.start_timestamp = start_timestamp;
        response.end_timestamp = unix_millis();
        response.version = VERSION;
        (status, response)
    }

    async fn command(&self, ctx: &Ctx, request: &V1Request) -> Result<V1Response> {
        let ok = |message: &str| V1Response {
            status: "ok",
            message: message.into(),
            ..V1Response::default()
        };
        for (name, value) in [
            ("headers", &request.headers),
            ("userAgent", &request.user_agent),
        ] {
            warn_removed(name, value.is_some());
        }
        match request.cmd.as_str() {
            "" => bail!("Request parameter 'cmd' is mandatory."),
            "sessions.create" => {
                let config = self.config();
                let proxy = choose_proxy(request.proxy.as_ref(), config.proxy.as_ref());
                let created = self.sessions.create(ctx, &config, &request.session, proxy);
                let (session, fresh) = created.await?;
                let mut response = ok("Session already exists.");
                if fresh {
                    response = ok("Session created successfully.");
                    self.remember_user_agent(ctx, &*session.browser().await?)
                        .await;
                }
                response.session = session.id.clone();
                Ok(response)
            }
            "sessions.list" => {
                let mut response = ok("");
                response.sessions = Some(self.sessions.ids());
                Ok(response)
            }
            "sessions.destroy" => match self.sessions.destroy(&request.session).await {
                true => Ok(ok("The session has been removed.")),
                false => bail!(NO_SESSION),
            },
            "request.get" | "request.post" | SOLVE_TURNSTILE => {
                validate(request)?;
                let resolved = self.resolve(ctx, request).await?;
                let mut response = ok(&resolved.message);
                response.solution = Some(resolved.solution);
                Ok(response)
            }
            other => bail!("Request parameter 'cmd' = '{other}' is invalid."),
        }
    }

    async fn resolve(&self, ctx: &Ctx, request: &V1Request) -> Result<Resolved> {
        let config = self.config();
        let mut proxy = choose_proxy(request.proxy.as_ref(), config.proxy.as_ref());
        let widget = (request.cmd == SOLVE_TURNSTILE).then(|| Widget {
            sitekey: request.sitekey.trim().into(),
            action: request.action.clone(),
            cdata: request.cdata.clone(),
            api: None,
        });
        // A session has cookies of its own.
        let known = match request.use_cache && request.session.is_empty() {
            true => self.clearances.get(&request.url, proxy.as_ref()),
            false => None,
        };
        let mut cookies = request.cookies.clone();
        if let Some(known) = known {
            if wants_only_cookies(request) {
                return Ok(from_cache(request, &known));
            }
            let missing = |name: &str| !request.cookies.iter().any(|own| own.name == name);
            let known = known.cookies.iter().filter(|own| missing(&own.name));
            cookies.extend(known.cloned());
        }
        let page = Request {
            url: request.url.clone(),
            post: request.cmd == "request.post",
            post_data: request.post_data.clone(),
            cookies,
            max_timeout_ms: match request.max_timeout {
                1.. => request.max_timeout,
                _ => DEFAULT_TIMEOUT_MS,
            },
            return_only_cookies: request.return_only_cookies,
            return_screenshot: request.return_screenshot,
            wait_in_seconds: request.wait_in_seconds,
            disable_media: request.disable_media.unwrap_or(config.disable_media),
            tabs_till_verify: request.tabs_till_verify,
            log_html: config.log_html,
            widget,
        };
        let max_timeout_ms = page.max_timeout_ms;

        let started;
        let resolved = if request.session.is_empty() {
            let created = self.factory.create(ctx, &config, proxy.as_ref()).await;
            let browser = created.context("create ephemeral browser")?;
            started = Instant::now();
            let resolved = browser.resolve(ctx, page).await;
            // The answer need not wait for this.
            self.closing.spawn(async move { browser.close().await });
            resolved
        } else {
            let minutes = u64::try_from(request.session_ttl_minutes).unwrap_or(0);
            let ttl = Duration::from_secs(minutes.saturating_mul(60));
            let session = self
                .sessions
                .get(ctx, &config, &request.session, proxy, ttl);
            let session = session.await?;
            // The one it was started with, whatever this request says.
            proxy = session.proxy.clone();
            let browser = session.browser().await?;
            started = Instant::now();
            browser.resolve(ctx, page).await
        };
        match resolved {
            Ok(resolved) => {
                self.store_user_agent(&resolved.solution.user_agent);
                self.clearances
                    .store(&request.url, proxy.as_ref(), &resolved.solution);
                Ok(resolved)
            }
            Err(err) if err.is::<Closed>() => bail!(NO_SESSION),
            Err(err) if is_deadline(&err) => {
                bail!(timeout_message(max_timeout_ms, started.elapsed()))
            }
            Err(err) => {
                let reason = format!("{err:#}").replace('\n', "\\n").replace('\r', "");
                Err(anyhow!("Error solving the challenge. {reason}"))
            }
        }
    }

    /// Has a browser pass the challenge at `url`, for a request that does not
    /// come from one. `stale` is what the site no longer accepts.
    pub(crate) async fn clear(
        &self,
        ctx: &Ctx,
        url: &Url,
        proxy: Option<&Proxy>,
        stale: Option<&Arc<Clearance>>,
    ) -> Result<Arc<Clearance>> {
        let find = || {
            let known = self.clearances.get(url.as_str(), proxy);
            known.filter(|known| !stale.is_some_and(|stale| Arc::ptr_eq(stale, known)))
        };
        let _turn = ctx.run(self.clearances.turn(url.as_str(), proxy)).await?;
        if let Some(known) = find() {
            return Ok(known);
        }
        let visit = V1Request {
            cmd: "request.get".into(),
            url: url.to_string(),
            proxy: proxy.cloned(),
            return_only_cookies: true,
            ..V1Request::default()
        };
        self.resolve(ctx, &visit).await?;
        find().context(
            "The browser got in, but the site gave it no clearance cookie. Use request.get instead.",
        )
    }

    fn store_user_agent(&self, value: &str) {
        let mut user_agent = self.user_agent.lock().unwrap();
        if user_agent.is_empty() {
            *user_agent = value.trim().to_string();
        }
    }

    async fn remember_user_agent(&self, ctx: &Ctx, browser: &dyn Client) {
        if self.user_agent().is_empty() {
            match browser.user_agent(ctx).await {
                Ok(user_agent) => self.store_user_agent(&user_agent),
                Err(err) => {
                    tracing::debug!(err = format!("{err:#}"), "read browser user agent failed");
                }
            }
        }
    }
}

fn unix_millis() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_millis() as i64
}

fn warn_removed(name: &str, present: bool) {
    if present {
        tracing::warn!("request parameter '{name}' was removed in FlareSolverr v2");
    }
}

/// Whether the cache can answer without a browser.
fn wants_only_cookies(request: &V1Request) -> bool {
    request.cmd == "request.get"
        && request.return_only_cookies
        && !request.return_screenshot
        && request.tabs_till_verify.is_none()
}

fn from_cache(request: &V1Request, known: &Clearance) -> Resolved {
    Resolved {
        solution: Solution {
            url: request.url.clone(),
            status: 200,
            user_agent: known.user_agent.clone(),
            cookies: known.cookies.clone(),
            ..Solution::default()
        },
        message: MESSAGE_CACHED.into(),
    }
}

fn validate(request: &V1Request) -> Result<()> {
    if request.url.is_empty() {
        bail!(
            "Request parameter 'url' is mandatory in '{}' command.",
            request.cmd
        );
    }
    // A browser also opens file:// and chrome://, and the answer would contain
    // what is there.
    let url = Url::parse(&request.url).ok();
    if !url.is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()) {
        bail!("Request parameter 'url' must be an absolute http or https URL.");
    }
    if request.cmd == SOLVE_TURNSTILE && request.sitekey.trim().is_empty() {
        bail!("Request parameter 'sitekey' is mandatory in '{SOLVE_TURNSTILE}' command.");
    }
    if request.cmd == "request.get" && !request.post_data.is_empty() {
        bail!("Cannot use 'postBody' when sending a GET request.");
    }
    if request.cmd == "request.post" && request.post_data.is_empty() {
        bail!("Request parameter 'postData' is mandatory in 'request.post' command.");
    }
    warn_removed("download", request.download.is_some());
    warn_removed("returnRawHtml", request.return_raw_html.is_some());
    Ok(())
}

/// Names the deadline that passed. The first message is FlareSolverr's own, and
/// clients look for it. It would mislead when something else, like a command to
/// the driver, gave up long before `maxTimeout`.
fn timeout_message(max_timeout_ms: i64, elapsed: Duration) -> String {
    let budget = Duration::from_millis(max_timeout_ms.max(1) as u64);
    let seconds = budget.as_secs_f64();
    if elapsed + TIMEOUT_SLACK >= budget {
        return format!("Error solving the challenge. Timeout after {seconds} seconds.");
    }
    format!(
        "Error solving the challenge. The browser stopped responding after {:.1} seconds, well inside the {seconds}-second maxTimeout.",
        elapsed.as_secs_f64()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{browser::Cookie, metrics, sessions::testing::FakeFactory};

    fn service(config: Config, factory: FakeFactory) -> (Service, Arc<FakeFactory>) {
        let factory = Arc::new(factory);
        (Service::new(config, factory.clone()), factory)
    }

    fn request(json: serde_json::Value) -> V1Request {
        serde_json::from_value(json).unwrap()
    }

    async fn run(service: &Service, json: serde_json::Value) -> (u16, V1Response) {
        service.run(&Ctx::background(), &request(json)).await
    }

    use serde_json::json;

    #[test]
    fn the_message_names_the_deadline_that_passed() {
        let message =
            |budget: i64, elapsed: f64| timeout_message(budget, Duration::from_secs_f64(elapsed));
        for (budget, elapsed) in [(220_000, 220.0), (220_000, 231.0), (220_000, 219.0)] {
            assert_eq!(
                message(budget, elapsed),
                "Error solving the challenge. Timeout after 220 seconds."
            );
        }
        assert!(message(1500, 1.5).ends_with("Timeout after 1.5 seconds."));
        let early = message(220_000, 37.4);
        assert!(
            early.contains("stopped responding after 37.4 seconds"),
            "{early}"
        );
        assert!(early.contains("220-second maxTimeout"), "{early}");
        assert_eq!(metrics::result_label(&early), "error");
    }

    #[tokio::test]
    async fn a_request_without_a_session_gets_a_browser_of_its_own() {
        let (service, factory) = service(Config::default(), FakeFactory::default());
        let (status, response) = run(
            &service,
            json!({"cmd": "request.get", "url": "http://x.test/"}),
        )
        .await;
        assert_eq!((status, response.status), (200, "ok"));
        assert_eq!(response.message, "Challenge not detected!");
        assert!(response.start_timestamp > 0 && response.end_timestamp >= response.start_timestamp);
        assert_eq!(response.solution.unwrap().url, "http://x.test/");
        assert_eq!(service.user_agent(), "fake-ua");
        service.close().await;
        assert_eq!(factory.closed(), [1]);
        let sent = factory.browsers.lock().unwrap()[0].requests.lock().unwrap()[0].clone();
        assert_eq!(
            (sent.max_timeout_ms, sent.disable_media, sent.post),
            (60_000, false, false)
        );
    }

    #[tokio::test]
    async fn the_observed_user_agent_never_becomes_a_setting() {
        let (service, factory) = service(Config::default(), FakeFactory::default());
        for n in 0..3 {
            run(
                &service,
                json!({"cmd": "request.get", "url": "http://x.test/"}),
            )
            .await;
            run(
                &service,
                json!({"cmd": "sessions.create", "session": format!("s{n}")}),
            )
            .await;
        }
        assert_eq!(service.user_agent(), "fake-ua");
        let launches = factory.launches.lock().unwrap();
        assert_eq!(launches.len(), 6);
        assert!(
            launches
                .iter()
                .all(|(config, _)| config.startup_user_agent.is_empty())
        );
    }

    #[tokio::test]
    async fn a_configured_user_agent_reaches_every_browser() {
        let config = Config {
            startup_user_agent: "UA/1".into(),
            ..Config::default()
        };
        let (service, factory) = service(config, FakeFactory::default());
        for _ in 0..2 {
            run(
                &service,
                json!({"cmd": "request.get", "url": "http://x.test/"}),
            )
            .await;
        }
        run(&service, json!({"cmd": "sessions.create"})).await;
        let launches = factory.launches.lock().unwrap();
        assert!(
            launches
                .iter()
                .all(|(config, _)| config.startup_user_agent == "UA/1")
        );
    }

    #[tokio::test]
    async fn no_way_to_a_browser_forgets_the_proxy() {
        let proxy = |url: &str| Proxy {
            url: url.into(),
            ..Proxy::default()
        };
        let config = Config {
            proxy: Some(proxy("http://default:1")),
            ..Config::default()
        };
        let (service, factory) = service(config, FakeFactory::default());
        let own = json!({"url": "http://own:1"});
        let url = "http://x.test/";
        for command in [
            json!({"cmd": "sessions.create", "session": "a"}),
            // This one starts the session "b" on the way.
            json!({"cmd": "request.get", "url": url, "session": "b"}),
            json!({"cmd": "request.get", "url": url}),
            json!({"cmd": "sessions.create", "session": "c", "proxy": own}),
            json!({"cmd": "request.get", "url": url, "session": "d", "proxy": own}),
            json!({"cmd": "request.get", "url": url, "proxy": own}),
        ] {
            assert_eq!(run(&service, command).await.0, 200);
        }
        let launches = factory.launches.lock().unwrap();
        let used: Vec<&str> = launches
            .iter()
            .map(|(_, p)| p.as_ref().unwrap().url.as_str())
            .collect();
        let (default, own) = ("http://default:1", "http://own:1");
        assert_eq!(used, [default, default, default, own, own, own]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_timeout_has_the_wording_clients_look_for() {
        let factory = FakeFactory {
            solve_time: Duration::from_secs(100),
            ..FakeFactory::default()
        };
        let (service, factory) = service(Config::default(), factory);
        let command = json!({"cmd": "request.get", "url": "http://x.test/", "maxTimeout": 1500});
        let (status, response) = run(&service, command).await;
        assert_eq!((status, response.status), (500, "error"));
        assert_eq!(
            response.message,
            "Error: Error solving the challenge. Timeout after 1.5 seconds."
        );
        service.close().await;
        assert_eq!(factory.closed(), [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_leaves_cancels_the_request() {
        let factory = FakeFactory {
            solve_time: Duration::from_secs(100),
            ..FakeFactory::default()
        };
        let (service, factory) = service(Config::default(), factory);
        let token = tokio_util::sync::CancellationToken::new();
        let ctx = Ctx::with_cancel(token.clone());
        let request = request(json!({"cmd": "request.get", "url": "http://x.test/"}));
        let started = tokio::time::Instant::now();
        let leave = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            token.cancel();
        };
        let ((_, response), ()) = tokio::join!(service.run(&ctx, &request), leave);
        assert!(
            response.message.contains("canceled"),
            "{}",
            response.message
        );
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        service.close().await;
        assert_eq!(factory.closed(), [1]);
    }

    #[tokio::test]
    async fn the_cache_is_used_only_when_asked_for() {
        let factory = FakeFactory {
            cookies: ["cf_clearance", "login"]
                .map(|name| Cookie {
                    name: name.into(),
                    value: "solved".into(),
                    ..Cookie::default()
                })
                .to_vec(),
            ..FakeFactory::default()
        };
        let (service, factory) = service(Config::default(), factory);
        let get = json!({"cmd": "request.get", "url": "http://x.test/"});
        let with = |more: serde_json::Value| {
            let mut command = get.clone();
            let more = more.as_object().unwrap().clone();
            command.as_object_mut().unwrap().extend(more);
            command
        };
        let sent = |browser: usize| {
            let browsers = factory.browsers.lock().unwrap();
            let sent = browsers[browser].requests.lock().unwrap()[0].clone();
            let cookies = sent
                .cookies
                .iter()
                .map(|c| format!("{}={}", c.name, c.value));
            cookies.collect::<Vec<_>>()
        };
        run(&service, get.clone()).await;
        run(&service, get.clone()).await;
        assert!(sent(1).is_empty());
        let own = json!([{"name": "a", "value": "1"}]);
        run(&service, with(json!({"useCache": true, "cookies": own}))).await;
        assert_eq!(sent(2), ["a=1", "cf_clearance=solved"]);
        let own = json!([{"name": "cf_clearance", "value": "own"}]);
        run(&service, with(json!({"useCache": true, "cookies": own}))).await;
        assert_eq!(sent(3), ["cf_clearance=own"]);

        // For nothing but the cookies no browser is needed.
        let only = json!({"useCache": true, "returnOnlyCookies": true});
        let (status, response) = run(&service, with(only.clone())).await;
        assert_eq!((status, response.message.as_str()), (200, MESSAGE_CACHED));
        let solution = response.solution.unwrap();
        assert_eq!((solution.cookies.len(), solution.status), (1, 200));
        assert_eq!(solution.user_agent, "fake-ua");
        assert_eq!(factory.launches.lock().unwrap().len(), 4);

        service.apply_config(Config::default()).await;
        run(&service, with(only)).await;
        assert_eq!(factory.launches.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_session_solves_for_its_own_proxy() {
        let factory = FakeFactory {
            cookies: vec![Cookie {
                name: "cf_clearance".into(),
                ..Cookie::default()
            }],
            ..FakeFactory::default()
        };
        let (service, _) = service(Config::default(), factory);
        let (url, proxy) = ("http://x.test/", |url: &str| json!({"url": url}));
        let create =
            json!({"cmd": "sessions.create", "session": "s", "proxy": proxy("http://a:1")});
        run(&service, create).await;
        let get =
            json!({"cmd": "request.get", "session": "s", "url": url, "proxy": proxy("http://b:1")});
        run(&service, get).await;
        let known = |url_of_proxy: &str| {
            let proxy: Proxy = serde_json::from_value(proxy(url_of_proxy)).unwrap();
            service.clearances.get(url, Some(&proxy)).is_some()
        };
        assert!(known("http://a:1") && !known("http://b:1"));
    }

    #[tokio::test]
    async fn a_widget_needs_a_sitekey() {
        let (service, factory) = service(Config::default(), FakeFactory::default());
        let mut command = json!({"cmd": "turnstile.solve", "url": "http://x.test/login"});
        let (status, response) = run(&service, command.clone()).await;
        assert_eq!(status, 500);
        assert!(
            response.message.contains("'sitekey'"),
            "{}",
            response.message
        );
        command["siteKey"] = "0x1".into();
        command["cData"] = "c".into();
        assert_eq!(run(&service, command).await.0, 200);
        let browsers = factory.browsers.lock().unwrap();
        let widget = browsers[0].requests.lock().unwrap()[0]
            .widget
            .clone()
            .unwrap();
        assert_eq!(
            (widget.sitekey.as_str(), widget.cdata.as_str()),
            ("0x1", "c")
        );
    }

    #[tokio::test]
    async fn new_settings_end_the_sessions() {
        let (service, factory) = service(Config::default(), FakeFactory::default());
        run(&service, json!({"cmd": "sessions.create", "session": "s"})).await;
        let config = Config {
            headless: false,
            ..Config::default()
        };
        service.apply_config(config).await;
        assert_eq!(factory.closed(), [1]);
        assert_eq!(service.user_agent(), "");
        run(&service, json!({"cmd": "sessions.create", "session": "s"})).await;
        assert!(!factory.launches.lock().unwrap()[1].0.headless);
    }
}
