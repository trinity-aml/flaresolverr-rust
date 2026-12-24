use std::{collections::VecDeque, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStderr, Command},
    sync::{mpsc, oneshot, watch},
};
use url::Url;

use super::{Engine, Profile};
use crate::browser::{
    common::{cookie_path, first_non_empty, normalize_headers},
    display::Display,
    proxy_auth,
    rpc::{Event, Rpc},
    targets::ClickTarget,
    types::{BrowserConfig, Cookie, DocumentResponse, Proxy},
};

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_BUDGET: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(2);

/// A script fails when its page is replaced underneath it. It is then run again
/// in the new page.
const EVALUATE_ATTEMPTS: usize = 50;
const EVALUATE_RETRY: Duration = Duration::from_millis(100);

/// What the events have told about the page.
#[derive(Clone, Debug, Default)]
struct PageState {
    top_frame: String,
    /// How many documents the top frame has had.
    commits: u64,
    loaded: bool,
    response: Option<DocumentResponse>,
}

pub struct Direct {
    config: BrowserConfig,
    proxy: Option<Proxy>,
    headless: bool,
    profile: Option<Profile>,
    display: Option<Display>,
    chrome: Option<Child>,
    page: Option<PageSession>,
}

struct PageSession {
    rpc: Rpc,
    target: String,
    session: String,
    state: watch::Receiver<PageState>,
}

impl PageSession {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.rpc.call_in(&self.session, method, params).await
    }
}

/// What chromedriver adds by itself, so that a page sees the same browser either
/// way.
const DRIVER_ARGS: [&str; 18] = [
    "--allow-pre-commit-input",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    // Our window is outside the screen. Without this, Chrome counts that as
    // covered: pages are hidden, draw nothing, and mouse events never return.
    "--disable-backgrounding-occluded-windows",
    "--disable-client-side-phishing-detection",
    "--disable-default-apps",
    "--disable-features=IgnoreDuplicateNavs,Prewarm",
    "--disable-hang-monitor",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-sync",
    "--no-default-browser-check",
    "--no-first-run",
    "--no-service-autorun",
    "--password-store=basic",
    "--remote-debugging-port=0",
    "--test-type=webdriver",
    "--use-mock-keychain",
];

impl Direct {
    pub fn new(config: BrowserConfig, proxy: Option<Proxy>) -> Direct {
        Direct {
            config,
            proxy,
            headless: false,
            profile: None,
            display: None,
            chrome: None,
            page: None,
        }
    }

    fn page(&self) -> Result<&PageSession> {
        self.page.as_ref().context("the browser is not running")
    }

    async fn attach(&mut self, url: &str) -> Result<()> {
        let (state, watched) = watch::channel(PageState::default());
        let (requests, held) = mpsc::unbounded_channel();
        let (dialogs, mut opened) = mpsc::unbounded_channel();
        let rpc = Rpc::connect(url, move |event| {
            if event.method.starts_with("Fetch.") {
                let _ = requests.send(event);
            } else if event.method == "Page.javascriptDialogOpening" {
                let _ = dialogs.send(event.session);
            } else {
                state.send_modify(|state| follow(state, &event));
            }
        })
        .await?;

        let target = first_page(&rpc).await?;
        let attached = rpc
            .call(
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
            )
            .await?;
        let session = attached["sessionId"].as_str().context("no session")?;
        let page = self.page.insert(PageSession {
            rpc,
            // A page's target and its top frame have the same id.
            target,
            session: session.to_string(),
            state: watched,
        });

        // An open alert() blocks every script until somebody answers it.
        let connection = page.rpc.clone();
        tokio::spawn(async move {
            while let Some(session) = opened.recv().await {
                let accept = json!({"accept": true});
                let _ = connection
                    .call_in(&session, "Page.handleJavaScriptDialog", accept)
                    .await;
            }
        });
        // Runtime stays off: pages can tell that it is on.
        page.call("Page.enable", json!({})).await?;
        page.call("Network.enable", json!({})).await?;
        if let Some(proxy) = self.proxy.as_ref().filter(|proxy| proxy.has_credentials()) {
            proxy_auth::intercept(&page.rpc, &page.session, held, proxy)
                .await
                .context("proxy authentication")?;
        }
        Ok(())
    }
}

