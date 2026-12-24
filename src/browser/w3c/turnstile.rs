//! The Turnstile checkbox, reached through the driver.
//!
//! Two closed shadow roots hide it from page JavaScript: one around the iframe
//! in the page, one around the checkbox inside that iframe.

use std::time::Duration;

use anyhow::{Context, Result};

use super::session::Session;

/// The cross-origin iframe that Cloudflare serves the widget in.
pub const CHALLENGE_FRAME: &str = r#"iframe[src*="challenges.cloudflare.com"]"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checkbox {
    Ticked,
    /// Clicked, but it did not become ticked.
    NotTicked,
    /// A challenge that wants no click has none.
    Missing,
    NoWidget,
}

impl Session {
    /// Clicks the checkbox, unless it is ticked already. Leaves the session in
    /// the top-level page, except when cancelled.
    pub async fn tick_turnstile_checkbox(&self) -> Result<Checkbox> {
        let Some(frame) = self.find_through_shadow_dom(CHALLENGE_FRAME).await?.element else {
            return Ok(Checkbox::NoWidget);
        };
        self.switch_to_frame(&frame)
            .await
            .context("enter the challenge frame")?;
        let result = self.tick_in_frame().await;
        self.switch_to_default_content()
            .await
            .context("leave the challenge frame")?;
        result
    }

    async fn tick_in_frame(&self) -> Result<Checkbox> {
        let search = self.find_through_shadow_dom("input[type=checkbox]").await?;
        let Some(checkbox) = search.element else {
            return Ok(Checkbox::Missing);
        };
        if self.element_selected(&checkbox).await.unwrap_or(false) {
            return Ok(Checkbox::Ticked);
        }
        self.click_element(&checkbox)
            .await
            .context("click the checkbox")?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Cloudflare replaces an accepted widget, so an element that is gone
        // counts as a success.
        match self.element_selected(&checkbox).await {
            Ok(false) => Ok(Checkbox::NotTicked),
            Ok(true) | Err(_) => Ok(Checkbox::Ticked),
        }
    }
}
