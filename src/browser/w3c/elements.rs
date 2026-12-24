//! Elements addressed by driver-side reference.
//!
//! A closed shadow root is invisible to page JavaScript, but the driver hands
//! it over. That makes these calls the only way to a Turnstile widget.

use std::collections::HashMap;

use anyhow::{Result, bail};
use reqwest::Method;
use serde_json::{Value, json};

use super::session::{DriverError, Session};

/// Keys fixed by the W3C specification.
const ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";
const SHADOW_KEY: &str = "shadow-6066-11e4-a52e-4f735466cecf";

const NO_SUCH_ELEMENT: &str = "no such element";
const NO_SUCH_SHADOW_ROOT: &str = "no such shadow root";

/// Every candidate host costs a round-trip, so an unbounded walk over a large
/// page would use up the whole `maxTimeout`.
const SHADOW_WALK_MAX_NODES: usize = 400;
const SHADOW_WALK_MAX_DEPTH: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The outcome of [`Session::find_through_shadow_dom`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShadowSearch {
    pub element: Option<String>,
    /// How many possible hosts were asked for a shadow root.
    pub probed: usize,
}

impl Session {
    /// Elements of the current frame. No match is an empty list.
    pub async fn find_elements(&self, selector: &str) -> Result<Vec<String>> {
        self.find_in(None, selector).await
    }

    /// Searches a shadow root, or the document.
    async fn find_in(&self, shadow: Option<&str>, selector: &str) -> Result<Vec<String>> {
        let path = match shadow {
            Some(id) => format!("/shadow/{id}/elements"),
            None => "/elements".to_string(),
        };
        let payload = json!({"using": "css selector", "value": selector});
        let found = match self.post(&path, payload).await {
            Ok(found) => found,
            Err(err) if DriverError::has_code(&err, &[NO_SUCH_ELEMENT]) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let references: Vec<HashMap<String, String>> = serde_json::from_value(found)?;
        Ok(references
            .into_iter()
            .filter_map(|mut reference| reference.remove(ELEMENT_KEY))
            .filter(|id| !id.is_empty())
            .collect())
    }

    /// The shadow root of an element, open or closed.
    pub async fn shadow_root(&self, element: &str) -> Result<Option<String>> {
        match self
            .get::<Value>(&format!("/element/{element}/shadow"))
            .await
        {
            Ok(reference) => Ok(reference[SHADOW_KEY].as_str().map(str::to_string)),
            Err(err) if DriverError::has_code(&err, &[NO_SUCH_SHADOW_ROOT, NO_SUCH_ELEMENT]) => {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// The first element that matches, in the document or in a shadow root at
    /// any depth.
    pub async fn find_through_shadow_dom(&self, selector: &str) -> Result<ShadowSearch> {
        let mut search = ShadowSearch {
            element: self.find_elements(selector).await?.into_iter().next(),
            probed: 0,
        };
        if search.element.is_some() {
            return Ok(search);
        }
        let mut roots = vec![None];
        for _ in 0..SHADOW_WALK_MAX_DEPTH {
            let mut deeper = Vec::new();
            for root in roots {
                // An element may vanish while we walk; the rest is still worth it.
                let hosts = self.find_in(root.as_deref(), "*").await.unwrap_or_default();
                for host in hosts {
                    if search.probed >= SHADOW_WALK_MAX_NODES {
                        bail!("shadow walk hit its {SHADOW_WALK_MAX_NODES}-node cap");
                    }
                    search.probed += 1;
                    let Ok(Some(shadow)) = self.shadow_root(&host).await else {
                        continue;
                    };
                    let found = self.find_in(Some(&shadow), selector).await;
                    if let Some(element) = found.unwrap_or_default().into_iter().next() {
                        search.element = Some(element);
                        return Ok(search);
                    }
                    deeper.push(Some(shadow));
                }
            }
            if deeper.is_empty() {
                break;
            }
            roots = deeper;
        }
        Ok(search)
    }

    /// Position and size in viewport coordinates.
    pub async fn element_rect(&self, element: &str) -> Result<Rect> {
        let rect: Value = self.get(&format!("/element/{element}/rect")).await?;
        let field = |name: &str| rect[name].as_f64().unwrap_or_default();
        Ok(Rect {
            x: field("x"),
            y: field("y"),
            width: field("width"),
            height: field("height"),
        })
    }

    pub async fn element_attribute(&self, element: &str, name: &str) -> Result<Option<String>> {
        let path = format!("/element/{element}/attribute/{name}");
        match self.get(&path).await {
            Err(err) if DriverError::has_code(&err, &[NO_SUCH_ELEMENT]) => Ok(None),
            result => result,
        }
    }

    /// A native click: the driver scrolls the element into view and sends a
    /// trusted pointer event.
    pub async fn click_element(&self, element: &str) -> Result<()> {
        self.post(&format!("/element/{element}/click"), json!({}))
            .await
            .map(drop)
    }

    /// Whether a checkbox is ticked.
    pub async fn element_selected(&self, element: &str) -> Result<bool> {
        self.get(&format!("/element/{element}/selected")).await
    }

    /// Makes an iframe the target of every later command, until
    /// [`Session::switch_to_default_content`].
    pub async fn switch_to_frame(&self, element: &str) -> Result<()> {
        self.post("/frame", json!({"id": {ELEMENT_KEY: element}}))
            .await
            .map(drop)
    }

    pub async fn switch_to_default_content(&self) -> Result<()> {
        self.post("/frame", json!({"id": null})).await.map(drop)
    }

    pub async fn perform_actions(&self, actions: Value) -> Result<()> {
        self.post("/actions", json!({"actions": actions}))
            .await
            .map(drop)
    }

    pub async fn release_actions(&self) -> Result<()> {
        let path = format!("/session/{}/actions", self.id());
        self.command(Method::DELETE, &path, None).await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::session::testing::*, *};

    fn reference(id: &str) -> String {
        format!(r#"{{"{ELEMENT_KEY}":"{id}"}}"#)
    }

    #[tokio::test]
    async fn references_are_unwrapped() {
        let (session, log) =
            fake_session(|_| (200, format!("[{},{}]", reference("a"), reference("b")))).await;
        assert_eq!(session.find_elements("iframe").await.unwrap(), ["a", "b"]);
        assert_eq!(calls(&log), ["POST /session/S/elements"]);
        assert_eq!(
            body(&log, 0),
            json!({"using": "css selector", "value": "iframe"})
        );
    }

    #[tokio::test]
    async fn no_match_is_not_an_error() {
        let missing = r#"{"error":"no such element","message":"nothing matched"}"#;
        for (status, value) in [(200, "[]"), (404, missing)] {
            let (session, _) = answering(status, value).await;
            assert!(session.find_elements("iframe").await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn an_element_without_a_shadow_root() {
        // Firefox sends the code and no message.
        let (session, log) =
            answering(404, r#"{"error":"no such shadow root","message":""}"#).await;
        assert_eq!(session.shadow_root("e").await.unwrap(), None);
        assert_eq!(calls(&log), ["GET /session/S/element/e/shadow"]);

        let (session, _) = answering(500, r#"{"error":"unknown error","message":"died"}"#).await;
        assert!(session.shadow_root("e").await.is_err());
    }

    /// `doc > host1 # shadow1 > host2 # shadow2 > input`, all roots closed.
    #[tokio::test]
    async fn a_match_is_found_through_nested_shadow_roots() {
        let (session, log) = fake_session(|recorded| {
            let everything = recorded.body["value"] == "*";
            let value = match recorded
                .call
                .strip_prefix("POST /session/S")
                .unwrap_or_default()
            {
                "/elements" if everything => {
                    format!("[{},{}]", reference("plain"), reference("host1"))
                }
                "/shadow/shadow1/elements" if everything => format!("[{}]", reference("host2")),
                "/shadow/shadow2/elements" => format!("[{}]", reference("input")),
                "" => match recorded.call.as_str() {
                    "GET /session/S/element/host1/shadow" => {
                        format!(r#"{{"{SHADOW_KEY}":"shadow1"}}"#)
                    }
                    "GET /session/S/element/host2/shadow" => {
                        format!(r#"{{"{SHADOW_KEY}":"shadow2"}}"#)
                    }
                    _ => {
                        return (
                            404,
                            r#"{"error":"no such shadow root","message":""}"#.into(),
                        );
                    }
                },
                _ => "[]".to_string(),
            };
            (200, value)
        })
        .await;
        let found = session.find_through_shadow_dom("input").await.unwrap();
        assert_eq!(
            found,
            ShadowSearch {
                element: Some("input".into()),
                probed: 3
            }
        );
        assert_eq!(
            calls(&log).last().unwrap(),
            "POST /session/S/shadow/shadow2/elements"
        );
    }

    #[tokio::test]
    async fn the_shadow_walk_is_bounded() {
        let (session, _) = fake_session(|recorded| {
            if recorded.call.starts_with("GET") {
                return (
                    404,
                    r#"{"error":"no such shadow root","message":""}"#.into(),
                );
            }
            let count = if recorded.body["value"] == "*" {
                401
            } else {
                0
            };
            (200, format!("[{}]", vec![reference("e"); count].join(",")))
        })
        .await;
        let err = session.find_through_shadow_dom("input").await.unwrap_err();
        assert!(err.to_string().contains("400-node cap"), "{err}");
    }

    #[tokio::test]
    async fn element_commands_use_the_right_wire_shape() {
        let (session, log) = answering(200, "null").await;
        session.click_element("e").await.unwrap();
        session.switch_to_frame("f").await.unwrap();
        session.switch_to_default_content().await.unwrap();
        session.perform_actions(json!([])).await.unwrap();
        session.release_actions().await.unwrap();
        assert_eq!(
            calls(&log),
            [
                "POST /session/S/element/e/click",
                "POST /session/S/frame",
                "POST /session/S/frame",
                "POST /session/S/actions",
                "DELETE /session/S/actions",
            ]
        );
        // Some drivers reject a missing body, and a missing id.
        assert_eq!(body(&log, 0), json!({}));
        assert_eq!(body(&log, 1), json!({"id": {ELEMENT_KEY: "f"}}));
        assert_eq!(body(&log, 2), json!({"id": null}));
    }

    #[tokio::test]
    async fn element_state() {
        let (session, log) = answering(200, "true").await;
        assert!(session.element_selected("e").await.unwrap());
        assert_eq!(calls(&log), ["GET /session/S/element/e/selected"]);

        let (session, _) = answering(200, "null").await;
        assert_eq!(session.element_attribute("e", "x").await.unwrap(), None);
        let (session, _) = answering(200, r#"{"x":1,"y":2.5,"width":3,"height":4}"#).await;
        let rect = session.element_rect("e").await.unwrap();
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (1.0, 2.5, 3.0, 4.0)
        );
    }
}