async fn first_page(rpc: &Rpc) -> Result<String> {
    loop {
        let targets = rpc.call("Target.getTargets", json!({})).await?;
        if let Some(id) = page_targets(&targets).next() {
            return Ok(id.to_string());
        }
        // Chrome opens its first window a moment after it starts listening.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn page_targets(targets: &Value) -> impl Iterator<Item = &str> {
    let all = targets["targetInfos"].as_array().into_iter().flatten();
    all.filter(|target| target["type"] == "page")
        .filter_map(|target| target["targetId"].as_str())
}

fn follow(state: &mut PageState, event: &Event) {
    let params = &event.params;
    match event.method.as_str() {
        "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
            let id = params["frame"]["id"].as_str().unwrap_or_default();
            state.top_frame = id.to_string();
            state.commits += 1;
            state.loaded = false;
        }
        "Page.loadEventFired" => state.loaded = true,
        // Comes before the document it belongs to is committed, and iframes are
        // documents too. The first one of all has no known top frame yet.
        "Network.responseReceived"
            if params["type"] == "Document"
                && (state.top_frame.is_empty()
                    || params["frameId"] == state.top_frame.as_str()) =>
        {
            let response = &params["response"];
            state.response = Some(DocumentResponse {
                url: response["url"].as_str().unwrap_or_default().to_string(),
                status: response["status"].as_i64().unwrap_or_default(),
                headers: normalize_headers(&response["headers"]),
            });
        }
        _ => {}
    }
}

/// Waits for the address of the DevTools endpoint, which Chrome prints among
/// its messages, and keeps reading them: a full pipe would block Chrome.
async fn endpoint(stderr: ChildStderr) -> Result<String> {
    let (found, address) = oneshot::channel();
    tokio::spawn(async move {
        let mut found = Some(found);
        let mut last = VecDeque::new();
        let mut lines = BufReader::new(stderr).split(b'\n');
        while let Ok(Some(line)) = lines.next_segment().await {
            if found.is_none() {
                continue;
            }
            let line = String::from_utf8_lossy(&line).trim().to_string();
            if let Some(url) = line.strip_prefix("DevTools listening on ") {
                let _ = found.take().map(|found| found.send(Ok(url.to_string())));
            } else if !line.is_empty() {
                last.push_back(line);
                last.truncate(12);
            }
        }
        if let Some(found) = found {
            let _ = found.send(Err(Vec::from(last).join(" | ")));
        }
    });
    match tokio::time::timeout(START_TIMEOUT, address).await {
        Ok(Ok(Ok(url))) => Ok(url),
        Ok(Ok(Err(output))) => bail!("the browser exited at startup: {output}"),
        Ok(Err(_)) => bail!("the browser exited at startup"),
        Err(_) => bail!("the browser did not start listening in {START_TIMEOUT:?}"),
    }
}

#[async_trait]
impl Engine for Direct {
    async fn start(&mut self) -> Result<()> {
        if self.config.browser_path.trim().is_empty() {
            bail!("chrome executable not found");
        }
        let profile = Profile::prepare().await?;
        let profile = self.profile.insert(profile);
        let display = Display::prepare(self.config.headless).await?;
        let display = self.display.insert(display);
        self.headless = display.headless;
        let mut args = DRIVER_ARGS.map(str::to_string).to_vec();
        args.extend(profile.args(&self.config, self.proxy.as_ref(), self.headless)?);
        args.push("about:blank".into());

        tracing::debug!(
            browser = self.config.browser_path,
            ?args,
            "starting the browser"
        );
        let mut command = Command::new(&self.config.browser_path);
        command
            .args(&args)
            .envs(display.envs())
            .envs(self.config.envs())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let chrome = crate::process::end_with_us(&mut command)
            .spawn()
            .with_context(|| format!("start {}", self.config.browser_path))?;
        let stderr = self.chrome.insert(chrome).stderr.take();
        let url = endpoint(stderr.context("no stderr")?).await?;
        self.attach(&url).await.context("attach to the browser")
    }

    async fn tidy(&self) {
        let Ok(page) = self.page() else { return };
        // A navigation that the request has given up on would still finish.
        let _ = page.call("Page.stopLoading", json!({})).await;
        let Ok(targets) = page.rpc.call("Target.getTargets", json!({})).await else {
            return;
        };
        let strays: Vec<&str> = page_targets(&targets)
            .filter(|id| *id != page.target)
            .collect();
        for id in &strays {
            let close = page.rpc.call("Target.closeTarget", json!({"targetId": id}));
            let _ = close.await;
        }
        if !strays.is_empty() {
            tracing::info!(closed = strays.len(), "closed windows that pages opened");
        }
    }

    async fn close(&mut self) {
        let page = self.page.take();
        if let Some(mut chrome) = self.chrome.take() {
            // Asking first lets Chrome finish with its profile; one that still
            // runs would create the files again after we delete them.
            let ask = async {
                if let Some(page) = &page {
                    let _ = page.rpc.call("Browser.close", json!({})).await;
                    let _ = chrome.wait().await;
                }
            };
            let _ = tokio::time::timeout(CLOSE_BUDGET, ask).await;
            if !matches!(chrome.try_wait(), Ok(Some(_))) {
                crate::process::terminate(&mut chrome, STOP_GRACE).await;
            }
        }
        if let Some(profile) = self.profile.take() {
            profile.remove().await;
        }
        if let Some(display) = self.display.take() {
            display.stop().await;
        }
    }

