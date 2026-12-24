//! Forwarding ordinary HTTP requests to a site behind a challenge.
//!
//! A request with the header `x-hostname` goes to that host as it is. If the site
//! answers with a challenge, a browser solves it, and the request goes out again
//! with the browser's cookies and user agent. The names of the headers are those
//! of CloudflareBypassForScraping.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    response::Response,
};
use url::Url;

use crate::{
    browser::{Proxy, proxy},
    clearance::Clearance,
    config::choose_proxy,
    ctx::Ctx,
    service::Service,
};

pub const HOSTNAME: &str = "x-hostname";
const PROXY: &str = "x-proxy";
const BYPASS_CACHE: &str = "x-bypass-cache";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The same for one address of a site that has others.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(5);
/// Between two pieces of an answer; a download may take as long as it likes.
const READ_TIMEOUT: Duration = Duration::from_secs(90);

/// Clients to keep, one for each route, for the sake of their open connections.
const MAX_CLIENTS: usize = 64;

/// Headers that concern one connection only, in both directions.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Where a request is to go.
#[derive(Debug)]
pub struct Target {
    url: Url,
    proxy: Option<Proxy>,
    /// Do not use the cookies of an earlier challenge.
    fresh: bool,
}

impl Target {
    /// `None` if the request is meant for us.
    pub fn of(headers: &HeaderMap, uri: &Uri) -> Option<Result<Target>> {
        headers.contains_key(HOSTNAME).then(|| {
            let text = |name: &str| match headers.get(name) {
                Some(value) => value.to_str().with_context(|| format!("invalid {name}")),
                None => Ok(""),
            };
            let proxy = text(PROXY)?.trim();
            let fresh = text(BYPASS_CACHE)?.trim();
            Ok(Target {
                url: address(text(HOSTNAME)?.trim(), uri)?,
                proxy: match proxy {
                    "" => None,
                    proxy => Some(proxy::from_url(proxy).context(PROXY)?),
                },
                fresh: crate::config::parse_bool(fresh).unwrap_or(false),
            })
        })
    }
}

/// `host` as in `site.test`, `site.test:8443` or `http://site.test`; the rest is
/// that of the request.
fn address(host: &str, uri: &Uri) -> Result<Url> {
    let base = match host.contains("://") {
        true => host.to_string(),
        false => format!("https://{host}"),
    };
    let mut url = Url::parse(&base).with_context(|| format!("invalid {HOSTNAME}"))?;
    let is_bare = matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if !is_bare {
        bail!("{HOSTNAME} must be a host name, with http:// in front if the site has no https");
    }
    url.set_path(uri.path());
    url.set_query(uri.query());
    Ok(url)
}

