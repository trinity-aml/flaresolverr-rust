//! JSON commands and events over a WebSocket: the transport that the Chrome
//! DevTools protocol and WebDriver BiDi have in common.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    task::AbortHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::json::from_browser;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A whole page may come back in one message.
const MAX_MESSAGE: usize = 256 << 20;

#[derive(Clone, Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
    /// The DevTools session it belongs to; empty for BiDi.
    pub session: String,
}

/// `None` once the connection is gone.
type Pending = Arc<Mutex<Option<(u64, HashMap<u64, oneshot::Sender<Result<Value>>>)>>>;

/// A connection. Commands may overlap; clones share the connection, which
/// closes with the last of them.
#[derive(Clone)]
pub struct Rpc {
    outgoing: mpsc::UnboundedSender<String>,
    pending: Pending,
    _tasks: Arc<Tasks>,
}

struct Tasks([AbortHandle; 2]);

impl Drop for Tasks {
    fn drop(&mut self) {
        self.0.iter().for_each(AbortHandle::abort);
    }
}

impl Rpc {
    /// Connects. `on_event` runs for every event, in order, before any later
    /// message is handled. It must not block; to answer an event with a
    /// command, spawn a task.
    pub async fn connect(
        url: &str,
        mut on_event: impl FnMut(Event) + Send + 'static,
    ) -> Result<Rpc> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) = tokio_tungstenite::connect_async_with_config(url, Some(config), true)
            .await
            .with_context(|| format!("connect to {url}"))?;
        let (sink, mut incoming) = socket.split();
        let (outgoing, queue) = mpsc::unbounded_channel();
        let pending: Pending = Arc::new(Mutex::new(Some((0, HashMap::new()))));

        let waiting = pending.clone();
        let reader = tokio::spawn(async move {
            while let Some(Ok(message)) = incoming.next().await {
                let data = match message {
                    Message::Text(text) => text.as_bytes().to_vec(),
                    Message::Binary(data) => data.to_vec(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                if let Some(event) = dispatch(&waiting, &data) {
                    on_event(event);
                }
            }
            // Dropping the senders fails every command that still waits.
            waiting.lock().unwrap().take();
        });
        let writer = tokio::spawn(write(sink, queue));
        Ok(Rpc {
            outgoing,
            pending,
            _tasks: Arc::new(Tasks([reader.abort_handle(), writer.abort_handle()])),
        })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_in("", method, params).await
    }

    /// A command for one DevTools session of the connection.
    pub async fn call_in(&self, session: &str, method: &str, params: Value) -> Result<Value> {
        let (reply, answer) = oneshot::channel();
        let id = {
            let mut pending = self.pending.lock().unwrap();
            let Some((last_id, waiting)) = pending.as_mut() else {
                bail!("{method}: the browser closed the connection");
            };
            *last_id += 1;
            waiting.insert(*last_id, reply);
            *last_id
        };
        let mut command = json!({"id": id, "method": method, "params": params});
        if !session.is_empty() {
            command["sessionId"] = session.into();
        }
        let _forget = Forget(&self.pending, id);
        let _ = self.outgoing.send(command.to_string());
        match answer.await {
            Ok(result) => result.with_context(|| method.to_string()),
            Err(_) => bail!("{method}: the browser closed the connection"),
        }
    }
}

/// Removes a command from the waiting list when its caller gives up.
struct Forget<'a>(&'a Pending, u64);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        if let Some((_, waiting)) = self.0.lock().unwrap().as_mut() {
            waiting.remove(&self.1);
        }
    }
}

async fn write(mut sink: SplitSink<Socket, Message>, mut queue: mpsc::UnboundedReceiver<String>) {
    while let Some(text) = queue.recv().await {
        if sink.send(Message::text(text)).await.is_err() {
            return;
        }
    }
}

