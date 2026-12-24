//! Where a browser puts its window.

use anyhow::Result;

use super::xvfb::Xvfb;

/// `headless` in the config means "do not bother the user", not Chrome's
/// headless mode: that one is easier to detect. So the browser runs with a
/// window on a display nobody sees, and falls back to its own headless mode
/// only when there is no way to get one.
pub struct Display {
    /// Whether the browser has to run in its own headless mode.
    pub headless: bool,
    xvfb: Option<Xvfb>,
}

impl Display {
    pub async fn prepare(headless: bool) -> Result<Display> {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
        let mut display = Display {
            headless: headless && cfg!(windows),
            xvfb: None,
        };
        if !headless || cfg!(windows) || has_display {
            return Ok(display);
        }
        if crate::paths::find_program("Xvfb").is_some() {
            display.xvfb = Some(Xvfb::start().await?);
        } else {
            tracing::warn!(
                "headless without DISPLAY or Xvfb; falling back to the browser's own headless mode"
            );
            display.headless = true;
        }
        Ok(display)
    }

    /// For the environment of the browser or its driver.
    pub fn envs(&self) -> Vec<(String, String)> {
        let xvfb = self.xvfb.iter();
        xvfb.map(|xvfb| ("DISPLAY".to_string(), xvfb.display.clone()))
            .collect()
    }

    pub async fn stop(self) {
        if let Some(xvfb) = self.xvfb {
            xvfb.stop().await;
        }
    }
}