    fn config(&self) -> &BrowserConfig {
        &self.config
    }

    fn headless(&self) -> bool {
        self.headless
    }

    async fn evaluate(&self, expression: &str) -> Result<Value> {
        let page = self.page()?;
        let params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
        });
        for attempt in 1.. {
            match page.call("Runtime.evaluate", params.clone()).await {
                Ok(mut reply) => {
                    let exception = &reply["exceptionDetails"];
                    if exception.is_null() {
                        return Ok(reply["result"]["value"].take());
                    }
                    let details = [&exception["exception"]["description"], &exception["text"]];
                    let details = details.iter().find_map(|text| text.as_str());
                    bail!("javascript error: {}", details.unwrap_or("unknown"));
                }
                Err(err) if attempt < EVALUATE_ATTEMPTS && page_was_replaced(&err) => {
                    tokio::time::sleep(EVALUATE_RETRY).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("the last attempt returns")
    }

    async fn cdp(&self, method: &str, params: Value) -> Result<Value> {
        self.page()?.call(method, params).await
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        let page = self.page()?;
        let mut state = page.state.clone();
        let before = state.borrow().commits;
        let reply = page.call("Page.navigate", json!({"url": url})).await?;
        match reply["errorText"].as_str().unwrap_or_default() {
            // An error status without a body. It still has headers to report.
            "" | "net::ERR_HTTP_RESPONSE_CODE_FAILURE" => {}
            error => bail!("page load error {error}"),
        }
        // Without a loader only the fragment has changed.
        if reply["loaderId"].is_string() {
            state
                .wait_for(|state| state.commits > before && state.loaded)
                .await
                .context("the browser closed the connection")?;
        }
        Ok(())
    }

    async fn cookies(&self, url: &str) -> Result<Vec<Cookie>> {
        let reply = self
            .cdp("Network.getCookies", json!({"urls": [url]}))
            .await?;
        let entries = reply["cookies"].as_array().into_iter().flatten();
        Ok(entries
            .map(|entry| {
                let text = |name: &str| entry[name].as_str().unwrap_or_default().to_string();
                let flag = |name: &str| entry[name].as_bool().unwrap_or_default();
                Cookie {
                    name: text("name"),
                    value: text("value"),
                    domain: text("domain"),
                    path: text("path"),
                    // -1 for a session cookie.
                    expires: entry["expires"]
                        .as_f64()
                        .unwrap_or_default()
                        .trunc()
                        .max(0.0),
                    http_only: flag("httpOnly"),
                    secure: flag("secure"),
                    // Lax is what a cookie without the attribute gets.
                    same_site: first_non_empty(&[&text("sameSite"), "Lax"]).to_string(),
                    ..Cookie::default()
                }
            })
            .collect())
    }

    async fn set_cookies(&self, url: &str, cookies: &[Cookie]) -> Result<()> {
        let parsed = Url::parse(url)?;
        let host = parsed.host_str().unwrap_or_default();
        for cookie in cookies.iter().filter(|cookie| !cookie.name.is_empty()) {
            let mut params = json!({
                "name": cookie.name,
                "value": cookie.value,
                "url": url,
                "domain": first_non_empty(&[&cookie.domain, host]),
                "path": cookie_path(&cookie.path),
                "secure": cookie.secure || parsed.scheme() == "https",
                "httpOnly": cookie.http_only,
            });
            if cookie.expires > 0.0 {
                params["expires"] = cookie.expires.into();
            }
            if ["Strict", "Lax", "None"].contains(&cookie.same_site.trim()) {
                params["sameSite"] = cookie.same_site.trim().into();
            }
            let reply = self.cdp("Network.setCookie", params).await;
            let reply = reply.with_context(|| format!("cookie {:?}", cookie.name))?;
            if reply["success"] == false {
                bail!("cookie {:?}: the browser rejected it", cookie.name);
            }
        }
        Ok(())
    }

    async fn document_response(&self, _: &str) -> Result<Option<DocumentResponse>> {
        Ok(self.page()?.state.borrow().response.clone())
    }

    async fn challenge_frame(&self) -> Result<Option<ClickTarget>> {
        // `pierce` is the point: it opens closed shadow roots.
        let document = self
            .cdp("DOM.getDocument", json!({"depth": -1, "pierce": true}))
            .await?;
        let Some(node) = find_challenge_frame(&document["root"]) else {
            return Ok(None);
        };
        let id = json!({"backendNodeId": node["backendNodeId"]});
        let model = self.cdp("DOM.getBoxModel", id).await?;
        // The corners clockwise from the top left, x before y.
        let corner = |at: usize| model["model"]["border"][at].as_f64().unwrap_or_default();
        let (left, top) = (corner(0), corner(1));
        let (width, height) = (corner(2) - left, corner(5) - top);
        Ok(Some(ClickTarget {
            kind: "iframe".into(),
            tag: "iframe".into(),
            id: attribute(node, "id").to_string(),
            title: attribute(node, "title").to_string(),
            src: attribute(node, "src").to_string(),
            left,
            top,
            width,
            height,
            visible: width > 0.0 && height > 0.0,
            ..ClickTarget::default()
        }))
    }

    /// Clicking the iframe where the checkbox is has to do here.
    async fn tick_checkbox(&self) -> Result<bool> {
        Ok(false)
    }
}

fn page_was_replaced(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    [
        "Execution context was destroyed",
        "Cannot find default execution context",
        "Inspected target navigated or closed",
    ]
    .iter()
    .any(|known| text.contains(known))
}

fn find_challenge_frame(node: &Value) -> Option<&Value> {
    let is_frame = node["nodeName"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case("iframe"));
    if is_frame && attribute(node, "src").contains("challenges.cloudflare.com") {
        return Some(node);
    }
    // Shadow roots and the documents of iframes are not among the children.
    let lists = ["children", "shadowRoots"].into_iter();
    lists
        .filter_map(|name| node[name].as_array())
        .flatten()
        .chain(node.get("contentDocument"))
        .find_map(find_challenge_frame)
}

/// DevTools lists attributes as name, value, name, value…
fn attribute<'a>(node: &'a Value, name: &str) -> &'a str {
    let list = node["attributes"].as_array().map(Vec::as_slice);
    list.unwrap_or_default()
        .as_chunks()
        .0
        .iter()
        .find(|[own, _]| own == name)
        .and_then(|[_, value]| value.as_str())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(method: &str, params: Value) -> Event {
        Event {
            method: method.into(),
            params,
            session: "s".into(),
        }
    }

    #[test]
    fn events_of_iframes_do_not_count() {
        let received = |frame: &str, status: i64| {
            event(
                "Network.responseReceived",
                json!({"type": "Document", "frameId": frame, "response": {
                    "url": "http://x/", "status": status, "headers": {"A": "b"},
                }}),
            )
        };
        let navigated = |frame: Value| event("Page.frameNavigated", json!({"frame": frame}));
        let mut state = PageState::default();
        follow(&mut state, &received("top", 403));
        follow(&mut state, &navigated(json!({"id": "top"})));
        follow(&mut state, &received("child", 200));
        follow(
            &mut state,
            &navigated(json!({"id": "child", "parentId": "top"})),
        );
        assert_eq!((state.commits, state.loaded), (1, false));
        follow(&mut state, &event("Page.loadEventFired", json!({})));
        assert!(state.loaded);
        assert_eq!(state.response.as_ref().unwrap().status, 403);
        follow(&mut state, &received("top", 200));
        follow(&mut state, &navigated(json!({"id": "top"})));
        assert_eq!((state.commits, state.loaded), (2, false));
        assert_eq!(state.response.unwrap().status, 200);
    }

    #[test]
    fn the_widget_is_found_through_closed_shadow_roots() {
        let frame =
            |src: &str| json!({"nodeName": "IFRAME", "attributes": ["id", "w", "src", src]});
        let widget = "https://challenges.cloudflare.com/turnstile";
        let document = json!({"nodeName": "#document", "children": [
            frame("https://ads.test/"),
            {"nodeName": "DIV", "shadowRoots": [
                {"nodeName": "#document-fragment", "shadowRootType": "closed", "children": [frame(widget)]},
            ]},
        ]});
        let found = find_challenge_frame(&document).unwrap();
        assert_eq!(
            (attribute(found, "id"), attribute(found, "src")),
            ("w", widget)
        );
        assert!(find_challenge_frame(&document["children"][0]).is_none());

        let nested =
            json!({"nodeName": "IFRAME", "contentDocument": {"children": [frame(widget)]}});
        assert!(find_challenge_frame(&nested).is_some());
    }

    #[tokio::test]
    async fn a_browser_that_does_not_start_is_reported_with_its_output() {
        let config = BrowserConfig {
            browser_path: "/bin/false".into(),
            ..BrowserConfig::default()
        };
        let mut direct = Direct::new(config, None);
        let err = direct.start().await.unwrap_err();
        assert!(err.to_string().contains("exited at startup"), "{err:#}");
        let dir = direct.profile.as_ref().unwrap().dir.clone();
        direct.close().await;
        assert!(!dir.exists());
    }
}
