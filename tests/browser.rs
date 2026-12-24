//! Real browsers against fake challenges. Nothing leaves this machine: the test
//! server is the proxy of the browsers, and so every site there is.
//!
//!     cargo test --test browser -- --ignored

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::Request as HttpRequest,
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use flaresolverr::{
    browser::{
        Client, Cookie, Proxy, Request, Resolved, Widget, chromium,
        client::launch,
        factory::{Browsers, Factory},
    },
    config::{Backend, Config},
    ctx::Ctx,
    logging,
};

#[derive(Clone, Copy, PartialEq)]
enum Browser {
    Chromedriver,
    Direct,
    Firefox,
}

/// The widget: a cross-site iframe in a closed shadow root, as Cloudflare builds
/// it. The real host name would not do: Chrome only opens that with HTTPS.
const WIDGET: &str = r#"
<div id="widget"></div>
<script>
    const frame = document.createElement('iframe');
    frame.src = 'http://frame.test/challenges.cloudflare.com/widget';
    frame.width = 300;
    frame.height = 65;
    document.getElementById('widget').attachShadow({mode: 'closed'}).append(frame);
</script>"#;

/// The script of the widget. Like the real one it hears from its frames by one
/// listener, and a second copy of it does nothing.
const WIDGET_API: &str = r#"
if (!window.turnstile) {
    let done = () => {};
    addEventListener('message', () => done());
    window.turnstile = {render: (place, options) => {
        done = () => options.callback('for ' + options.sitekey);
        const frame = document.createElement('iframe');
        frame.src = 'http://frame.test/challenges.cloudflare.com/widget';
        frame.width = 300;
        frame.height = 65;
        const host = document.createElement('div');
        host.attachShadow({mode: 'closed'}).append(frame);
        document.querySelector(place).replaceChildren(host);
    }};
    if (window.renderWidget) renderWidget();
}
"#;

/// The checkbox, in another one, and where it is in the real widget: on the left,
/// half way down, or on the right in some languages. Only a real click counts.
const CHECKBOX: &str = r#"<body style="margin: 0; padding: 22px 16px"><div id="host"></div><script>
    if (/^(ar|fa|he)/.test(navigator.language)) document.documentElement.dir = 'rtl';
    const root = document.getElementById('host').attachShadow({mode: 'closed'});
    root.innerHTML = '<label><input type="checkbox"> Verify</label>';
    root.querySelector('input').addEventListener('click', event => {
        if (event.isTrusted) setTimeout(() => parent.postMessage('passed', '*'), 800);
    });
</script></body>"#;

const PASS: &str = "document.cookie = 'cf_clearance=ok; path=/'; location.reload();";

fn challenge(body: &str) -> Response {
    let page =
        format!("<html><head><title>Just a moment...</title></head><body>{body}</body></html>");
    (StatusCode::FORBIDDEN, Html(page)).into_response()
}

