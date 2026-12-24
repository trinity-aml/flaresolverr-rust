//! The HTTP side: the FlareSolverr API, the settings page and the exporter.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::any,
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    api::parse_request,
    browser::factory::Factory,
    buildinfo::VERSION,
    config::{self, Config},
    ctx::Ctx,
    forward::{self, Call, Target},
    logging,
    metrics::Metrics,
    service::Service,
    settings::{self, Settings, SettingsResponse},
};

const MAX_V1_BODY: usize = 4 << 20;
const MAX_FORWARDED_BODY: usize = 32 << 20;
const MAX_SETTINGS_BODY: usize = 64 << 10;
const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// Also the time a connection may stay open without a request: hyper counts
/// both the same. There is no limit for the answer, which takes as long as the
/// client's `maxTimeout` allows.
const HEADER_TIMEOUT: Duration = Duration::from_secs(120);

/// For requests that are being answered when the program is told to stop.
const FINISH_BUDGET: Duration = Duration::from_secs(30);
/// For browsers, after that. Nothing may keep the program for ever.
const CLOSE_BUDGET: Duration = Duration::from_secs(30);

pub struct Server {
    service: Service,
    metrics: Arc<Metrics>,
    exporter: tokio::sync::Mutex<Exporter>,
    /// One change of the settings at a time, from reading them to applying them.
    saving: tokio::sync::Mutex<()>,
    config_path: Mutex<PathBuf>,
    /// Requests, which outlive the connection they came from.
    requests: TaskTracker,
    /// Ends every request.
    abort: CancellationToken,
}

impl Server {
    pub fn new(config: Config, factory: Arc<dyn Factory>) -> Arc<Server> {
        Arc::new(Server {
            service: Service::new(config, factory),
            metrics: Arc::default(),
            exporter: Default::default(),
            saving: Default::default(),
            config_path: Mutex::new(config::path()),
            requests: TaskTracker::new(),
            abort: CancellationToken::new(),
        })
    }

    pub fn router(self: &Arc<Server>) -> Router {
        Router::new()
            .route("/", any(index))
            .route("/health", any(health))
            .route("/settings", any(settings_page))
            .route("/api/settings", any(settings_api))
            .route("/v1", any(v1))
            .fallback(|| async { error(StatusCode::NOT_FOUND, "Not Found") })
            // Before the routes: a site has a /v1 and a / of its own.
            .layer(middleware::from_fn_with_state(self.clone(), forwarded))
            .layer(middleware::from_fn(log_request))
            .with_state(self.clone())
    }

    /// Serves until `stop`, then finishes the requests that are under way and
    /// closes all browsers. `hurry` cuts the first of these short.
    pub async fn run(
        self: &Arc<Server>,
        listener: TcpListener,
        stop: CancellationToken,
        hurry: CancellationToken,
    ) {
        let config = self.service.config();
        self.exporter
            .lock()
            .await
            .apply(&config, &self.metrics)
            .await;
        let connections = TaskTracker::new();
        serve(listener, self.router(), stop, &connections).await;

        self.requests.close();
        connections.close();
        let finish = async {
            self.requests.wait().await;
            connections.wait().await;
        };
        tokio::select! {
            finished = tokio::time::timeout(FINISH_BUDGET, finish) => {
                if finished.is_err() {
                    tracing::warn!("requests still running after {FINISH_BUDGET:?}, ending them");
                }
            }
            () = hurry.cancelled() => {}
        }
        self.abort.cancel();
        self.exporter.lock().await.stop();
        let close = async {
            self.requests.wait().await;
            self.service.close().await;
        };
        if tokio::time::timeout(CLOSE_BUDGET, close).await.is_err() {
            tracing::error!("browsers still running after {CLOSE_BUDGET:?}");
        }
    }