/// Delivers a reply to its caller, or returns the event.
fn dispatch(pending: &Pending, data: &[u8]) -> Option<Event> {
    let mut message: Value = from_browser(data).ok()?;
    if let Some(id) = message["id"].as_u64() {
        let mut pending = pending.lock().unwrap();
        let waiter = pending.as_mut()?.1.remove(&id)?;
        // DevTools: {"error":{"message":…}}. BiDi: {"error":"code","message":…}.
        let result = match &message["error"] {
            Value::Null => Ok(message["result"].take()),
            Value::String(code) => Err(anyhow!(
                "{code}: {}",
                message["message"].as_str().unwrap_or_default()
            )),
            error => Err(anyhow!(
                "{}",
                error["message"].as_str().unwrap_or("unknown error")
            )),
        };
        let _ = waiter.send(result);
        return None;
    }
    Some(Event {
        method: message["method"].as_str()?.to_string(),
        session: message["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        params: message["params"].take(),
    })
}

#[cfg(test)]
pub mod testing {
    use tokio::net::TcpListener;

    use super::*;

    /// A WebSocket server for one client. `handle` gets every command and
    /// returns the messages to send back.
    pub async fn fake_server<F>(mut handle: F) -> String
    where
        F: FnMut(Value) -> Vec<Value> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                let Ok(text) = message.to_text() else { break };
                let Ok(command) = serde_json::from_str(text) else {
                    break;
                };
                for reply in handle(command) {
                    if reply == "close" {
                        return;
                    }
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            }
        });
        format!("ws://{address}")
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::fake_server, *};

    #[tokio::test]
    async fn replies_reach_their_callers_in_any_order() {
        let mut held = None;
        let url = fake_server(move |command| {
            let reply = json!({"id": command["id"], "result": command["params"]});
            match held.take() {
                None => {
                    held = Some(reply);
                    vec![json!({"method": "Page.event", "params": {"a": 1}, "sessionId": "s"})]
                }
                Some(first) => vec![reply, first],
            }
        })
        .await;
        let (events, mut seen) = mpsc::unbounded_channel();
        let rpc = Rpc::connect(&url, move |event| drop(events.send(event)))
            .await
            .unwrap();
        let (one, two) = tokio::join!(rpc.call("a", json!(1)), rpc.call_in("s", "b", json!(2)));
        assert_eq!((one.unwrap(), two.unwrap()), (json!(1), json!(2)));
        let event = seen.recv().await.unwrap();
        assert_eq!(
            (event.method.as_str(), event.session.as_str()),
            ("Page.event", "s")
        );
        assert_eq!(event.params["a"], 1);
    }

    #[tokio::test]
    async fn both_error_forms_are_understood() {
        let url = fake_server(|command| {
            let error = match command["method"].as_str() {
                Some("cdp") => json!({"id": command["id"], "error": {"code": -32000, "message": "No node"}}),
                _ => json!({"id": command["id"], "type": "error", "error": "no such request", "message": "gone"}),
            };
            vec![error]
        })
        .await;
        let rpc = Rpc::connect(&url, |_| {}).await.unwrap();
        let cdp = rpc.call("cdp", json!({})).await.unwrap_err();
        assert_eq!(format!("{cdp:#}"), "cdp: No node");
        let bidi = rpc.call("bidi", json!({})).await.unwrap_err();
        assert_eq!(format!("{bidi:#}"), "bidi: no such request: gone");
    }

    #[tokio::test]
    async fn a_lost_connection_fails_every_command() {
        let url = fake_server(|_| vec![json!("close")]).await;
        let rpc = Rpc::connect(&url, |_| {}).await.unwrap();
        for _ in 0..2 {
            let err = rpc.call("Page.enable", json!({})).await.unwrap_err();
            assert!(err.to_string().contains("closed the connection"), "{err}");
        }
    }

    #[tokio::test]
    async fn an_abandoned_command_is_forgotten() {
        let url = fake_server(|_| vec![]).await;
        let rpc = Rpc::connect(&url, |_| {}).await.unwrap();
        let wait = std::time::Duration::from_millis(20);
        assert!(
            tokio::time::timeout(wait, rpc.call("x", json!({})))
                .await
                .is_err()
        );
        assert!(rpc.pending.lock().unwrap().as_ref().unwrap().1.is_empty());
    }
}