fn site(request: &HttpRequest) -> Response {
    let cookies = request.headers().get(header::COOKIE);
    let cookies = cookies.and_then(|value| value.to_str().ok()).unwrap_or("");
    let host = request.uri().host().unwrap_or_default();
    match (host, request.uri().path()) {
        ("frame.test", "/api.js") => {
            ([(header::CONTENT_TYPE, "text/javascript")], WIDGET_API).into_response()
        }
        ("frame.test", _) => Html(CHECKBOX).into_response(),
        ("site.test", "/cdn-cgi/trace") => "h=site.test\nloc=XX\n".into_response(),
        // A site without Cloudflare.
        ("strict.test", "/login") => {
            let policy = "script-src http://frame.test; frame-src http://frame.test";
            let policy = [(header::CONTENT_SECURITY_POLICY, policy)];
            let page = "<title>Login</title><script src=\"http://frame.test/api.js\"></script>";
            (policy, Html(page)).into_response()
        }
        ("strict.test", _) => {
            let policy = [(header::CONTENT_SECURITY_POLICY, "default-src 'none'")];
            (
                StatusCode::NOT_FOUND,
                policy,
                Html("<title>Nothing</title>"),
            )
                .into_response()
        }
        ("site.test", "/turnstile") => Html(format!(
            r#"<title>Form</title>{WIDGET}<input type="hidden" name="cf-turnstile-response">
            <script>addEventListener('message', () => {{
                document.getElementsByName('cf-turnstile-response')[0].value = 'token-1';
            }})</script>"#
        ))
        .into_response(),
        ("site.test", "/file") if cookies.contains("cf_clearance=ok") => {
            let kind = [
                (header::CONTENT_TYPE, "application/x-bittorrent"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"a.torrent\"",
                ),
            ];
            (kind, "d8:announce0:e").into_response()
        }
        ("site.test", _) if cookies.contains("cf_clearance=ok") => {
            Html("<title>Welcome</title><p>solved</p>").into_response()
        }
        ("site.test", "/widget") => challenge(&format!(
            "{WIDGET}<script>addEventListener('message', () => {{ {PASS} }})</script>"
        )),
        ("site.test", "/button") => challenge(&format!(
            r#"<button onclick="if (event.isTrusted) {{ {PASS} }}">Verify you are human</button>"#
        )),
        ("site.test", "/wait" | "/file") => challenge(&format!(
            "<script>setTimeout(() => {{ {PASS} }}, 2000)</script>"
        )),
        ("site.test", "/hopeless") => challenge("<p>Checking your browser</p>"),
        ("site.test", "/missing") => {
            (StatusCode::NOT_FOUND, Html("<title>Nothing</title>")).into_response()
        }
        // `?<port>` is that of the STUN server.
        ("site.test", "/webrtc") => Html(format!(
            r#"<title>Call</title><p id="state"></p><script>
            const peer = new RTCPeerConnection({{iceServers: [{{urls: 'stun:127.0.0.1:{port}'}}]}});
            peer.createDataChannel('data');
            peer.createOffer().then(offer => peer.setLocalDescription(offer))
                .then(() => state.textContent = 'gathering');</script>"#,
            port = request.uri().query().unwrap_or_default(),
        ))
        .into_response(),
        ("site.test", path) => Html(format!(
            r#"<title>Page</title><p>{path} cookies: {cookies}</p><p id="state"></p><script>
            let frames = 0;
            (function draw() {{
                state.textContent = document.visibilityState + (++frames > 5 ? ' and drawn' : '');
                requestAnimationFrame(draw);
            }})();</script>"#
        ))
        .into_response(),
        _ => StatusCode::BAD_GATEWAY.into_response(),
    }
}

struct Lab {
    client: Arc<dyn Client>,
    /// `<method> <host><path>` of what the browser asked for.
    log: Arc<Mutex<Vec<String>>>,
}

impl Lab {
    async fn start(browser: Browser) -> Lab {
        Lab::start_in("", browser).await
    }