/// What is sent there, possibly twice.
#[derive(Debug)]
pub struct Call {
    pub method: Method,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Call {
    fn headers(&self, clearance: Option<&Clearance>) -> Result<HeaderMap> {
        let mut headers = end_to_end(&self.headers);
        for name in ["host", "content-length", "expect"] {
            headers.remove(name);
        }
        for name in [HOSTNAME, PROXY, BYPASS_CACHE] {
            headers.remove(name);
        }
        let Some(clearance) = clearance else {
            return Ok(headers);
        };
        // The site compares the user agent with the one that got the cookies. The
        // hints of another browser would contradict it.
        let hints: Vec<HeaderName> = headers
            .keys()
            .filter(|name| name.as_str().starts_with("sec-ch-ua"))
            .cloned()
            .collect();
        for name in hints {
            headers.remove(name);
        }
        let user_agent = HeaderValue::from_str(&clearance.user_agent)?;
        headers.insert(header::USER_AGENT, user_agent);

        let own = headers.get_all(header::COOKIE);
        let own = own.iter().filter_map(|value| value.to_str().ok());
        let own = own.flat_map(|value| value.split(';')).map(str::trim);
        let mut cookies: Vec<String> = own
            .filter(|pair| !pair.is_empty())
            .filter(|pair| !clearance.has(pair.split('=').next().unwrap_or_default()))
            .map(str::to_string)
            .collect();
        let proof = clearance.cookies.iter();
        cookies.extend(proof.map(|cookie| format!("{}={}", cookie.name, cookie.value)));
        headers.insert(header::COOKIE, HeaderValue::from_str(&cookies.join("; "))?);
        Ok(headers)
    }

    async fn send(
        &self,
        client: &reqwest::Client,
        url: &Url,
        clearance: Option<&Clearance>,
    ) -> Result<reqwest::Response> {
        let sent = client
            .request(self.method.clone(), url.clone())
            .headers(self.headers(clearance)?)
            .body(self.body.clone())
            .send()
            .await;
        // An address may contain a key, and errors end up in the log.
        sent.map_err(reqwest::Error::without_url)
            .with_context(|| format!("forward to {}", url.host_str().unwrap_or_default()))
    }
}

fn end_to_end(headers: &HeaderMap) -> HeaderMap {
    let named = headers.get_all(header::CONNECTION).iter();
    let named: Vec<String> = named
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    let mut kept = headers.clone();
    for name in HOP_BY_HOP
        .iter()
        .copied()
        .chain(named.iter().map(String::as_str))
    {
        kept.remove(name);
    }
    kept
}

/// Why the site did not get to see a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    Challenge,
    /// Not even a challenge, for example because of the client's user agent. With
    /// that of a browser there may be one.
    Block,
}

fn is_refused(response: &reqwest::Response) -> bool {
    refusal(response.status(), response.headers()).is_some()
}

/// `None` for an answer of the site itself, which may be a 403 as well.
fn refusal(status: StatusCode, headers: &HeaderMap) -> Option<Refusal> {
    let has = |name: &str, start: &str| {
        let value = headers.get(name);
        value.is_some_and(|value| value.as_bytes().starts_with(start.as_bytes()))
    };
    // Cloudflare marks every challenge page with this.
    if has("cf-mitigated", "challenge") {
        return Some(Refusal::Challenge);
    }
    if status != StatusCode::FORBIDDEN {
        return None;
    }
    // DDoS-Guard marks nothing, so there a refusal by the site costs a visit with
    // the browser too.
    if has("server", "ddos-guard") {
        return Some(Refusal::Challenge);
    }
    // What comes from the site has passed the cache and says so.
    let own_page = has("server", "cloudflare")
        && has("content-type", "text/html")
        && !headers.contains_key("cf-cache-status");
    own_page.then_some(Refusal::Block)
}