    async fn save_settings(&self, new: Settings) -> Result<SettingsResponse, Response> {
        let bad = |err: anyhow::Error| error(StatusCode::BAD_REQUEST, &format!("{err:#}"));
        let failed =
            |err: anyhow::Error| error(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}"));
        let _one = self.saving.lock().await;
        let old = self.service.config();
        let config = new.to_config().map_err(bad)?;
        let path = config::path();
        let (saved, target) = (config.clone(), path.clone());
        tokio::task::spawn_blocking(move || saved.save(&target))
            .await
            .map_err(|err| failed(err.into()))?
            .map_err(failed)?;
        *self.config_path.lock().unwrap() = path;

        let mut restart_required = Vec::new();
        if (&old.host, old.port) != (&config.host, config.port) {
            restart_required.push("main HTTP listen address");
        }
        logging::set_level(config.log_level);
        self.exporter
            .lock()
            .await
            .apply(&config, &self.metrics)
            .await;
        self.service.apply_config(config).await;
        Ok(SettingsResponse {
            message: "Settings saved and applied.",
            restart_required,
            ..self.settings()
        })
    }

    fn settings(&self) -> SettingsResponse {
        let path = self.config_path.lock().unwrap();
        SettingsResponse {
            status: "ok",
            message: "",
            config: Settings::from(&*self.service.config()),
            config_path: path.to_string_lossy().into_owned(),
            restart_required: Vec::new(),
        }
    }
}

/// The exporter's own listener, which comes and goes with the settings.
#[derive(Default)]
struct Exporter {
    running: Option<(u16, CancellationToken)>,
}

impl Exporter {
    async fn apply(&mut self, config: &Config, metrics: &Arc<Metrics>) {
        let port = config.prometheus_port;
        let wanted = config.prometheus_enabled;
        if wanted && self.running.as_ref().is_some_and(|(own, _)| *own == port) {
            return;
        }
        self.stop();
        if !wanted {
            return;
        }
        // A failure leaves nothing "running", so the next change tries again.
        let listener = match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => listener,
            Err(err) => return tracing::error!(%err, port, "prometheus server failed"),
        };
        tracing::info!(
            addr = format!("0.0.0.0:{port}"),
            "serving prometheus exporter"
        );
        let metrics = metrics.clone();
        let app = Router::new().fallback(move || async move {
            let kind = "text/plain; version=0.0.4; charset=utf-8";
            ([(header::CONTENT_TYPE, kind)], metrics.render())
        });
        let stop = CancellationToken::new();
        self.running = Some((port, stop.clone()));
        tokio::spawn(async move { serve(listener, app, stop, &TaskTracker::new()).await });
    }

    fn stop(&mut self) {
        if let Some((_, stop)) = self.running.take() {
            stop.cancel();
        }
    }
}

