//! Answering a proxy's request for credentials.
//!
//! A proxy setting carries no credentials in either engine, and WebDriver has
//! no command for them. The browser reports the challenge as an event, over the
//! DevTools protocol in Chromium and over BiDi in Firefox, and gets the answer
//! the same way. Command-line extensions, the old trick, no longer load.

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    rpc::{Event, Rpc},
    types::Proxy,
};

/// A paused request that nobody answers stalls the page, so a reply that does
/// not get through promptly is better given up.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// How many requests to remember; forgetting them costs one more attempt each.
const MAX_REMEMBERED: usize = 4096;

/// Works until dropped.
pub struct ProxyAuth {
    _connection: Rpc,
}

impl ProxyAuth {
    /// Attaches to the page of a browser that chromedriver owns. Dropping the
    /// result only closes our connection, so the browser stays.
    pub async fn chromium(debugger_address: &str, proxy: &Proxy) -> Result<ProxyAuth> {
        let attach = async {
            let url = page_socket(debugger_address).await?;
            let (events, queue) = mpsc::unbounded_channel();
            let connection = Rpc::connect(&url, move |event| drop(events.send(event))).await?;
            intercept(&connection, "", queue, proxy).await?;
            Ok(ProxyAuth {
                _connection: connection,
            })
        };
        tokio::time::timeout(ATTACH_TIMEOUT, attach)
            .await
            .context("attach to the browser")?
    }

    /// `socket_url` is the `webSocketUrl` capability of a geckodriver session.
    pub async fn firefox(socket_url: &str, proxy: &Proxy) -> Result<ProxyAuth> {
        let (events, queue) = mpsc::unbounded_channel();
        let connection = Rpc::connect(socket_url, move |event| drop(events.send(event))).await?;
        tokio::spawn(answer_firefox(connection.clone(), queue, proxy.clone()));
        // The intercept is what holds the request. Without it the event still
        // comes, but answering it fails with "no such request".
        connection
            .call("network.addIntercept", json!({"phases": ["authRequired"]}))
            .await?;
        connection
            .call(
                "session.subscribe",
                json!({"events": ["network.authRequired"]}),
            )
            .await?;
        Ok(ProxyAuth {
            _connection: connection,
        })
    }
}

/// Starts answering on a DevTools session (empty for a page connection), given
/// the queue of its events.
pub async fn intercept(
    connection: &Rpc,
    session: &str,
    queue: mpsc::UnboundedReceiver<Event>,
    proxy: &Proxy,
) -> Result<()> {
    tokio::spawn(answer_chromium(
        connection.clone(),
        session.to_string(),
        queue,
        proxy.clone(),
    ));
    let params = json!({"handleAuthRequests": true, "patterns": [{"urlPattern": "*"}]});
    connection.call_in(session, "Fetch.enable", params).await?;
    Ok(())
}

async fn page_socket(debugger_address: &str) -> Result<String> {
    let http = reqwest::Client::builder().no_proxy().build()?;
    let targets: Value = http
        .get(format!("http://{debugger_address}/json/list"))
        .send()
        .await?
        .json()
        .await?;
    let page = targets
        .as_array()
        .into_iter()
        .flatten()
        .find(|target| target["type"] == "page");
    match page.and_then(|page| page["webSocketDebuggerUrl"].as_str()) {
        Some(url) => Ok(url.to_string()),
        None => bail!("no page at {debugger_address}"),
    }
}

fn reply(connection: Rpc, session: String, method: &'static str, params: Value) {
    tokio::spawn(async move {
        let sent = connection.call_in(&session, method, params);
        match tokio::time::timeout(REPLY_TIMEOUT, sent).await {
            Ok(Ok(_)) => {}
            // Usual for a request that the page has cancelled meanwhile.
            Ok(Err(err)) => tracing::debug!(err = format!("{err:#}"), "reply to a held request"),
            Err(_) => tracing::debug!(method, "the browser did not take the reply in time"),
        }
    });
}

/// Interception holds every request, so each one is let go.
async fn answer_chromium(
    connection: Rpc,
    session: String,
    mut queue: mpsc::UnboundedReceiver<Event>,
    proxy: Proxy,
) {
    let mut tried = Tried::default();
    while let Some(event) = queue.recv().await {
        let id = &event.params["requestId"];
        let (method, params) = match event.method.as_str() {
            "Fetch.requestPaused" => ("Fetch.continueRequest", json!({"requestId": id})),
            "Fetch.authRequired" => {
                let from_proxy = event.params["authChallenge"]["source"] == "Proxy";
                let answer = match (from_proxy, tried.first(id)) {
                    (false, _) => json!({"response": "Default"}),
                    (true, true) => json!({
                        "response": "ProvideCredentials",
                        "username": proxy.username,
                        "password": proxy.password,
                    }),
                    (true, false) => json!({"response": "CancelAuth"}),
                };
                log_answer(
                    &event.params["request"]["url"],
                    &answer["response"],
                    answer["response"] == "CancelAuth",
                );
                (
                    "Fetch.continueWithAuth",
                    json!({"requestId": id, "authChallengeResponse": answer}),
                )
            }
            _ => continue,
        };
        reply(connection.clone(), session.clone(), method, params);
    }
}