    async fn start_in(language: &str, browser: Browser) -> Lab {
        // `LOG_LEVEL=debug` shows what the browsers do.
        logging::install(Config::load().0.log_level);
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let requests = log.clone();
        let app = Router::new().fallback(move |request: HttpRequest<Body>| async move {
            let line = format!("{} {}", request.method(), request.uri());
            requests.lock().unwrap().push(line);
            site(&request)
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Proxy {
            url: format!("http://{}", listener.local_addr().unwrap()),
            ..Proxy::default()
        };
        tokio::spawn(async move { axum::serve(listener, app).await });

        let (ctx, mut config) = (Ctx::background(), Config::default());
        config.browser_language = language.into();
        let client = match browser {
            Browser::Direct => {
                let path = flaresolverr::browser::find::chrome().expect("Chrome is installed");
                config.browser_path = path.to_string_lossy().into();
                launch(&ctx, chromium::direct(config.browser(), Some(proxy))).await
            }
            Browser::Chromedriver | Browser::Firefox => {
                config.browser_backend = match browser {
                    Browser::Firefox => Backend::Geckodriver,
                    _ => Backend::Chromedriver,
                };
                Browsers::default()
                    .create(&ctx, &config, Some(&proxy))
                    .await
            }
        };
        let client = client.unwrap();
        Lab { client, log }
    }

    async fn get(&self, path: &str, change: impl FnOnce(&mut Request)) -> anyhow::Result<Resolved> {
        let mut request = Request {
            url: format!("http://site.test{path}"),
            max_timeout_ms: std::env::var("MS").map_or(40_000, |v| v.parse().unwrap()),
            ..Request::default()
        };
        change(&mut request);
        self.client.resolve(&Ctx::background(), request).await
    }

    async fn solves(self, path: &str) {
        let got = self.get(path, |_| {}).await;
        self.client.close().await;
        let got = got.unwrap_or_else(|err| panic!("{err:#}\n{:#?}", self.log.lock().unwrap()));
        assert_eq!(got.message, "Challenge solved!");
        let page = &got.solution;
        assert!(page.response.contains("<p>solved</p>"), "{}", page.response);
        assert_eq!(page.status, 200);
        assert_eq!(page.url, format!("http://site.test{path}"));
        assert!(
            page.cookies
                .iter()
                .any(|cookie| cookie.name == "cf_clearance")
        );
    }
}

async fn reads_a_page(browser: Browser) {
    let lab = Lab::start(browser).await;
    let cookie = Cookie {
        name: "mine".into(),
        value: "1".into(),
        ..Cookie::default()
    };
    let got = lab.get("/page", |request| {
        request.cookies = vec![cookie];
        request.wait_in_seconds = 1;
    });
    let got = got.await;
    let user_agent = lab.client.user_agent(&Ctx::background()).await.unwrap();
    lab.client.close().await;
    let got = got.unwrap();
    assert_eq!(got.message, "Challenge not detected!");
    assert!(
        got.solution.response.contains("/page cookies: mine=1"),
        "{}",
        got.solution.response
    );
    // Challenges do not run in a hidden page.
    assert!(
        got.solution.response.contains("visible and drawn"),
        "{}",
        got.solution.response
    );
    assert_eq!(got.solution.user_agent, user_agent);
    assert!(!user_agent.contains("Headless"), "{user_agent}");
}

async fn reports_the_status(browser: Browser) {
    let lab = Lab::start(browser).await;
    let got = lab.get("/missing", |_| {}).await;
    lab.client.close().await;
    assert_eq!(got.unwrap().solution.status, 404);
}

/// WebRTC goes over UDP, past the proxy, and would show a site the real address.
async fn keeps_webrtc_behind_the_proxy(browser: Browser) {
    let stun = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = stun.local_addr().unwrap().port();
    let lab = Lab::start(browser).await;
    let path = format!("/webrtc?{port}");
    let got = lab.get(&path, |request| request.wait_in_seconds = 3).await;
    lab.client.close().await;
    let page = got.unwrap().solution.response;
    assert!(page.contains(">gathering<"), "{page}");
    let leaked = stun.try_recv(&mut [0; 64]);
    assert!(leaked.is_err(), "a packet of {leaked:?} bytes");
}

async fn gets_a_token(browser: Browser) {
    let lab = Lab::start(browser).await;
    // The page has a widget but works without it.
    let plain = lab.get("/turnstile", |_| {}).await;
    let clicked = lab
        .get("/turnstile", |request| request.tabs_till_verify = Some(1))
        .await;
    lab.client.close().await;
    let _ = plain;
    assert_eq!(clicked.unwrap().solution.turnstile_token, "token-1");
}

/// The browser saves the file, and the challenge stays on screen.
async fn brings_the_cookies_from_a_download(browser: Browser) {
    let lab = Lab::start(browser).await;
    let got = lab.get("/file", |request| request.return_only_cookies = true);
    let got = got.await;
    // The browser is still good for the next request.
    let next = lab.get("/", |_| {}).await;
    lab.client.close().await;
    let cookies = got.unwrap().solution.cookies;
    assert!(cookies.iter().any(|cookie| cookie.name == "cf_clearance"));
    assert!(next.unwrap().solution.response.contains("solved"));
}

/// The site has just refused it, so it must not pass for a solution.
async fn an_old_cookie_is_no_solution(browser: Browser) {
    let lab = Lab::start(browser).await;
    let old = Cookie {
        name: "cf_clearance".into(),
        value: "old".into(),
        ..Cookie::default()
    };
    let got = lab.get("/hopeless", |request| {
        request.cookies = vec![old];
        request.return_only_cookies = true;
    });
    let got = got.await;
    lab.client.close().await;
    let err = got.expect_err("nothing was solved");
    assert!(format!("{err:#}").contains("challenge"), "{err:#}");
}

/// Everything is the other way round there, the checkbox too.
async fn clicks_a_challenge_in_hebrew(browser: Browser) {
    let lab = Lab::start_in("he-IL", browser).await;
    let widget = lab.get("/", |request| {
        request.widget = Some(Widget {
            sitekey: "0x1".into(),
            api: Some("http://frame.test/api.js".into()),
            ..Widget::default()
        });
    });
    let widget = widget.await;
    lab.solves("/widget").await;
    assert_eq!(widget.unwrap().solution.turnstile_token, "for 0x1");
}

async fn solves_a_widget_on_its_own(browser: Browser) {
    let lab = Lab::start(browser).await;
    let widget = Widget {
        sitekey: "0x1".into(),
        api: Some("http://frame.test/api.js".into()),
        ..Widget::default()
    };
    let on_strict_site = Some(widget.clone());
    let got = lab.get("/hopeless", |request| request.widget = Some(widget));
    let got = got.await;
    let strict = lab.get("", |request| {
        request.url = "http://strict.test/login".into();
        request.widget = on_strict_site;
    });
    let strict = strict.await;
    lab.client.close().await;
    for got in [got, strict] {
        assert_eq!(got.unwrap().solution.turnstile_token, "for 0x1");
    }
    let log = lab.log.lock().unwrap().join("\n");
    assert!(!log.contains("/hopeless"), "{log}");
}

/// Chromium gives up early here, Firefox after its 30 seconds.
async fn gives_up(browser: Browser) {
    let lab = Lab::start(browser).await;
    let got = lab.get("/hopeless", |_| {}).await;
    // The browser is still good for the next request.
    let next = lab.get("/page", |_| {}).await;
    lab.client.close().await;
    let err = format!("{:#}", got.expect_err("it cannot be solved"));
    assert!(err.contains("challenge"), "{err}");
    assert_eq!(next.unwrap().message, "Challenge not detected!");
}

macro_rules! tests {
    ($($name:ident: $browser:expr;)*) => {$(
        mod $name {
            use super::*;

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn reads_a_page() {
                super::reads_a_page($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn clicks_the_checkbox_in_closed_shadow_roots() {
                Lab::start($browser).await.solves("/widget").await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn waits_for_a_challenge_that_needs_no_click() {
                Lab::start($browser).await.solves("/wait").await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn reports_the_status() {
                super::reports_the_status($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn keeps_webrtc_behind_the_proxy() {
                super::keeps_webrtc_behind_the_proxy($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn gets_a_token() {
                super::gets_a_token($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn brings_the_cookies_from_a_download() {
                super::brings_the_cookies_from_a_download($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn an_old_cookie_is_no_solution() {
                super::an_old_cookie_is_no_solution($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn clicks_a_challenge_in_hebrew() {
                super::clicks_a_challenge_in_hebrew($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn solves_a_widget_on_its_own() {
                super::solves_a_widget_on_its_own($browser).await;
            }

            #[tokio::test]
            #[ignore = "starts a real browser"]
            async fn gives_up() {
                super::gives_up($browser).await;
            }
        }
    )*};
}

tests! {
    chromedriver: Browser::Chromedriver;
    direct: Browser::Direct;
    firefox: Browser::Firefox;
}

#[tokio::test]
#[ignore = "starts a real browser"]
async fn chromium_clicks_a_button() {
    Lab::start(Browser::Chromedriver)
        .await
        .solves("/button")
        .await;
}