/// Accepts connections until `stop`. Idle ones are closed then, and busy ones
/// after their answer.
async fn serve(
    listener: TcpListener,
    app: Router,
    stop: CancellationToken,
    connections: &TaskTracker,
) {
    loop {
        let (stream, peer) = tokio::select! {
            () = stop.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(err) => {
                    // Out of file descriptors, for example. It may pass.
                    tracing::warn!(%err, "accept a connection");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let _ = stream.set_nodelay(true);
        let service = TowerToHyperService::new(app.clone().layer(Extension(peer)));
        let stop = stop.clone();
        connections.spawn(async move {
            // hyper drops the handler when the client hangs up.
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .max_buf_size(1 << 20)
                .serve_connection(TokioIo::new(stream), service);
            tokio::pin!(connection);
            let result = tokio::select! {
                result = connection.as_mut() => result,
                () = stop.cancelled() => {
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(err) = result {
                tracing::debug!(%err, "connection ended");
            }
        });
    }
}

fn json_response(status: StatusCode, payload: &impl Serialize) -> Response {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let kind = [(header::CONTENT_TYPE, "application/json")];
    (status, kind, body).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    let payload = json!({"error": message, "status_code": status.as_u16()});
    json_response(status, &payload)
}

fn wrong_method() -> Response {
    error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
}

async fn log_request(request: Request, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<SocketAddr>()
        .map(SocketAddr::to_string);
    let method = request.method().clone();
    let forwarded_to = request.headers().get(forward::HOSTNAME);
    let forwarded_to =
        forwarded_to.map(|host| String::from_utf8_lossy(host.as_bytes()).into_owned());
    // What clients send to a site may be secret.
    let url = match forwarded_to {
        Some(_) => request.uri().path().to_string(),
        None => request.uri().to_string(),
    };
    let response = next.run(request).await;
    if url != "/health" {
        tracing::info!(
            remote_addr = peer.unwrap_or_default(),
            %method,
            url,
            forwarded_to,
            status = response.status().as_u16(),
            "http request"
        );
    }
    response
}

async fn forwarded(State(server): State<Arc<Server>>, request: Request, next: Next) -> Response {
    let target = match Target::of(request.headers(), request.uri()) {
        None => return next.run(request).await,
        Some(Err(err)) => return error(StatusCode::BAD_REQUEST, &format!("{err:#}")),
        Some(Ok(target)) => target,
    };
    let (parts, body) = request.into_parts();
    let Some(body) = read_body(body, MAX_FORWARDED_BODY).await else {
        return error(StatusCode::BAD_REQUEST, "cannot read the request body");
    };
    let call = Call {
        method: parts.method,
        headers: parts.headers,
        body: body.into(),
    };

    // As for `/v1`.
    let cancel = server.abort.child_token();
    let _guard = cancel.clone().drop_guard();
    let task = server.requests.spawn({
        let server = server.clone();
        async move {
            let ctx = Ctx::with_cancel(cancel);
            server.service.forward(&ctx, &target, &call).await
        }
    });
    match task.await {
        Ok(Ok(response)) => forward::answer(response),
        Ok(Err(err)) => {
            tracing::error!(err = format!("{err:#}"), "forwarding failed");
            error(StatusCode::BAD_GATEWAY, &format!("{err:#}"))
        }
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn index(State(server): State<Arc<Server>>, method: Method) -> Response {
    if method != Method::GET {
        return wrong_method();
    }
    let payload = json!({
        "msg": "FlareSolverr is ready!",
        "version": VERSION,
        "userAgent": server.service.user_agent(),
    });
    json_response(StatusCode::OK, &payload)
}

async fn health(method: Method) -> Response {
    match method {
        Method::GET => json_response(StatusCode::OK, &json!({"status": "ok"})),
        _ => wrong_method(),
    }
}

async fn settings_page(method: Method) -> Response {
    match method {
        Method::GET => Html(settings::PAGE).into_response(),
        _ => wrong_method(),
    }
}

/// `None` if it is too long, too slow or broken off.
async fn read_body(body: Body, limit: usize) -> Option<Vec<u8>> {
    let body = tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, limit));
    Some(body.await.ok()?.ok()?.to_vec())
}

fn invalid_body() -> Response {
    error(StatusCode::BAD_REQUEST, "invalid json body")
}

async fn settings_api(State(server): State<Arc<Server>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    match parts.method {
        Method::GET => json_response(StatusCode::OK, &server.settings()),
        Method::POST => {
            if let Err(err) = settings::check_origin(&parts.headers) {
                return error(StatusCode::FORBIDDEN, &err.to_string());
            }
            let body = read_body(body, MAX_SETTINGS_BODY).await;
            let Some(new) = body.and_then(|body| serde_json::from_slice(&body).ok()) else {
                return invalid_body();
            };
            // A task, so that a client that leaves does not stop it half way.
            let save = server.requests.spawn({
                let server = server.clone();
                async move { server.save_settings(new).await }
            });
            match save.await {
                Ok(Ok(response)) => json_response(StatusCode::OK, &response),
                Ok(Err(response)) => response,
                Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
            }
        }
        _ => wrong_method(),
    }
}

async fn v1(State(server): State<Arc<Server>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if parts.method != Method::POST {
        return wrong_method();
    }
    let body = read_body(body, MAX_V1_BODY).await;
    let Some(request) = body.and_then(|body| parse_request(&body)) else {
        return invalid_body();
    };

    // When the client hangs up, this handler is dropped and the guard cancels
    // the request. The task goes on until the browser is cleaned up.
    let cancel = server.abort.child_token();
    let _guard = cancel.clone().drop_guard();
    let task = server.requests.spawn({
        let server = server.clone();
        async move {
            let ctx = Ctx::with_cancel(cancel);
            let (status, response) = server.service.run(&ctx, &request).await;
            if server.service.config().prometheus_enabled {
                server.metrics.observe(&request.url, &response);
            }
            (status, response)
        }
    });
    match task.await {
        Ok((status, response)) => {
            let status = StatusCode::from_u16(status).unwrap_or_default();
            json_response(status, &response)
        }
        Err(err) => {
            tracing::error!(%err, "panic");
            let payload = json!({"error": err.to_string()});
            json_response(StatusCode::INTERNAL_SERVER_ERROR, &payload)
        }
    }
}

/// `host` may be a name or an IPv6 address.
pub async fn bind(host: &str, port: u16) -> Result<TcpListener> {
    let host = host.trim().trim_matches(['[', ']']);
    let bound = TcpListener::bind((host, port)).await;
    bound.with_context(|| format!("listen on {host}:{port}"))
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    use super::*;
    use crate::sessions::testing::FakeFactory;

    fn server(factory: FakeFactory) -> (Arc<Server>, Arc<FakeFactory>) {
        let factory = Arc::new(factory);
        (Server::new(Config::default(), factory.clone()), factory)
    }

    async fn send(server: &Arc<Server>, method: &str, path: &str, body: &str) -> (u16, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = server.router().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    #[tokio::test]
    async fn a_request_for_another_site_is_never_ours() {
        let site = Router::new().fallback(|request: Request| async move {
            let line = format!("{} {}", request.method(), request.uri());
            (StatusCode::IM_A_TEAPOT, line)
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, site).await });
        let server = Server::new(Config::default(), Arc::new(FakeFactory::default()));
        for path in ["/v1?a=1", "/settings", "/health"] {
            let request = Request::builder().uri(path).header("x-hostname", &address);
            let request = request.body(Body::empty()).unwrap();
            let response = server.router().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, format!("GET {path}"));
        }
        let request = Request::builder().uri("/").header("x-hostname", "a b");
        let request = request.body(Body::empty()).unwrap();
        let response = server.router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_simple_endpoints() {
        let (server, _) = server(FakeFactory::default());
        let (status, body) = send(&server, "GET", "/health", "").await;
        assert_eq!((status, body), (200, json!({"status": "ok"})));
        let (status, body) = send(&server, "GET", "/", "").await;
        assert_eq!(
            (status, &body["msg"]),
            (200, &json!("FlareSolverr is ready!"))
        );
        assert_eq!(body["version"], VERSION);
        let (status, body) = send(&server, "GET", "/nope", "").await;
        assert_eq!(
            (status, body),
            (404, json!({"error": "Not Found", "status_code": 404}))
        );
        for (method, path) in [
            ("POST", "/health"),
            ("POST", "/"),
            ("GET", "/v1"),
            ("POST", "/settings"),
            ("PUT", "/api/settings"),
        ] {
            assert_eq!(
                send(&server, method, path, "").await.0,
                405,
                "{method} {path}"
            );
        }
        let page = Request::get("/settings").body(Body::empty()).unwrap();
        let page = server.router().oneshot(page).await.unwrap();
        assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
    }

    #[tokio::test]
    async fn commands_and_their_mistakes() {
        let (server, factory) = server(FakeFactory::default());
        let (status, body) = send(&server, "POST", "/v1", r#"{"cmd":"sessions.list"}"#).await;
        assert_eq!((status, &body["sessions"]), (200, &json!([])));
        assert_eq!(send(&server, "POST", "/v1", r#"{"cmd":"#).await.0, 400);

        let url = |url: &str| json!({"cmd": "request.get", "url": url});
        for (command, message) in [
            (json!(null), "'cmd' is mandatory"),
            (
                json!({"cmd": "request.teleport"}),
                "'request.teleport' is invalid",
            ),
            (
                json!({"cmd": "sessions.destroy", "session": "absent"}),
                "The session doesn't exist.",
            ),
            (
                json!({"cmd": "request.get"}),
                "'url' is mandatory in 'request.get'",
            ),
            (
                json!({"cmd": "request.post", "url": "http://x.test/"}),
                "'postData' is mandatory",
            ),
            (
                json!({"cmd": "request.get", "url": "http://x.test/", "postData": "a"}),
                "Cannot use 'postBody'",
            ),
            (url("file:///etc/passwd"), "http or https"),
            (url("chrome://settings"), "http or https"),
            (url("ftp://example.com/x"), "http or https"),
            (url("javascript:alert(1)"), "http or https"),
            (url("/relative/path"), "http or https"),
            (url("example.com"), "http or https"),
        ] {
            let (status, body) = send(&server, "POST", "/v1", &command.to_string()).await;
            let text = body["message"].as_str().unwrap();
            assert!(
                status == 500 && text.starts_with("Error: ") && text.contains(message),
                "{command}: {text}"
            );
            assert!(body.get("sessions").is_none());
        }
        // All of that without starting a browser.
        assert_eq!(factory.launches.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn settings_from_another_site_are_refused() {
        let (server, _) = server(FakeFactory::default());
        let (status, body) = send(&server, "GET", "/api/settings", "").await;
        assert_eq!((status, &body["config"]["port"]), (200, &json!(8191)));
        for (name, value) in [
            ("content-type", "text/plain"),
            ("origin", "http://evil.example"),
        ] {
            let request = Request::post("/api/settings")
                .header("content-type", "application/json")
                .header(name, value);
            let mut request = request.body(Body::from("{}")).unwrap();
            request.headers_mut().insert(
                axum::http::HeaderName::from_static(name),
                value.parse().unwrap(),
            );
            let response = server.router().oneshot(request).await.unwrap();
            assert_eq!(response.status(), 403, "{name}: {value}");
        }
        assert_eq!(send(&server, "POST", "/api/settings", "{}").await.0, 400);
    }

    struct Running {
        address: SocketAddr,
        stop: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    async fn start(server: &Arc<Server>) -> Running {
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (server, stop) = (server.clone(), CancellationToken::new());
        let signal = stop.clone();
        let task = tokio::spawn(async move {
            server.run(listener, signal, CancellationToken::new()).await;
        });
        Running {
            address,
            stop,
            task,
        }
    }

    fn raw_request(session: &str) -> String {
        let body =
            json!({"cmd": "request.get", "url": "http://x.test/", "session": session}).to_string();
        format!(
            "POST /v1 HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn stopping_lets_a_request_finish_and_closes_the_browsers() {
        let (server, factory) = server(FakeFactory {
            solve_time: Duration::from_millis(300),
            ..FakeFactory::default()
        });
        let running = start(&server).await;
        // One connection that is idle after an answer, and one with a request.
        let mut idle = tokio::net::TcpStream::connect(running.address)
            .await
            .unwrap();
        idle.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        idle.read_exact(&mut [0; 12]).await.unwrap();
        let mut busy = tokio::net::TcpStream::connect(running.address)
            .await
            .unwrap();
        busy.write_all(raw_request("s").as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        running.stop.cancel();

        let mut answer = String::new();
        busy.read_to_string(&mut answer).await.unwrap();
        assert!(answer.contains("Challenge not detected!"), "{answer}");
        tokio::time::timeout(Duration::from_secs(5), running.task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(factory.closed(), [1]);
        assert!(
            tokio::net::TcpStream::connect(running.address)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn hanging_up_ends_the_request() {
        let (server, factory) = server(FakeFactory {
            solve_time: Duration::from_secs(60),
            ..FakeFactory::default()
        });
        let running = start(&server).await;
        let mut client = tokio::net::TcpStream::connect(running.address)
            .await
            .unwrap();
        client.write_all(raw_request("").as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(factory.closed(), [0]);
        drop(client);
        for _ in 0..200 {
            if factory.closed() == [1] {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the browser is still open");
    }

    #[tokio::test]
    async fn the_exporter_follows_the_settings() {
        let free = || crate::browser::w3c::free_local_port().unwrap();
        let get = |port: u16| async move {
            let response = reqwest::get(format!("http://127.0.0.1:{port}/metrics"))
                .await
                .ok()?;
            Some(
                response.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .to_string(),
            )
        };
        let (metrics, mut exporter) = (Arc::default(), Exporter::default());
        let mut config = Config {
            prometheus_enabled: true,
            prometheus_port: free(),
            ..Config::default()
        };
        exporter.apply(&config, &metrics).await;
        let first = config.prometheus_port;
        assert!(
            get(first)
                .await
                .unwrap()
                .starts_with("text/plain; version=0.0.4")
        );

        // A port that is taken; the next change must still work.
        let taken = TcpListener::bind("0.0.0.0:0").await.unwrap();
        config.prometheus_port = taken.local_addr().unwrap().port();
        exporter.apply(&config, &metrics).await;
        assert!(exporter.running.is_none());
        config.prometheus_port = free();
        exporter.apply(&config, &metrics).await;
        assert!(get(config.prometheus_port).await.is_some());
        assert!(get(first).await.is_none());

        config.prometheus_enabled = false;
        exporter.apply(&config, &metrics).await;
        tokio::task::yield_now().await;
        assert!(get(config.prometheus_port).await.is_none());
    }
}