/// The answer of the site, unchanged, and its body as it comes in.
pub fn answer(response: reqwest::Response) -> Response {
    let mut headers = end_to_end(response.headers());
    // It would send the client to a port of this machine.
    headers.remove(header::ALT_SVC);
    let status = response.status();
    let mut answer = Response::new(Body::from_stream(response.bytes_stream()));
    *answer.status_mut() = status;
    *answer.headers_mut() = headers;
    answer
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Route {
    Any(Option<Proxy>),
    /// To one of the addresses that a host has, without a proxy.
    Address(String, IpAddr),
}

#[derive(Default)]
pub struct Clients {
    clients: Mutex<HashMap<Route, reqwest::Client>>,
    /// Those of every site.
    #[cfg(test)]
    addresses: Vec<IpAddr>,
}

impl Clients {
    fn get(&self, route: Route) -> Result<reqwest::Client> {
        let mut clients = self.clients.lock().unwrap();
        if let Some(client) = clients.get(&route) {
            return Ok(client.clone());
        }
        let builder = match &route {
            Route::Any(proxy) => {
                proxy::http_client(proxy.as_ref())?.connect_timeout(CONNECT_TIMEOUT)
            }
            // The port is that of the URL.
            Route::Address(host, address) => proxy::http_client(None)?
                .resolve(host, SocketAddr::new(*address, 0))
                .connect_timeout(ADDRESS_TIMEOUT),
        };
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .read_timeout(READ_TIMEOUT)
            .build()?;
        if clients.len() >= MAX_CLIENTS {
            clients.clear();
        }
        clients.insert(route, client.clone());
        Ok(client)
    }

    /// Empty if they cannot be found, or if the URL has one instead of a name.
    async fn addresses(&self, url: &Url) -> Vec<IpAddr> {
        #[cfg(test)]
        if !self.addresses.is_empty() {
            return self.addresses.clone();
        }
        let Some(host) = url.domain() else {
            return Vec::new();
        };
        let mut addresses = Vec::new();
        if let Ok(found) = tokio::net::lookup_host((host, 0)).await {
            for address in found.map(|found| found.ip().to_canonical()) {
                if !addresses.contains(&address) {
                    addresses.push(address);
                }
            }
        }
        addresses
    }
}

impl Service {
    async fn send_to(
        &self,
        address: IpAddr,
        call: &Call,
        url: &Url,
        clearance: Option<&Clearance>,
    ) -> Result<reqwest::Response> {
        let host = url.host_str().unwrap_or_default().to_string();
        let client = self.clients.get(Route::Address(host, address))?;
        call.send(&client, url, clearance).await
    }

    /// Goes to where `clearance` is known to count, if there is such a place, and
    /// finds out otherwise.
    async fn send(
        &self,
        call: &Call,
        url: &Url,
        proxy: Option<&Proxy>,
        clearance: Option<&Clearance>,
    ) -> Result<reqwest::Response> {
        if let Some(address) = clearance.and_then(|known| known.accepted_at.get()) {
            match self.send_to(*address, call, url, clearance).await {
                Err(err) if is_connect(&err) => {
                    tracing::debug!(%address, "the site is no longer there");
                }
                sent => return sent,
            }
        }
        let client = self.clients.get(Route::Any(proxy.cloned()));
        let client = client.context("unusable proxy")?;
        let response = call.send(&client, url, clearance).await?;
        if let (Some(clearance), None) = (clearance, proxy)
            && !is_refused(&response)
            && let Some(used) = response.remote_addr().map(|used| used.ip().to_canonical())
            // It is that of a proxy if the environment names one.
            && self.clients.addresses(url).await.contains(&used)
        {
            let _ = clearance.accepted_at.set(used);
        }
        Ok(response)
    }

    /// Sends the cookies that a browser has just got.
    ///
    /// They count for the address it had, and that can depend on where it
    /// connected to: many providers have several public addresses for their
    /// customers and choose one by the destination. The site has several addresses
    /// too, and the browser does not tell which one it took. So if the cookies are
    /// not accepted, the others get their turn, and the right one is remembered.
    async fn send_cleared(
        &self,
        call: &Call,
        url: &Url,
        proxy: Option<&Proxy>,
        clearance: &Clearance,
    ) -> Result<reqwest::Response> {
        let first = self.send(call, url, proxy, Some(clearance)).await?;
        if !is_refused(&first) {
            return Ok(first);
        }
        let used = first.remote_addr().map(|used| used.ip().to_canonical());
        let mut others = match proxy {
            None => self.clients.addresses(url).await,
            Some(_) => Vec::new(),
        };
        others.retain(|address| Some(*address) != used);
        for address in others {
            match self.send_to(address, call, url, Some(clearance)).await {
                Ok(response) if !is_refused(&response) => {
                    let _ = clearance.accepted_at.set(address);
                    return Ok(response);
                }
                Ok(_) => {}
                Err(err) => tracing::debug!(%address, err = format!("{err:#}"), "no answer"),
            }
        }
        tracing::warn!(
            host = url.host_str(),
            "the site does not accept the browser's cookies from another program"
        );
        Ok(first)
    }

    /// Call it like [`Service::run`]: it may start a browser.
    pub async fn forward(
        &self,
        ctx: &Ctx,
        target: &Target,
        call: &Call,
    ) -> Result<reqwest::Response> {
        let url = &target.url;
        let config = self.config();
        let proxy = choose_proxy(target.proxy.as_ref(), config.proxy.as_ref());
        let proxy = proxy.as_ref();
        if target.fresh {
            self.clearances.forget(url.as_str(), proxy);
        }
        let known = self.clearances.get(url.as_str(), proxy);
        let sent = self.send(call, url, proxy, known.as_deref());
        let response = ctx.run(sent).await??;
        match refusal(response.status(), response.headers()) {
            Some(Refusal::Challenge) => {}
            Some(Refusal::Block) if known.is_none() => {}
            _ => return Ok(response),
        }
        // The site itself has not seen the request, so sending it again is safe
        // whatever it does.
        drop(response);
        let clearance = self.clear(ctx, url, proxy, known.as_ref()).await?;
        ctx.run(self.send_cleared(call, url, proxy, &clearance))
            .await?
    }
}

fn is_connect(err: &anyhow::Error) -> bool {
    let err = err.downcast_ref::<reqwest::Error>();
    err.is_some_and(reqwest::Error::is_connect)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{Router, extract::Request, response::IntoResponse};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{browser::Cookie, config::Config, sessions::testing::FakeFactory};

    /// Lets nobody in without the cookie, except to `/open`, and then tells what
    /// it was sent.
    async fn site() -> String {
        let app = Router::new().fallback(|request: Request| async move {
            let headers = request.headers();
            let text = |name: &str| {
                let value = headers.get(name).and_then(|value| value.to_str().ok());
                value.unwrap_or("-").to_string()
            };
            let cookies = text("cookie");
            if request.uri().path() != "/open" && !cookies.contains("cf_clearance=ok") {
                let mark = [("cf-mitigated", "challenge")];
                return (StatusCode::FORBIDDEN, mark, "Just a moment...").into_response();
            }
            let line = format!(
                "{} {} ua={} cookies={cookies} hints={} own={}{}",
                request.method(),
                request.uri(),
                text("user-agent"),
                text("sec-ch-ua"),
                text("x-hostname"),
                text("x-hop"),
            );
            let body = axum::body::to_bytes(request.into_body(), 1 << 20).await;
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            let headers = [("location", "/next"), ("alt-svc", "h3=\":443\"")];
            (StatusCode::FOUND, headers, format!("{line} body={body}")).into_response()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        address
    }

    /// Its browsers bring back a cookie of this value.
    fn service(value: &str) -> (Arc<Service>, Arc<FakeFactory>) {
        let factory = Arc::new(FakeFactory {
            cookies: vec![Cookie {
                name: "cf_clearance".into(),
                value: value.into(),
                ..Cookie::default()
            }],
            solve_time: Duration::from_millis(50),
            ..FakeFactory::default()
        });
        let service = Service::new(Config::default(), factory.clone());
        (Arc::new(service), factory)
    }

    fn call(headers: &[(&'static str, &str)], body: &'static str) -> Call {
        let headers = headers.iter().map(|(name, value)| {
            let name = HeaderName::from_static(name);
            (name, HeaderValue::from_str(value).unwrap())
        });
        Call {
            method: match body {
                "" => Method::GET,
                _ => Method::POST,
            },
            headers: headers.collect(),
            body: body.into(),
        }
    }

    async fn forward(service: &Service, call: &Call, path: &'static str) -> Result<Response> {
        let target = Target::of(&call.headers, &Uri::from_static(path)).expect("a target")?;
        let sent = service.forward(&Ctx::background(), &target, call).await?;
        Ok(answer(sent))
    }

    async fn text(answer: Response) -> String {
        let body = axum::body::to_bytes(answer.into_body(), 1 << 20).await;
        String::from_utf8(body.unwrap().to_vec()).unwrap()
    }

    fn launches(factory: &FakeFactory) -> usize {
        factory.launches.lock().unwrap().len()
    }

    #[tokio::test]
    async fn a_site_without_a_challenge_costs_no_browser() {
        let (site, (service, factory)) = (site().await, service("ok"));
        let headers = [
            ("x-hostname", site.as_str()),
            ("user-agent", "curl/8"),
            ("sec-ch-ua", "own"),
            ("connection", "x-hop"),
            ("x-hop", "1"),
            ("cookie", "a=1"),
        ];
        let got = forward(&service, &call(&headers, ""), "/open?q=%2F1").await;
        let got = got.unwrap();
        // The client follows redirects, or does not.
        assert_eq!(got.status(), StatusCode::FOUND);
        assert_eq!(got.headers()["location"], "/next");
        assert!(!got.headers().contains_key("alt-svc"));
        assert_eq!(
            text(got).await,
            "GET /open?q=%2F1 ua=curl/8 cookies=a=1 hints=own own=-- body="
        );
        assert_eq!(launches(&factory), 0);
    }

    #[tokio::test]
    async fn a_challenge_is_solved_once_for_everybody() {
        let (site, (service, factory)) = (site().await, service("ok"));
        let headers = [
            ("x-hostname", site.as_str()),
            ("user-agent", "curl/8"),
            ("sec-ch-ua", "own"),
            ("cookie", "a=1; cf_clearance=old"),
        ];
        let post = call(&headers, "x=1");
        let (one, two) = tokio::join!(
            forward(&service, &post, "/v1"),
            forward(&service, &post, "/v1")
        );
        for got in [one, two, forward(&service, &post, "/v1").await] {
            assert_eq!(
                text(got.unwrap()).await,
                "POST /v1 ua=fake-ua cookies=a=1; cf_clearance=ok hints=- own=-- body=x=1"
            );
        }
        assert_eq!(launches(&factory), 1);
        let visited = factory.browsers.lock().unwrap()[0].requests.lock().unwrap()[0].clone();
        assert_eq!((visited.url, visited.post), (format!("{site}/v1"), false));

        let mut headers = headers.to_vec();
        headers.push(("x-bypass-cache", "true"));
        forward(&service, &call(&headers, ""), "/v1").await.unwrap();
        assert_eq!(launches(&factory), 2);
    }

    #[tokio::test]
    async fn an_answer_that_stays_a_challenge_is_passed_on() {
        let (site, (service, factory)) = (site().await, service("bad"));
        let get = call(&[("x-hostname", site.as_str())], "");
        for browsers in 1..3 {
            let got = forward(&service, &get, "/").await.unwrap();
            assert_eq!(got.status(), StatusCode::FORBIDDEN);
            // A cookie that no longer works is replaced.
            assert_eq!(launches(&factory), browsers);
        }
    }

    /// A provider may give its customer another public address for each address of
    /// the site, and the cookies count for only one of them.
    #[tokio::test]
    async fn the_cookies_go_where_they_are_accepted() {
        let site = |name: &'static str, accepts: bool, visits: Arc<Mutex<Vec<&'static str>>>| {
            Router::new().fallback(move |request: Request| async move {
                visits.lock().unwrap().push(name);
                let cookies = request.headers().get("cookie").cloned();
                let known = cookies.is_some_and(|value| value == "cf_clearance=ok");
                match known && accepts {
                    true => name.into_response(),
                    false => {
                        let mark = [("cf-mitigated", "challenge")];
                        (StatusCode::FORBIDDEN, mark).into_response()
                    }
                }
            })
        };
        let one = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = one.local_addr().unwrap().port();
        let Ok(two) = TcpListener::bind(("127.0.0.2", port)).await else {
            // Only Linux and Windows have more than one address here.
            return;
        };
        let visits: Arc<Mutex<Vec<&str>>> = Arc::default();
        let (app_one, app_two) = (
            site("one", false, visits.clone()),
            site("two", true, visits.clone()),
        );
        tokio::spawn(async move { axum::serve(one, app_one).await });
        tokio::spawn(async move { axum::serve(two, app_two).await });

        let (service, factory) = service("ok");
        let mut service = Arc::into_inner(service).unwrap();
        // Nobody is at the second.
        let addresses = ["127.0.0.1", "127.0.0.3", "127.0.0.2"];
        service.clients.addresses = addresses.map(|address| address.parse().unwrap()).into();
        let host = format!("http://localhost:{port}");
        let post = call(&[("x-hostname", &host)], "x=1");
        for _ in 0..2 {
            let got = forward(&service, &post, "/").await.unwrap();
            assert_eq!(
                (got.status(), text(got).await),
                (StatusCode::OK, "two".into())
            );
        }
        assert_eq!(launches(&factory), 1);
        // Without the cookies, with them, and then the second request, which goes
        // straight to the right address.
        assert_eq!(*visits.lock().unwrap(), ["one", "one", "two", "two"]);
    }

    #[tokio::test]
    async fn the_proxy_of_the_header_is_used_for_everything() {
        // As a proxy it answers for every host.
        let (site, (service, factory)) = (site().await, service("ok"));
        let proxy = site.replace("http://", "http://user:p%40ss@");
        let headers = [("x-hostname", "http://a.test:81"), ("x-proxy", &proxy)];
        let got = forward(&service, &call(&headers, ""), "/page").await;
        assert!(
            text(got.unwrap())
                .await
                .starts_with("GET http://a.test:81/page ")
        );
        let used = factory.launches.lock().unwrap()[0].1.clone().unwrap();
        assert_eq!(
            (&used.url, used.username.as_str(), used.password.as_str()),
            (&site, "user", "p@ss")
        );
        let headers = [("x-hostname", "a.test"), ("x-proxy", "ftp://p:1")];
        assert!(forward(&service, &call(&headers, ""), "/").await.is_err());
    }

    #[test]
    fn refusals() {
        let of = |status: u16, headers: &[(&'static str, &'static str)]| {
            let headers = headers.iter().map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            });
            refusal(StatusCode::from_u16(status).unwrap(), &headers.collect())
        };
        let cloudflare = ("server", "cloudflare");
        let html = ("content-type", "text/html; charset=UTF-8");
        let challenge = [cloudflare, html, ("cf-mitigated", "challenge")];
        assert_eq!(of(403, &challenge), Some(Refusal::Challenge));
        assert_eq!(of(403, &[cloudflare, html]), Some(Refusal::Block));
        assert_eq!(
            of(403, &[("server", "ddos-guard")]),
            Some(Refusal::Challenge)
        );
        // These come from the site.
        let passed = ("cf-cache-status", "DYNAMIC");
        assert_eq!(of(403, &[cloudflare, html, passed]), None);
        assert_eq!(
            of(403, &[cloudflare, ("content-type", "application/json")]),
            None
        );
        assert_eq!(of(403, &[("server", "nginx"), html]), None);
        assert_eq!(of(200, &[cloudflare, html]), None);
        assert_eq!(of(200, &[("server", "ddos-guard")]), None);
    }

    #[test]
    fn addresses() {
        let of = |host: &str, uri: &'static str| {
            address(host, &Uri::from_static(uri)).map(|url| url.to_string())
        };
        assert_eq!(of("a.test", "/x?y=1").unwrap(), "https://a.test/x?y=1");
        assert_eq!(of("http://a.test:81", "/").unwrap(), "http://a.test:81/");
        // The path cannot name another host.
        assert_eq!(
            of("a.test", "//b.test/x").unwrap(),
            "https://a.test//b.test/x"
        );
        for bad in ["", "ftp://a.test", "a.test/path", "u:p@a.test", "a.test?x"] {
            assert!(of(bad, "/").is_err(), "{bad}");
        }
    }
}
