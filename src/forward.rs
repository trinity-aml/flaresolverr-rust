//! Forwarding ordinary HTTP requests to a site behind a challenge.
//!
//! A request with the header `x-hostname` goes to that host as it is. If the site
//! answers with a challenge, a browser solves it, and the request goes out again
//! with the browser's cookies and user agent. The names of the headers are those
//! of CloudflareBypassForScraping.

use std::{collections::HashMap, sync::Mutex, time::Duration};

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
/// Between two pieces of an answer; a download may take as long as it likes.
const READ_TIMEOUT: Duration = Duration::from_secs(90);

/// Clients to keep, one for each proxy, for the sake of their open connections.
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

#[derive(Default)]
pub struct Clients {
    clients: Mutex<HashMap<Option<Proxy>, reqwest::Client>>,
}

impl Clients {
    fn get(&self, proxy: Option<&Proxy>) -> Result<reqwest::Client> {
        let key = proxy.cloned();
        let mut clients = self.clients.lock().unwrap();
        if let Some(client) = clients.get(&key) {
            return Ok(client.clone());
        }
        let client = proxy::http_client(proxy)?
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()?;
        if clients.len() >= MAX_CLIENTS {
            clients.clear();
        }
        clients.insert(key, client.clone());
        Ok(client)
    }
}

impl Service {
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
        let client = self.clients.get(proxy).context("unusable proxy")?;
        if target.fresh {
            self.clearances.forget(url.as_str(), proxy);
        }
        let known = self.clearances.get(url.as_str(), proxy);
        let sent = call.send(&client, url, known.as_deref());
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
        let sent = call.send(&client, url, Some(&clearance));
        let response = ctx.run(sent).await??;
        if refusal(response.status(), response.headers()).is_some() {
            tracing::warn!(
                host = url.host_str(),
                "the site does not accept the browser's cookies from another program"
            );
        }
        Ok(response)
    }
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