async fn answer_firefox(connection: Rpc, mut queue: mpsc::UnboundedReceiver<Event>, proxy: Proxy) {
    let mut tried = Tried::default();
    while let Some(event) = queue.recv().await {
        let request = &event.params["request"];
        if event.method != "network.authRequired" || !request["request"].is_string() {
            continue;
        }
        let mut answer = json!({"request": request["request"], "action": "cancel"});
        if tried.first(&request["request"]) {
            answer["action"] = "provideCredentials".into();
            answer["credentials"] = json!({
                "type": "password",
                "username": proxy.username,
                "password": proxy.password,
            });
        }
        log_answer(
            &request["url"],
            &answer["action"],
            answer["action"] == "cancel",
        );
        reply(
            connection.clone(),
            String::new(),
            "network.continueWithAuth",
            answer,
        );
    }
}

/// "The browser never asked" and "the credentials are wrong" look the same from
/// outside: both end as a 407.
fn log_answer(url: &Value, answer: &Value, rejected: bool) {
    let (url, answer) = (url.as_str(), answer.as_str());
    if rejected {
        tracing::warn!(url, "the proxy rejected the supplied credentials");
    } else {
        tracing::debug!(url, answer, "answering a request for credentials");
    }
}

/// Requests that already got the credentials. A proxy that rejects them asks
/// again, and answering for ever wedges the browser; cancelling fails the
/// navigation instead.
#[derive(Default)]
struct Tried(HashSet<String>);

impl Tried {
    fn first(&mut self, id: &Value) -> bool {
        if self.0.len() >= MAX_REMEMBERED {
            self.0.clear();
        }
        self.0.insert(id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{super::rpc::testing::fake_server, *};

    fn proxy() -> Proxy {
        Proxy {
            url: "http://proxy:1".into(),
            username: "user".into(),
            password: "pass".into(),
        }
    }

    /// Replies to every command, sends `events` after the last setup command
    /// and passes on what comes in answer to them.
    async fn browser(
        last_setup: &'static str,
        events: Vec<Value>,
    ) -> (String, mpsc::UnboundedReceiver<Value>) {
        let (log, seen) = mpsc::unbounded_channel();
        let url = fake_server(move |command| {
            let mut replies = vec![json!({"id": command["id"], "result": {}})];
            if command["method"] == last_setup {
                replies.extend(events.clone());
            }
            log.send(command).unwrap();
            replies
        })
        .await;
        (url, seen)
    }

    #[tokio::test]
    async fn chromium_lets_requests_go_and_offers_credentials_once() {
        let challenge = |id: &str, source: &str| {
            json!({"method": "Fetch.authRequired", "params": {
                "requestId": id, "request": {"url": "http://x/"}, "authChallenge": {"source": source},
            }})
        };
        let events = vec![
            json!({"method": "Fetch.requestPaused", "params": {"requestId": "r1"}}),
            challenge("r2", "Proxy"),
            challenge("r2", "Proxy"),
            challenge("r3", "Server"),
        ];
        let (url, mut seen) = browser("Fetch.enable", events).await;
        let (sender, queue) = mpsc::unbounded_channel();
        let rpc = Rpc::connect(&url, move |event| drop(sender.send(event)))
            .await
            .unwrap();
        intercept(&rpc, "", queue, &proxy()).await.unwrap();

        let enable = seen.recv().await.unwrap();
        assert_eq!(enable["params"]["handleAuthRequests"], true);
        let mut answers = Vec::new();
        for _ in 0..4 {
            let command = seen.recv().await.unwrap();
            let params = &command["params"];
            answers.push(format!(
                "{} {} {}",
                params["requestId"].as_str().unwrap(),
                command["method"].as_str().unwrap(),
                params["authChallengeResponse"]
            ));
        }
        answers.sort();
        assert_eq!(
            answers,
            [
                r#"r1 Fetch.continueRequest null"#,
                r#"r2 Fetch.continueWithAuth {"password":"pass","response":"ProvideCredentials","username":"user"}"#,
                r#"r2 Fetch.continueWithAuth {"response":"CancelAuth"}"#,
                r#"r3 Fetch.continueWithAuth {"response":"Default"}"#,
            ]
        );
    }

    #[tokio::test]
    async fn firefox_offers_credentials_once() {
        let challenge = json!({"type": "event", "method": "network.authRequired", "params": {
            "request": {"request": "7", "url": "http://x/"},
        }});
        let (url, mut seen) =
            browser("session.subscribe", vec![challenge.clone(), challenge]).await;
        let _auth = ProxyAuth::firefox(&url, &proxy()).await.unwrap();
        // The intercept comes before the subscription.
        assert_eq!(seen.recv().await.unwrap()["method"], "network.addIntercept");
        assert_eq!(seen.recv().await.unwrap()["method"], "session.subscribe");
        let mut answers = [seen.recv().await.unwrap(), seen.recv().await.unwrap()]
            .map(|command| command["params"].to_string());
        answers.sort();
        assert_eq!(
            answers,
            [
                r#"{"action":"cancel","request":"7"}"#,
                r#"{"action":"provideCredentials","credentials":{"password":"pass","type":"password","username":"user"},"request":"7"}"#,
            ]
        );
    }

    #[test]
    fn the_memory_of_requests_is_bounded() {
        let mut tried = Tried::default();
        for id in 0..MAX_REMEMBERED + 10 {
            assert!(tried.first(&json!(id.to_string())));
        }
        assert!(!tried.first(&json!((MAX_REMEMBERED + 5).to_string())));
        assert!(tried.0.len() <= MAX_REMEMBERED);
    }
}
